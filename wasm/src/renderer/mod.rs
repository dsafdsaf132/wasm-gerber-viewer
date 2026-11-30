mod buffer;
mod camera;
mod composite;
mod shader;

// Internal use only
use buffer::{BufferCache, Fbo, TriangleTemplateBufferCache};
use camera::{compute_rte_transform_and_eye_for_origin, eye_nm_to_hi_lo, Camera};
use composite::{
    get_bit as composite_get_bit, normalize_fallback_bounds, preset_bitset,
    validate_bitset as validate_composite_bitset,
    validate_source_count as validate_composite_source_count, CompositeDiagnostics,
    CompositeLayerMetadata, CompositePreset, MaskSourceKind, OutlineMaskCacheKey,
    ResolvedMaskSource, MAX_COMPOSITE_SOURCES,
};
use shader::{
    compile_program, ShaderProgram, ShaderPrograms, ALWAYS, ARRAY_BUFFER, BLEND, COLOR_BUFFER_BIT,
    EQUAL, FLOAT, FUNC_ADD, HIGHLIGHT_FRAGMENT_SHADER, HIGHLIGHT_STENCIL_FRAGMENT_SHADER,
    HIGHLIGHT_VERTEX_SHADER, INVERT, KEEP, NOTEQUAL, ONE, ONE_MINUS_SRC_ALPHA, REPLACE, SRC_ALPHA,
    STATIC_DRAW, STENCIL_BUFFER_BIT, STENCIL_TEST, STREAM_DRAW, TRIANGLES, ZERO,
};

use crate::geometry::{
    Arcs, Boundary, Circles, GerberData, Lines, PathRegions, PathRegionsBuilder, Thermals,
    TriangleTemplateInstances, Triangles, PATH_SECTOR_VERTEX_FLOATS,
};
use crate::geometry::{RegionContour, RegionSegment};
use crate::interaction::{HighlightBatch, InteractionFeature, PathRegionRef};
use crate::parser::geometry::{build_path_regions, canonical_arc_curve_bounds};
use crate::parser::ParserState;
use js_sys::{Array, Float32Array, Int32Array, Reflect, Uint32Array};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use wasm_bindgen::{prelude::*, JsCast};
use web_sys::{
    WebGl2RenderingContext, WebGlBuffer, WebGlFramebuffer, WebGlProgram, WebGlRenderbuffer,
    WebGlSampler, WebGlTexture, WebGlVertexArrayObject,
};

const PATH_SECTOR_VERTEX_FLOATS_U32: u32 = PATH_SECTOR_VERTEX_FLOATS as u32;
const EXACT_F32_NM_LIMIT: i32 = 16_777_216;
const COMPOSITE_SOURCE_UNIFORMS: [&str; 8] = [
    "u_source0",
    "u_source1",
    "u_source2",
    "u_source3",
    "u_source4",
    "u_source5",
    "u_source6",
    "u_source7",
];
type OutlineFillLayers = (Vec<GerberData>, Vec<RegionContour>);

enum CompositeVisibleBits<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl CompositeVisibleBits<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(bits) => bits,
            Self::Owned(bits) => bits,
        }
    }

    fn into_owned(self) -> Result<Vec<u8>, JsValue> {
        match self {
            Self::Owned(bits) => Ok(bits),
            Self::Borrowed(bits) => {
                let mut owned = Vec::new();
                owned.try_reserve_exact(bits.len()).map_err(|_| {
                    JsValue::from_str("Unable to reserve memory for composite visible areas")
                })?;
                owned.extend_from_slice(bits);
                Ok(owned)
            }
        }
    }
}

/// Metadata for a single user layer (may contain multiple polarity sublayers)
pub struct LayerMetadata {
    gerber_data: Vec<GerberData>,    // Polarity sublayers for this layer
    fbo: Fbo,                        // FBO for rendering this layer
    buffer_caches: Vec<BufferCache>, // Buffer cache per polarity sublayer
    boundary: Boundary,              // Combined boundary
    fbo_dirty: bool,
    fbo_transform: Option<[f64; 9]>,
    fbo_generation: u64,
    inner_outline_pixels: f32,
    inner_outline_world: f32,
    cpu_geometry_released: bool,
    has_path_regions: bool,
    mask_in_red: bool,
}

/// WebGL renderer for Gerber graphics with multi-layer support
/// Shared multisampled render target. Every layer mask is drawn into it and
/// resolved into the layer's own texture, so one allocation anti-aliases all
/// layers: width x height x samples x (1 byte colour + 1 byte stencil).
struct MsaaTarget {
    framebuffer: WebGlFramebuffer,
    color: web_sys::WebGlRenderbuffer,
    /// Allocated the first time a layer that needs it (one with path
    /// regions, the same test as the layer's own FBO) is drawn, then kept
    /// for every later layer. Always `STENCIL_INDEX8`: with the R8 colour
    /// that is two bytes per pixel per sample, which the export budget
    /// counts, and a context that cannot multisample it renders the masks
    /// point-sampled rather than taking a larger format.
    stencil: Option<web_sys::WebGlRenderbuffer>,
    width: u32,
    height: u32,
    samples: i32,
}

/// Why a multisample target or its stencil could not be created. Each
/// allocation is checked as soon as it is made, and the first failure is
/// the one kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MsaaFailure {
    /// The context cannot multisample the R8 mask with a `STENCIL_INDEX8`
    /// stencil: fewer than two samples, or a format unsupported or
    /// incompatible in sample count (`INVALID_OPERATION` from the storage
    /// call, `FRAMEBUFFER_UNSUPPORTED` or `FRAMEBUFFER_INCOMPLETE_MULTISAMPLE`).
    /// The masks render point-sampled until the context is restored.
    Unsupported,
    /// `OUT_OF_MEMORY` or `INVALID_VALUE` (a size the context will not
    /// allocate). Not retried at this size; another size or toggling the
    /// option retries.
    SizeLimited,
    /// The context was lost. Nothing is recorded; restoring the context
    /// rebuilds the renderer.
    ContextLost,
    /// Any other GL error or framebuffer status, kept as reported. Not
    /// retried until the option is toggled or the context restored.
    Unexpected(u32),
}

/// How a batch of layer masks is being rendered, which decides what happens
/// when multisampling becomes unavailable part-way through the batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaskRenderMode {
    /// A whole frame (screen or offscreen pixels): every mask is redrawn
    /// point-sampled in the same call, so the frame never mixes modes.
    Frame,
    /// One tile of a tiled export. Earlier tiles are already out of reach,
    /// so the call fails instead of producing a tile in the other mode.
    Tile,
}

/// Anti-aliasing state for diagnostics and tests.
pub struct AntiAliasingDiagnostics {
    pub enabled: bool,
    pub requested_samples: i32,
    pub samples: i32,
    pub status: &'static str,
    pub target_allocated: bool,
    pub stencil_allocated: bool,
    pub failed_size: Option<(u32, u32)>,
    pub unexpected_error: Option<u32>,
    /// "multisampled" or "point-sampled": the mode the masks were last drawn
    /// in, which an exporter pins so every band of a PNG comes out alike.
    pub mode: &'static str,
}

/// Returned by a `render_tile*` call that would otherwise produce a tile in
/// a different anti-aliasing mode from the tiles before it.
const MSAA_TILE_MODE_CHANGED: &str = "Anti-aliasing became unavailable during a tiled render; the tile was \
     not produced so the export does not mix anti-aliased and point-sampled tiles. Retry the export.";

/// What the masks of one batch need from the multisample target.
#[derive(Default)]
struct MaskNeeds {
    r8: bool,
    other: bool,
    stencil: bool,
}

/// Samples per pixel for the layer masks. Triangle edges (regions, macro
/// flashes, path regions) and line bodies are anti-aliased by the multisampling; discs and
/// arcs compute their edge coverage analytically in the fragment
/// shader, which multisampling cannot do for a `discard`-shaped edge.
const DEFAULT_MSAA_SAMPLES: i32 = 4;

/// Bounded, allocation-free error checkpoints for worker payload uploads.
/// Keep polarity sublayer resources separate, but share error checkpoints
/// across the whole layer without synchronizing for every attribute buffer.
/// Other upload paths keep their existing immediate error checks.
struct BufferUploadBatch<'a> {
    gl: &'a WebGl2RenderingContext,
    bytes: usize,
}

impl<'a> BufferUploadBatch<'a> {
    const MAX_BYTES: usize = 16 * 1024 * 1024;

    fn new(gl: &'a WebGl2RenderingContext) -> Self {
        Renderer::drain_gl_errors(gl);
        Self { gl, bytes: 0 }
    }

    fn checkpoint(&mut self) -> Result<(), JsValue> {
        let mut error = self.gl.get_error();
        if error != WebGl2RenderingContext::NO_ERROR {
            // Failed allocation can also make subsequent bufferSubData or
            // attribute setup invalid. Error flags have no guaranteed order;
            // preserve OOM/context loss rather than reporting only a symptom.
            for _ in 1..Renderer::MAX_GL_ERROR_DRAIN {
                let next = self.gl.get_error();
                if next == WebGl2RenderingContext::NO_ERROR {
                    break;
                }
                if next == WebGl2RenderingContext::CONTEXT_LOST_WEBGL
                    || (next == WebGl2RenderingContext::OUT_OF_MEMORY
                        && error != WebGl2RenderingContext::CONTEXT_LOST_WEBGL)
                {
                    error = next;
                }
            }
            let cause = if error == WebGl2RenderingContext::CONTEXT_LOST_WEBGL
                || self.gl.is_context_lost()
            {
                " (WebGL context lost)"
            } else if error == WebGl2RenderingContext::OUT_OF_MEMORY {
                " (GPU allocation out of memory)"
            } else {
                ""
            };
            return Err(JsValue::from_str(&format!(
                "WebGL buffer upload batch failed with error 0x{error:x}{cause}"
            )));
        }
        self.bytes = 0;
        Ok(())
    }

    fn finish_with_error(&mut self, error: JsValue) -> JsValue {
        match self.checkpoint() {
            Ok(()) => error,
            Err(upload_error) => upload_error,
        }
    }

    fn upload(&mut self, data: &Float32Array) -> Result<(), JsValue> {
        let bytes = data.byte_length() as usize;
        self.gl
            .buffer_data_with_f64(ARRAY_BUFFER, bytes as f64, STATIC_DRAW);
        self.gl
            .buffer_sub_data_with_i32_and_array_buffer_view(ARRAY_BUFFER, 0, data);
        self.bytes = self.bytes.saturating_add(bytes);
        // Whole attributes keep their existing buffer layout. A crossing or
        // oversized attribute is checked immediately after its upload; the
        // threshold is not a hard cap on the size of an individual buffer.
        if self.bytes >= Self::MAX_BYTES {
            self.checkpoint()?;
        }
        Ok(())
    }

    fn upload_f32_slice(&mut self, data: &[f32]) -> Result<(), JsValue> {
        unsafe {
            let array = Float32Array::view(data);
            self.upload(&array)
        }
    }
}

pub struct Renderer {
    gl: WebGl2RenderingContext,
    explicit_size: Option<(u32, u32)>,
    msaa_target: Option<MsaaTarget>,
    /// Set once the context proves unable to multisample or resolve the mask
    /// formats (too few samples, incomplete framebuffer, failed blit), so the
    /// masks are rendered directly from then on. Cleared on context restore.
    msaa_unsupported: bool,
    /// Canvas size at which the last allocation failed for lack of memory.
    /// The same size is not retried every frame; a different size is.
    msaa_failed_size: Option<(u32, u32)>,
    /// GL error or framebuffer status of an unexpected allocation failure.
    msaa_unexpected_error: Option<u32>,
    /// Set when multisampling stops being available (allocation or resolve
    /// failure) so the current batch of masks can be made consistent: the
    /// masks already drawn multisampled are invalidated and redrawn
    /// point-sampled before anything is composited.
    msaa_fell_back: bool,
    /// Mode of the masks cached since the last invalidation: true when they
    /// were drawn through the multisample target. A batch is multisampled
    /// only when the option is on, every mask it draws is R8 and the target
    /// is available; otherwise the whole batch is point-sampled, so one
    /// frame, and one tiled export, never mixes the two. Decided before the
    /// first mask of a batch by `preflight_msaa`, which invalidates the
    /// caches when the mode changes.
    batch_multisampled: bool,
    batch_samples: i32,
    /// True while a layer mask is drawn into the multisample target with
    /// per-sample coverage: the shaders compute analytic edge alpha,
    /// SAMPLE_ALPHA_TO_COVERAGE turns it into a sample mask, and the blend
    /// writes one (dark) or zero (clear) to the covered samples. False for
    /// the option-off path, an RGBA8 fallback mask and the direct fallback,
    /// which all render exactly as the option off.
    mask_pass_analytic_edges: bool,
    layers: Vec<Option<LayerMetadata>>, // Sparse vec (None = deallocated slot)
    composites: Vec<Option<CompositeLayerMetadata>>,
    internal_layer_ids: HashSet<usize>,
    outline_mask_cache: HashMap<OutlineMaskCacheKey, OutlineMaskCacheEntry>,
    composite_errors: HashMap<usize, String>,
    layer_count: usize, // Active layer count
    programs: ShaderPrograms,
    camera: Camera,
    quad_buffer: WebGlBuffer, // Shared quad buffer for all layers
    fullscreen_vertex_array: WebGlVertexArrayObject,
    minimum_feature_pixels: f32,
    /// Anti-aliased layer masks: multisampled render target plus analytic
    /// edge coverage in the disc, arc and hole shaders (lines and triangles use
    /// hardware multisampling). Off by default;
    /// costs one canvas-sized multisample target and a resolve per layer.
    anti_aliasing: bool,
    msaa_samples: i32,
    msaa_supported_samples: Option<(u32, u32)>,
    highlight_program: Option<ShaderProgram>,
    highlight_stencil_program: Option<ShaderProgram>,
    highlight_buffer: Option<WebGlBuffer>,
    highlight_buffer_lo: Option<WebGlBuffer>,
    highlight_vertex_array: Option<WebGlVertexArrayObject>,
    membership_scratch: Option<Fbo>,
    membership_scratch_owner: Option<(usize, [f64; 9])>,
    active_composite_scratch: HashSet<usize>,
    render_scratch_growth_count: u64,
    selection_composite_id: Option<usize>,
    composite_area_scan: Option<CompositeAreaScanState>,
}

struct CompositeAreaScanState {
    composite_id: usize,
    transform: [f64; 9],
    width: u32,
    height: u32,
    next_row: u32,
    present: Vec<u8>,
    membership_pixels: Vec<u8>,
    outline_pixels: Vec<u8>,
}

struct OutlineMaskCacheEntry {
    layer_id: usize,
    references: usize,
}

struct BufferCacheBuildGuard {
    gl: WebGl2RenderingContext,
    cache: BufferCache,
    committed: bool,
}

struct FboBuildGuard {
    gl: WebGl2RenderingContext,
    framebuffer: Option<WebGlFramebuffer>,
    texture: Option<WebGlTexture>,
    stencil: Option<WebGlRenderbuffer>,
}

/// Restores only the bindings temporarily touched by an unsuccessful FBO
/// allocation. Unlike `GlObjectBindingStateGuard`, this deliberately avoids
/// walking every texture unit on the normal layer allocation path.
struct FboBuildBindingGuard {
    gl: WebGl2RenderingContext,
    draw_framebuffer: Option<JsValue>,
    read_framebuffer: Option<JsValue>,
    renderbuffer: Option<JsValue>,
    active_texture: u32,
    texture_2d: Option<JsValue>,
    restore: bool,
}

enum FboBuildError {
    UnsupportedFormat(JsValue),
    Fatal(JsValue),
}

impl FboBuildError {
    fn into_js_value(self) -> JsValue {
        match self {
            Self::UnsupportedFormat(error) | Self::Fatal(error) => error,
        }
    }
}

struct FboListBuildGuard {
    gl: WebGl2RenderingContext,
    fbos: Vec<Option<Fbo>>,
}

struct GlCapabilityGuard {
    gl: WebGl2RenderingContext,
    capability: u32,
    was_enabled: bool,
}

struct PixelStoreUnpackAlignmentGuard {
    gl: WebGl2RenderingContext,
    states: [(u32, i32); 6],
}

struct PixelStorePackAlignmentGuard {
    gl: WebGl2RenderingContext,
    states: [(u32, i32); 4],
}

struct GlObjectBindingStateGuard {
    gl: WebGl2RenderingContext,
    draw_framebuffer: Option<JsValue>,
    read_framebuffer: Option<JsValue>,
    renderbuffer: Option<JsValue>,
    program: Option<JsValue>,
    vertex_array: Option<JsValue>,
    array_buffer: Option<JsValue>,
    pixel_pack_buffer: Option<JsValue>,
    pixel_unpack_buffer: Option<JsValue>,
    active_texture: u32,
    texture_2d_bindings: Vec<(u32, Option<JsValue>, Option<JsValue>)>,
    read_buffer: u32,
    draw_buffers: Vec<u32>,
}

struct RasterWriteStateGuard {
    gl: WebGl2RenderingContext,
    capability_states: [(u32, bool); 9],
    viewport: [i32; 4],
    blend: BlendState,
    clear_color: [f32; 4],
    clear_stencil: i32,
    color_mask: [bool; 4],
    stencil_front: StencilFaceState,
    stencil_back: StencilFaceState,
    _object_bindings: GlObjectBindingStateGuard,
}

#[derive(Clone, Copy)]
struct BlendState {
    equation_rgb: u32,
    equation_alpha: u32,
    source_rgb: u32,
    destination_rgb: u32,
    source_alpha: u32,
    destination_alpha: u32,
}

#[derive(Clone, Copy)]
struct StencilFaceState {
    func: u32,
    reference: i32,
    value_mask: u32,
    write_mask: u32,
    fail: u32,
    depth_fail: u32,
    depth_pass: u32,
}

impl GlObjectBindingStateGuard {
    const COMPOSITE_TEXTURE_UNIT_COUNT: u32 = 8;

    fn optional_object(
        gl: &WebGl2RenderingContext,
        parameter: u32,
    ) -> Result<Option<JsValue>, JsValue> {
        let value = gl.get_parameter(parameter)?;
        if value.is_null() || value.is_undefined() || value.as_f64() == Some(0.0) {
            return Ok(None);
        }
        Ok(Some(value))
    }

    fn parameter_u32(
        gl: &WebGl2RenderingContext,
        parameter: u32,
        label: &str,
    ) -> Result<u32, JsValue> {
        gl.get_parameter(parameter)?
            .as_f64()
            .map(|value| value as u32)
            .ok_or_else(|| JsValue::from_str(&format!("WebGL {label} is unavailable")))
    }

    fn capture(gl: &WebGl2RenderingContext) -> Result<Self, JsValue> {
        let draw_framebuffer =
            Self::optional_object(gl, WebGl2RenderingContext::DRAW_FRAMEBUFFER_BINDING)?;
        let read_framebuffer =
            Self::optional_object(gl, WebGl2RenderingContext::READ_FRAMEBUFFER_BINDING)?;
        let renderbuffer = Self::optional_object(gl, WebGl2RenderingContext::RENDERBUFFER_BINDING)?;
        let program = Self::optional_object(gl, WebGl2RenderingContext::CURRENT_PROGRAM)?;
        let vertex_array = Self::optional_object(gl, WebGl2RenderingContext::VERTEX_ARRAY_BINDING)?;
        let array_buffer = Self::optional_object(gl, WebGl2RenderingContext::ARRAY_BUFFER_BINDING)?;
        let pixel_pack_buffer =
            Self::optional_object(gl, WebGl2RenderingContext::PIXEL_PACK_BUFFER_BINDING)?;
        let pixel_unpack_buffer =
            Self::optional_object(gl, WebGl2RenderingContext::PIXEL_UNPACK_BUFFER_BINDING)?;
        let active_texture =
            Self::parameter_u32(gl, WebGl2RenderingContext::ACTIVE_TEXTURE, "ACTIVE_TEXTURE")?;
        let read_buffer =
            Self::parameter_u32(gl, WebGl2RenderingContext::READ_BUFFER, "READ_BUFFER")?;
        let draw_buffer_count = if draw_framebuffer.is_some() {
            Self::parameter_u32(
                gl,
                WebGl2RenderingContext::MAX_DRAW_BUFFERS,
                "MAX_DRAW_BUFFERS",
            )? as usize
        } else {
            1
        };
        let mut draw_buffers = Vec::new();
        draw_buffers
            .try_reserve_exact(draw_buffer_count)
            .map_err(|_| JsValue::from_str("Unable to reserve WebGL draw-buffer state"))?;
        for index in 0..draw_buffer_count {
            draw_buffers.push(Self::parameter_u32(
                gl,
                WebGl2RenderingContext::DRAW_BUFFER0 + index as u32,
                "DRAW_BUFFER",
            )?);
        }

        let mut texture_2d_bindings = Vec::new();
        texture_2d_bindings
            .try_reserve_exact(Self::COMPOSITE_TEXTURE_UNIT_COUNT as usize + 1)
            .map_err(|_| JsValue::from_str("Unable to reserve WebGL texture binding state"))?;
        for unit in 0..Self::COMPOSITE_TEXTURE_UNIT_COUNT {
            let texture_unit = WebGl2RenderingContext::TEXTURE0 + unit;
            gl.active_texture(texture_unit);
            let binding = Self::optional_object(gl, WebGl2RenderingContext::TEXTURE_BINDING_2D);
            let sampler = Self::optional_object(gl, WebGl2RenderingContext::SAMPLER_BINDING);
            match (binding, sampler) {
                (Ok(binding), Ok(sampler)) => {
                    texture_2d_bindings.push((texture_unit, binding, sampler))
                }
                (Err(error), _) | (_, Err(error)) => {
                    gl.active_texture(active_texture);
                    return Err(error);
                }
            }
        }
        if active_texture >= WebGl2RenderingContext::TEXTURE0 + Self::COMPOSITE_TEXTURE_UNIT_COUNT {
            gl.active_texture(active_texture);
            let binding = Self::optional_object(gl, WebGl2RenderingContext::TEXTURE_BINDING_2D);
            let sampler = Self::optional_object(gl, WebGl2RenderingContext::SAMPLER_BINDING);
            match (binding, sampler) {
                (Ok(binding), Ok(sampler)) => {
                    texture_2d_bindings.push((active_texture, binding, sampler))
                }
                (Err(error), _) | (_, Err(error)) => {
                    gl.active_texture(active_texture);
                    return Err(error);
                }
            }
        }
        gl.active_texture(active_texture);
        for (texture_unit, _, _) in &texture_2d_bindings {
            gl.bind_sampler(*texture_unit - WebGl2RenderingContext::TEXTURE0, None);
        }
        // All renderer uploads/readbacks use direct typed-array overloads.
        // A caller-owned PBO would reinterpret or reject those operations.
        gl.bind_buffer(WebGl2RenderingContext::PIXEL_PACK_BUFFER, None);
        gl.bind_buffer(WebGl2RenderingContext::PIXEL_UNPACK_BUFFER, None);

        Ok(Self {
            gl: gl.clone(),
            draw_framebuffer,
            read_framebuffer,
            renderbuffer,
            program,
            vertex_array,
            array_buffer,
            pixel_pack_buffer,
            pixel_unpack_buffer,
            active_texture,
            texture_2d_bindings,
            read_buffer,
            draw_buffers,
        })
    }
}

impl Drop for GlObjectBindingStateGuard {
    fn drop(&mut self) {
        self.gl.bind_framebuffer(
            WebGl2RenderingContext::DRAW_FRAMEBUFFER,
            self.draw_framebuffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlFramebuffer>),
        );
        let draw_buffers = Array::new();
        for buffer in &self.draw_buffers {
            draw_buffers.push(&JsValue::from_f64(*buffer as f64));
        }
        self.gl.draw_buffers(&draw_buffers);
        self.gl.bind_framebuffer(
            WebGl2RenderingContext::READ_FRAMEBUFFER,
            self.read_framebuffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlFramebuffer>),
        );
        self.gl.read_buffer(self.read_buffer);
        self.gl.bind_renderbuffer(
            WebGl2RenderingContext::RENDERBUFFER,
            self.renderbuffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlRenderbuffer>),
        );
        self.gl.use_program(
            self.program
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlProgram>),
        );
        self.gl.bind_vertex_array(
            self.vertex_array
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlVertexArrayObject>),
        );
        self.gl.bind_buffer(
            WebGl2RenderingContext::ARRAY_BUFFER,
            self.array_buffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlBuffer>),
        );
        self.gl.bind_buffer(
            WebGl2RenderingContext::PIXEL_PACK_BUFFER,
            self.pixel_pack_buffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlBuffer>),
        );
        self.gl.bind_buffer(
            WebGl2RenderingContext::PIXEL_UNPACK_BUFFER,
            self.pixel_unpack_buffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlBuffer>),
        );
        for (unit, texture, sampler) in &self.texture_2d_bindings {
            self.gl.active_texture(*unit);
            self.gl.bind_texture(
                WebGl2RenderingContext::TEXTURE_2D,
                texture.as_ref().map(JsValue::unchecked_ref::<WebGlTexture>),
            );
            self.gl.bind_sampler(
                *unit - WebGl2RenderingContext::TEXTURE0,
                sampler.as_ref().map(JsValue::unchecked_ref::<WebGlSampler>),
            );
        }
        self.gl.active_texture(self.active_texture);
    }
}

impl RasterWriteStateGuard {
    fn parameter_i32(
        gl: &WebGl2RenderingContext,
        parameter: u32,
        label: &str,
    ) -> Result<i32, JsValue> {
        gl.get_parameter(parameter)?
            .as_f64()
            .map(|value| value as i32)
            .ok_or_else(|| JsValue::from_str(&format!("WebGL {label} is unavailable")))
    }

    fn parameter_u32(
        gl: &WebGl2RenderingContext,
        parameter: u32,
        label: &str,
    ) -> Result<u32, JsValue> {
        gl.get_parameter(parameter)?
            .as_f64()
            .map(|value| value as u32)
            .ok_or_else(|| JsValue::from_str(&format!("WebGL {label} is unavailable")))
    }

    fn stencil_face_state(
        gl: &WebGl2RenderingContext,
        back: bool,
    ) -> Result<StencilFaceState, JsValue> {
        let prefix = if back { "BACK_STENCIL" } else { "STENCIL" };
        let parameters = if back {
            [
                WebGl2RenderingContext::STENCIL_BACK_FUNC,
                WebGl2RenderingContext::STENCIL_BACK_REF,
                WebGl2RenderingContext::STENCIL_BACK_VALUE_MASK,
                WebGl2RenderingContext::STENCIL_BACK_WRITEMASK,
                WebGl2RenderingContext::STENCIL_BACK_FAIL,
                WebGl2RenderingContext::STENCIL_BACK_PASS_DEPTH_FAIL,
                WebGl2RenderingContext::STENCIL_BACK_PASS_DEPTH_PASS,
            ]
        } else {
            [
                WebGl2RenderingContext::STENCIL_FUNC,
                WebGl2RenderingContext::STENCIL_REF,
                WebGl2RenderingContext::STENCIL_VALUE_MASK,
                WebGl2RenderingContext::STENCIL_WRITEMASK,
                WebGl2RenderingContext::STENCIL_FAIL,
                WebGl2RenderingContext::STENCIL_PASS_DEPTH_FAIL,
                WebGl2RenderingContext::STENCIL_PASS_DEPTH_PASS,
            ]
        };
        Ok(StencilFaceState {
            func: Self::parameter_u32(gl, parameters[0], &format!("{prefix}_FUNC"))?,
            reference: Self::parameter_i32(gl, parameters[1], &format!("{prefix}_REF"))?,
            value_mask: Self::parameter_u32(gl, parameters[2], &format!("{prefix}_VALUE_MASK"))?,
            write_mask: Self::parameter_u32(gl, parameters[3], &format!("{prefix}_WRITEMASK"))?,
            fail: Self::parameter_u32(gl, parameters[4], &format!("{prefix}_FAIL"))?,
            depth_fail: Self::parameter_u32(
                gl,
                parameters[5],
                &format!("{prefix}_PASS_DEPTH_FAIL"),
            )?,
            depth_pass: Self::parameter_u32(
                gl,
                parameters[6],
                &format!("{prefix}_PASS_DEPTH_PASS"),
            )?,
        })
    }

    fn parameter_i32_array4(
        gl: &WebGl2RenderingContext,
        parameter: u32,
        label: &str,
    ) -> Result<[i32; 4], JsValue> {
        let value = gl.get_parameter(parameter)?;
        let mut result = [0; 4];
        for (index, element) in result.iter_mut().enumerate() {
            *element = Reflect::get(&value, &JsValue::from_f64(index as f64))?
                .as_f64()
                .map(|number| number as i32)
                .ok_or_else(|| JsValue::from_str(&format!("WebGL {label} is unavailable")))?;
        }
        Ok(result)
    }

    fn parameter_f32_array4(
        gl: &WebGl2RenderingContext,
        parameter: u32,
        label: &str,
    ) -> Result<[f32; 4], JsValue> {
        let value = gl.get_parameter(parameter)?;
        let mut result = [0.0; 4];
        for (index, element) in result.iter_mut().enumerate() {
            *element = Reflect::get(&value, &JsValue::from_f64(index as f64))?
                .as_f64()
                .map(|number| number as f32)
                .ok_or_else(|| JsValue::from_str(&format!("WebGL {label} is unavailable")))?;
        }
        Ok(result)
    }

    fn normalize(gl: &WebGl2RenderingContext) -> Result<Self, JsValue> {
        let object_bindings = GlObjectBindingStateGuard::capture(gl)?;
        let viewport =
            Self::parameter_i32_array4(gl, WebGl2RenderingContext::VIEWPORT, "VIEWPORT")?;
        let blend = BlendState {
            equation_rgb: Self::parameter_u32(
                gl,
                WebGl2RenderingContext::BLEND_EQUATION_RGB,
                "BLEND_EQUATION_RGB",
            )?,
            equation_alpha: Self::parameter_u32(
                gl,
                WebGl2RenderingContext::BLEND_EQUATION_ALPHA,
                "BLEND_EQUATION_ALPHA",
            )?,
            source_rgb: Self::parameter_u32(
                gl,
                WebGl2RenderingContext::BLEND_SRC_RGB,
                "BLEND_SRC_RGB",
            )?,
            destination_rgb: Self::parameter_u32(
                gl,
                WebGl2RenderingContext::BLEND_DST_RGB,
                "BLEND_DST_RGB",
            )?,
            source_alpha: Self::parameter_u32(
                gl,
                WebGl2RenderingContext::BLEND_SRC_ALPHA,
                "BLEND_SRC_ALPHA",
            )?,
            destination_alpha: Self::parameter_u32(
                gl,
                WebGl2RenderingContext::BLEND_DST_ALPHA,
                "BLEND_DST_ALPHA",
            )?,
        };
        let clear_color = Self::parameter_f32_array4(
            gl,
            WebGl2RenderingContext::COLOR_CLEAR_VALUE,
            "COLOR_CLEAR_VALUE",
        )?;
        let clear_stencil = Self::parameter_i32(
            gl,
            WebGl2RenderingContext::STENCIL_CLEAR_VALUE,
            "STENCIL_CLEAR_VALUE",
        )?;
        let mask_value = gl.get_parameter(WebGl2RenderingContext::COLOR_WRITEMASK)?;
        let mut color_mask = [false; 4];
        for (index, channel) in color_mask.iter_mut().enumerate() {
            *channel = Reflect::get(&mask_value, &JsValue::from_f64(index as f64))?
                .as_bool()
                .ok_or_else(|| JsValue::from_str("WebGL COLOR_WRITEMASK is unavailable"))?;
        }
        let stencil_front = Self::stencil_face_state(gl, false)?;
        let stencil_back = Self::stencil_face_state(gl, true)?;
        let mut capability_states = [
            (WebGl2RenderingContext::SCISSOR_TEST, false),
            (WebGl2RenderingContext::CULL_FACE, false),
            (WebGl2RenderingContext::DEPTH_TEST, false),
            (WebGl2RenderingContext::STENCIL_TEST, false),
            (WebGl2RenderingContext::RASTERIZER_DISCARD, false),
            (WebGl2RenderingContext::SAMPLE_ALPHA_TO_COVERAGE, false),
            (WebGl2RenderingContext::SAMPLE_COVERAGE, false),
            (WebGl2RenderingContext::DITHER, false),
            (WebGl2RenderingContext::BLEND, false),
        ];
        for (capability, was_enabled) in &mut capability_states {
            *was_enabled = gl.is_enabled(*capability);
            gl.disable(*capability);
        }
        gl.color_mask(true, true, true, true);
        Ok(Self {
            gl: gl.clone(),
            capability_states,
            viewport,
            blend,
            clear_color,
            clear_stencil,
            color_mask,
            stencil_front,
            stencil_back,
            _object_bindings: object_bindings,
        })
    }

    fn restore_stencil_face(&self, face: u32, state: StencilFaceState) {
        self.gl
            .stencil_func_separate(face, state.func, state.reference, state.value_mask);
        self.gl.stencil_mask_separate(face, state.write_mask);
        self.gl
            .stencil_op_separate(face, state.fail, state.depth_fail, state.depth_pass);
    }
}

impl Drop for RasterWriteStateGuard {
    fn drop(&mut self) {
        self.gl.viewport(
            self.viewport[0],
            self.viewport[1],
            self.viewport[2],
            self.viewport[3],
        );
        self.gl
            .blend_equation_separate(self.blend.equation_rgb, self.blend.equation_alpha);
        self.gl.blend_func_separate(
            self.blend.source_rgb,
            self.blend.destination_rgb,
            self.blend.source_alpha,
            self.blend.destination_alpha,
        );
        self.gl.clear_color(
            self.clear_color[0],
            self.clear_color[1],
            self.clear_color[2],
            self.clear_color[3],
        );
        self.gl.clear_stencil(self.clear_stencil);
        self.restore_stencil_face(WebGl2RenderingContext::FRONT, self.stencil_front);
        self.restore_stencil_face(WebGl2RenderingContext::BACK, self.stencil_back);
        self.gl.color_mask(
            self.color_mask[0],
            self.color_mask[1],
            self.color_mask[2],
            self.color_mask[3],
        );
        for (capability, was_enabled) in self.capability_states {
            if was_enabled {
                self.gl.enable(capability);
            } else {
                self.gl.disable(capability);
            }
        }
    }
}

impl PixelStoreUnpackAlignmentGuard {
    fn set_one(gl: &WebGl2RenderingContext) -> Result<Self, JsValue> {
        let parameters = [
            WebGl2RenderingContext::UNPACK_ALIGNMENT,
            WebGl2RenderingContext::UNPACK_ROW_LENGTH,
            WebGl2RenderingContext::UNPACK_IMAGE_HEIGHT,
            WebGl2RenderingContext::UNPACK_SKIP_PIXELS,
            WebGl2RenderingContext::UNPACK_SKIP_ROWS,
            WebGl2RenderingContext::UNPACK_SKIP_IMAGES,
        ];
        let mut states = [(0u32, 0i32); 6];
        for (index, parameter) in parameters.into_iter().enumerate() {
            let value = gl
                .get_parameter(parameter)?
                .as_f64()
                .map(|value| value as i32)
                .ok_or_else(|| JsValue::from_str("WebGL UNPACK state is unavailable"))?;
            states[index] = (parameter, value);
        }
        for &(parameter, _) in &states {
            gl.pixel_storei(
                parameter,
                if parameter == WebGl2RenderingContext::UNPACK_ALIGNMENT {
                    1
                } else {
                    0
                },
            );
        }
        Ok(Self {
            gl: gl.clone(),
            states,
        })
    }
}

impl Drop for PixelStoreUnpackAlignmentGuard {
    fn drop(&mut self) {
        for &(parameter, value) in &self.states {
            self.gl.pixel_storei(parameter, value);
        }
    }
}

impl PixelStorePackAlignmentGuard {
    fn set_one(gl: &WebGl2RenderingContext) -> Result<Self, JsValue> {
        let parameters = [
            WebGl2RenderingContext::PACK_ALIGNMENT,
            WebGl2RenderingContext::PACK_ROW_LENGTH,
            WebGl2RenderingContext::PACK_SKIP_PIXELS,
            WebGl2RenderingContext::PACK_SKIP_ROWS,
        ];
        let mut states = [(0u32, 0i32); 4];
        for (index, parameter) in parameters.into_iter().enumerate() {
            let value = gl
                .get_parameter(parameter)?
                .as_f64()
                .map(|value| value as i32)
                .ok_or_else(|| JsValue::from_str("WebGL PACK state is unavailable"))?;
            states[index] = (parameter, value);
        }
        for &(parameter, _) in &states {
            gl.pixel_storei(
                parameter,
                if parameter == WebGl2RenderingContext::PACK_ALIGNMENT {
                    1
                } else {
                    0
                },
            );
        }
        Ok(Self {
            gl: gl.clone(),
            states,
        })
    }
}

impl Drop for PixelStorePackAlignmentGuard {
    fn drop(&mut self) {
        for &(parameter, value) in &self.states {
            self.gl.pixel_storei(parameter, value);
        }
    }
}

impl GlCapabilityGuard {
    fn disable(gl: &WebGl2RenderingContext, capability: u32) -> Self {
        let was_enabled = gl.is_enabled(capability);
        gl.disable(capability);
        Self {
            gl: gl.clone(),
            capability,
            was_enabled,
        }
    }
}

impl Drop for GlCapabilityGuard {
    fn drop(&mut self) {
        if self.was_enabled {
            self.gl.enable(self.capability);
        } else {
            self.gl.disable(self.capability);
        }
    }
}

struct RendererResourcesBuildGuard {
    gl: WebGl2RenderingContext,
    programs: Option<ShaderPrograms>,
    quad_buffer: Option<WebGlBuffer>,
    fullscreen_vertex_array: Option<WebGlVertexArrayObject>,
    fbos: Vec<Option<Fbo>>,
}

#[derive(Clone)]
struct OutlineSegment {
    start: [f32; 2],
    end: [f32; 2],
    points: Vec<[f32; 2]>,
    segment: RegionSegment,
}

fn include_optional_boundary(boundary: &mut Option<Boundary>, next: Boundary) {
    if let Some(boundary) = boundary {
        boundary.include_boundary(&next);
    } else {
        *boundary = Some(next);
    }
}

fn try_composite_source_bookkeeping(
    source_count: usize,
) -> Result<(HashSet<usize>, Vec<ResolvedMaskSource>), &'static str> {
    let mut unique_sources = HashSet::new();
    unique_sources
        .try_reserve(source_count)
        .map_err(|_| "Unable to reserve composite source validation state")?;
    let mut normalized_sources = Vec::new();
    normalized_sources
        .try_reserve_exact(source_count)
        .map_err(|_| "Unable to reserve composite source IDs")?;
    Ok((unique_sources, normalized_sources))
}

fn try_reserve_internal_layer_id_slot(
    internal_layer_ids: &mut HashSet<usize>,
    additional: usize,
) -> Result<(), &'static str> {
    internal_layer_ids
        .try_reserve(additional)
        .map_err(|_| "Unable to reserve internal outline layer state")
}

fn try_reserve_outline_cache_slot(
    outline_mask_cache: &mut HashMap<OutlineMaskCacheKey, OutlineMaskCacheEntry>,
    additional: usize,
) -> Result<(), &'static str> {
    outline_mask_cache
        .try_reserve(additional)
        .map_err(|_| "Unable to reserve outline mask cache state")
}

fn js_value_message(error: &JsValue) -> String {
    error
        .as_string()
        .or_else(|| {
            Reflect::get(error, &JsValue::from_str("message"))
                .ok()
                .and_then(|message| message.as_string())
        })
        .unwrap_or_else(|| "Composite rendering failed".to_string())
}

fn fill_layers_boundary(fill_layers: &[GerberData]) -> Result<Boundary, JsValue> {
    let mut boundary = None;
    for layer in fill_layers {
        include_optional_boundary(&mut boundary, layer.boundary.clone());
    }
    boundary.ok_or_else(|| JsValue::from_str("Board outline region boundary is not finite"))
}

impl BufferCacheBuildGuard {
    fn new(gl: &WebGl2RenderingContext) -> Self {
        Self {
            gl: gl.clone(),
            cache: BufferCache::default(),
            committed: false,
        }
    }

    fn commit(mut self) -> BufferCache {
        self.committed = true;
        std::mem::take(&mut self.cache)
    }
}

impl Drop for BufferCacheBuildGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }

        self.gl.bind_vertex_array(None);
        Renderer::delete_buffer_cache(&self.gl, std::mem::take(&mut self.cache));
    }
}

impl FboBuildGuard {
    fn new(gl: &WebGl2RenderingContext) -> Self {
        Self {
            gl: gl.clone(),
            framebuffer: None,
            texture: None,
            stencil: None,
        }
    }

    fn commit(mut self, color_bytes_per_pixel: usize, color_format: &'static str) -> Fbo {
        Fbo {
            framebuffer: self
                .framebuffer
                .take()
                .expect("completed FBO must have a framebuffer"),
            texture: self
                .texture
                .take()
                .expect("completed FBO must have a texture"),
            stencil: self.stencil.take(),
            color_bytes_per_pixel,
            color_format,
        }
    }
}

impl Drop for FboBuildGuard {
    fn drop(&mut self) {
        self.gl
            .bind_texture(WebGl2RenderingContext::TEXTURE_2D, None);
        self.gl
            .bind_renderbuffer(WebGl2RenderingContext::RENDERBUFFER, None);
        self.gl
            .bind_framebuffer(WebGl2RenderingContext::FRAMEBUFFER, None);
        if let Some(stencil) = self.stencil.take() {
            self.gl.delete_renderbuffer(Some(&stencil));
        }
        if let Some(framebuffer) = self.framebuffer.take() {
            self.gl.delete_framebuffer(Some(&framebuffer));
        }
        if let Some(texture) = self.texture.take() {
            self.gl.delete_texture(Some(&texture));
        }
    }
}

impl FboBuildBindingGuard {
    fn capture(gl: &WebGl2RenderingContext) -> Result<Self, JsValue> {
        let draw_framebuffer = GlObjectBindingStateGuard::optional_object(
            gl,
            WebGl2RenderingContext::DRAW_FRAMEBUFFER_BINDING,
        )?;
        let read_framebuffer = GlObjectBindingStateGuard::optional_object(
            gl,
            WebGl2RenderingContext::READ_FRAMEBUFFER_BINDING,
        )?;
        let renderbuffer = GlObjectBindingStateGuard::optional_object(
            gl,
            WebGl2RenderingContext::RENDERBUFFER_BINDING,
        )?;
        let active_texture = GlObjectBindingStateGuard::parameter_u32(
            gl,
            WebGl2RenderingContext::ACTIVE_TEXTURE,
            "ACTIVE_TEXTURE",
        )?;
        let texture_2d = GlObjectBindingStateGuard::optional_object(
            gl,
            WebGl2RenderingContext::TEXTURE_BINDING_2D,
        )?;
        Ok(Self {
            gl: gl.clone(),
            draw_framebuffer,
            read_framebuffer,
            renderbuffer,
            active_texture,
            texture_2d,
            restore: true,
        })
    }

    fn disarm(&mut self) {
        self.restore = false;
    }
}

impl Drop for FboBuildBindingGuard {
    fn drop(&mut self) {
        if !self.restore {
            return;
        }
        self.gl.bind_framebuffer(
            WebGl2RenderingContext::DRAW_FRAMEBUFFER,
            self.draw_framebuffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlFramebuffer>),
        );
        self.gl.bind_framebuffer(
            WebGl2RenderingContext::READ_FRAMEBUFFER,
            self.read_framebuffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlFramebuffer>),
        );
        self.gl.bind_renderbuffer(
            WebGl2RenderingContext::RENDERBUFFER,
            self.renderbuffer
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlRenderbuffer>),
        );
        self.gl.active_texture(self.active_texture);
        self.gl.bind_texture(
            WebGl2RenderingContext::TEXTURE_2D,
            self.texture_2d
                .as_ref()
                .map(JsValue::unchecked_ref::<WebGlTexture>),
        );
    }
}

impl FboListBuildGuard {
    fn new(gl: &WebGl2RenderingContext, capacity: usize) -> Result<Self, JsValue> {
        let mut fbos = Vec::new();
        fbos.try_reserve(capacity).map_err(|_| {
            JsValue::from_str("Unable to reserve memory for replacement framebuffers")
        })?;
        Ok(Self {
            gl: gl.clone(),
            fbos,
        })
    }

    fn push(&mut self, fbo: Option<Fbo>) {
        self.fbos.push(fbo);
    }

    fn commit(mut self) -> Vec<Option<Fbo>> {
        std::mem::take(&mut self.fbos)
    }
}

impl Drop for FboListBuildGuard {
    fn drop(&mut self) {
        for fbo in self.fbos.drain(..).flatten() {
            Renderer::delete_fbo(&self.gl, fbo);
        }
    }
}

impl RendererResourcesBuildGuard {
    fn new(gl: &WebGl2RenderingContext, fbo_capacity: usize) -> Result<Self, JsValue> {
        let mut fbos = Vec::new();
        fbos.try_reserve(fbo_capacity)
            .map_err(|_| JsValue::from_str("Unable to reserve renderer resource build state"))?;
        Ok(Self {
            gl: gl.clone(),
            programs: None,
            quad_buffer: None,
            fullscreen_vertex_array: None,
            fbos,
        })
    }

    fn commit(
        mut self,
    ) -> (
        ShaderPrograms,
        WebGlBuffer,
        WebGlVertexArrayObject,
        Vec<Option<Fbo>>,
    ) {
        (
            self.programs
                .take()
                .expect("completed renderer resources must have shader programs"),
            self.quad_buffer
                .take()
                .expect("completed renderer resources must have a quad buffer"),
            self.fullscreen_vertex_array
                .take()
                .expect("completed renderer resources must have a fullscreen vertex array"),
            std::mem::take(&mut self.fbos),
        )
    }
}

impl Drop for RendererResourcesBuildGuard {
    fn drop(&mut self) {
        for fbo in self.fbos.drain(..).flatten() {
            Renderer::delete_fbo(&self.gl, fbo);
        }
        if let Some(quad_buffer) = self.quad_buffer.take() {
            self.gl.delete_buffer(Some(&quad_buffer));
        }
        if let Some(vertex_array) = self.fullscreen_vertex_array.take() {
            self.gl.delete_vertex_array(Some(&vertex_array));
        }
        if let Some(programs) = self.programs.take() {
            Renderer::delete_shader_programs(&self.gl, &programs);
        }
    }
}

impl Renderer {
    const MAX_GL_ERROR_DRAIN: usize = 32;

    fn drain_gl_errors(gl: &WebGl2RenderingContext) {
        for _ in 0..Self::MAX_GL_ERROR_DRAIN {
            if gl.get_error() == WebGl2RenderingContext::NO_ERROR {
                return;
            }
        }
    }

    fn check_gl_stage(gl: &WebGl2RenderingContext, stage: &str) -> Result<(), JsValue> {
        let error = gl.get_error();
        if error == WebGl2RenderingContext::NO_ERROR {
            return Ok(());
        }
        Self::drain_gl_errors(gl);
        Err(JsValue::from_str(&format!(
            "{stage} failed with WebGL error 0x{error:x}"
        )))
    }

    fn bind_draw_target(gl: &WebGl2RenderingContext, framebuffer: Option<&WebGlFramebuffer>) {
        gl.bind_framebuffer(WebGl2RenderingContext::DRAW_FRAMEBUFFER, framebuffer);
        let buffers = Array::new();
        buffers.push(&JsValue::from_f64(if framebuffer.is_some() {
            WebGl2RenderingContext::COLOR_ATTACHMENT0
        } else {
            WebGl2RenderingContext::BACK
        } as f64));
        gl.draw_buffers(&buffers);
    }

    fn bind_read_target(gl: &WebGl2RenderingContext, framebuffer: &WebGlFramebuffer) {
        gl.bind_framebuffer(WebGl2RenderingContext::READ_FRAMEBUFFER, Some(framebuffer));
        gl.read_buffer(WebGl2RenderingContext::COLOR_ATTACHMENT0);
    }

    /// Create a new renderer with WebGL context (no layers initially)
    pub fn new(gl: WebGl2RenderingContext) -> Result<Renderer, JsValue> {
        Self::new_with_size(gl, None)
    }

    /// Create a renderer with an explicit framebuffer size.
    pub fn new_headless(
        gl: WebGl2RenderingContext,
        width: u32,
        height: u32,
    ) -> Result<Renderer, JsValue> {
        Self::validate_framebuffer_size(width, height)?;
        Self::new_with_size(gl, Some((width, height)))
    }

    fn new_with_size(
        gl: WebGl2RenderingContext,
        explicit_size: Option<(u32, u32)>,
    ) -> Result<Renderer, JsValue> {
        let _object_bindings = GlObjectBindingStateGuard::capture(&gl)?;
        let mut pending = RendererResourcesBuildGuard::new(&gl, 0)?;
        pending.programs = Some(ShaderPrograms::new(&gl)?);
        pending.quad_buffer = Some(Self::create_quad_buffer(&gl)?);
        pending.fullscreen_vertex_array = Some(
            gl.create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create fullscreen vertex array"))?,
        );
        let (programs, quad_buffer, fullscreen_vertex_array, _) = pending.commit();

        Ok(Renderer {
            gl,
            explicit_size,
            msaa_target: None,
            msaa_unsupported: false,
            msaa_failed_size: None,
            msaa_unexpected_error: None,
            msaa_fell_back: false,
            batch_multisampled: false,
            batch_samples: 0,
            mask_pass_analytic_edges: false,
            layers: Vec::new(),
            composites: Vec::new(),
            internal_layer_ids: HashSet::new(),
            outline_mask_cache: HashMap::new(),
            composite_errors: HashMap::new(),
            layer_count: 0,
            programs,
            camera: Camera::new(),
            quad_buffer,
            fullscreen_vertex_array,
            minimum_feature_pixels: 0.0,
            anti_aliasing: false,
            msaa_samples: DEFAULT_MSAA_SAMPLES,
            msaa_supported_samples: None,
            highlight_program: None,
            highlight_stencil_program: None,
            highlight_buffer: None,
            highlight_buffer_lo: None,
            highlight_vertex_array: None,
            membership_scratch: None,
            membership_scratch_owner: None,
            active_composite_scratch: HashSet::new(),
            render_scratch_growth_count: 0,
            selection_composite_id: None,
            composite_area_scan: None,
        })
    }

    /// Configure a display-space minimum feature size in CSS/device pixels.
    ///
    /// This is applied in the WebGL shaders and only affects rendering. Parsed
    /// geometry and layer bounds remain unchanged.
    pub fn set_minimum_feature_pixels(&mut self, pixels: f32) {
        let next_pixels = if pixels.is_finite() {
            pixels.clamp(0.0, 8.0)
        } else {
            0.0
        };

        if (self.minimum_feature_pixels - next_pixels).abs() <= f32::EPSILON {
            return;
        }

        self.minimum_feature_pixels = next_pixels;
        self.mark_all_layers_dirty();
    }

    /// Turn anti-aliased layer masks on or off. Off renders the masks
    /// point-sampled as before; on adds the multisample target and analytic
    /// edge coverage.
    pub fn set_anti_aliasing(&mut self, enabled: bool) {
        if self.anti_aliasing == enabled {
            return;
        }
        self.anti_aliasing = enabled;
        if !enabled {
            self.release_msaa_target();
        }
        // A size-specific allocation failure was about the memory available
        // then; switching the option off and on is a request to try again.
        // Formats this context cannot multisample stay unsupported.
        self.msaa_failed_size = None;
        self.msaa_unexpected_error = None;
        self.mark_all_layers_dirty();
    }

    pub fn set_msaa_samples(&mut self, samples: u32) -> Result<(), JsValue> {
        if !matches!(samples, 2 | 4 | 8 | 16) {
            return Err(JsValue::from_str("MSAA samples must be 2, 4, 8 or 16"));
        }
        if self.msaa_samples != samples as i32 {
            self.msaa_samples = samples as i32;
            self.release_msaa_target();
            self.msaa_unsupported = false;
            self.msaa_failed_size = None;
            self.msaa_unexpected_error = None;
            self.mark_all_layers_dirty();
        }
        Ok(())
    }

    pub fn set_layer_inner_outline(
        &mut self,
        layer_id: usize,
        pixels: f32,
        world: f32,
    ) -> Result<(), JsValue> {
        let next_pixels = if pixels.is_finite() {
            pixels.clamp(0.0, 8.0)
        } else {
            0.0
        };
        let next_world = if world.is_finite() {
            world.max(0.0)
        } else {
            0.0
        };
        {
            let layer = self.get_layer_mut(layer_id)?;
            if (layer.inner_outline_pixels - next_pixels).abs() <= f32::EPSILON
                && (layer.inner_outline_world - next_world).abs() <= f32::EPSILON
            {
                return Ok(());
            }

            layer.inner_outline_pixels = next_pixels;
            layer.inner_outline_world = next_world;
            layer.fbo_dirty = true;
            layer.fbo_transform = None;
        }

        self.invalidate_composites_for_source_change(layer_id);
        Ok(())
    }

    /// Add a new layer with parsed Gerber data
    /// Returns the layer index (layer_id)
    pub fn add_layer(&mut self, gerber_data: Vec<GerberData>) -> Result<usize, JsValue> {
        self.add_layer_with_mask_format(gerber_data, false)
    }

    fn add_internal_mask_layer(&mut self, gerber_data: Vec<GerberData>) -> Result<usize, JsValue> {
        self.add_layer_with_mask_format(gerber_data, true)
    }

    fn add_layer_with_mask_format(
        &mut self,
        gerber_data: Vec<GerberData>,
        mask_in_red: bool,
    ) -> Result<usize, JsValue> {
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        let (width, height) = self.get_canvas_size()?;
        Self::validate_gerber_data_layers(&gerber_data)?;

        // Calculate combined boundary from all polarity sublayers
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for data in &gerber_data {
            let b = &data.boundary;
            min_x = min_x.min(b.min_x);
            max_x = max_x.max(b.max_x);
            min_y = min_y.min(b.min_y);
            max_y = max_y.max(b.max_y);
        }

        if !min_x.is_finite() || !max_x.is_finite() || !min_y.is_finite() || !max_y.is_finite() {
            return Err(JsValue::from_str("Layer boundary is not finite"));
        }

        let boundary = Boundary::new(min_x, max_x, min_y, max_y);
        let free_slot = self.layers.iter().enumerate().position(|(index, layer)| {
            layer.is_none() && self.composites.get(index).is_none_or(Option::is_none)
        });
        if free_slot.is_none() {
            self.layers
                .try_reserve(1)
                .map_err(|_| JsValue::from_str("Unable to reserve memory for renderer layers"))?;
            self.composites.try_reserve(1).map_err(|_| {
                JsValue::from_str("Unable to reserve memory for composite renderer layers")
            })?;
        }

        // Create buffer caches before allocating GPU resources so a CPU
        // allocation failure cannot leak a completed framebuffer.
        let buffer_caches = Self::create_buffer_caches(gerber_data.len())?;

        // Create FBO for this layer. Arc-containing path regions need stencil fill.
        let needs_stencil = gerber_data
            .iter()
            .any(|data| data.path_regions.has_geometry());
        let fbo = if mask_in_red {
            Self::create_red_mask_fbo(&self.gl, width, height, needs_stencil)?
        } else {
            Self::create_layer_mask_fbo(&self.gl, width, height, needs_stencil)?
        };

        // R8 allocation may have fallen back to RGBA8. Keep the sampling and
        // polarity mode coupled to the format that was actually created.
        let actual_mask_in_red = fbo.color_format == "R8";
        let layer_metadata = LayerMetadata {
            gerber_data,
            fbo,
            buffer_caches,
            boundary,
            fbo_dirty: true,
            fbo_transform: None,
            fbo_generation: 0,
            inner_outline_pixels: 0.0,
            inner_outline_world: 0.0,
            cpu_geometry_released: false,
            has_path_regions: needs_stencil,
            mask_in_red: actual_mask_in_red,
        };

        // Find next free slot or extend vec
        if let Some(free_slot) = free_slot {
            self.layers[free_slot] = Some(layer_metadata);
            self.layer_count += 1;
            Ok(free_slot)
        } else {
            self.layers.push(Some(layer_metadata));
            self.composites.push(None);
            self.layer_count += 1;
            Ok(self.layers.len() - 1)
        }
    }

    pub fn add_composite_layer_from_bounds(
        &mut self,
        source_ids: &[u32],
        visible_bits: &[u8],
        inverted: bool,
        bounds: Boundary,
    ) -> Result<usize, JsValue> {
        self.add_composite_layer_from_bounds_bits(
            source_ids,
            CompositeVisibleBits::Borrowed(visible_bits),
            inverted,
            bounds,
        )
    }

    fn add_composite_layer_from_bounds_bits(
        &mut self,
        source_ids: &[u32],
        visible_bits: CompositeVisibleBits<'_>,
        inverted: bool,
        bounds: Boundary,
    ) -> Result<usize, JsValue> {
        let bounds =
            normalize_fallback_bounds(bounds).map_err(|error| JsValue::from_str(&error))?;
        let key = OutlineMaskCacheKey::Bounds {
            min_x: bounds.min_x.to_bits(),
            max_x: bounds.max_x.to_bits(),
            min_y: bounds.min_y.to_bits(),
            max_y: bounds.max_y.to_bits(),
        };
        self.add_composite_layer(source_ids, visible_bits, inverted, key, move || {
            Ok(vec![Self::bounds_fill_layer(bounds)?])
        })
    }

    pub fn add_composite_preset_from_bounds(
        &mut self,
        source_ids: &[u32],
        preset: &str,
        inverted: bool,
        bounds: Boundary,
    ) -> Result<usize, JsValue> {
        let bits = preset_bitset(source_ids.len(), CompositePreset::parse(preset)?)?;
        self.add_composite_layer_from_bounds_bits(
            source_ids,
            CompositeVisibleBits::Owned(bits),
            inverted,
            bounds,
        )
    }

    pub fn add_composite_layer_from_outline(
        &mut self,
        source_ids: &[u32],
        visible_bits: &[u8],
        inverted: bool,
        outline_layer_id: usize,
    ) -> Result<usize, JsValue> {
        self.add_composite_layer_from_outline_bits(
            source_ids,
            CompositeVisibleBits::Borrowed(visible_bits),
            inverted,
            outline_layer_id,
        )
    }

    fn add_composite_layer_from_outline_bits(
        &mut self,
        source_ids: &[u32],
        visible_bits: CompositeVisibleBits<'_>,
        inverted: bool,
        outline_layer_id: usize,
    ) -> Result<usize, JsValue> {
        if self.internal_layer_ids.contains(&outline_layer_id)
            || self
                .composites
                .get(outline_layer_id)
                .is_some_and(Option::is_some)
        {
            return Err(JsValue::from_str(
                "Composite outlineLayerId must reference a Gerber layer",
            ));
        }
        let fill_layers = {
            let outline = self.get_layer(outline_layer_id)?;
            Self::inverted_outline_fill_layers(&outline.gerber_data)?.0
        };
        let key = OutlineMaskCacheKey::Layer {
            layer_id: outline_layer_id,
        };
        self.add_composite_layer(source_ids, visible_bits, inverted, key, move || {
            Ok(fill_layers)
        })
    }

    pub fn add_composite_layer_from_outline_data(
        &mut self,
        source_ids: &[u32],
        visible_bits: &[u8],
        inverted: bool,
        outline_cache_token: usize,
        outline_content: &str,
        outline_offset_x: f32,
        outline_offset_y: f32,
        outline_preserve_arc_regions: bool,
        outline_arc_tessellation_quality: u32,
        outline_data: &[GerberData],
    ) -> Result<usize, JsValue> {
        if self.internal_layer_ids.contains(&outline_cache_token)
            || self
                .composites
                .get(outline_cache_token)
                .is_some_and(Option::is_some)
        {
            return Err(JsValue::from_str(
                "Composite outlineLayerId must reference a Gerber layer",
            ));
        }
        self.get_layer(outline_cache_token)?;
        let fill_layers = Self::inverted_outline_fill_layers(outline_data)?.0;
        let key = OutlineMaskCacheKey::Parsed {
            layer_id: outline_cache_token,
            content_sha256: Sha256::digest(outline_content.as_bytes()).into(),
            content_len: outline_content.len(),
            offset_x: outline_offset_x.to_bits(),
            offset_y: outline_offset_y.to_bits(),
            preserve_arc_regions: outline_preserve_arc_regions,
            arc_tessellation_quality: outline_arc_tessellation_quality,
        };
        self.add_composite_layer(
            source_ids,
            CompositeVisibleBits::Borrowed(visible_bits),
            inverted,
            key,
            move || Ok(fill_layers),
        )
    }

    pub fn add_composite_preset_from_outline(
        &mut self,
        source_ids: &[u32],
        preset: &str,
        inverted: bool,
        outline_layer_id: usize,
    ) -> Result<usize, JsValue> {
        let bits = preset_bitset(source_ids.len(), CompositePreset::parse(preset)?)?;
        self.add_composite_layer_from_outline_bits(
            source_ids,
            CompositeVisibleBits::Owned(bits),
            inverted,
            outline_layer_id,
        )
    }

    fn add_composite_layer<F>(
        &mut self,
        source_ids: &[u32],
        visible_bits: CompositeVisibleBits<'_>,
        inverted: bool,
        outline_key: OutlineMaskCacheKey,
        create_outline: F,
    ) -> Result<usize, JsValue>
    where
        F: FnOnce() -> Result<Vec<GerberData>, JsValue>,
    {
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        validate_composite_source_count(source_ids.len())?;
        validate_composite_bitset(source_ids.len(), visible_bits.as_slice())?;
        let owned_visible_bits = visible_bits.into_owned()?;
        let (mut unique_sources, mut normalized_sources) =
            try_composite_source_bookkeeping(source_ids.len()).map_err(JsValue::from_str)?;
        let mut source_boundary: Option<Boundary> = None;
        for &source_id in source_ids {
            let source_id = source_id as usize;
            if !unique_sources.insert(source_id) {
                return Err(JsValue::from_str(
                    "Composite source layer IDs must be unique",
                ));
            }
            let source = self.resolve_composite_source(source_id)?;
            include_optional_boundary(&mut source_boundary, self.mask_source_boundary(source)?);
            normalized_sources.push(source);
        }

        let outline_mask_id = if let Some(entry) = self.outline_mask_cache.get_mut(&outline_key) {
            entry.references = entry
                .references
                .checked_add(1)
                .ok_or_else(|| JsValue::from_str("Composite outline reference count overflow"))?;
            entry.layer_id
        } else {
            try_reserve_internal_layer_id_slot(&mut self.internal_layer_ids, 1)
                .map_err(JsValue::from_str)?;
            try_reserve_outline_cache_slot(&mut self.outline_mask_cache, 1)
                .map_err(JsValue::from_str)?;
            let cache_key = outline_key;
            let outline_id = self.add_internal_mask_layer(create_outline()?)?;
            self.internal_layer_ids.insert(outline_id);
            self.outline_mask_cache.insert(
                cache_key,
                OutlineMaskCacheEntry {
                    layer_id: outline_id,
                    references: 1,
                },
            );
            outline_id
        };

        let allocation = (|| -> Result<(usize, Boundary), JsValue> {
            let outline_boundary = self.mask_source_boundary(ResolvedMaskSource::new(
                outline_mask_id,
                MaskSourceKind::InternalOutline,
            ))?;
            let mut boundary = source_boundary.ok_or_else(|| {
                JsValue::from_str("Composite source layers do not have a finite boundary")
            })?;
            if inverted || composite_get_bit(&owned_visible_bits, 0) {
                boundary.include_boundary(&outline_boundary);
            }

            let free_slot = self.layers.iter().enumerate().position(|(index, layer)| {
                layer.is_none() && self.composites.get(index).is_none_or(Option::is_none)
            });
            let layer_id = if let Some(index) = free_slot {
                index
            } else {
                self.layers.try_reserve(1).map_err(|_| {
                    JsValue::from_str("Unable to reserve memory for renderer layers")
                })?;
                self.composites.try_reserve(1).map_err(|_| {
                    JsValue::from_str("Unable to reserve memory for composite renderer layers")
                })?;
                self.layers.push(None);
                self.composites.push(None);
                self.layers.len() - 1
            };
            Ok((layer_id, boundary))
        })();
        let (layer_id, boundary) = match allocation {
            Ok(value) => value,
            Err(error) => {
                self.release_outline_mask_reference(&outline_key);
                return Err(error);
            }
        };

        self.composites[layer_id] = Some(CompositeLayerMetadata {
            sources: normalized_sources,
            visible_bits: owned_visible_bits,
            outline_mask_id,
            outline_cache_key: outline_key,
            boundary,
            inverted,
            output_fbo: None,
            output_is_r8: false,
            lookup_texture: None,
            lookup_width: 0,
            dirty: true,
            membership_dirty: true,
            source_generations: Vec::new(),
            outline_generation: None,
            transform: None,
            membership_encode_count: 0,
            membership_encode_pass_count: 0,
            last_membership_encode_pass_count: 0,
            lookup_render_count: 0,
        });
        self.layer_count += 1;
        Ok(layer_id)
    }

    pub fn set_composite_visible_bits(
        &mut self,
        composite_id: usize,
        visible_bits: &[u8],
    ) -> Result<(), JsValue> {
        let source_count = self
            .composites
            .get(composite_id)
            .and_then(Option::as_ref)
            .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?
            .sources
            .len();
        validate_composite_bitset(source_count, visible_bits)?;
        let composite = self.composites[composite_id].as_mut().unwrap();
        composite.visible_bits.clear();
        composite.visible_bits.extend_from_slice(visible_bits);
        if let Some(texture) = composite.lookup_texture.take() {
            self.gl.delete_texture(Some(&texture));
        }
        composite.lookup_width = 0;
        composite.dirty = true;
        self.recompute_composite_boundary(composite_id)?;
        self.composite_errors.remove(&composite_id);
        Ok(())
    }

    pub fn set_composite_visible_byte(
        &mut self,
        composite_id: usize,
        byte_index: usize,
        value: u8,
    ) -> Result<(), JsValue> {
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        // The upload uses a one-byte integer row. Preserve the embedding
        // application's pixel-store contract across success and every error.
        let _unpack_alignment = PixelStoreUnpackAlignmentGuard::set_one(&self.gl)?;
        let (old_value, texture, lookup_width) = {
            let composite = self
                .composites
                .get_mut(composite_id)
                .and_then(Option::as_mut)
                .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
            let Some(byte) = composite.visible_bits.get_mut(byte_index) else {
                return Err(JsValue::from_str(
                    "Composite lookup byte index is out of range",
                ));
            };
            let old_value = *byte;
            *byte = value;
            (
                old_value,
                composite.lookup_texture.clone(),
                composite.lookup_width,
            )
        };
        if let Some(texture) = texture {
            let x = (byte_index % lookup_width as usize) as i32;
            let y = (byte_index / lookup_width as usize) as i32;
            self.gl
                .bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(&texture));
            // An unrelated caller may have left errors queued on the shared
            // context. Drain those before attributing errors to this upload.
            Self::drain_gl_errors(&self.gl);
            let update_result = self
                .gl
                .tex_sub_image_2d_with_i32_and_i32_and_u32_and_type_and_opt_u8_array(
                    WebGl2RenderingContext::TEXTURE_2D,
                    0,
                    x,
                    y,
                    1,
                    1,
                    WebGl2RenderingContext::RED_INTEGER,
                    WebGl2RenderingContext::UNSIGNED_BYTE,
                    Some(&[value]),
                );
            self.gl
                .bind_texture(WebGl2RenderingContext::TEXTURE_2D, None);
            let update_gl_error = self.gl.get_error();
            if let Err(error) = update_result {
                let failed_texture = {
                    let composite = self.composites[composite_id].as_mut().unwrap();
                    composite.visible_bits[byte_index] = old_value;
                    composite.lookup_width = 0;
                    composite.dirty = true;
                    composite.lookup_texture.take()
                };
                if let Some(texture) = failed_texture {
                    self.gl.delete_texture(Some(&texture));
                }
                return Err(error);
            }
            if update_gl_error != WebGl2RenderingContext::NO_ERROR {
                let failed_texture = {
                    let composite = self.composites[composite_id].as_mut().unwrap();
                    composite.visible_bits[byte_index] = old_value;
                    composite.lookup_width = 0;
                    composite.dirty = true;
                    composite.lookup_texture.take()
                };
                if let Some(texture) = failed_texture {
                    self.gl.delete_texture(Some(&texture));
                }
                return Err(JsValue::from_str(&format!(
                    "Composite lookup byte upload failed with WebGL error 0x{:x}",
                    update_gl_error
                )));
            }
        }
        let composite = self.composites[composite_id].as_mut().unwrap();
        composite.dirty = true;
        self.recompute_composite_boundary(composite_id)?;
        self.composite_errors.remove(&composite_id);
        Ok(())
    }

    pub fn set_composite_inverted(
        &mut self,
        composite_id: usize,
        inverted: bool,
    ) -> Result<(), JsValue> {
        let composite = self
            .composites
            .get_mut(composite_id)
            .and_then(Option::as_mut)
            .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
        if composite.inverted != inverted {
            composite.inverted = inverted;
            composite.dirty = true;
        }
        self.recompute_composite_boundary(composite_id)?;
        self.composite_errors.remove(&composite_id);
        Ok(())
    }

    pub fn set_composite_bounds(
        &mut self,
        composite_id: usize,
        bounds: Boundary,
    ) -> Result<(), JsValue> {
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        if self
            .composites
            .get(composite_id)
            .is_none_or(Option::is_none)
        {
            return Err(JsValue::from_str("Invalid composite layer ID"));
        }
        let bounds =
            normalize_fallback_bounds(bounds).map_err(|error| JsValue::from_str(&error))?;
        let next_key = OutlineMaskCacheKey::Bounds {
            min_x: bounds.min_x.to_bits(),
            max_x: bounds.max_x.to_bits(),
            min_y: bounds.min_y.to_bits(),
            max_y: bounds.max_y.to_bits(),
        };
        if self.composites[composite_id]
            .as_ref()
            .is_some_and(|composite| composite.outline_cache_key == next_key)
        {
            return Ok(());
        }

        // Validate and build the replacement before changing the composite so a
        // failed allocation leaves its previous outline mask fully intact.
        let fill_layer = Self::bounds_fill_layer(bounds)?;
        let mut sources = [ResolvedMaskSource::default(); MAX_COMPOSITE_SOURCES];
        let (source_count, include_outline) = {
            let composite = self.composites[composite_id].as_ref().unwrap();
            let source_count = composite.sources.len();
            sources[..source_count].copy_from_slice(&composite.sources);
            (
                source_count,
                composite.inverted || composite_get_bit(&composite.visible_bits, 0),
            )
        };
        let mut next_boundary = None;
        for &source in &sources[..source_count] {
            include_optional_boundary(&mut next_boundary, self.mask_source_boundary(source)?);
        }
        let mut next_boundary = next_boundary.ok_or_else(|| {
            JsValue::from_str("Composite source layers do not have a finite boundary")
        })?;
        if include_outline {
            next_boundary.include_boundary(&fill_layer.boundary);
        }
        let next_outline_id = if let Some(entry) = self.outline_mask_cache.get_mut(&next_key) {
            entry.references = entry
                .references
                .checked_add(1)
                .ok_or_else(|| JsValue::from_str("Composite outline reference count overflow"))?;
            entry.layer_id
        } else {
            try_reserve_internal_layer_id_slot(&mut self.internal_layer_ids, 1)
                .map_err(JsValue::from_str)?;
            try_reserve_outline_cache_slot(&mut self.outline_mask_cache, 1)
                .map_err(JsValue::from_str)?;
            let cache_key = next_key;
            let mut fill_layers = Self::reserved_vec("composite bounds fill layers", 1)?;
            fill_layers.push(fill_layer);
            let outline_id = self.add_internal_mask_layer(fill_layers)?;
            self.internal_layer_ids.insert(outline_id);
            self.outline_mask_cache.insert(
                cache_key,
                OutlineMaskCacheEntry {
                    layer_id: outline_id,
                    references: 1,
                },
            );
            outline_id
        };

        let previous_key = {
            let composite = self.composites[composite_id].as_mut().unwrap();
            let previous_key = std::mem::replace(&mut composite.outline_cache_key, next_key);
            composite.outline_mask_id = next_outline_id;
            composite.boundary = next_boundary;
            composite.outline_generation = None;
            composite.dirty = true;
            previous_key
        };
        self.release_outline_mask_reference(&previous_key);
        self.invalidate_composite_selection_freshness(composite_id);
        self.composite_errors.remove(&composite_id);
        Ok(())
    }

    fn invalidate_composite_selection_freshness(&mut self, composite_id: usize) {
        if self
            .membership_scratch_owner
            .as_ref()
            .is_some_and(|(owner_id, _)| *owner_id == composite_id)
        {
            self.membership_scratch_owner = None;
        }
        if self
            .composite_area_scan
            .as_ref()
            .is_some_and(|scan| scan.composite_id == composite_id)
        {
            self.composite_area_scan = None;
        }
    }

    fn invalidate_composites_for_source_change(&mut self, source_id: usize) {
        let mut scratch_owner_is_stale = false;
        for (composite_id, composite) in self.composites.iter_mut().enumerate() {
            let Some(composite) = composite else {
                continue;
            };
            if !composite
                .sources
                .iter()
                .any(|source| source.layer_id() == source_id)
            {
                continue;
            }

            composite.dirty = true;
            composite.membership_dirty = true;
            composite.source_generations.clear();
            self.composite_errors.remove(&composite_id);
            scratch_owner_is_stale |= self
                .membership_scratch_owner
                .as_ref()
                .is_some_and(|(owner_id, _)| *owner_id == composite_id);
        }
        if scratch_owner_is_stale {
            self.membership_scratch_owner = None;
            self.composite_area_scan = None;
        }
    }

    fn recompute_composite_boundary(&mut self, composite_id: usize) -> Result<(), JsValue> {
        let mut sources = [ResolvedMaskSource::default(); MAX_COMPOSITE_SOURCES];
        let (source_count, outline_mask_id, include_outline) = {
            let composite = self
                .composites
                .get(composite_id)
                .and_then(Option::as_ref)
                .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
            let source_count = composite.sources.len();
            sources[..source_count].copy_from_slice(&composite.sources);
            (
                source_count,
                composite.outline_mask_id,
                composite.inverted || composite_get_bit(&composite.visible_bits, 0),
            )
        };

        let mut boundary = None;
        for &source in &sources[..source_count] {
            include_optional_boundary(&mut boundary, self.mask_source_boundary(source)?);
        }
        let mut boundary = boundary.ok_or_else(|| {
            JsValue::from_str("Composite source layers do not have a finite boundary")
        })?;
        if include_outline {
            boundary.include_boundary(&self.mask_source_boundary(ResolvedMaskSource::new(
                outline_mask_id,
                MaskSourceKind::InternalOutline,
            ))?);
        }
        self.composites[composite_id].as_mut().unwrap().boundary = boundary;
        Ok(())
    }

    pub fn update_composite_sources(
        &mut self,
        composite_id: usize,
        source_ids: &[u32],
        visible_bits: &[u8],
    ) -> Result<(), JsValue> {
        validate_composite_source_count(source_ids.len())?;
        validate_composite_bitset(source_ids.len(), visible_bits)?;
        let mut owned_visible_bits = Vec::new();
        owned_visible_bits
            .try_reserve_exact(visible_bits.len())
            .map_err(|_| {
                JsValue::from_str("Unable to reserve memory for composite visible areas")
            })?;
        owned_visible_bits.extend_from_slice(visible_bits);
        let (mut unique, mut normalized) =
            try_composite_source_bookkeeping(source_ids.len()).map_err(JsValue::from_str)?;
        let mut boundary: Option<Boundary> = None;
        for &source_id in source_ids {
            let source_id = source_id as usize;
            if !unique.insert(source_id) {
                return Err(JsValue::from_str(
                    "Composite source layer IDs must be unique",
                ));
            }
            let source = self.resolve_composite_source(source_id)?;
            include_optional_boundary(&mut boundary, self.mask_source_boundary(source)?);
            normalized.push(source);
        }
        let (outline_id, inverted) = {
            let composite = self
                .composites
                .get(composite_id)
                .and_then(Option::as_ref)
                .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
            (composite.outline_mask_id, composite.inverted)
        };
        let mut boundary = boundary.ok_or_else(|| {
            JsValue::from_str("Composite source layers do not have a finite boundary")
        })?;
        if inverted || composite_get_bit(visible_bits, 0) {
            boundary.include_boundary(&self.mask_source_boundary(ResolvedMaskSource::new(
                outline_id,
                MaskSourceKind::InternalOutline,
            ))?);
        }
        let composite = self.composites[composite_id].as_mut().unwrap();
        composite.sources = normalized;
        composite.visible_bits = owned_visible_bits;
        composite.boundary = boundary;
        if let Some(texture) = composite.lookup_texture.take() {
            self.gl.delete_texture(Some(&texture));
        }
        composite.lookup_width = 0;
        composite.dirty = true;
        composite.membership_dirty = true;
        composite.source_generations.clear();
        composite.transform = None;
        self.invalidate_composite_selection_freshness(composite_id);
        self.composite_errors.remove(&composite_id);
        Ok(())
    }

    pub fn release_composite_cache(&mut self, composite_id: usize) -> Result<(), JsValue> {
        let composite = self
            .composites
            .get_mut(composite_id)
            .and_then(Option::as_mut)
            .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
        if let Some(output) = composite.output_fbo.take() {
            Self::delete_fbo(&self.gl, output);
        }
        if let Some(texture) = composite.lookup_texture.take() {
            self.gl.delete_texture(Some(&texture));
        }
        composite.lookup_width = 0;
        composite.dirty = true;
        composite.membership_dirty = true;
        composite.transform = None;
        if self.selection_composite_id == Some(composite_id) {
            self.selection_composite_id = None;
        }
        self.invalidate_composite_selection_freshness(composite_id);
        self.composite_errors.remove(&composite_id);
        Ok(())
    }

    pub fn get_composite_error(&self, composite_id: usize) -> Result<Option<String>, JsValue> {
        if self
            .composites
            .get(composite_id)
            .is_none_or(Option::is_none)
        {
            return Err(JsValue::from_str("Invalid composite layer ID"));
        }
        Ok(self.composite_errors.get(&composite_id).cloned())
    }

    pub fn get_composite_diagnostics(
        &self,
        composite_id: usize,
    ) -> Result<CompositeDiagnostics, JsValue> {
        let composite = self
            .composites
            .get(composite_id)
            .and_then(Option::as_ref)
            .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
        let (viewport_width, viewport_height) = self.get_canvas_size()?;
        let pixel_count = (viewport_width as usize)
            .checked_mul(viewport_height as usize)
            .ok_or_else(|| JsValue::from_str("Composite diagnostic byte count overflow"))?;
        let gpu_lookup_bytes = if composite.lookup_texture.is_some() {
            let width = composite.lookup_width.max(1) as usize;
            width
                .checked_mul(composite.visible_bits.len().div_ceil(width))
                .ok_or_else(|| JsValue::from_str("Composite lookup byte count overflow"))?
        } else {
            0
        };
        let output_mask_bytes = if composite.output_fbo.is_some() {
            pixel_count
                .checked_mul(if composite.output_is_r8 { 1 } else { 4 })
                .ok_or_else(|| JsValue::from_str("Composite output byte count overflow"))?
        } else {
            0
        };
        let outline_fbo = &self.get_layer(composite.outline_mask_id)?.fbo;
        let shared_outline_bytes = pixel_count
            .checked_mul(outline_fbo.color_bytes_per_pixel)
            .ok_or_else(|| JsValue::from_str("Composite outline byte count overflow"))?;

        Ok(CompositeDiagnostics {
            viewport_width,
            viewport_height,
            source_count: composite.sources.len(),
            encode_pass_count: composite.last_membership_encode_pass_count,
            cpu_bitset_bytes: composite.visible_bits.len(),
            gpu_lookup_bytes,
            output_mask_bytes,
            shared_membership_bytes: if self.membership_scratch.is_some() {
                pixel_count
                    .checked_mul(4)
                    .ok_or_else(|| JsValue::from_str("Composite membership byte count overflow"))?
            } else {
                0
            },
            shared_outline_bytes,
            outline_format: outline_fbo.color_format,
            output_format: if composite.output_fbo.is_none() {
                "unallocated"
            } else if composite.output_is_r8 {
                "R8"
            } else {
                "RGBA8"
            },
            membership_encode_count: composite.membership_encode_count,
            membership_encode_pass_count: composite.membership_encode_pass_count,
            render_scratch_growth_count: self.render_scratch_growth_count,
            lookup_render_count: composite.lookup_render_count,
        })
    }

    /// Add a display-only layer that fills the board outline, then clears the
    /// target layer geometry from it. This preserves the existing polarity
    /// sublayer renderer while supporting inverted solder mask style previews.
    pub fn add_inverted_layer_from_outline(
        &mut self,
        outline_data: &[GerberData],
        mut target_data: Vec<GerberData>,
    ) -> Result<usize, JsValue> {
        let (mut fill_layers, fill_contours) = Self::inverted_outline_fill_layers(outline_data)?;
        let clip_layer = Self::outside_clip_layer(
            &fill_contours,
            &fill_layers_boundary(&fill_layers)?,
            &target_data,
        )?;
        let mut inverted_data = Vec::with_capacity(
            fill_layers
                .len()
                .saturating_add(target_data.len())
                .saturating_add(1),
        );
        inverted_data.append(&mut fill_layers);

        for mut sublayer in target_data.drain(..) {
            sublayer.is_negative = !sublayer.is_negative;
            inverted_data.push(sublayer);
        }
        inverted_data.push(clip_layer);

        self.add_layer(inverted_data)
    }

    fn inverted_outline_fill_layers(
        outline_data: &[GerberData],
    ) -> Result<OutlineFillLayers, JsValue> {
        match Self::outline_fill_layer_with_contours(outline_data) {
            Ok((fill_layer, fill_contours)) => Ok((vec![fill_layer], fill_contours)),
            Err(outline_error) => match Self::region_outline_fill_layers(outline_data)? {
                Some(region_source) => Ok(region_source),
                None => Err(outline_error),
            },
        }
    }

    fn region_outline_fill_layers(
        outline_data: &[GerberData],
    ) -> Result<Option<OutlineFillLayers>, JsValue> {
        let mut fill_layers = Vec::new();
        let mut all_contours = Vec::new();

        for data in outline_data {
            if !data.path_regions.has_source_contours() {
                continue;
            }

            let path_regions =
                Self::path_regions_from_source_groups(&data.path_regions.source_contours)?;
            if !path_regions.has_geometry() {
                continue;
            }

            let boundary = Self::region_groups_boundary(&data.path_regions.source_contours)
                .ok_or_else(|| JsValue::from_str("Board outline region boundary is not finite"))?;
            for group in &data.path_regions.source_contours {
                all_contours.try_reserve(group.len()).map_err(|_| {
                    JsValue::from_str("Not enough memory to collect board outline region contours")
                })?;
                all_contours.extend(group.iter().cloned());
            }
            fill_layers.push(Self::path_region_layer(
                path_regions,
                boundary,
                data.is_negative,
            )?);
        }

        if fill_layers.is_empty() {
            return Ok(None);
        }
        if all_contours.is_empty() {
            return Err(JsValue::from_str(
                "Board outline region produced no fill contours",
            ));
        }
        Ok(Some((fill_layers, all_contours)))
    }

    fn path_regions_from_source_groups(
        region_groups: &[Vec<RegionContour>],
    ) -> Result<PathRegionsBuilder, JsValue> {
        let mut path_regions = PathRegionsBuilder::empty();
        for group in region_groups {
            let group_regions = build_path_regions(group, &ParserState::default(), 1, false, false)
                .map_err(|error| {
                    JsValue::from_str(&format!("Failed to build board outline region: {error}"))
                })?;
            path_regions.append(group_regions).map_err(|error| {
                JsValue::from_str(&format!("Failed to build board outline region: {error}"))
            })?;
        }
        Ok(path_regions)
    }

    fn region_groups_boundary(region_groups: &[Vec<RegionContour>]) -> Option<Boundary> {
        let mut boundary = None;
        for group in region_groups {
            if let Some(group_boundary) = Self::outline_regions_boundary(group) {
                include_optional_boundary(&mut boundary, group_boundary);
            }
        }
        boundary
    }

    pub fn add_inverted_layer_from_bounds(
        &mut self,
        bounds: Boundary,
        mut target_data: Vec<GerberData>,
    ) -> Result<usize, JsValue> {
        let fill_contours = vec![Self::bounds_region_contour(&bounds)?];
        let fill_layer = Self::bounds_fill_layer(bounds)?;
        let clip_layer =
            Self::outside_clip_layer(&fill_contours, &fill_layer.boundary, &target_data)?;
        let mut inverted_data = Vec::with_capacity(target_data.len().saturating_add(2));
        inverted_data.push(fill_layer);

        for mut sublayer in target_data.drain(..) {
            sublayer.is_negative = !sublayer.is_negative;
            inverted_data.push(sublayer);
        }
        inverted_data.push(clip_layer);

        self.add_layer(inverted_data)
    }

    fn outline_fill_layer_with_contours(
        outline_data: &[GerberData],
    ) -> Result<(GerberData, Vec<RegionContour>), JsValue> {
        let segments = Self::outline_segments(outline_data)?;
        let contours = Self::closed_outline_regions(&segments)?;
        if contours.is_empty() {
            return Err(JsValue::from_str(
                "Board outline must contain a closed aperture draw contour",
            ));
        }
        let boundary = Self::outline_regions_boundary(&contours)
            .ok_or_else(|| JsValue::from_str("Board outline boundary is not finite"))?;
        let path_regions = build_path_regions(&contours, &ParserState::default(), 1, false, false)
            .map_err(|error| {
                JsValue::from_str(&format!("Failed to build board outline region: {error}"))
            })?;
        if !path_regions.has_geometry() {
            return Err(JsValue::from_str(
                "Board outline region produced no fill geometry",
            ));
        }

        let layer = Self::path_region_layer(path_regions, boundary, false)?;
        Ok((layer, contours))
    }

    fn bounds_fill_layer(bounds: Boundary) -> Result<GerberData, JsValue> {
        Self::validate_finite_value("inverted bounds min_x", bounds.min_x)?;
        Self::validate_finite_value("inverted bounds max_x", bounds.max_x)?;
        Self::validate_finite_value("inverted bounds min_y", bounds.min_y)?;
        Self::validate_finite_value("inverted bounds max_y", bounds.max_y)?;
        if bounds.min_x >= bounds.max_x || bounds.min_y >= bounds.max_y {
            return Err(JsValue::from_str(
                "Inverted layer fallback bounds must have positive area",
            ));
        }

        let min_x_nm = (bounds.min_x as f64 * 1_000_000.0).round() as i64;
        let max_x_nm = (bounds.max_x as f64 * 1_000_000.0).round() as i64;
        let min_y_nm = (bounds.min_y as f64 * 1_000_000.0).round() as i64;
        let max_y_nm = (bounds.max_y as f64 * 1_000_000.0).round() as i64;
        let span_x = max_x_nm.saturating_sub(min_x_nm);
        let span_y = max_y_nm.saturating_sub(min_y_nm);
        if span_x > u32::MAX as i64 || span_y > u32::MAX as i64 {
            return Err(JsValue::from_str(
                "Layer dimensions exceed maximum supported span (4.29 m) for integer nanometer coordinates",
            ));
        }
        let origin_nm = [min_x_nm + (span_x + 1) / 2, min_y_nm + (span_y + 1) / 2];
        let x0 = (min_x_nm - origin_nm[0]) as i32;
        let x1 = (max_x_nm - origin_nm[0]) as i32;
        let y0 = (min_y_nm - origin_nm[1]) as i32;
        let y1 = (max_y_nm - origin_nm[1]) as i32;
        let vertices_nm = vec![x0, y0, x1, y0, x1, y1, x0, y0, x1, y1, x0, y1];

        Ok(GerberData::new_with_origin(
            Triangles::new_with_nm(vertices_nm, Vec::new(), Vec::new(), Vec::new()),
            Vec::new(),
            Lines::new(Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()),
            Circles::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            Arcs::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            Thermals::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            PathRegions::empty(),
            bounds,
            false,
            origin_nm,
        ))
    }

    fn outside_clip_layer(
        fill_contours: &[RegionContour],
        fill_boundary: &Boundary,
        target_data: &[GerberData],
    ) -> Result<GerberData, JsValue> {
        let mut clip_boundary = fill_boundary.clone();
        for sublayer in target_data {
            clip_boundary.include_boundary(&sublayer.boundary);
        }
        Self::validate_finite_value("inverted clip min_x", clip_boundary.min_x)?;
        Self::validate_finite_value("inverted clip max_x", clip_boundary.max_x)?;
        Self::validate_finite_value("inverted clip min_y", clip_boundary.min_y)?;
        Self::validate_finite_value("inverted clip max_y", clip_boundary.max_y)?;
        if clip_boundary.min_x >= clip_boundary.max_x || clip_boundary.min_y >= clip_boundary.max_y
        {
            return Err(JsValue::from_str(
                "Inverted layer clip bounds must have positive area",
            ));
        }

        let mut clip_contours = Vec::with_capacity(fill_contours.len().saturating_add(1));
        clip_contours.push(Self::bounds_region_contour(&clip_boundary)?);
        clip_contours.extend(fill_contours.iter().cloned());
        let path_regions =
            build_path_regions(&clip_contours, &ParserState::default(), 1, false, false).map_err(
                |error| {
                    JsValue::from_str(&format!("Failed to build inverted clip region: {error}"))
                },
            )?;

        Self::path_region_layer(path_regions, clip_boundary, true)
    }

    fn path_region_layer(
        path_regions: PathRegionsBuilder,
        boundary: Boundary,
        is_negative: bool,
    ) -> Result<GerberData, JsValue> {
        let min_x_nm = (boundary.min_x as f64 * 1_000_000.0).round() as i64;
        let max_x_nm = (boundary.max_x as f64 * 1_000_000.0).round() as i64;
        let min_y_nm = (boundary.min_y as f64 * 1_000_000.0).round() as i64;
        let max_y_nm = (boundary.max_y as f64 * 1_000_000.0).round() as i64;
        let span_x = max_x_nm.saturating_sub(min_x_nm);
        let span_y = max_y_nm.saturating_sub(min_y_nm);
        if span_x > u32::MAX as i64 || span_y > u32::MAX as i64 {
            return Err(JsValue::from_str(
                "Layer dimensions exceed maximum supported span (4.29 m) for integer nanometer coordinates",
            ));
        }
        let origin_nm = [min_x_nm + (span_x + 1) / 2, min_y_nm + (span_y + 1) / 2];
        let path_regions = path_regions
            .finalize_origin_nm(origin_nm)
            .map_err(|msg| JsValue::from_str(&msg))?;
        Ok(GerberData::new_with_origin(
            Triangles::new(Vec::new(), Vec::new(), Vec::new(), Vec::new()),
            Vec::new(),
            Lines::new(Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()),
            Circles::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            Arcs::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            Thermals::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            path_regions,
            boundary,
            is_negative,
            origin_nm,
        ))
    }

    fn bounds_region_contour(bounds: &Boundary) -> Result<RegionContour, JsValue> {
        Self::validate_finite_value("region bounds min_x", bounds.min_x)?;
        Self::validate_finite_value("region bounds max_x", bounds.max_x)?;
        Self::validate_finite_value("region bounds min_y", bounds.min_y)?;
        Self::validate_finite_value("region bounds max_y", bounds.max_y)?;
        if bounds.min_x >= bounds.max_x || bounds.min_y >= bounds.max_y {
            return Err(JsValue::from_str("Region bounds must have positive area"));
        }

        let min_x = bounds.min_x;
        let max_x = bounds.max_x;
        let min_y = bounds.min_y;
        let max_y = bounds.max_y;
        Ok(RegionContour {
            points: vec![
                [min_x, min_y],
                [max_x, min_y],
                [max_x, max_y],
                [min_x, max_y],
                [min_x, min_y],
            ],
            segments: vec![
                RegionSegment::Line {
                    start: [min_x, min_y],
                    end: [max_x, min_y],
                },
                RegionSegment::Line {
                    start: [max_x, min_y],
                    end: [max_x, max_y],
                },
                RegionSegment::Line {
                    start: [max_x, max_y],
                    end: [min_x, max_y],
                },
                RegionSegment::Line {
                    start: [min_x, max_y],
                    end: [min_x, min_y],
                },
            ],
            has_arc: false,
        })
    }

    fn outline_segments(outline_data: &[GerberData]) -> Result<Vec<OutlineSegment>, JsValue> {
        const MIN_OUTLINE_WIDTH: f32 = 0.000001;

        let mut segments = Vec::new();
        for data in outline_data {
            if data.is_negative {
                continue;
            }
            let to_world_x =
                |x_rel: i32| -> f32 { ((data.origin_nm[0] + x_rel as i64) as f64 * 1e-6) as f32 };
            let to_world_y =
                |y_rel: i32| -> f32 { ((data.origin_nm[1] + y_rel as i64) as f64 * 1e-6) as f32 };

            let line_count = data
                .lines
                .start_x_nm
                .len()
                .min(data.lines.start_y_nm.len())
                .min(data.lines.end_x_nm.len())
                .min(data.lines.end_y_nm.len())
                .min(data.lines.width_nm.len());
            segments.try_reserve(line_count).map_err(|_| {
                JsValue::from_str("Not enough memory to collect board outline segments")
            })?;
            for idx in 0..line_count {
                let width_nm = data.lines.width_nm[idx];
                if width_nm < 0 {
                    continue;
                }

                let start = [
                    to_world_x(data.lines.start_x_nm[idx]),
                    to_world_y(data.lines.start_y_nm[idx]),
                ];
                let end = [
                    to_world_x(data.lines.end_x_nm[idx]),
                    to_world_y(data.lines.end_y_nm[idx]),
                ];
                if !Self::finite_outline_point(start) || !Self::finite_outline_point(end) {
                    continue;
                }
                if Self::outline_points_close(start, end, MIN_OUTLINE_WIDTH) {
                    continue;
                }

                segments.push(OutlineSegment {
                    start,
                    end,
                    points: vec![start, end],
                    segment: RegionSegment::Line { start, end },
                });
            }

            let arc_count = data
                .arcs
                .x_nm
                .len()
                .min(data.arcs.y_nm.len())
                .min(data.arcs.radius_nm.len())
                .min(data.arcs.start_angle.len())
                .min(data.arcs.sweep_angle.len())
                .min(data.arcs.thickness_nm.len());
            segments.try_reserve(arc_count).map_err(|_| {
                JsValue::from_str("Not enough memory to collect board outline arcs")
            })?;
            for idx in 0..arc_count {
                let thickness_nm = data.arcs.thickness_nm[idx];
                if thickness_nm < 0 {
                    continue;
                }
                let center = [
                    to_world_x(data.arcs.x_nm[idx]),
                    to_world_y(data.arcs.y_nm[idx]),
                ];
                let radius = (data.arcs.radius_nm[idx] as f64 * 1e-6) as f32;
                let start_angle = data.arcs.start_angle[idx];
                let sweep_angle = data.arcs.sweep_angle[idx];
                if !Self::valid_outline_arc(center, radius, start_angle, sweep_angle) {
                    continue;
                }
                let points = Self::outline_arc_points(center, radius, start_angle, sweep_angle);
                let start = points[0];
                let end = *points.last().unwrap_or(&start);
                segments.push(OutlineSegment {
                    start,
                    end,
                    points,
                    segment: RegionSegment::Arc {
                        start,
                        end,
                        center,
                        radius,
                        start_angle,
                        sweep_angle,
                        clamp_sweep: false,
                    },
                });
            }
        }

        if segments.is_empty() {
            return Err(JsValue::from_str(
                "Board outline does not contain aperture line or arc geometry",
            ));
        }

        Ok(segments)
    }

    fn outline_arc_points(
        center: [f32; 2],
        radius: f32,
        start_angle: f32,
        sweep_angle: f32,
    ) -> Vec<[f32; 2]> {
        let quarter_turn = std::f32::consts::FRAC_PI_2;
        let steps = ((sweep_angle.abs() / quarter_turn).ceil() as usize).clamp(1, 32);
        let mut points = Vec::with_capacity(steps.saturating_add(1));
        for step in 0..=steps {
            let t = step as f32 / steps as f32;
            let angle = start_angle + sweep_angle * t;
            points.push([
                center[0] + radius * angle.cos(),
                center[1] + radius * angle.sin(),
            ]);
        }
        if sweep_angle.abs() >= std::f32::consts::PI * 2.0 - 0.00001 {
            let first = points[0];
            if let Some(last) = points.last_mut() {
                *last = first;
            }
        }
        points
    }

    fn valid_outline_arc(
        center: [f32; 2],
        radius: f32,
        start_angle: f32,
        sweep_angle: f32,
    ) -> bool {
        Self::finite_outline_point(center)
            && radius.is_finite()
            && radius > 0.0
            && start_angle.is_finite()
            && sweep_angle.is_finite()
            && sweep_angle.abs() > f32::EPSILON
    }

    fn closed_outline_regions(segments: &[OutlineSegment]) -> Result<Vec<RegionContour>, JsValue> {
        if segments.is_empty() {
            return Ok(Vec::new());
        }

        let tolerance = Self::outline_close_tolerance(segments);
        let mut contours = Vec::new();
        let mut consumed =
            Self::try_zeroed_outline_flags(segments.len()).map_err(JsValue::from_str)?;
        let mut used = Self::try_zeroed_outline_flags(segments.len()).map_err(JsValue::from_str)?;

        for start_idx in 0..segments.len() {
            if consumed[start_idx] {
                continue;
            }

            used.fill(false);
            used[start_idx] = true;
            let mut contour = Self::outline_segment_to_region_contour(&segments[start_idx], false)?;

            for _ in 0..segments.len() {
                if Self::outline_contour_is_closed(&contour.points, tolerance) {
                    if let Some(contour) =
                        Self::normalize_outline_region_contour(contour, tolerance)?
                    {
                        for (idx, is_used) in used.iter().enumerate() {
                            if *is_used {
                                consumed[idx] = true;
                            }
                        }
                        contours.try_reserve(1).map_err(|_| {
                            JsValue::from_str(
                                "Not enough memory to collect closed board outline contours",
                            )
                        })?;
                        contours.push(contour);
                    }
                    break;
                }

                let Some(last) = contour.points.last().copied() else {
                    break;
                };
                let mut next = None;
                for (idx, segment) in segments.iter().enumerate() {
                    if used[idx] {
                        continue;
                    }

                    if Self::outline_points_close(last, segment.start, tolerance) {
                        next = Some((idx, false));
                        break;
                    }
                    if Self::outline_points_close(last, segment.end, tolerance) {
                        next = Some((idx, true));
                        break;
                    }
                }

                let Some((next_idx, reverse)) = next else {
                    break;
                };
                used[next_idx] = true;
                Self::append_outline_segment_to_region(
                    &mut contour,
                    &segments[next_idx],
                    reverse,
                    tolerance,
                )?;
            }
        }

        Self::orient_nested_outline_contours(&mut contours);
        Ok(contours)
    }

    fn try_zeroed_outline_flags(len: usize) -> Result<Vec<bool>, &'static str> {
        let mut flags = Vec::new();
        flags
            .try_reserve_exact(len)
            .map_err(|_| "Not enough memory to chain board outline segments")?;
        flags.resize(len, false);
        Ok(flags)
    }

    fn orient_nested_outline_contours(contours: &mut [RegionContour]) {
        for index in 0..contours.len() {
            let Some(sample) = contours[index].points.first().copied() else {
                continue;
            };
            let nesting_depth = contours
                .iter()
                .enumerate()
                .filter(|(other_index, other)| {
                    *other_index != index
                        && Self::outline_contour_contains_point(&other.points, sample)
                })
                .count();
            if nesting_depth % 2 == 1 {
                Self::reverse_outline_contour(&mut contours[index]);
            }
        }
    }

    fn outline_contour_contains_point(points: &[[f32; 2]], point: [f32; 2]) -> bool {
        if points.len() < 4 {
            return false;
        }
        let mut inside = false;
        for edge in points.windows(2) {
            let [x1, y1] = edge[0];
            let [x2, y2] = edge[1];
            if (y1 > point[1]) == (y2 > point[1]) {
                continue;
            }
            let crossing_x = x1 + (point[1] - y1) * (x2 - x1) / (y2 - y1);
            if point[0] < crossing_x {
                inside = !inside;
            }
        }
        inside
    }

    fn reverse_outline_contour(contour: &mut RegionContour) {
        contour.points.reverse();
        contour.segments.reverse();
        for segment in &mut contour.segments {
            *segment = Self::reverse_region_segment(segment);
        }
    }

    fn outline_segment_to_region_contour(
        segment: &OutlineSegment,
        reverse: bool,
    ) -> Result<RegionContour, JsValue> {
        let mut points = Vec::new();
        points
            .try_reserve_exact(segment.points.len())
            .map_err(|_| JsValue::from_str("Not enough memory to copy a board outline segment"))?;
        points.extend_from_slice(&segment.points);
        let mut region_segment = segment.segment.clone();
        if reverse {
            points.reverse();
            region_segment = Self::reverse_region_segment(&region_segment);
        }
        let has_arc = matches!(region_segment, RegionSegment::Arc { .. });
        let mut region_segments = Vec::new();
        region_segments
            .try_reserve_exact(1)
            .map_err(|_| JsValue::from_str("Not enough memory to start a board outline contour"))?;
        region_segments.push(region_segment);

        Ok(RegionContour {
            points,
            segments: region_segments,
            has_arc,
        })
    }

    fn append_outline_segment_to_region(
        contour: &mut RegionContour,
        segment: &OutlineSegment,
        reverse: bool,
        tolerance: f32,
    ) -> Result<(), JsValue> {
        let mut points = Vec::new();
        points
            .try_reserve_exact(segment.points.len())
            .map_err(|_| {
                JsValue::from_str("Not enough memory to copy a chained board outline segment")
            })?;
        points.extend_from_slice(&segment.points);
        let mut region_segment = segment.segment.clone();
        if reverse {
            points.reverse();
            region_segment = Self::reverse_region_segment(&region_segment);
        }

        contour
            .points
            .try_reserve(points.len().saturating_sub(1))
            .map_err(|_| JsValue::from_str("Not enough memory to extend a board outline"))?;
        contour
            .segments
            .try_reserve(1)
            .map_err(|_| JsValue::from_str("Not enough memory to extend a board outline"))?;

        for point in points.into_iter().skip(1) {
            if contour
                .points
                .last()
                .is_none_or(|last| !Self::outline_points_close(*last, point, tolerance))
            {
                contour.points.push(point);
            }
        }

        if matches!(region_segment, RegionSegment::Arc { .. }) {
            contour.has_arc = true;
        }
        contour.segments.push(region_segment);
        Ok(())
    }

    fn reverse_region_segment(segment: &RegionSegment) -> RegionSegment {
        match *segment {
            RegionSegment::Line { start, end } => RegionSegment::Line {
                start: end,
                end: start,
            },
            RegionSegment::Arc {
                start,
                end,
                center,
                radius,
                start_angle,
                sweep_angle,
                clamp_sweep,
            } => RegionSegment::Arc {
                start: end,
                end: start,
                center,
                radius,
                start_angle: start_angle + sweep_angle,
                sweep_angle: -sweep_angle,
                clamp_sweep,
            },
        }
    }

    fn normalize_outline_region_contour(
        mut contour: RegionContour,
        tolerance: f32,
    ) -> Result<Option<RegionContour>, JsValue> {
        let point_capacity = contour
            .points
            .len()
            .checked_add(1)
            .ok_or_else(|| JsValue::from_str("Board outline point count overflow"))?;
        let mut points = Vec::new();
        points.try_reserve_exact(point_capacity).map_err(|_| {
            JsValue::from_str("Not enough memory to normalize a board outline contour")
        })?;
        for point in contour.points {
            if !Self::finite_outline_point(point) {
                return Ok(None);
            }
            if points
                .last()
                .is_none_or(|last| !Self::outline_points_close(*last, point, tolerance))
            {
                points.push(point);
            }
        }

        if points.len() < 3 {
            return Ok(None);
        }

        if Self::outline_points_close(
            *points.first().expect("non-empty outline points"),
            *points.last().expect("non-empty outline points"),
            tolerance,
        ) {
            let first = *points.first().expect("non-empty outline points");
            if let Some(last) = points.last_mut() {
                *last = first;
            }
        } else {
            points.push(*points.first().expect("non-empty outline points"));
        }

        if points.len() < 4 {
            return Ok(None);
        }

        let area = Self::outline_area(&points);
        if area.abs() <= tolerance * tolerance {
            return Ok(None);
        }

        contour.points = points;
        if area < 0.0 {
            Self::reverse_outline_contour(&mut contour);
        }
        contour.has_arc = contour
            .segments
            .iter()
            .any(|segment| matches!(segment, RegionSegment::Arc { .. }));

        Ok(Some(contour))
    }

    fn outline_regions_boundary(contours: &[RegionContour]) -> Option<Boundary> {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for contour in contours {
            Self::include_outline_contour_boundary(
                contour, &mut min_x, &mut max_x, &mut min_y, &mut max_y,
            )?;
        }

        if min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite() {
            Some(Boundary::new(min_x, max_x, min_y, max_y))
        } else {
            None
        }
    }

    fn include_outline_contour_boundary(
        contour: &RegionContour,
        min_x: &mut f32,
        max_x: &mut f32,
        min_y: &mut f32,
        max_y: &mut f32,
    ) -> Option<()> {
        for point in &contour.points {
            if !Self::finite_outline_point(*point) {
                return None;
            }
            *min_x = min_x.min(point[0]);
            *max_x = max_x.max(point[0]);
            *min_y = min_y.min(point[1]);
            *max_y = max_y.max(point[1]);
        }

        for segment in &contour.segments {
            if let RegionSegment::Arc {
                start,
                end,
                center,
                radius,
                start_angle,
                sweep_angle,
                clamp_sweep,
                ..
            } = *segment
            {
                let (arc_min_x, arc_max_x, arc_min_y, arc_max_y) = canonical_arc_curve_bounds(
                    start,
                    end,
                    center,
                    radius,
                    start_angle,
                    sweep_angle,
                    clamp_sweep,
                );
                *min_x = min_x.min(arc_min_x);
                *max_x = max_x.max(arc_max_x);
                *min_y = min_y.min(arc_min_y);
                *max_y = max_y.max(arc_max_y);
            }
        }

        Some(())
    }

    fn outline_contour_is_closed(points: &[[f32; 2]], tolerance: f32) -> bool {
        points.len() >= 4
            && points
                .first()
                .zip(points.last())
                .is_some_and(|(first, last)| Self::outline_points_close(*first, *last, tolerance))
    }

    fn outline_close_tolerance(segments: &[OutlineSegment]) -> f32 {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for segment in segments {
            for point in [segment.start, segment.end] {
                min_x = min_x.min(point[0]);
                max_x = max_x.max(point[0]);
                min_y = min_y.min(point[1]);
                max_y = max_y.max(point[1]);
            }
        }

        let extent = (max_x - min_x).abs().max((max_y - min_y).abs());
        (extent * 0.00001).max(0.0001)
    }

    fn outline_points_close(a: [f32; 2], b: [f32; 2], tolerance: f32) -> bool {
        (a[0] - b[0]).abs() <= tolerance && (a[1] - b[1]).abs() <= tolerance
    }

    fn finite_outline_point(point: [f32; 2]) -> bool {
        point[0].is_finite() && point[1].is_finite()
    }

    fn outline_area(points: &[[f32; 2]]) -> f32 {
        let mut area = 0.0;
        for idx in 0..points.len() {
            let next_idx = (idx + 1) % points.len();
            area += points[idx][0] * points[next_idx][1] - points[next_idx][0] * points[idx][1];
        }
        area * 0.5
    }

    /// Add a layer from a worker-produced render payload without rebuilding
    /// CPU-side GerberData geometry in the main WASM instance.
    pub fn add_layer_from_render_payload(&mut self, payload: &JsValue) -> Result<usize, JsValue> {
        let (width, height) = self.get_canvas_size()?;
        let sublayers = Array::from(&Self::js_property(payload, "sublayers")?);
        if sublayers.length() == 0 {
            return Err(JsValue::from_str("Layer does not contain any sublayers"));
        }

        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let sublayer_count =
            Self::checked_u32_to_usize("render payload sublayer count", sublayers.length())?;
        let mut gerber_data = Self::reserved_vec("render payload sublayers", sublayer_count)?;
        let mut buffer_caches = Self::reserved_vec("render payload buffer caches", sublayer_count)?;
        let mut needs_stencil = false;
        let mut batch = BufferUploadBatch::new(&self.gl);

        for sublayer in sublayers.iter() {
            let path_regions = match Self::decode_path_region_metadata(&sublayer) {
                Ok(path_regions) => path_regions,
                Err(error) => {
                    let error = batch.finish_with_error(error);
                    Self::delete_buffer_caches(&self.gl, &mut buffer_caches);
                    return Err(error);
                }
            };
            needs_stencil |= path_regions.region_count() > 0;
            let boundary = match Self::decode_render_payload_boundary(&sublayer) {
                Ok(boundary) => boundary,
                Err(error) => {
                    let error = batch.finish_with_error(error);
                    Self::delete_buffer_caches(&self.gl, &mut buffer_caches);
                    return Err(error);
                }
            };

            min_x = min_x.min(boundary.min_x);
            max_x = max_x.max(boundary.max_x);
            min_y = min_y.min(boundary.min_y);
            max_y = max_y.max(boundary.max_y);

            let mut buffer_cache = BufferCache::default();
            let populate_result = self.populate_buffer_cache_from_render_payload(
                &mut buffer_cache,
                &sublayer,
                &mut batch,
            );
            let template_count = match populate_result {
                Ok(template_count) => template_count,
                Err(error) => {
                    let error = batch.finish_with_error(error);
                    Self::delete_buffer_cache(&self.gl, buffer_cache);
                    Self::delete_buffer_caches(&self.gl, &mut buffer_caches);
                    return Err(error);
                }
            };
            let origin_nm = Self::decode_render_payload_origin_nm(&sublayer);
            buffer_caches.push(buffer_cache);
            gerber_data.push(Self::placeholder_gerber_data(
                boundary,
                Self::js_bool_property(&sublayer, "isNegative"),
                template_count,
                path_regions,
                origin_nm,
            ));
        }

        if !min_x.is_finite() || !max_x.is_finite() || !min_y.is_finite() || !max_y.is_finite() {
            let error = batch.finish_with_error(JsValue::from_str("Layer boundary is not finite"));
            Self::delete_buffer_caches(&self.gl, &mut buffer_caches);
            return Err(error);
        }

        // Check the final partial batch and attribute setup after the last
        // threshold checkpoint before FBO creation can drain the GL errors.
        if let Err(error) = batch.checkpoint() {
            Self::delete_buffer_caches(&self.gl, &mut buffer_caches);
            return Err(error);
        }

        let fbo = match Self::create_layer_mask_fbo(&self.gl, width, height, needs_stencil) {
            Ok(fbo) => fbo,
            Err(error) => {
                Self::delete_buffer_caches(&self.gl, &mut buffer_caches);
                return Err(error);
            }
        };
        let mask_in_red = fbo.color_format == "R8";
        if let Err(error) = Self::check_gl_stage(&self.gl, "Render payload registration") {
            Self::delete_fbo(&self.gl, fbo);
            Self::delete_buffer_caches(&self.gl, &mut buffer_caches);
            return Err(error);
        }

        let layer_metadata = LayerMetadata {
            gerber_data,
            fbo,
            buffer_caches,
            boundary: Boundary::new(min_x, max_x, min_y, max_y),
            fbo_dirty: true,
            fbo_transform: None,
            fbo_generation: 0,
            inner_outline_pixels: 0.0,
            inner_outline_world: 0.0,
            cpu_geometry_released: true,
            has_path_regions: needs_stencil,
            // `create_layer_mask_fbo` falls back to RGBA8 when R8 attachments
            // are unsupported, so derive this from the actual allocation.
            mask_in_red,
        };

        if let Some(free_slot) = self.layers.iter().enumerate().position(|(index, layer)| {
            layer.is_none() && self.composites.get(index).is_none_or(Option::is_none)
        }) {
            self.layers[free_slot] = Some(layer_metadata);
            self.layer_count += 1;
            Ok(free_slot)
        } else {
            self.layers.push(Some(layer_metadata));
            self.composites.push(None);
            self.layer_count += 1;
            Ok(self.layers.len() - 1)
        }
    }

    fn decode_render_payload_boundary(sublayer: &JsValue) -> Result<Boundary, JsValue> {
        let boundary_payload = Self::js_property(sublayer, "boundary")?;
        let boundary = Boundary::new(
            Self::js_f32_property(&boundary_payload, "minX")?,
            Self::js_f32_property(&boundary_payload, "maxX")?,
            Self::js_f32_property(&boundary_payload, "minY")?,
            Self::js_f32_property(&boundary_payload, "maxY")?,
        );
        Self::validate_finite_value("boundary.min_x", boundary.min_x)?;
        Self::validate_finite_value("boundary.max_x", boundary.max_x)?;
        Self::validate_finite_value("boundary.min_y", boundary.min_y)?;
        Self::validate_finite_value("boundary.max_y", boundary.max_y)?;
        Ok(boundary)
    }

    fn decode_render_payload_origin_nm(sublayer: &JsValue) -> [i64; 2] {
        let origin_x = Reflect::get(sublayer, &JsValue::from_str("originNmX"))
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64)
            .unwrap_or(0);
        let origin_y = Reflect::get(sublayer, &JsValue::from_str("originNmY"))
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64)
            .unwrap_or(0);
        [origin_x, origin_y]
    }

    fn placeholder_gerber_data(
        boundary: Boundary,
        is_negative: bool,
        template_count: usize,
        path_regions: PathRegions,
        origin_nm: [i64; 2],
    ) -> GerberData {
        GerberData::new_with_origin(
            Triangles::new(Vec::new(), Vec::new(), Vec::new(), Vec::new()),
            (0..template_count)
                .map(|_| TriangleTemplateInstances::new(Vec::new(), Vec::new(), Vec::new()))
                .collect(),
            Lines::new(Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()),
            Circles::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            Arcs::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            Thermals::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            path_regions,
            boundary,
            is_negative,
            origin_nm,
        )
    }

    fn populate_buffer_cache_from_render_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<usize, JsValue> {
        self.populate_triangle_cache_from_payload(buffer_cache, sublayer, batch)?;
        let template_count =
            self.populate_triangle_template_cache_from_payload(buffer_cache, sublayer, batch)?;
        self.populate_line_cache_from_payload(buffer_cache, sublayer, batch)?;
        self.populate_circle_cache_from_payload(buffer_cache, sublayer, batch)?;
        self.populate_arc_cache_from_payload(buffer_cache, sublayer, batch)?;
        self.populate_thermal_cache_from_payload(buffer_cache, sublayer, batch)?;
        self.populate_path_region_cache_from_payload(buffer_cache, sublayer, batch)?;
        Ok(template_count)
    }

    fn populate_triangle_cache_from_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<(), JsValue> {
        let triangles = Self::js_property(sublayer, "triangles")?;
        let vertices_nm = Self::js_i32_array(&triangles, "vertices")?;
        if vertices_nm.length() == 0 {
            return Ok(());
        }
        let vertex_count =
            Self::validate_triangle_vertex_len("triangle vertices", vertices_nm.length())?;

        let vao = self
            .gl
            .create_vertex_array()
            .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
        self.gl.bind_vertex_array(Some(&vao));
        buffer_cache.triangle_vao = Some(vao);
        buffer_cache.triangle_vertex_count = vertex_count;
        let (vertex_buffer, vertex_lo_buffer) = Self::create_hi_lo_attrib_buffers_from_js_array(
            batch,
            &self.gl,
            &vertices_nm,
            &self.programs.triangle,
            "position_hi",
            "position_lo",
            2,
            0,
        )?;
        buffer_cache.triangle_vertex_buffer = Some(vertex_buffer);
        buffer_cache.triangle_vertex_lo_buffer = vertex_lo_buffer;

        let hole_radius_nm = Self::js_i32_array(&triangles, "holeRadius")?;
        let has_holes = hole_radius_nm.length() > 0;

        if !has_holes {
            Self::use_constant_vertex_attrib_1f(
                &self.gl,
                &self.programs.triangle,
                "hole_x_hi",
                0.0,
            )?;
            Self::use_constant_vertex_attrib_1f(
                &self.gl,
                &self.programs.triangle,
                "hole_x_lo",
                0.0,
            )?;
            Self::use_constant_vertex_attrib_1f(
                &self.gl,
                &self.programs.triangle,
                "hole_y_hi",
                0.0,
            )?;
            Self::use_constant_vertex_attrib_1f(
                &self.gl,
                &self.programs.triangle,
                "hole_y_lo",
                0.0,
            )?;
            Self::use_constant_vertex_attrib_1f(
                &self.gl,
                &self.programs.triangle,
                "hole_radius_instance",
                0.0,
            )?;
        } else {
            let hole_x_nm = Self::js_i32_array(&triangles, "holeX")?;
            let hole_y_nm = Self::js_i32_array(&triangles, "holeY")?;
            Self::validate_js_len("triangle hole_x", hole_x_nm.length(), vertex_count as u32)?;
            Self::validate_js_len("triangle hole_y", hole_y_nm.length(), vertex_count as u32)?;
            Self::validate_js_len(
                "triangle hole_radius",
                hole_radius_nm.length(),
                vertex_count as u32,
            )?;
            let (hx_buf, hx_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &hole_x_nm,
                &self.programs.triangle,
                "hole_x_hi",
                "hole_x_lo",
                1,
                0,
            )?;
            buffer_cache.triangle_hole_x_buffer = Some(hx_buf);
            buffer_cache.triangle_hole_x_lo_buffer = hx_lo_buf;
            let (hy_buf, hy_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &hole_y_nm,
                &self.programs.triangle,
                "hole_y_hi",
                "hole_y_lo",
                1,
                0,
            )?;
            buffer_cache.triangle_hole_y_buffer = Some(hy_buf);
            buffer_cache.triangle_hole_y_lo_buffer = hy_lo_buf;
            buffer_cache.triangle_hole_radius_buffer =
                Some(Self::create_dim_f32_buffer_from_js_array(
                    batch,
                    &self.gl,
                    &hole_radius_nm,
                    &self.programs.triangle,
                    "hole_radius_instance",
                    1,
                    0,
                )?);
        }

        self.gl.bind_vertex_array(None);
        Ok(())
    }

    fn populate_triangle_template_cache_from_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<usize, JsValue> {
        let templates = Array::from(&Self::js_property(sublayer, "triangleTemplates")?);
        let template_count = templates.length() as usize;
        buffer_cache
            .triangle_template_caches
            .resize_with(template_count, TriangleTemplateBufferCache::default);

        for (template_idx, template) in templates.iter().enumerate() {
            let vertices = Self::js_f32_array(&template, "vertices")?;
            let instance_x_nm = Self::js_i32_array(&template, "instanceX")?;
            let instance_y_nm = Self::js_i32_array(&template, "instanceY")?;
            let instance_count =
                Self::validate_instance_len("triangle template instances", instance_x_nm.length())?;
            Self::validate_js_len(
                "triangle template instance_y",
                instance_y_nm.length(),
                instance_x_nm.length(),
            )?;
            if vertices.length() == 0 || instance_count == 0 {
                continue;
            }

            let vertex_count =
                Self::validate_triangle_vertex_array("triangle template vertices", &vertices)?;

            let vao = self
                .gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
            self.gl.bind_vertex_array(Some(&vao));
            let template_cache = &mut buffer_cache.triangle_template_caches[template_idx];
            template_cache.vao = Some(vao);
            template_cache.vertex_count = vertex_count;
            template_cache.instance_count = instance_count;
            let vertex_buffer = Self::create_attrib_buffer_from_js_array(
                batch,
                &self.gl,
                &vertices,
                &self.programs.triangle_template,
                "position",
                2,
                0,
            )?;
            template_cache.vertex_buffer = Some(vertex_buffer);
            let (ix_buf, ix_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &instance_x_nm,
                &self.programs.triangle_template,
                "instance_x_hi",
                "instance_x_lo",
                1,
                1,
            )?;
            template_cache.instance_x_buffer = Some(ix_buf);
            template_cache.instance_x_lo_buffer = ix_lo_buf;
            let (iy_buf, iy_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &instance_y_nm,
                &self.programs.triangle_template,
                "instance_y_hi",
                "instance_y_lo",
                1,
                1,
            )?;
            template_cache.instance_y_buffer = Some(iy_buf);
            template_cache.instance_y_lo_buffer = iy_lo_buf;
            self.gl.bind_vertex_array(None);
        }

        Ok(template_count)
    }

    fn populate_line_cache_from_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<(), JsValue> {
        let lines = Self::js_property(sublayer, "lines")?;
        let start_x_nm = Self::js_i32_array(&lines, "startX")?;
        if start_x_nm.length() == 0 {
            return Ok(());
        }
        let instance_count =
            Self::validate_instance_len("line instances", start_x_nm.length())? as usize;
        let start_y_nm = Self::js_i32_array(&lines, "startY")?;
        let end_x_nm = Self::js_i32_array(&lines, "endX")?;
        let end_y_nm = Self::js_i32_array(&lines, "endY")?;
        let width_nm = Self::js_i32_array(&lines, "width")?;
        Self::validate_js_len("line start_y", start_y_nm.length(), instance_count as u32)?;
        Self::validate_js_len("line end_x", end_x_nm.length(), instance_count as u32)?;
        Self::validate_js_len("line end_y", end_y_nm.length(), instance_count as u32)?;
        Self::validate_js_len("line width", width_nm.length(), instance_count as u32)?;

        let vao = self
            .gl
            .create_vertex_array()
            .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
        self.gl.bind_vertex_array(Some(&vao));
        buffer_cache.line_vao = Some(vao);
        buffer_cache.line_instance_count = instance_count as i32;
        self.bind_quad_position(&self.programs.line)?;
        let (sx_buf, sx_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
            batch,
            &self.gl,
            &start_x_nm,
            &self.programs.line,
            "start_x_hi",
            "start_x_lo",
            1,
            1,
        )?;
        buffer_cache.line_start_x_buffer = Some(sx_buf);
        buffer_cache.line_start_x_lo_buffer = sx_lo_buf;
        let (sy_buf, sy_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
            batch,
            &self.gl,
            &start_y_nm,
            &self.programs.line,
            "start_y_hi",
            "start_y_lo",
            1,
            1,
        )?;
        buffer_cache.line_start_y_buffer = Some(sy_buf);
        buffer_cache.line_start_y_lo_buffer = sy_lo_buf;
        let (ex_buf, ex_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
            batch,
            &self.gl,
            &end_x_nm,
            &self.programs.line,
            "end_x_hi",
            "end_x_lo",
            1,
            1,
        )?;
        buffer_cache.line_end_x_buffer = Some(ex_buf);
        buffer_cache.line_end_x_lo_buffer = ex_lo_buf;
        let (ey_buf, ey_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
            batch,
            &self.gl,
            &end_y_nm,
            &self.programs.line,
            "end_y_hi",
            "end_y_lo",
            1,
            1,
        )?;
        buffer_cache.line_end_y_buffer = Some(ey_buf);
        buffer_cache.line_end_y_lo_buffer = ey_lo_buf;
        buffer_cache.line_width_buffer = Some(Self::create_dim_f32_buffer_from_js_array(
            batch,
            &self.gl,
            &width_nm,
            &self.programs.line,
            "width_instance",
            1,
            1,
        )?);

        self.gl.bind_vertex_array(None);
        Ok(())
    }

    fn populate_circle_cache_from_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<(), JsValue> {
        let circles = Self::js_property(sublayer, "circles")?;
        let x_nm = Self::js_i32_array(&circles, "x")?;
        if x_nm.length() == 0 {
            return Ok(());
        }
        let instance_count = Self::validate_instance_len("circle", x_nm.length())? as usize;
        let y_nm = Self::js_i32_array(&circles, "y")?;
        let radius_nm = Self::js_i32_array(&circles, "radius")?;
        Self::validate_js_len("circle y", y_nm.length(), instance_count as u32)?;
        Self::validate_js_len("circle radius", radius_nm.length(), instance_count as u32)?;

        let hole_radius_nm = Self::js_i32_array(&circles, "holeRadius")?;
        let has_holes = hole_radius_nm.length() > 0;
        let program = if has_holes {
            &self.programs.circle_holed
        } else {
            &self.programs.circle
        };

        let vao = self
            .gl
            .create_vertex_array()
            .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
        self.gl.bind_vertex_array(Some(&vao));
        buffer_cache.circle_vao = Some(vao);
        buffer_cache.circle_instance_count = instance_count as i32;
        self.bind_quad_position(program)?;
        let (center_x_buffer, center_x_lo_buffer) =
            Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &x_nm,
                program,
                "center_x_hi",
                "center_x_lo",
                1,
                1,
            )?;
        buffer_cache.circle_center_x_buffer = Some(center_x_buffer);
        buffer_cache.circle_center_x_lo_buffer = center_x_lo_buffer;
        let (center_y_buffer, center_y_lo_buffer) =
            Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &y_nm,
                program,
                "center_y_hi",
                "center_y_lo",
                1,
                1,
            )?;
        buffer_cache.circle_center_y_buffer = Some(center_y_buffer);
        buffer_cache.circle_center_y_lo_buffer = center_y_lo_buffer;
        let radius_buffer = Self::create_dim_f32_buffer_from_js_array(
            batch,
            &self.gl,
            &radius_nm,
            program,
            "radius_instance",
            1,
            1,
        )?;
        buffer_cache.circle_radius_buffer = Some(radius_buffer);

        if has_holes {
            let hole_x_nm = Self::js_i32_array(&circles, "holeX")?;
            let hole_y_nm = Self::js_i32_array(&circles, "holeY")?;
            Self::validate_js_len("circle hole_x", hole_x_nm.length(), instance_count as u32)?;
            Self::validate_js_len("circle hole_y", hole_y_nm.length(), instance_count as u32)?;
            Self::validate_js_len(
                "circle hole_radius",
                hole_radius_nm.length(),
                instance_count as u32,
            )?;
            let (hx_buf, hx_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &hole_x_nm,
                program,
                "hole_x_hi",
                "hole_x_lo",
                1,
                1,
            )?;
            buffer_cache.circle_hole_x_buffer = Some(hx_buf);
            buffer_cache.circle_hole_x_lo_buffer = hx_lo_buf;
            let (hy_buf, hy_lo_buf) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &hole_y_nm,
                program,
                "hole_y_hi",
                "hole_y_lo",
                1,
                1,
            )?;
            buffer_cache.circle_hole_y_buffer = Some(hy_buf);
            buffer_cache.circle_hole_y_lo_buffer = hy_lo_buf;
            buffer_cache.circle_hole_radius_buffer =
                Some(Self::create_dim_f32_buffer_from_js_array(
                    batch,
                    &self.gl,
                    &hole_radius_nm,
                    program,
                    "hole_radius_instance",
                    1,
                    1,
                )?);
        }

        self.gl.bind_vertex_array(None);
        Ok(())
    }

    fn populate_arc_cache_from_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<(), JsValue> {
        let arcs = Self::js_property(sublayer, "arcs")?;
        let x_nm = Self::js_i32_array(&arcs, "x")?;
        if x_nm.length() == 0 {
            return Ok(());
        }
        let instance_count = Self::validate_instance_len("arc", x_nm.length())? as usize;
        let y_nm = Self::js_i32_array(&arcs, "y")?;
        let radius_nm = Self::js_i32_array(&arcs, "radius")?;
        let thickness_nm = Self::js_i32_array(&arcs, "thickness")?;
        let start_angle = Self::js_f32_array(&arcs, "startAngle")?;
        let sweep_angle = Self::js_f32_array(&arcs, "sweepAngle")?;
        Self::validate_js_len("arc y", y_nm.length(), instance_count as u32)?;
        Self::validate_js_len("arc radius", radius_nm.length(), instance_count as u32)?;
        Self::validate_js_len(
            "arc thickness",
            thickness_nm.length(),
            instance_count as u32,
        )?;
        Self::validate_js_len(
            "arc startAngle",
            start_angle.length(),
            instance_count as u32,
        )?;
        Self::validate_js_len(
            "arc sweepAngle",
            sweep_angle.length(),
            instance_count as u32,
        )?;

        let vao = self
            .gl
            .create_vertex_array()
            .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
        self.gl.bind_vertex_array(Some(&vao));
        buffer_cache.arc_vao = Some(vao);
        buffer_cache.arc_instance_count = instance_count as i32;
        self.bind_quad_position(&self.programs.arc)?;
        let (center_x_buffer, center_x_lo_buffer) =
            Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &x_nm,
                &self.programs.arc,
                "center_x_hi",
                "center_x_lo",
                1,
                1,
            )?;
        buffer_cache.arc_center_x_buffer = Some(center_x_buffer);
        buffer_cache.arc_center_x_lo_buffer = center_x_lo_buffer;
        let (center_y_buffer, center_y_lo_buffer) =
            Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &y_nm,
                &self.programs.arc,
                "center_y_hi",
                "center_y_lo",
                1,
                1,
            )?;
        buffer_cache.arc_center_y_buffer = Some(center_y_buffer);
        buffer_cache.arc_center_y_lo_buffer = center_y_lo_buffer;
        let radius_buffer = Self::create_dim_f32_buffer_from_js_array(
            batch,
            &self.gl,
            &radius_nm,
            &self.programs.arc,
            "radius_instance",
            1,
            1,
        )?;
        buffer_cache.arc_radius_buffer = Some(radius_buffer);
        let start_angle_buffer = Self::create_attrib_buffer_from_js_array(
            batch,
            &self.gl,
            &start_angle,
            &self.programs.arc,
            "startAngle_instance",
            1,
            1,
        )?;
        buffer_cache.arc_start_angle_buffer = Some(start_angle_buffer);
        let sweep_angle_buffer = Self::create_attrib_buffer_from_js_array(
            batch,
            &self.gl,
            &sweep_angle,
            &self.programs.arc,
            "sweepAngle_instance",
            1,
            1,
        )?;
        buffer_cache.arc_sweep_angle_buffer = Some(sweep_angle_buffer);
        let thickness_buffer = Self::create_dim_f32_buffer_from_js_array(
            batch,
            &self.gl,
            &thickness_nm,
            &self.programs.arc,
            "thickness_instance",
            1,
            1,
        )?;
        buffer_cache.arc_thickness_buffer = Some(thickness_buffer);

        self.gl.bind_vertex_array(None);
        Ok(())
    }

    fn populate_thermal_cache_from_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<(), JsValue> {
        let thermals = Self::js_property(sublayer, "thermals")?;
        let x_nm = Self::js_i32_array(&thermals, "x")?;
        if x_nm.length() == 0 {
            return Ok(());
        }
        let instance_count = Self::validate_instance_len("thermal", x_nm.length())? as usize;
        let y_nm = Self::js_i32_array(&thermals, "y")?;
        let outer_nm = Self::js_i32_array(&thermals, "outerDiameter")?;
        let inner_nm = Self::js_i32_array(&thermals, "innerDiameter")?;
        let gap_nm = Self::js_i32_array(&thermals, "gapThickness")?;
        let rotation = Self::js_f32_array(&thermals, "rotation")?;
        Self::validate_js_len("thermal y", y_nm.length(), instance_count as u32)?;
        Self::validate_js_len(
            "thermal outerDiameter",
            outer_nm.length(),
            instance_count as u32,
        )?;
        Self::validate_js_len(
            "thermal innerDiameter",
            inner_nm.length(),
            instance_count as u32,
        )?;
        Self::validate_js_len(
            "thermal gapThickness",
            gap_nm.length(),
            instance_count as u32,
        )?;
        Self::validate_js_len("thermal rotation", rotation.length(), instance_count as u32)?;

        let vao = self
            .gl
            .create_vertex_array()
            .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
        self.gl.bind_vertex_array(Some(&vao));
        buffer_cache.thermal_vao = Some(vao);
        buffer_cache.thermal_instance_count = instance_count as i32;
        self.bind_quad_position(&self.programs.thermal)?;
        let (center_x_buffer, center_x_lo_buffer) =
            Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &x_nm,
                &self.programs.thermal,
                "center_x_hi",
                "center_x_lo",
                1,
                1,
            )?;
        buffer_cache.thermal_center_x_buffer = Some(center_x_buffer);
        buffer_cache.thermal_center_x_lo_buffer = center_x_lo_buffer;
        let (center_y_buffer, center_y_lo_buffer) =
            Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &y_nm,
                &self.programs.thermal,
                "center_y_hi",
                "center_y_lo",
                1,
                1,
            )?;
        buffer_cache.thermal_center_y_buffer = Some(center_y_buffer);
        buffer_cache.thermal_center_y_lo_buffer = center_y_lo_buffer;
        let outer_diameter_buffer = Self::create_dim_f32_buffer_from_js_array(
            batch,
            &self.gl,
            &outer_nm,
            &self.programs.thermal,
            "outer_diameter_instance",
            1,
            1,
        )?;
        buffer_cache.thermal_outer_diameter_buffer = Some(outer_diameter_buffer);
        let inner_diameter_buffer = Self::create_dim_f32_buffer_from_js_array(
            batch,
            &self.gl,
            &inner_nm,
            &self.programs.thermal,
            "inner_diameter_instance",
            1,
            1,
        )?;
        buffer_cache.thermal_inner_diameter_buffer = Some(inner_diameter_buffer);
        let gap_thickness_buffer = Self::create_dim_f32_buffer_from_js_array(
            batch,
            &self.gl,
            &gap_nm,
            &self.programs.thermal,
            "gap_thickness_instance",
            1,
            1,
        )?;
        buffer_cache.thermal_gap_thickness_buffer = Some(gap_thickness_buffer);
        let rotation_buffer = Self::create_attrib_buffer_from_js_array(
            batch,
            &self.gl,
            &rotation,
            &self.programs.thermal,
            "rotation_instance",
            1,
            1,
        )?;
        buffer_cache.thermal_rotation_buffer = Some(rotation_buffer);

        self.gl.bind_vertex_array(None);
        Ok(())
    }

    fn decode_path_region_metadata(sublayer: &JsValue) -> Result<PathRegions, JsValue> {
        let path_regions = Self::js_property(sublayer, "pathRegions")?;
        Self::validate_path_sector_stride_marker(&path_regions)?;
        let wedge_vertices = Self::js_i32_array(&path_regions, "wedgeVertices")?;
        let sector_vertices = Self::js_i32_array(&path_regions, "sectorVertices")?;
        let cover_vertices = Self::js_i32_array(&path_regions, "coverVertices")?;
        let clear_vertices = Self::js_i32_array(&path_regions, "clearVertices")?;
        if cover_vertices.length() % 12 != 0 {
            return Err(JsValue::from_str(
                "path region cover vertex buffer length must be a multiple of 12",
            ));
        }
        if clear_vertices.length() % 12 != 0 {
            return Err(JsValue::from_str(
                "path region clear vertex buffer length must be a multiple of 12",
            ));
        }
        if sector_vertices.length() % PATH_SECTOR_VERTEX_FLOATS_U32 != 0 {
            return Err(JsValue::from_str(&format!(
                "path region arc sector buffer length must be a multiple of {}",
                PATH_SECTOR_VERTEX_FLOATS
            )));
        }
        Self::validate_js_path_sector_vertices(&sector_vertices)?;
        let region_count = (cover_vertices.length() / 12) as usize;
        if clear_vertices.length() / 12 != cover_vertices.length() / 12 {
            return Err(JsValue::from_str(
                "path region clear vertex count must match cover vertex count",
            ));
        }
        let wedge_offsets = Self::js_u32_array(&path_regions, "wedgeVertexOffsets")?.to_vec();
        let sector_offsets = Self::js_u32_array(&path_regions, "sectorVertexOffsets")?.to_vec();
        Self::validate_len(
            "path wedge offsets",
            0,
            wedge_offsets.len(),
            region_count + 1,
        )?;
        Self::validate_len(
            "path sector offsets",
            0,
            sector_offsets.len(),
            region_count + 1,
        )?;
        Self::validate_offsets(
            "path wedge offsets",
            0,
            &wedge_offsets,
            (wedge_vertices.length() / 2) as usize,
        )?;
        Self::validate_offsets(
            "path sector offsets",
            0,
            &sector_offsets,
            (sector_vertices.length() / PATH_SECTOR_VERTEX_FLOATS_U32) as usize,
        )?;
        Ok(PathRegions::new(
            Vec::new(),
            wedge_offsets,
            Vec::new(),
            sector_offsets,
            Vec::new(),
            Vec::new(),
        ))
    }

    fn populate_path_region_cache_from_payload(
        &self,
        buffer_cache: &mut BufferCache,
        sublayer: &JsValue,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<(), JsValue> {
        let path_regions = Self::js_property(sublayer, "pathRegions")?;
        Self::validate_path_sector_stride_marker(&path_regions)?;
        let wedge_vertices = Self::js_i32_array(&path_regions, "wedgeVertices")?;
        let sector_vertices = Self::js_i32_array(&path_regions, "sectorVertices")?;
        let cover_vertices = Self::js_i32_array(&path_regions, "coverVertices")?;
        let clear_vertices = Self::js_i32_array(&path_regions, "clearVertices")?;

        if wedge_vertices.length() > 0 {
            if wedge_vertices.length() % 2 != 0 {
                return Err(JsValue::from_str(
                    "path region wedge vertex buffer has an odd coordinate count",
                ));
            }
            let vao = self
                .gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path wedge VAO"))?;
            buffer_cache.path_wedge_vao = Some(vao);
            self.gl
                .bind_vertex_array(buffer_cache.path_wedge_vao.as_ref());
            let (buffer, lo_buffer) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &wedge_vertices,
                &self.programs.path_solid,
                "position_hi",
                "position_lo",
                2,
                0,
            )?;
            buffer_cache.path_wedge_vertex_count = Self::checked_u32_to_i32(
                "path region wedge vertex count",
                wedge_vertices.length() / 2,
            )?;
            buffer_cache.path_wedge_vertex_buffer = Some(buffer);
            buffer_cache.path_wedge_vertex_lo_buffer = lo_buffer;
            self.gl.bind_vertex_array(None);
        }

        if sector_vertices.length() > 0 {
            if sector_vertices.length() % PATH_SECTOR_VERTEX_FLOATS_U32 != 0 {
                return Err(JsValue::from_str(&format!(
                    "path region arc sector buffer length must be a multiple of {}",
                    PATH_SECTOR_VERTEX_FLOATS
                )));
            }
            Self::validate_js_path_sector_vertices(&sector_vertices)?;
            let vao = self
                .gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path sector VAO"))?;
            buffer_cache.path_sector_vao = Some(vao);
            self.gl
                .bind_vertex_array(buffer_cache.path_sector_vao.as_ref());
            let (buffer, lo_buffer) = self.create_path_sector_buffers(&sector_vertices, batch)?;
            buffer_cache.path_sector_vertex_count = Self::checked_u32_to_i32(
                "path region sector vertex count",
                sector_vertices.length() / PATH_SECTOR_VERTEX_FLOATS_U32,
            )?;
            buffer_cache.path_sector_vertex_buffer = Some(buffer);
            buffer_cache.path_sector_vertex_lo_buffer = lo_buffer;
            self.gl.bind_vertex_array(None);
        }

        if cover_vertices.length() > 0 {
            if cover_vertices.length() % 2 != 0 {
                return Err(JsValue::from_str(
                    "path region cover vertex buffer has an odd coordinate count",
                ));
            }
            let vao = self
                .gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path cover VAO"))?;
            buffer_cache.path_cover_vao = Some(vao);
            self.gl
                .bind_vertex_array(buffer_cache.path_cover_vao.as_ref());
            let (buffer, lo_buffer) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &cover_vertices,
                &self.programs.path_solid,
                "position_hi",
                "position_lo",
                2,
                0,
            )?;
            buffer_cache.path_cover_vertex_count = Self::checked_u32_to_i32(
                "path region cover vertex count",
                cover_vertices.length() / 2,
            )?;
            buffer_cache.path_cover_vertex_buffer = Some(buffer);
            buffer_cache.path_cover_vertex_lo_buffer = lo_buffer;
            self.gl.bind_vertex_array(None);
        }

        if clear_vertices.length() > 0 {
            if clear_vertices.length() % 2 != 0 {
                return Err(JsValue::from_str(
                    "path region clear vertex buffer has an odd coordinate count",
                ));
            }
            let vao = self
                .gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path clear VAO"))?;
            buffer_cache.path_clear_vao = Some(vao);
            self.gl
                .bind_vertex_array(buffer_cache.path_clear_vao.as_ref());
            let (buffer, lo_buffer) = Self::create_hi_lo_attrib_buffers_from_js_array(
                batch,
                &self.gl,
                &clear_vertices,
                &self.programs.path_solid,
                "position_hi",
                "position_lo",
                2,
                0,
            )?;
            buffer_cache.path_clear_vertex_count = Self::checked_u32_to_i32(
                "path region clear vertex count",
                clear_vertices.length() / 2,
            )?;
            buffer_cache.path_clear_vertex_buffer = Some(buffer);
            buffer_cache.path_clear_vertex_lo_buffer = lo_buffer;
            self.gl.bind_vertex_array(None);
        }

        Ok(())
    }

    fn split_i32_slice_hi_lo(data: &[i32]) -> (Vec<f32>, Option<Vec<f32>>) {
        let mut hi = Vec::with_capacity(data.len());
        let mut needs_lo = false;
        for &v in data {
            hi.push(v as f32);
            if v.saturating_abs() > EXACT_F32_NM_LIMIT {
                needs_lo = true;
            }
        }
        if !needs_lo {
            return (hi, None);
        }
        let mut lo = Vec::with_capacity(data.len());
        for (&v, &h) in data.iter().zip(&hi) {
            lo.push((v as i64 - h as i64) as f32);
        }
        (hi, Some(lo))
    }

    fn split_path_sector_hi_lo(data: &[i32]) -> (Vec<f32>, Option<Vec<f32>>) {
        let vertex_count = data.len() / PATH_SECTOR_VERTEX_FLOATS;
        let mut hi = Vec::with_capacity(data.len());
        let mut needs_lo = false;
        for chunk in data.chunks_exact(PATH_SECTOR_VERTEX_FLOATS) {
            hi.push(chunk[0] as f32);
            hi.push(chunk[1] as f32);
            hi.push(chunk[2] as f32);
            hi.push(chunk[3] as f32);
            hi.push(chunk[4] as f32);
            if chunk[0].saturating_abs() > EXACT_F32_NM_LIMIT
                || chunk[1].saturating_abs() > EXACT_F32_NM_LIMIT
                || chunk[2].saturating_abs() > EXACT_F32_NM_LIMIT
                || chunk[3].saturating_abs() > EXACT_F32_NM_LIMIT
            {
                needs_lo = true;
            }
        }
        if !needs_lo {
            return (hi, None);
        }
        let mut lo = Vec::with_capacity(vertex_count * 4);
        for (chunk, hi_chunk) in data
            .chunks_exact(PATH_SECTOR_VERTEX_FLOATS)
            .zip(hi.chunks_exact(PATH_SECTOR_VERTEX_FLOATS))
        {
            lo.push((chunk[0] as i64 - hi_chunk[0] as i64) as f32);
            lo.push((chunk[1] as i64 - hi_chunk[1] as i64) as f32);
            lo.push((chunk[2] as i64 - hi_chunk[2] as i64) as f32);
            lo.push((chunk[3] as i64 - hi_chunk[3] as i64) as f32);
        }
        (hi, Some(lo))
    }

    fn i32_slice_to_f32(data: &[i32]) -> Vec<f32> {
        data.iter().map(|&v| v as f32).collect()
    }

    fn set_eye_uniforms(gl: &WebGl2RenderingContext, program: &ShaderProgram, eye_nm: [i32; 2]) {
        let (eye_hi, eye_lo) = eye_nm_to_hi_lo(eye_nm);
        if let Some(loc) = program.uniforms.get("u_eye_hi") {
            gl.uniform2f(Some(loc), eye_hi[0], eye_hi[1]);
        }
        if let Some(loc) = program.uniforms.get("u_eye_lo") {
            gl.uniform2f(Some(loc), eye_lo[0], eye_lo[1]);
        }
    }

    fn bind_constant_zero_lo(
        gl: &WebGl2RenderingContext,
        program: &ShaderProgram,
        attr_name: &str,
        components: i32,
    ) -> Result<(), JsValue> {
        if components == 2 {
            Self::use_constant_vertex_attrib_2f(gl, program, attr_name, 0.0, 0.0)
        } else {
            Self::use_constant_vertex_attrib_1f(gl, program, attr_name, 0.0)
        }
    }

    fn create_path_sector_buffers(
        &self,
        data: &Int32Array,
        batch: &mut BufferUploadBatch<'_>,
    ) -> Result<(WebGlBuffer, Option<WebGlBuffer>), JsValue> {
        let raw = data.to_vec();
        let (hi, lo) = Self::split_path_sector_hi_lo(&raw);
        let hi_buffer = self
            .gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("Failed to create path sector buffer"))?;
        self.gl.bind_buffer(ARRAY_BUFFER, Some(&hi_buffer));
        let hi_result = (|| {
            batch.upload_f32_slice(&hi)?;
            let stride = (PATH_SECTOR_VERTEX_FLOATS * 4) as i32;
            self.enable_path_sector_attribute("position_hi", 2, stride, 0)?;
            self.enable_path_sector_attribute("center_hi", 2, stride, 2 * 4)?;
            self.enable_path_sector_attribute("radius", 1, stride, 4 * 4)?;
            Ok(())
        })();
        if let Err(error) = hi_result {
            self.gl.delete_buffer(Some(&hi_buffer));
            return Err(error);
        }

        let lo_buffer = if let Some(lo_data) = lo {
            let buffer = match self.gl.create_buffer() {
                Some(b) => b,
                None => {
                    self.gl.delete_buffer(Some(&hi_buffer));
                    return Err(JsValue::from_str("Failed to create path sector lo buffer"));
                }
            };
            self.gl.bind_buffer(ARRAY_BUFFER, Some(&buffer));
            let lo_result = (|| {
                batch.upload_f32_slice(&lo_data)?;
                let stride = 4 * 4;
                self.enable_path_sector_attribute("position_lo", 2, stride, 0)?;
                self.enable_path_sector_attribute("center_lo", 2, stride, 2 * 4)?;
                Ok(())
            })();
            if let Err(error) = lo_result {
                self.gl.delete_buffer(Some(&buffer));
                self.gl.delete_buffer(Some(&hi_buffer));
                return Err(error);
            }
            Some(buffer)
        } else {
            Self::use_constant_vertex_attrib_2f(
                &self.gl,
                &self.programs.path_sector,
                "position_lo",
                0.0,
                0.0,
            )?;
            Self::use_constant_vertex_attrib_2f(
                &self.gl,
                &self.programs.path_sector,
                "center_lo",
                0.0,
                0.0,
            )?;
            None
        };
        Ok((hi_buffer, lo_buffer))
    }

    fn enable_path_sector_attribute(
        &self,
        attr_name: &str,
        components: i32,
        stride: i32,
        offset: i32,
    ) -> Result<(), JsValue> {
        let loc = Self::shader_attribute(&self.programs.path_sector, attr_name)?;
        self.gl.enable_vertex_attrib_array(loc);
        self.gl
            .vertex_attrib_pointer_with_i32(loc, components, FLOAT, false, stride, offset);
        self.gl.vertex_attrib_divisor(loc, 0);
        Ok(())
    }

    fn create_attrib_buffer_from_js_array(
        batch: &mut BufferUploadBatch<'_>,
        gl: &WebGl2RenderingContext,
        data: &Float32Array,
        program: &ShaderProgram,
        attr_name: &str,
        components: i32,
        divisor: u32,
    ) -> Result<WebGlBuffer, JsValue> {
        let buffer = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("Failed to create buffer"))?;
        gl.bind_buffer(ARRAY_BUFFER, Some(&buffer));
        if let Err(error) = batch.upload(data) {
            gl.delete_buffer(Some(&buffer));
            return Err(error);
        }
        let loc = match Self::shader_attribute(program, attr_name) {
            Ok(loc) => loc,
            Err(error) => {
                gl.delete_buffer(Some(&buffer));
                return Err(error);
            }
        };
        gl.enable_vertex_attrib_array(loc);
        gl.vertex_attrib_pointer_with_i32(loc, components, FLOAT, false, 0, 0);
        gl.vertex_attrib_divisor(loc, divisor);
        Ok(buffer)
    }

    fn create_f32_attrib_buffer_from_batch_slice(
        batch: &mut BufferUploadBatch<'_>,
        gl: &WebGl2RenderingContext,
        data: &[f32],
        program: &ShaderProgram,
        attr_name: &str,
        components: i32,
        divisor: u32,
    ) -> Result<WebGlBuffer, JsValue> {
        let buffer = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("Failed to create buffer"))?;
        gl.bind_buffer(ARRAY_BUFFER, Some(&buffer));
        if let Err(error) = batch.upload_f32_slice(data) {
            gl.delete_buffer(Some(&buffer));
            return Err(error);
        }
        let loc = match Self::shader_attribute(program, attr_name) {
            Ok(loc) => loc,
            Err(error) => {
                gl.delete_buffer(Some(&buffer));
                return Err(error);
            }
        };
        gl.enable_vertex_attrib_array(loc);
        gl.vertex_attrib_pointer_with_i32(loc, components, FLOAT, false, 0, 0);
        gl.vertex_attrib_divisor(loc, divisor);
        Ok(buffer)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_hi_lo_attrib_buffers_from_js_array(
        batch: &mut BufferUploadBatch<'_>,
        gl: &WebGl2RenderingContext,
        data: &Int32Array,
        program: &ShaderProgram,
        hi_attr: &str,
        lo_attr: &str,
        components: i32,
        divisor: u32,
    ) -> Result<(WebGlBuffer, Option<WebGlBuffer>), JsValue> {
        let raw = data.to_vec();
        let (hi, lo) = Self::split_i32_slice_hi_lo(&raw);
        let hi_buffer = Self::create_f32_attrib_buffer_from_batch_slice(
            batch, gl, &hi, program, hi_attr, components, divisor,
        )?;
        let lo_buffer = if let Some(lo_data) = lo {
            match Self::create_f32_attrib_buffer_from_batch_slice(
                batch, gl, &lo_data, program, lo_attr, components, divisor,
            ) {
                Ok(buf) => Some(buf),
                Err(error) => {
                    gl.delete_buffer(Some(&hi_buffer));
                    return Err(error);
                }
            }
        } else {
            if let Err(error) = Self::bind_constant_zero_lo(gl, program, lo_attr, components) {
                gl.delete_buffer(Some(&hi_buffer));
                return Err(error);
            }
            None
        };
        Ok((hi_buffer, lo_buffer))
    }

    fn create_dim_f32_buffer_from_js_array(
        batch: &mut BufferUploadBatch<'_>,
        gl: &WebGl2RenderingContext,
        data: &Int32Array,
        program: &ShaderProgram,
        attr_name: &str,
        components: i32,
        divisor: u32,
    ) -> Result<WebGlBuffer, JsValue> {
        let raw = data.to_vec();
        let f32_data = Self::i32_slice_to_f32(&raw);
        Self::create_f32_attrib_buffer_from_batch_slice(
            batch, gl, &f32_data, program, attr_name, components, divisor,
        )
    }

    fn bind_quad_position(&self, program: &ShaderProgram) -> Result<(), JsValue> {
        self.gl.bind_buffer(ARRAY_BUFFER, Some(&self.quad_buffer));
        let position_loc = Self::shader_attribute(program, "position")?;
        self.gl.enable_vertex_attrib_array(position_loc);
        self.gl
            .vertex_attrib_pointer_with_i32(position_loc, 2, FLOAT, false, 0, 0);
        self.gl.vertex_attrib_divisor(position_loc, 0);
        Ok(())
    }

    fn checked_usize_to_i32(label: &str, value: usize) -> Result<i32, JsValue> {
        i32::try_from(value)
            .map_err(|_| JsValue::from_str(&format!("{label} exceeds WebGL draw limits")))
    }

    fn checked_u32_to_i32(label: &str, value: u32) -> Result<i32, JsValue> {
        i32::try_from(value)
            .map_err(|_| JsValue::from_str(&format!("{label} exceeds WebGL draw limits")))
    }

    fn checked_u32_to_usize(label: &str, value: u32) -> Result<usize, JsValue> {
        usize::try_from(value)
            .map_err(|_| JsValue::from_str(&format!("{label} exceeds platform limits")))
    }

    fn reserved_vec<T>(label: &str, capacity: usize) -> Result<Vec<T>, JsValue> {
        let mut values = Vec::new();
        values
            .try_reserve(capacity)
            .map_err(|_| JsValue::from_str(&format!("Unable to reserve memory for {label}")))?;
        Ok(values)
    }

    fn checked_path_region_quad_start(region_idx: usize) -> Result<i32, JsValue> {
        let start = region_idx.checked_mul(6).ok_or_else(|| {
            JsValue::from_str("path region cover vertex start overflows WebGL draw limits")
        })?;
        Self::checked_usize_to_i32("path region cover vertex start", start)
    }

    fn validate_triangle_vertex_len(label: &str, length: u32) -> Result<i32, JsValue> {
        if !length.is_multiple_of(2) {
            return Err(JsValue::from_str(&format!(
                "{} buffer has an odd number of coordinates",
                label
            )));
        }
        let vertex_count = length / 2;
        if !vertex_count.is_multiple_of(3) {
            return Err(JsValue::from_str(&format!(
                "{} count is not divisible by 3",
                label
            )));
        }
        if vertex_count > i32::MAX as u32 {
            return Err(JsValue::from_str(&format!(
                "{} count exceeds WebGL draw limits",
                label
            )));
        }
        Self::checked_u32_to_i32(label, vertex_count)
    }

    fn validate_triangle_vertex_array(label: &str, values: &Float32Array) -> Result<i32, JsValue> {
        Self::validate_triangle_vertex_len(label, values.length())
    }

    fn set_view_feature_uniforms(
        &self,
        program: &ShaderProgram,
        transform: &[f32; 9],
        viewport_width: u32,
        viewport_height: u32,
        inner_outline_pixels: f32,
        inner_outline_world: f32,
    ) {
        // Only the anti-aliased edges read the view scale, so it is computed
        // here once per draw instead of per vertex, and not at all when the
        // pass is point-sampled.
        if self.mask_pass_analytic_edges {
            if let Some(loc) = program.uniforms.get("pixels_per_world") {
                self.gl.uniform1f(
                    Some(loc),
                    weakest_pixels_per_world(transform, viewport_width, viewport_height),
                );
            }
        }
        if let Some(loc) = program.uniforms.get("viewport_size") {
            self.gl.uniform2f(
                Some(loc),
                viewport_width.max(1) as f32,
                viewport_height.max(1) as f32,
            );
        }
        if let Some(loc) = program.uniforms.get("minimum_feature_pixels") {
            self.gl.uniform1f(Some(loc), self.minimum_feature_pixels);
        }
        if let Some(loc) = program.uniforms.get("anti_aliasing") {
            self.gl.uniform1f(
                Some(loc),
                if self.mask_pass_analytic_edges {
                    1.0
                } else {
                    0.0
                },
            );
        }
        if let Some(loc) = program.uniforms.get("inner_outline_pixels") {
            self.gl.uniform1f(Some(loc), inner_outline_pixels);
        }
        if let Some(loc) = program.uniforms.get("inner_outline_world") {
            self.gl.uniform1f(Some(loc), inner_outline_world);
        }
    }

    fn validate_instance_len(label: &str, length: u32) -> Result<i32, JsValue> {
        if length > i32::MAX as u32 {
            return Err(JsValue::from_str(&format!(
                "{} count exceeds WebGL draw limits",
                label
            )));
        }
        Self::checked_u32_to_i32(label, length)
    }

    fn validate_js_len(label: &str, actual: u32, expected: u32) -> Result<(), JsValue> {
        if actual != expected {
            return Err(JsValue::from_str(&format!(
                "{} length mismatch: expected {}, got {}",
                label, expected, actual
            )));
        }
        Ok(())
    }

    fn js_property(value: &JsValue, key: &str) -> Result<JsValue, JsValue> {
        let property = Reflect::get(value, &JsValue::from_str(key))
            .map_err(|_| JsValue::from_str(&format!("Missing render payload field `{key}`")))?;
        if property.is_undefined() || property.is_null() {
            return Err(JsValue::from_str(&format!(
                "Missing render payload field `{key}`"
            )));
        }
        Ok(property)
    }

    fn js_f32_array(value: &JsValue, key: &str) -> Result<Float32Array, JsValue> {
        Self::js_property(value, key)?
            .dyn_into::<Float32Array>()
            .map_err(|_| {
                JsValue::from_str(&format!(
                    "Render payload field `{key}` must be a Float32Array"
                ))
            })
    }

    fn js_u32_array(value: &JsValue, key: &str) -> Result<Uint32Array, JsValue> {
        Self::js_property(value, key)?
            .dyn_into::<Uint32Array>()
            .map_err(|_| {
                JsValue::from_str(&format!(
                    "Render payload field `{key}` must be a Uint32Array"
                ))
            })
    }

    fn js_i32_array(value: &JsValue, key: &str) -> Result<Int32Array, JsValue> {
        Self::js_property(value, key)?
            .dyn_into::<Int32Array>()
            .map_err(|_| {
                JsValue::from_str(&format!(
                    "Render payload field `{key}` must be an Int32Array"
                ))
            })
    }

    fn js_f32_property(value: &JsValue, key: &str) -> Result<f32, JsValue> {
        let number = Self::js_property(value, key)?.as_f64().ok_or_else(|| {
            JsValue::from_str(&format!("Render payload field `{key}` is not numeric"))
        })?;
        Ok(number as f32)
    }

    fn js_usize_property(value: &JsValue, key: &str) -> Result<usize, JsValue> {
        let number = Self::js_property(value, key)?.as_f64().ok_or_else(|| {
            JsValue::from_str(&format!("Render payload field `{key}` is not numeric"))
        })?;
        if !number.is_finite() || number < 0.0 || number.fract() != 0.0 {
            return Err(JsValue::from_str(&format!(
                "Render payload field `{key}` must be a non-negative integer"
            )));
        }
        Ok(number as usize)
    }

    fn js_bool_property(value: &JsValue, key: &str) -> bool {
        Self::js_property(value, key)
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    fn validate_gerber_data_layers(gerber_data: &[GerberData]) -> Result<(), JsValue> {
        if gerber_data.is_empty() {
            return Err(JsValue::from_str("Layer does not contain any sublayers"));
        }

        for (sublayer_idx, data) in gerber_data.iter().enumerate() {
            Self::validate_gerber_data(data, sublayer_idx)?;
        }

        Ok(())
    }

    fn validate_gerber_data(data: &GerberData, sublayer_idx: usize) -> Result<(), JsValue> {
        Self::validate_triangle_data(&data.triangles, sublayer_idx)?;
        Self::validate_triangle_template_data(&data.triangle_templates, sublayer_idx)?;
        Self::validate_line_data(&data.lines, sublayer_idx)?;
        Self::validate_circle_data(&data.circles, sublayer_idx)?;
        Self::validate_arc_data(&data.arcs, sublayer_idx)?;
        Self::validate_thermal_data(&data.thermals, sublayer_idx)?;
        Self::validate_path_region_data(&data.path_regions, sublayer_idx)?;
        Self::validate_finite_value("boundary.min_x", data.boundary.min_x)?;
        Self::validate_finite_value("boundary.max_x", data.boundary.max_x)?;
        Self::validate_finite_value("boundary.min_y", data.boundary.min_y)?;
        Self::validate_finite_value("boundary.max_y", data.boundary.max_y)?;
        Ok(())
    }

    fn validate_non_negative_i32_slice(label: &str, values: &[i32]) -> Result<(), JsValue> {
        if values.iter().any(|&value| value < 0) {
            return Err(JsValue::from_str(&format!(
                "Invalid Gerber layer geometry: {label} contains negative values"
            )));
        }
        Ok(())
    }

    fn validate_triangle_data(triangles: &Triangles, sublayer_idx: usize) -> Result<(), JsValue> {
        if !triangles.vertices_nm.len().is_multiple_of(2) {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} triangle vertex buffer has an odd number of coordinates",
                sublayer_idx
            )));
        }
        let vertex_count = triangles.vertices_nm.len() / 2;
        if !vertex_count.is_multiple_of(3) {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} triangle vertex count is not divisible by 3",
                sublayer_idx
            )));
        }

        if !triangles.hole_x_nm.is_empty()
            || !triangles.hole_y_nm.is_empty()
            || !triangles.hole_radius_nm.is_empty()
        {
            Self::validate_len(
                "triangle hole_x",
                sublayer_idx,
                triangles.hole_x_nm.len(),
                vertex_count,
            )?;
            Self::validate_len(
                "triangle hole_y",
                sublayer_idx,
                triangles.hole_y_nm.len(),
                vertex_count,
            )?;
            Self::validate_len(
                "triangle hole_radius",
                sublayer_idx,
                triangles.hole_radius_nm.len(),
                vertex_count,
            )?;
            Self::validate_non_negative_i32_slice(
                "triangle hole_radius",
                &triangles.hole_radius_nm,
            )?;
        }

        if vertex_count > i32::MAX as usize {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} triangle vertex count exceeds WebGL draw limits",
                sublayer_idx
            )));
        }

        Ok(())
    }

    fn validate_triangle_template_data(
        templates: &[TriangleTemplateInstances],
        sublayer_idx: usize,
    ) -> Result<(), JsValue> {
        for (template_idx, template) in templates.iter().enumerate() {
            if !template.vertices.len().is_multiple_of(2) {
                return Err(JsValue::from_str(&format!(
                    "Sublayer {} triangle template {} vertex buffer has an odd number of coordinates",
                    sublayer_idx, template_idx
                )));
            }
            let vertex_count = template.vertices.len() / 2;
            if !vertex_count.is_multiple_of(3) {
                return Err(JsValue::from_str(&format!(
                    "Sublayer {} triangle template {} vertex count is not divisible by 3",
                    sublayer_idx, template_idx
                )));
            }
            let instance_count = template.instance_x_nm.len();
            Self::validate_instance_count("triangle template", sublayer_idx, instance_count)?;
            Self::validate_len(
                "triangle template instance_y",
                sublayer_idx,
                template.instance_y_nm.len(),
                instance_count,
            )?;
            Self::validate_finite_slice("triangle template vertices", &template.vertices)?;

            if vertex_count > i32::MAX as usize {
                return Err(JsValue::from_str(&format!(
                    "Sublayer {} triangle template {} vertex count exceeds WebGL draw limits",
                    sublayer_idx, template_idx
                )));
            }
        }

        Ok(())
    }

    fn validate_line_data(lines: &Lines, sublayer_idx: usize) -> Result<(), JsValue> {
        let count = lines.start_x_nm.len();
        Self::validate_instance_count("line", sublayer_idx, count)?;
        Self::validate_len("line start_y", sublayer_idx, lines.start_y_nm.len(), count)?;
        Self::validate_len("line end_x", sublayer_idx, lines.end_x_nm.len(), count)?;
        Self::validate_len("line end_y", sublayer_idx, lines.end_y_nm.len(), count)?;
        Self::validate_len("line width", sublayer_idx, lines.width_nm.len(), count)?;
        Self::validate_non_negative_i32_slice("line width", &lines.width_nm)?;
        Ok(())
    }

    fn validate_circle_data(circles: &Circles, sublayer_idx: usize) -> Result<(), JsValue> {
        let count = circles.x_nm.len();
        Self::validate_instance_count("circle", sublayer_idx, count)?;
        Self::validate_len("circle y", sublayer_idx, circles.y_nm.len(), count)?;
        Self::validate_len(
            "circle radius",
            sublayer_idx,
            circles.radius_nm.len(),
            count,
        )?;
        Self::validate_non_negative_i32_slice("circle radius", &circles.radius_nm)?;
        if !circles.hole_x_nm.is_empty()
            || !circles.hole_y_nm.is_empty()
            || !circles.hole_radius_nm.is_empty()
        {
            Self::validate_len(
                "circle hole_x",
                sublayer_idx,
                circles.hole_x_nm.len(),
                count,
            )?;
            Self::validate_len(
                "circle hole_y",
                sublayer_idx,
                circles.hole_y_nm.len(),
                count,
            )?;
            Self::validate_len(
                "circle hole_radius",
                sublayer_idx,
                circles.hole_radius_nm.len(),
                count,
            )?;
            Self::validate_non_negative_i32_slice("circle hole_radius", &circles.hole_radius_nm)?;
        }
        Ok(())
    }

    fn validate_arc_data(arcs: &Arcs, sublayer_idx: usize) -> Result<(), JsValue> {
        let count = arcs.x_nm.len();
        Self::validate_instance_count("arc", sublayer_idx, count)?;
        Self::validate_len("arc y", sublayer_idx, arcs.y_nm.len(), count)?;
        Self::validate_len("arc radius", sublayer_idx, arcs.radius_nm.len(), count)?;
        Self::validate_len(
            "arc start_angle",
            sublayer_idx,
            arcs.start_angle.len(),
            count,
        )?;
        Self::validate_len(
            "arc sweep_angle",
            sublayer_idx,
            arcs.sweep_angle.len(),
            count,
        )?;
        Self::validate_len(
            "arc thickness",
            sublayer_idx,
            arcs.thickness_nm.len(),
            count,
        )?;
        Self::validate_non_negative_i32_slice("arc radius", &arcs.radius_nm)?;
        Self::validate_finite_slice("arc start_angle", &arcs.start_angle)?;
        Self::validate_finite_slice("arc sweep_angle", &arcs.sweep_angle)?;
        Self::validate_non_negative_i32_slice("arc thickness", &arcs.thickness_nm)?;
        Ok(())
    }

    fn validate_thermal_data(thermals: &Thermals, sublayer_idx: usize) -> Result<(), JsValue> {
        let count = thermals.x_nm.len();
        Self::validate_instance_count("thermal", sublayer_idx, count)?;
        Self::validate_len("thermal y", sublayer_idx, thermals.y_nm.len(), count)?;
        Self::validate_len(
            "thermal outer_diameter",
            sublayer_idx,
            thermals.outer_diameter_nm.len(),
            count,
        )?;
        Self::validate_len(
            "thermal inner_diameter",
            sublayer_idx,
            thermals.inner_diameter_nm.len(),
            count,
        )?;
        Self::validate_len(
            "thermal gap_thickness",
            sublayer_idx,
            thermals.gap_thickness_nm.len(),
            count,
        )?;
        Self::validate_len(
            "thermal rotation",
            sublayer_idx,
            thermals.rotation.len(),
            count,
        )?;
        Self::validate_non_negative_i32_slice(
            "thermal outer_diameter",
            &thermals.outer_diameter_nm,
        )?;
        Self::validate_non_negative_i32_slice(
            "thermal inner_diameter",
            &thermals.inner_diameter_nm,
        )?;
        Self::validate_non_negative_i32_slice("thermal gap_thickness", &thermals.gap_thickness_nm)?;
        Self::validate_finite_slice("thermal rotation", &thermals.rotation)?;
        Ok(())
    }

    fn validate_path_region_data(
        path_regions: &PathRegions,
        sublayer_idx: usize,
    ) -> Result<(), JsValue> {
        if !path_regions.wedge_vertices_nm.len().is_multiple_of(2) {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} path wedge vertex buffer has an odd number of coordinates",
                sublayer_idx
            )));
        }
        let wedge_vertex_count = path_regions.wedge_vertices_nm.len() / 2;
        if !wedge_vertex_count.is_multiple_of(3) {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} path wedge vertex count is not divisible by 3",
                sublayer_idx
            )));
        }
        Self::checked_usize_to_i32(
            &format!("Sublayer {} path wedge vertex count", sublayer_idx),
            wedge_vertex_count,
        )?;
        let sector_vertex_count =
            Self::validate_path_sector_vertices_invariant(path_regions, sublayer_idx)
                .map_err(|message| JsValue::from_str(&message))?;
        Self::checked_usize_to_i32(
            &format!("Sublayer {} path sector vertex count", sublayer_idx),
            sector_vertex_count,
        )?;
        if !path_regions.cover_vertices_nm.len().is_multiple_of(12) {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} path cover vertex buffer length is not divisible by 12",
                sublayer_idx
            )));
        }
        Self::checked_usize_to_i32(
            &format!("Sublayer {} path cover vertex count", sublayer_idx),
            path_regions.cover_vertices_nm.len() / 2,
        )?;
        if !path_regions.clear_vertices_nm.len().is_multiple_of(12) {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} path clear vertex buffer length is not divisible by 12",
                sublayer_idx
            )));
        }
        Self::checked_usize_to_i32(
            &format!("Sublayer {} path clear vertex count", sublayer_idx),
            path_regions.clear_vertices_nm.len() / 2,
        )?;

        let region_count = path_regions.region_count();
        Self::checked_path_region_quad_start(region_count)?;
        let region_offset_count = region_count
            .checked_add(1)
            .ok_or_else(|| JsValue::from_str("path region offset count exceeds platform limits"))?;
        let cover_region_count = path_regions.cover_vertices_nm.len() / 12;
        if cover_region_count != 0 && cover_region_count != region_count {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} path cover region count does not match path offsets",
                sublayer_idx
            )));
        }
        let clear_region_count = path_regions.clear_vertices_nm.len() / 12;
        if clear_region_count != 0 && clear_region_count != region_count {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} path clear region count does not match path offsets",
                sublayer_idx
            )));
        }
        Self::validate_len(
            "path wedge offsets",
            sublayer_idx,
            path_regions.wedge_vertex_offsets.len(),
            region_offset_count,
        )?;
        Self::validate_len(
            "path sector offsets",
            sublayer_idx,
            path_regions.sector_vertex_offsets.len(),
            region_offset_count,
        )?;
        Self::validate_offsets(
            "path wedge offsets",
            sublayer_idx,
            &path_regions.wedge_vertex_offsets,
            wedge_vertex_count,
        )?;
        Self::validate_offsets(
            "path sector offsets",
            sublayer_idx,
            &path_regions.sector_vertex_offsets,
            sector_vertex_count,
        )?;

        Ok(())
    }

    fn validate_path_sector_vertices_invariant(
        path_regions: &PathRegions,
        sublayer_idx: usize,
    ) -> Result<usize, String> {
        if !path_regions
            .sector_vertices_nm
            .len()
            .is_multiple_of(PATH_SECTOR_VERTEX_FLOATS)
        {
            return Err(format!(
                "Sublayer {} path sector vertex buffer length is not divisible by {}",
                sublayer_idx, PATH_SECTOR_VERTEX_FLOATS
            ));
        }
        for vertex in path_regions
            .sector_vertices_nm
            .chunks_exact(PATH_SECTOR_VERTEX_FLOATS)
        {
            if vertex[4] < 0 {
                return Err(format!(
                    "Sublayer {} path sector radius contains a negative value",
                    sublayer_idx
                ));
            }
        }
        Ok(path_regions.sector_vertices_nm.len() / PATH_SECTOR_VERTEX_FLOATS)
    }

    fn validate_offsets(
        label: &str,
        sublayer_idx: usize,
        offsets: &[u32],
        vertex_count: usize,
    ) -> Result<(), JsValue> {
        Self::validate_offsets_invariant(label, sublayer_idx, offsets, vertex_count)
            .map_err(|message| JsValue::from_str(&message))
    }

    fn validate_offsets_invariant(
        label: &str,
        sublayer_idx: usize,
        offsets: &[u32],
        vertex_count: usize,
    ) -> Result<(), String> {
        if offsets.first().copied() != Some(0) {
            return Err(format!(
                "Sublayer {} {} must start at 0",
                sublayer_idx, label
            ));
        }
        let mut previous = 0;
        for &offset in offsets {
            let offset = offset as usize;
            if offset < previous || offset > vertex_count {
                return Err(format!(
                    "Sublayer {} {} are not monotonically within the vertex buffer",
                    sublayer_idx, label
                ));
            }
            previous = offset;
        }
        if previous != vertex_count {
            return Err(format!(
                "Sublayer {} {} must end at the vertex buffer length",
                sublayer_idx, label
            ));
        }
        Ok(())
    }

    fn validate_len(
        label: &str,
        sublayer_idx: usize,
        actual: usize,
        expected: usize,
    ) -> Result<(), JsValue> {
        if actual != expected {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} {} length mismatch: expected {}, got {}",
                sublayer_idx, label, expected, actual
            )));
        }
        Ok(())
    }

    fn validate_instance_count(
        label: &str,
        sublayer_idx: usize,
        count: usize,
    ) -> Result<(), JsValue> {
        if count > i32::MAX as usize {
            return Err(JsValue::from_str(&format!(
                "Sublayer {} {} instance count exceeds WebGL draw limits",
                sublayer_idx, label
            )));
        }
        Ok(())
    }

    fn validate_finite_slice(label: &str, values: &[f32]) -> Result<(), JsValue> {
        for &value in values {
            Self::validate_finite_value(label, value)?;
        }
        Ok(())
    }

    fn validate_finite_value(label: &str, value: f32) -> Result<(), JsValue> {
        if !value.is_finite() {
            return Err(JsValue::from_str(&format!("{} is not finite", label)));
        }
        Ok(())
    }

    fn validate_finite_f64(label: &str, value: f64) -> Result<(), JsValue> {
        if !value.is_finite() {
            return Err(JsValue::from_str(&format!("{} is not finite", label)));
        }
        Ok(())
    }

    fn validate_path_sector_stride_marker(path_regions: &JsValue) -> Result<(), JsValue> {
        let stride = Self::js_usize_property(path_regions, "sectorVertexStride")?;
        if stride != PATH_SECTOR_VERTEX_FLOATS {
            return Err(JsValue::from_str(
                "Render payload path sector vertex stride is unsupported",
            ));
        }
        Ok(())
    }

    fn validate_js_path_sector_vertices(values: &Int32Array) -> Result<(), JsValue> {
        for index in (4..values.length()).step_by(PATH_SECTOR_VERTEX_FLOATS) {
            if values.get_index(index) < 0 {
                return Err(JsValue::from_str(
                    "path region arc sector radius contains a negative value",
                ));
            }
        }
        Ok(())
    }

    /// Remove a layer by index
    pub fn remove_layer(&mut self, layer_id: usize) -> Result<(), JsValue> {
        if layer_id >= self.layers.len()
            || (self.layers[layer_id].is_none()
                && self.composites.get(layer_id).is_none_or(Option::is_none))
            || self.internal_layer_ids.contains(&layer_id)
        {
            return Err(JsValue::from_str(&format!(
                "Invalid layer_id: {}",
                layer_id
            )));
        }

        if self.composites.get(layer_id).is_some_and(Option::is_some) {
            self.remove_composite_layer(layer_id);
            return Ok(());
        }

        // Renderer-level safety mirrors the Viewer cascade rule. Public APIs
        // normally dispose the whole frame, while the Viewer confirms first.
        let is_dependent = |composite: &CompositeLayerMetadata| {
            composite
                .sources
                .iter()
                .any(|source| source.layer_id() == layer_id)
                || composite.outline_cache_key.references_layer(layer_id)
        };
        let dependent_count = self
            .composites
            .iter()
            .flatten()
            .filter(|composite| is_dependent(composite))
            .count();
        let mut dependent_ids =
            Self::reserved_vec("dependent composite layer IDs", dependent_count)?;
        for (id, composite) in self.composites.iter().enumerate() {
            if composite.as_ref().is_some_and(&is_dependent) {
                dependent_ids.push(id);
            }
        }
        for dependent_id in dependent_ids {
            self.remove_composite_layer(dependent_id);
        }

        // Remove layer metadata (which will drop cached WebGL resources)
        if let Some(layer) = self.layers[layer_id].take() {
            Self::delete_layer_gpu_resources(&self.gl, layer);
        }

        self.layer_count -= 1;
        Ok(())
    }

    fn remove_composite_layer(&mut self, layer_id: usize) {
        let Some(mut composite) = self.composites.get_mut(layer_id).and_then(Option::take) else {
            return;
        };
        Self::delete_composite_gpu_resources(&self.gl, &mut composite);
        self.release_outline_mask_reference(&composite.outline_cache_key);
        self.layer_count = self.layer_count.saturating_sub(1);
        self.composite_errors.remove(&layer_id);
        if self.selection_composite_id == Some(layer_id) {
            self.selection_composite_id = None;
        }
        if self
            .composite_area_scan
            .as_ref()
            .is_some_and(|scan| scan.composite_id == layer_id)
        {
            self.composite_area_scan = None;
        }
        if self
            .membership_scratch_owner
            .as_ref()
            .is_some_and(|(owner_id, _)| *owner_id == layer_id)
        {
            self.membership_scratch_owner = None;
        }
    }

    fn release_outline_mask_reference(&mut self, key: &OutlineMaskCacheKey) {
        let remove_layer_id = match self.outline_mask_cache.get_mut(key) {
            Some(entry) if entry.references > 1 => {
                entry.references -= 1;
                None
            }
            Some(entry) => Some(entry.layer_id),
            None => None,
        };
        let Some(layer_id) = remove_layer_id else {
            return;
        };
        self.outline_mask_cache.remove(key);
        self.internal_layer_ids.remove(&layer_id);
        if let Some(layer) = self.layers.get_mut(layer_id).and_then(Option::take) {
            Self::delete_layer_gpu_resources(&self.gl, layer);
            self.layer_count = self.layer_count.saturating_sub(1);
        }
    }

    /// Clear all layers and clean up WebGL resources
    pub fn clear_all(&mut self) {
        for mut composite in self.composites.drain(..).flatten() {
            Self::delete_composite_gpu_resources(&self.gl, &mut composite);
        }
        // Delete all cached resources for each layer
        for layer in self.layers.drain(..).flatten() {
            Self::delete_layer_gpu_resources(&self.gl, layer);
        }
        if let Some(scratch) = self.membership_scratch.take() {
            Self::delete_fbo(&self.gl, scratch);
        }
        self.release_msaa_target();
        self.msaa_failed_size = None;
        self.membership_scratch_owner = None;
        self.active_composite_scratch = HashSet::new();
        self.render_scratch_growth_count = 0;
        self.internal_layer_ids.clear();
        self.outline_mask_cache.clear();
        self.composite_errors.clear();
        self.selection_composite_id = None;
        self.composite_area_scan = None;
        self.layer_count = 0;
    }

    fn create_buffer_caches(count: usize) -> Result<Vec<BufferCache>, JsValue> {
        let mut caches = Self::reserved_vec("buffer caches", count)?;
        caches.resize_with(count, BufferCache::default);
        Ok(caches)
    }

    fn reserve_generation_snapshot(
        generations: &mut Vec<u64>,
        source_count: usize,
    ) -> Result<(), JsValue> {
        if generations.capacity() < source_count {
            generations
                .try_reserve_exact(source_count.saturating_sub(generations.len()))
                .map_err(|_| {
                    JsValue::from_str("Unable to reserve composite generation snapshot")
                })?;
        }
        Ok(())
    }

    fn mark_all_layers_dirty(&mut self) {
        // Dropping every cached mask is what a multisampling fallback asks
        // for, so a pending fallback is satisfied here whichever caller
        // (a batch, an option change) runs the invalidation. With no cached
        // masks there is no mode for the next batch to keep.
        self.msaa_fell_back = false;
        self.batch_multisampled = false;
        self.composite_errors.clear();
        for layer in self.layers.iter_mut().flatten() {
            layer.fbo_dirty = true;
            layer.fbo_transform = None;
        }
        for composite in self.composites.iter_mut().flatten() {
            composite.dirty = true;
            composite.membership_dirty = true;
            composite.transform = None;
        }
        self.membership_scratch_owner = None;
        self.composite_area_scan = None;
    }

    fn delete_layer_gpu_resources(gl: &WebGl2RenderingContext, layer: LayerMetadata) {
        Self::delete_fbo(gl, layer.fbo);

        for cache in layer.buffer_caches {
            Self::delete_buffer_cache(gl, cache);
        }
    }

    fn delete_composite_gpu_resources(
        gl: &WebGl2RenderingContext,
        composite: &mut CompositeLayerMetadata,
    ) {
        if let Some(fbo) = composite.output_fbo.take() {
            Self::delete_fbo(gl, fbo);
        }
        if let Some(texture) = composite.lookup_texture.take() {
            gl.delete_texture(Some(&texture));
        }
    }

    fn delete_fbo(gl: &WebGl2RenderingContext, fbo: Fbo) {
        gl.delete_framebuffer(Some(&fbo.framebuffer));
        gl.delete_texture(Some(&fbo.texture));
        if let Some(stencil) = fbo.stencil {
            gl.delete_renderbuffer(Some(&stencil));
        }
    }

    fn delete_shader_programs(gl: &WebGl2RenderingContext, programs: &ShaderPrograms) {
        gl.delete_program(Some(&programs.triangle.program));
        gl.delete_program(Some(&programs.triangle_template.program));
        gl.delete_program(Some(&programs.line.program));
        gl.delete_program(Some(&programs.circle.program));
        gl.delete_program(Some(&programs.circle_holed.program));
        gl.delete_program(Some(&programs.arc.program));
        gl.delete_program(Some(&programs.thermal.program));
        gl.delete_program(Some(&programs.texture.program));
        gl.delete_program(Some(&programs.path_solid.program));
        gl.delete_program(Some(&programs.path_sector.program));
        gl.delete_program(Some(&programs.composite_membership.program));
        gl.delete_program(Some(&programs.composite_lookup.program));
        gl.delete_program(Some(&programs.composite_preview.program));
        gl.delete_program(Some(&programs.composite_highlight.program));
        gl.delete_program(Some(&programs.composite_texture.program));
    }

    fn delete_buffer_caches(gl: &WebGl2RenderingContext, caches: &mut Vec<BufferCache>) {
        for cache in caches.drain(..) {
            Self::delete_buffer_cache(gl, cache);
        }
    }

    fn delete_buffer_cache(gl: &WebGl2RenderingContext, cache: BufferCache) {
        if let Some(vao) = cache.triangle_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        let del_buf = |buf: Option<WebGlBuffer>| {
            if let Some(b) = buf {
                gl.delete_buffer(Some(&b));
            }
        };
        del_buf(cache.triangle_vertex_buffer);
        del_buf(cache.triangle_vertex_lo_buffer);
        del_buf(cache.triangle_hole_x_buffer);
        del_buf(cache.triangle_hole_x_lo_buffer);
        del_buf(cache.triangle_hole_y_buffer);
        del_buf(cache.triangle_hole_y_lo_buffer);
        del_buf(cache.triangle_hole_radius_buffer);
        for template_cache in cache.triangle_template_caches {
            if let Some(vao) = template_cache.vao {
                gl.delete_vertex_array(Some(&vao));
            }
            del_buf(template_cache.vertex_buffer);
            del_buf(template_cache.instance_x_buffer);
            del_buf(template_cache.instance_x_lo_buffer);
            del_buf(template_cache.instance_y_buffer);
            del_buf(template_cache.instance_y_lo_buffer);
        }

        if let Some(vao) = cache.line_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.line_start_x_buffer);
        del_buf(cache.line_start_x_lo_buffer);
        del_buf(cache.line_start_y_buffer);
        del_buf(cache.line_start_y_lo_buffer);
        del_buf(cache.line_end_x_buffer);
        del_buf(cache.line_end_x_lo_buffer);
        del_buf(cache.line_end_y_buffer);
        del_buf(cache.line_end_y_lo_buffer);
        del_buf(cache.line_width_buffer);

        if let Some(vao) = cache.circle_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.circle_center_x_buffer);
        del_buf(cache.circle_center_x_lo_buffer);
        del_buf(cache.circle_center_y_buffer);
        del_buf(cache.circle_center_y_lo_buffer);
        del_buf(cache.circle_radius_buffer);
        del_buf(cache.circle_hole_x_buffer);
        del_buf(cache.circle_hole_x_lo_buffer);
        del_buf(cache.circle_hole_y_buffer);
        del_buf(cache.circle_hole_y_lo_buffer);
        del_buf(cache.circle_hole_radius_buffer);

        if let Some(vao) = cache.arc_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.arc_center_x_buffer);
        del_buf(cache.arc_center_x_lo_buffer);
        del_buf(cache.arc_center_y_buffer);
        del_buf(cache.arc_center_y_lo_buffer);
        del_buf(cache.arc_radius_buffer);
        del_buf(cache.arc_start_angle_buffer);
        del_buf(cache.arc_sweep_angle_buffer);
        del_buf(cache.arc_thickness_buffer);

        if let Some(vao) = cache.thermal_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.thermal_center_x_buffer);
        del_buf(cache.thermal_center_x_lo_buffer);
        del_buf(cache.thermal_center_y_buffer);
        del_buf(cache.thermal_center_y_lo_buffer);
        del_buf(cache.thermal_outer_diameter_buffer);
        del_buf(cache.thermal_inner_diameter_buffer);
        del_buf(cache.thermal_gap_thickness_buffer);
        del_buf(cache.thermal_rotation_buffer);

        if let Some(vao) = cache.path_wedge_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_wedge_vertex_buffer);
        del_buf(cache.path_wedge_vertex_lo_buffer);
        if let Some(vao) = cache.path_sector_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_sector_vertex_buffer);
        del_buf(cache.path_sector_vertex_lo_buffer);
        if let Some(vao) = cache.path_cover_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_cover_vertex_buffer);
        del_buf(cache.path_cover_vertex_lo_buffer);
        if let Some(vao) = cache.path_clear_vao {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_clear_vertex_buffer);
        del_buf(cache.path_clear_vertex_lo_buffer);
    }

    fn delete_path_region_cache(gl: &WebGl2RenderingContext, cache: &mut BufferCache) {
        let del_buf = |buf: Option<WebGlBuffer>| {
            if let Some(b) = buf {
                gl.delete_buffer(Some(&b));
            }
        };
        if let Some(vao) = cache.path_wedge_vao.take() {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_wedge_vertex_buffer.take());
        del_buf(cache.path_wedge_vertex_lo_buffer.take());
        if let Some(vao) = cache.path_sector_vao.take() {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_sector_vertex_buffer.take());
        del_buf(cache.path_sector_vertex_lo_buffer.take());
        if let Some(vao) = cache.path_cover_vao.take() {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_cover_vertex_buffer.take());
        del_buf(cache.path_cover_vertex_lo_buffer.take());
        if let Some(vao) = cache.path_clear_vao.take() {
            gl.delete_vertex_array(Some(&vao));
        }
        del_buf(cache.path_clear_vertex_buffer.take());
        del_buf(cache.path_clear_vertex_lo_buffer.take());
        cache.path_wedge_vertex_count = 0;
        cache.path_sector_vertex_count = 0;
        cache.path_cover_vertex_count = 0;
        cache.path_clear_vertex_count = 0;
    }

    fn path_region_cache_complete(cache: &BufferCache, path_regions: &PathRegions) -> bool {
        if path_regions.region_count() == 0 {
            return true;
        }
        let needs_wedge_cache = path_regions
            .wedge_vertex_offsets
            .last()
            .copied()
            .unwrap_or(0)
            > 0;
        let needs_sector_cache = path_regions
            .sector_vertex_offsets
            .last()
            .copied()
            .unwrap_or(0)
            > 0;

        cache.path_cover_vao.is_some()
            && cache.path_clear_vao.is_some()
            && (!needs_wedge_cache || cache.path_wedge_vao.is_some())
            && (!needs_sector_cache || cache.path_sector_vao.is_some())
    }

    fn install_path_region_cache_fields(cache: &mut BufferCache, mut built_cache: BufferCache) {
        cache.path_wedge_vao = built_cache.path_wedge_vao.take();
        cache.path_wedge_vertex_count = built_cache.path_wedge_vertex_count;
        cache.path_wedge_vertex_buffer = built_cache.path_wedge_vertex_buffer.take();
        cache.path_wedge_vertex_lo_buffer = built_cache.path_wedge_vertex_lo_buffer.take();
        cache.path_sector_vao = built_cache.path_sector_vao.take();
        cache.path_sector_vertex_count = built_cache.path_sector_vertex_count;
        cache.path_sector_vertex_buffer = built_cache.path_sector_vertex_buffer.take();
        cache.path_sector_vertex_lo_buffer = built_cache.path_sector_vertex_lo_buffer.take();
        cache.path_cover_vao = built_cache.path_cover_vao.take();
        cache.path_cover_vertex_count = built_cache.path_cover_vertex_count;
        cache.path_cover_vertex_buffer = built_cache.path_cover_vertex_buffer.take();
        cache.path_cover_vertex_lo_buffer = built_cache.path_cover_vertex_lo_buffer.take();
        cache.path_clear_vao = built_cache.path_clear_vao.take();
        cache.path_clear_vertex_count = built_cache.path_clear_vertex_count;
        cache.path_clear_vertex_buffer = built_cache.path_clear_vertex_buffer.take();
        cache.path_clear_vertex_lo_buffer = built_cache.path_clear_vertex_lo_buffer.take();
    }

    fn create_fbo(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
        with_stencil: bool,
    ) -> Result<Fbo, JsValue> {
        Self::create_fbo_with_format(
            gl,
            width,
            height,
            with_stencil,
            WebGl2RenderingContext::RGBA as i32,
            WebGl2RenderingContext::RGBA,
            WebGl2RenderingContext::LINEAR,
        )
        .map_err(FboBuildError::into_js_value)
    }

    fn create_nearest_rgba_fbo(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
    ) -> Result<Fbo, JsValue> {
        Self::create_fbo_with_format(
            gl,
            width,
            height,
            false,
            WebGl2RenderingContext::RGBA8 as i32,
            WebGl2RenderingContext::RGBA,
            WebGl2RenderingContext::NEAREST,
        )
        .map_err(FboBuildError::into_js_value)
    }

    fn create_red_mask_fbo(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
        with_stencil: bool,
    ) -> Result<Fbo, JsValue> {
        Self::create_red_mask_fbo_with_fallback_filter(
            gl,
            width,
            height,
            with_stencil,
            WebGl2RenderingContext::NEAREST,
        )
    }

    /// General Gerber layers retain their historic linear RGBA fallback while
    /// preferring an R8 coverage attachment whenever the driver supports it.
    fn create_layer_mask_fbo(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
        with_stencil: bool,
    ) -> Result<Fbo, JsValue> {
        Self::create_red_mask_fbo_with_fallback_filter(
            gl,
            width,
            height,
            with_stencil,
            WebGl2RenderingContext::LINEAR,
        )
    }

    fn create_red_mask_fbo_with_fallback_filter(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
        with_stencil: bool,
        fallback_filter: u32,
    ) -> Result<Fbo, JsValue> {
        match Self::create_r8_mask_fbo_build(gl, width, height, with_stencil) {
            Ok(fbo) => Ok(fbo),
            Err(FboBuildError::UnsupportedFormat(_)) => {
                Self::drain_gl_errors(gl);
                Self::create_fbo_with_format(
                    gl,
                    width,
                    height,
                    with_stencil,
                    WebGl2RenderingContext::RGBA8 as i32,
                    WebGl2RenderingContext::RGBA,
                    fallback_filter,
                )
                .map_err(FboBuildError::into_js_value)
            }
            Err(FboBuildError::Fatal(error)) => Err(error),
        }
    }

    fn create_r8_mask_fbo_build(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
        with_stencil: bool,
    ) -> Result<Fbo, FboBuildError> {
        Self::create_fbo_with_format(
            gl,
            width,
            height,
            with_stencil,
            WebGl2RenderingContext::R8 as i32,
            WebGl2RenderingContext::RED,
            WebGl2RenderingContext::NEAREST,
        )
    }

    fn create_composite_output_fbo(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
    ) -> Result<(Fbo, bool), JsValue> {
        match Self::create_r8_mask_fbo_build(gl, width, height, false) {
            Ok(fbo) => Ok((fbo, true)),
            Err(FboBuildError::UnsupportedFormat(_)) => {
                Self::drain_gl_errors(gl);
                Ok((Self::create_nearest_rgba_fbo(gl, width, height)?, false))
            }
            Err(FboBuildError::Fatal(error)) => Err(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_fbo_with_format(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
        with_stencil: bool,
        internal_format: i32,
        format: u32,
        filter: u32,
    ) -> Result<Fbo, FboBuildError> {
        // FBO allocation is used from normal rendering as well as recovery and
        // failure-retry paths. On failure restore only the bindings touched by
        // allocation, without snapshotting every texture unit for successful
        // layer creation, resize, or context recovery.
        let mut bindings = FboBuildBindingGuard::capture(gl).map_err(FboBuildError::Fatal)?;
        let is_r8 = internal_format == WebGl2RenderingContext::R8 as i32;
        let fatal = FboBuildError::Fatal;
        if width == 0 || height == 0 {
            return Err(fatal(JsValue::from_str(
                "Cannot create an FBO with zero size",
            )));
        }

        Self::validate_texture_size(gl, width, height).map_err(fatal)?;
        let width_i32 = Self::checked_u32_to_i32("FBO width", width).map_err(fatal)?;
        let height_i32 = Self::checked_u32_to_i32("FBO height", height).map_err(fatal)?;
        let mut pending = FboBuildGuard::new(gl);
        Self::drain_gl_errors(gl);

        let texture = gl
            .create_texture()
            .ok_or_else(|| fatal(JsValue::from_str("Failed to create texture")))?;
        pending.texture = Some(texture.clone());
        gl.bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(&texture));
        let texture_upload = gl
            .tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                WebGl2RenderingContext::TEXTURE_2D,
                0,
                internal_format,
                width_i32,
                height_i32,
                0,
                format,
                WebGl2RenderingContext::UNSIGNED_BYTE,
                None,
            );
        let texture_upload_error = gl.get_error();
        texture_upload.map_err(fatal)?;
        if texture_upload_error != WebGl2RenderingContext::NO_ERROR {
            let error = JsValue::from_str(&format!(
                "Framebuffer texture allocation failed with WebGL error 0x{texture_upload_error:x}"
            ));
            return Err(
                if is_r8
                    && matches!(
                        texture_upload_error,
                        WebGl2RenderingContext::INVALID_ENUM
                            | WebGl2RenderingContext::INVALID_OPERATION
                    )
                {
                    FboBuildError::UnsupportedFormat(error)
                } else {
                    fatal(error)
                },
            );
        }
        gl.tex_parameteri(
            WebGl2RenderingContext::TEXTURE_2D,
            WebGl2RenderingContext::TEXTURE_MIN_FILTER,
            filter as i32,
        );
        gl.tex_parameteri(
            WebGl2RenderingContext::TEXTURE_2D,
            WebGl2RenderingContext::TEXTURE_MAG_FILTER,
            filter as i32,
        );
        gl.tex_parameteri(
            WebGl2RenderingContext::TEXTURE_2D,
            WebGl2RenderingContext::TEXTURE_WRAP_S,
            WebGl2RenderingContext::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameteri(
            WebGl2RenderingContext::TEXTURE_2D,
            WebGl2RenderingContext::TEXTURE_WRAP_T,
            WebGl2RenderingContext::CLAMP_TO_EDGE as i32,
        );

        let framebuffer = gl
            .create_framebuffer()
            .ok_or_else(|| fatal(JsValue::from_str("Failed to create FBO")))?;
        pending.framebuffer = Some(framebuffer.clone());
        gl.bind_framebuffer(WebGl2RenderingContext::FRAMEBUFFER, Some(&framebuffer));
        gl.framebuffer_texture_2d(
            WebGl2RenderingContext::FRAMEBUFFER,
            WebGl2RenderingContext::COLOR_ATTACHMENT0,
            WebGl2RenderingContext::TEXTURE_2D,
            Some(&texture),
            0,
        );

        if with_stencil {
            let stencil = gl
                .create_renderbuffer()
                .ok_or_else(|| fatal(JsValue::from_str("Failed to create stencil renderbuffer")))?;
            pending.stencil = Some(stencil.clone());
            gl.bind_renderbuffer(WebGl2RenderingContext::RENDERBUFFER, Some(&stencil));
            gl.renderbuffer_storage(
                WebGl2RenderingContext::RENDERBUFFER,
                WebGl2RenderingContext::STENCIL_INDEX8,
                width_i32,
                height_i32,
            );
            gl.framebuffer_renderbuffer(
                WebGl2RenderingContext::FRAMEBUFFER,
                WebGl2RenderingContext::STENCIL_ATTACHMENT,
                WebGl2RenderingContext::RENDERBUFFER,
                Some(&stencil),
            );
        }

        let status = gl.check_framebuffer_status(WebGl2RenderingContext::FRAMEBUFFER);
        if status != WebGl2RenderingContext::FRAMEBUFFER_COMPLETE {
            let error = JsValue::from_str(&format!("Framebuffer is incomplete: 0x{:x}", status));
            return Err(
                if is_r8
                    && matches!(
                        status,
                        WebGl2RenderingContext::FRAMEBUFFER_UNSUPPORTED
                            | WebGl2RenderingContext::FRAMEBUFFER_INCOMPLETE_ATTACHMENT
                    )
                {
                    FboBuildError::UnsupportedFormat(error)
                } else {
                    fatal(error)
                },
            );
        }
        Self::check_gl_stage(gl, "Framebuffer configuration").map_err(fatal)?;

        gl.bind_texture(WebGl2RenderingContext::TEXTURE_2D, None);
        gl.bind_renderbuffer(WebGl2RenderingContext::RENDERBUFFER, None);
        gl.bind_framebuffer(WebGl2RenderingContext::FRAMEBUFFER, None);

        let fbo = pending.commit(
            if is_r8 { 1 } else { 4 },
            if is_r8 { "R8" } else { "RGBA8" },
        );
        // Preserve the historical successful-build state cleanup above; the
        // binding snapshot is solely failure rollback.
        bindings.disarm();
        Ok(fbo)
    }

    fn create_composite_lookup_texture(
        gl: &WebGl2RenderingContext,
        bits: &[u8],
    ) -> Result<(WebGlTexture, i32), JsValue> {
        let _unpack_alignment = PixelStoreUnpackAlignmentGuard::set_one(gl)?;
        let max_texture_size = gl
            .get_parameter(WebGl2RenderingContext::MAX_TEXTURE_SIZE)?
            .as_f64()
            .unwrap_or(0.0) as usize;
        if max_texture_size == 0 {
            return Err(JsValue::from_str("MAX_TEXTURE_SIZE is unavailable"));
        }
        // Bitset lengths are powers of two. Keep the row width a power of two
        // as well so every row is complete and the authoritative slice can be
        // uploaded without a padded copy. MAX_TEXTURE_SIZE is a numeric limit;
        // WebGL callers and portable backends are not required to expose a
        // power-of-two value themselves.
        let width_limit = max_texture_size.min(4096);
        let canonical_width = 1usize << width_limit.ilog2();
        let width = bits.len().min(canonical_width).max(1);
        let height = bits.len().div_ceil(width);
        if height > max_texture_size {
            return Err(JsValue::from_str(
                "Composite lookup texture exceeds MAX_TEXTURE_SIZE",
            ));
        }
        let padded_len = width
            .checked_mul(height)
            .ok_or_else(|| JsValue::from_str("Composite lookup texture is too large"))?;
        // Valid composite bitsets have power-of-two byte lengths, and the
        // selected row width therefore divides them exactly. Upload the
        // authoritative CPU slice directly instead of transiently duplicating
        // as much as 2 MiB for a 24-source lookup table.
        if padded_len != bits.len() {
            return Err(JsValue::from_str(
                "Composite lookup bitset does not have a canonical texture layout",
            ));
        }

        let texture = gl
            .create_texture()
            .ok_or_else(|| JsValue::from_str("Failed to create composite lookup texture"))?;
        let result = (|| {
            gl.bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(&texture));
            Self::drain_gl_errors(gl);
            let upload_result = gl
                .tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                    WebGl2RenderingContext::TEXTURE_2D,
                    0,
                    WebGl2RenderingContext::R8UI as i32,
                    width as i32,
                    height as i32,
                    0,
                    WebGl2RenderingContext::RED_INTEGER,
                    WebGl2RenderingContext::UNSIGNED_BYTE,
                    Some(bits),
                );
            let upload_error = gl.get_error();
            upload_result?;
            if upload_error != WebGl2RenderingContext::NO_ERROR {
                return Err(JsValue::from_str(&format!(
                    "Composite lookup texture upload failed with WebGL error 0x{upload_error:x}"
                )));
            }
            gl.tex_parameteri(
                WebGl2RenderingContext::TEXTURE_2D,
                WebGl2RenderingContext::TEXTURE_MIN_FILTER,
                WebGl2RenderingContext::NEAREST as i32,
            );
            gl.tex_parameteri(
                WebGl2RenderingContext::TEXTURE_2D,
                WebGl2RenderingContext::TEXTURE_MAG_FILTER,
                WebGl2RenderingContext::NEAREST as i32,
            );
            gl.tex_parameteri(
                WebGl2RenderingContext::TEXTURE_2D,
                WebGl2RenderingContext::TEXTURE_WRAP_S,
                WebGl2RenderingContext::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameteri(
                WebGl2RenderingContext::TEXTURE_2D,
                WebGl2RenderingContext::TEXTURE_WRAP_T,
                WebGl2RenderingContext::CLAMP_TO_EDGE as i32,
            );
            Self::check_gl_stage(gl, "Composite lookup texture configuration")?;
            Ok((texture.clone(), width as i32))
        })();
        gl.bind_texture(WebGl2RenderingContext::TEXTURE_2D, None);
        if result.is_err() {
            gl.delete_texture(Some(&texture));
        }
        result
    }

    /// Create and bind a single-channel instance buffer
    fn create_instance_buffer(
        gl: &WebGl2RenderingContext,
        data: &[f32],
        program: &ShaderProgram,
        attr_name: &str,
        divisor: u32,
    ) -> Result<WebGlBuffer, JsValue> {
        let buffer = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("Failed to create buffer"))?;
        gl.bind_buffer(ARRAY_BUFFER, Some(&buffer));
        if let Err(error) = Self::upload_f32_slice_to_bound_buffer(gl, data) {
            gl.delete_buffer(Some(&buffer));
            return Err(error);
        }
        let loc = match program.attributes.get(attr_name) {
            Some(loc) => loc,
            None => {
                gl.delete_buffer(Some(&buffer));
                return Err(JsValue::from_str(&format!(
                    "Missing shader attribute: {}",
                    attr_name
                )));
            }
        };
        gl.enable_vertex_attrib_array(*loc);
        gl.vertex_attrib_pointer_with_i32(*loc, 1, FLOAT, false, 0, 0);
        gl.vertex_attrib_divisor(*loc, divisor);
        Ok(buffer)
    }

    fn create_f32_attrib_buffer_from_slice_with_divisor(
        gl: &WebGl2RenderingContext,
        data: &[f32],
        program: &ShaderProgram,
        attr_name: &str,
        components: i32,
        divisor: u32,
    ) -> Result<WebGlBuffer, JsValue> {
        let buffer = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("Failed to create buffer"))?;
        gl.bind_buffer(ARRAY_BUFFER, Some(&buffer));
        if let Err(error) = Self::upload_f32_slice_to_bound_buffer(gl, data) {
            gl.bind_buffer(ARRAY_BUFFER, None);
            gl.delete_buffer(Some(&buffer));
            return Err(error);
        }
        let loc = match Self::shader_attribute(program, attr_name) {
            Ok(loc) => loc,
            Err(error) => {
                gl.bind_buffer(ARRAY_BUFFER, None);
                gl.delete_buffer(Some(&buffer));
                return Err(error);
            }
        };
        gl.enable_vertex_attrib_array(loc);
        gl.vertex_attrib_pointer_with_i32(loc, components, FLOAT, false, 0, 0);
        gl.vertex_attrib_divisor(loc, divisor);
        Ok(buffer)
    }

    fn create_hi_lo_attrib_buffers_from_slice(
        gl: &WebGl2RenderingContext,
        data: &[i32],
        program: &ShaderProgram,
        hi_attr: &str,
        lo_attr: &str,
        components: i32,
        divisor: u32,
    ) -> Result<(WebGlBuffer, Option<WebGlBuffer>), JsValue> {
        let (hi, lo) = Self::split_i32_slice_hi_lo(data);
        let hi_buffer = Self::create_f32_attrib_buffer_from_slice_with_divisor(
            gl, &hi, program, hi_attr, components, divisor,
        )?;
        let lo_buffer = if let Some(lo_data) = lo {
            match Self::create_f32_attrib_buffer_from_slice_with_divisor(
                gl, &lo_data, program, lo_attr, components, divisor,
            ) {
                Ok(buf) => Some(buf),
                Err(error) => {
                    gl.delete_buffer(Some(&hi_buffer));
                    return Err(error);
                }
            }
        } else {
            if let Err(error) = Self::bind_constant_zero_lo(gl, program, lo_attr, components) {
                gl.delete_buffer(Some(&hi_buffer));
                return Err(error);
            }
            None
        };
        Ok((hi_buffer, lo_buffer))
    }

    fn create_dim_f32_buffer_from_slice(
        gl: &WebGl2RenderingContext,
        data: &[i32],
        program: &ShaderProgram,
        attr_name: &str,
        components: i32,
        divisor: u32,
    ) -> Result<WebGlBuffer, JsValue> {
        let f32_data = Self::i32_slice_to_f32(data);
        Self::create_f32_attrib_buffer_from_slice_with_divisor(
            gl, &f32_data, program, attr_name, components, divisor,
        )
    }

    fn use_constant_vertex_attrib_1f(
        gl: &WebGl2RenderingContext,
        program: &ShaderProgram,
        attr_name: &str,
        x: f32,
    ) -> Result<(), JsValue> {
        let loc = Self::shader_attribute(program, attr_name)?;
        gl.disable_vertex_attrib_array(loc);
        gl.vertex_attrib1f(loc, x);
        Ok(())
    }

    fn use_constant_vertex_attrib_2f(
        gl: &WebGl2RenderingContext,
        program: &ShaderProgram,
        attr_name: &str,
        x: f32,
        y: f32,
    ) -> Result<(), JsValue> {
        let loc = Self::shader_attribute(program, attr_name)?;
        gl.disable_vertex_attrib_array(loc);
        gl.vertex_attrib2f(loc, x, y);
        Ok(())
    }

    /// Create quad buffer for instanced rendering
    fn create_quad_buffer(gl: &WebGl2RenderingContext) -> Result<WebGlBuffer, JsValue> {
        let vertices: [f32; 12] = [
            -1.0, -1.0, 1.0, -1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0, 1.0, 1.0,
        ];

        let buffer = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("Failed to create quad buffer"))?;

        gl.bind_buffer(ARRAY_BUFFER, Some(&buffer));
        if let Err(error) = Self::upload_f32_slice_to_bound_buffer(gl, &vertices) {
            gl.delete_buffer(Some(&buffer));
            return Err(error);
        }

        Ok(buffer)
    }

    fn check_buffer_upload_error(
        gl: &WebGl2RenderingContext,
        operation: &str,
    ) -> Result<(), JsValue> {
        let error = gl.get_error();
        if error == WebGl2RenderingContext::NO_ERROR {
            Ok(())
        } else {
            let cause = if gl.is_context_lost() {
                " (WebGL context lost)"
            } else if operation == "bufferData" && error == WebGl2RenderingContext::OUT_OF_MEMORY {
                " (GPU allocation out of memory)"
            } else {
                ""
            };
            Err(JsValue::from_str(&format!(
                "WebGL {operation} failed with error 0x{error:x}{cause}"
            )))
        }
    }

    fn upload_float_array_to_bound_buffer(
        gl: &WebGl2RenderingContext,
        data: &Float32Array,
    ) -> Result<(), JsValue> {
        Self::drain_gl_errors(gl);
        gl.buffer_data_with_f64(ARRAY_BUFFER, data.byte_length() as f64, STATIC_DRAW);
        Self::check_buffer_upload_error(gl, "bufferData")?;

        Self::drain_gl_errors(gl);
        gl.buffer_sub_data_with_i32_and_array_buffer_view(ARRAY_BUFFER, 0, data);
        Self::check_buffer_upload_error(gl, "bufferSubData")
    }

    fn upload_f32_slice_to_bound_buffer(
        gl: &WebGl2RenderingContext,
        data: &[f32],
    ) -> Result<(), JsValue> {
        // Avoid JS memory copy.
        unsafe {
            let array = Float32Array::view(data);
            Self::upload_float_array_to_bound_buffer(gl, &array)
        }
    }

    fn upload_f32_slice_to_bound_buffer_with_usage(
        gl: &WebGl2RenderingContext,
        data: &[f32],
        usage: u32,
    ) -> Result<(), JsValue> {
        unsafe {
            let array = Float32Array::view(data);
            Self::drain_gl_errors(gl);
            gl.buffer_data_with_array_buffer_view(ARRAY_BUFFER, &array, usage);
            Self::check_buffer_upload_error(gl, "bufferData")
        }
    }

    fn get_canvas_size_from_gl(gl: &WebGl2RenderingContext) -> Result<(u32, u32), JsValue> {
        let canvas = gl
            .canvas()
            .ok_or_else(|| JsValue::from_str("No canvas"))?
            .dyn_into::<web_sys::HtmlCanvasElement>()?;
        Ok((canvas.width(), canvas.height()))
    }

    /// Get canvas dimensions
    fn get_canvas_size(&self) -> Result<(u32, u32), JsValue> {
        if let Some(size) = self.explicit_size {
            return Ok(size);
        }
        Self::get_canvas_size_from_gl(&self.gl)
    }

    fn validate_framebuffer_size(width: u32, height: u32) -> Result<(), JsValue> {
        if width == 0 || height == 0 {
            return Err(JsValue::from_str("Framebuffer size must be non-zero"));
        }

        let max_i32 = i32::MAX as u32;
        if width > max_i32 || height > max_i32 {
            return Err(JsValue::from_str("Framebuffer size is too large"));
        }

        Ok(())
    }

    fn validate_texture_size(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let max_texture_size = gl
            .get_parameter(WebGl2RenderingContext::MAX_TEXTURE_SIZE)?
            .as_f64()
            .unwrap_or(0.0) as u32;
        if max_texture_size > 0 && (width > max_texture_size || height > max_texture_size) {
            return Err(JsValue::from_str(&format!(
                "Canvas size {}x{} exceeds MAX_TEXTURE_SIZE {}",
                width, height, max_texture_size
            )));
        }
        Ok(())
    }

    /// Get layer reference with error handling
    fn get_layer(&self, layer_id: usize) -> Result<&LayerMetadata, JsValue> {
        if layer_id >= self.layers.len() {
            return Err(JsValue::from_str("Invalid layer index"));
        }
        self.layers[layer_id]
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Layer deallocated"))
    }

    fn get_layer_mut(&mut self, layer_id: usize) -> Result<&mut LayerMetadata, JsValue> {
        if layer_id >= self.layers.len() {
            return Err(JsValue::from_str("Invalid layer index"));
        }
        self.layers[layer_id]
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Layer deallocated"))
    }

    fn resolve_mask_source(&self, layer_id: usize) -> Result<ResolvedMaskSource, JsValue> {
        if self.composites.get(layer_id).is_some_and(Option::is_some) {
            return Ok(ResolvedMaskSource::new(layer_id, MaskSourceKind::Composite));
        }
        if self.internal_layer_ids.contains(&layer_id) {
            self.get_layer(layer_id)?;
            return Ok(ResolvedMaskSource::new(
                layer_id,
                MaskSourceKind::InternalOutline,
            ));
        }
        self.get_layer(layer_id)?;
        Ok(ResolvedMaskSource::new(layer_id, MaskSourceKind::Gerber))
    }

    fn resolve_composite_source(&self, layer_id: usize) -> Result<ResolvedMaskSource, JsValue> {
        let source = self.resolve_mask_source(layer_id)?;
        if source.kind() != MaskSourceKind::Gerber {
            return Err(JsValue::from_str(
                "Composite sources must be ordinary Gerber layers",
            ));
        }
        Ok(source)
    }

    fn mask_source_boundary(&self, source: ResolvedMaskSource) -> Result<Boundary, JsValue> {
        match source.kind() {
            MaskSourceKind::Gerber | MaskSourceKind::InternalOutline => {
                Ok(self.get_layer(source.layer_id())?.boundary.clone())
            }
            MaskSourceKind::Composite => self
                .composites
                .get(source.layer_id())
                .and_then(Option::as_ref)
                .map(|composite| composite.boundary.clone())
                .ok_or_else(|| JsValue::from_str("Composite mask source is deallocated")),
        }
    }

    fn ensure_mask_source_rendered(
        &mut self,
        source: ResolvedMaskSource,
        transform: [f64; 9],
        width: u32,
        height: u32,
        width_i32: i32,
        height_i32: i32,
    ) -> Result<(), JsValue> {
        match source.kind() {
            MaskSourceKind::Gerber | MaskSourceKind::InternalOutline => {
                self.render_gerber_fbo(
                    source.layer_id(),
                    transform,
                    width,
                    height,
                    width_i32,
                    height_i32,
                )?;
            }
            MaskSourceKind::Composite => {
                self.render_composite_fbo(source.layer_id(), transform, width, height)?;
            }
        }
        Ok(())
    }

    fn mask_source_generation(&self, source: ResolvedMaskSource) -> Result<u64, JsValue> {
        match source.kind() {
            MaskSourceKind::Gerber | MaskSourceKind::InternalOutline => {
                Ok(self.get_layer(source.layer_id())?.fbo_generation)
            }
            MaskSourceKind::Composite => self
                .composites
                .get(source.layer_id())
                .and_then(Option::as_ref)
                .map(|composite| composite.lookup_render_count)
                .ok_or_else(|| JsValue::from_str("Composite mask source is deallocated")),
        }
    }

    fn mask_source_texture(&self, source: ResolvedMaskSource) -> Result<WebGlTexture, JsValue> {
        match source.kind() {
            MaskSourceKind::Gerber | MaskSourceKind::InternalOutline => {
                Ok(self.get_layer(source.layer_id())?.fbo.texture.clone())
            }
            MaskSourceKind::Composite => self
                .composites
                .get(source.layer_id())
                .and_then(Option::as_ref)
                .and_then(|composite| composite.output_fbo.as_ref())
                .map(|fbo| fbo.texture.clone())
                .ok_or_else(|| JsValue::from_str("Composite mask texture is unavailable")),
        }
    }

    fn mask_source_is_red(&self, source: ResolvedMaskSource) -> Result<bool, JsValue> {
        match source.kind() {
            MaskSourceKind::Gerber | MaskSourceKind::InternalOutline => {
                Ok(self.get_layer(source.layer_id())?.mask_in_red)
            }
            MaskSourceKind::Composite => self
                .composites
                .get(source.layer_id())
                .and_then(Option::as_ref)
                .map(|composite| composite.output_is_r8)
                .ok_or_else(|| JsValue::from_str("Composite mask source is deallocated")),
        }
    }

    fn shader_attribute(program: &ShaderProgram, attr_name: &str) -> Result<u32, JsValue> {
        program
            .attributes
            .get(attr_name)
            .copied()
            .ok_or_else(|| JsValue::from_str(&format!("Missing shader attribute: {}", attr_name)))
    }

    /// Update camera state
    fn update_camera(&mut self, zoom_x: f64, zoom_y: f64, offset_x: f64, offset_y: f64) {
        self.camera.zoom_x = zoom_x;
        self.camera.zoom_y = zoom_y;
        self.camera.offset_x = offset_x;
        self.camera.offset_y = offset_y;
    }

    fn validate_render_inputs(
        active_layer_ids: &[u32],
        color_data: &[f32],
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
    ) -> Result<(), JsValue> {
        let required_color_len = active_layer_ids
            .len()
            .checked_mul(3)
            .ok_or_else(|| JsValue::from_str("Active layer count is too large"))?;
        if color_data.len() < required_color_len {
            return Err(JsValue::from_str(&format!(
                "Color data is too short: expected at least {}, got {}",
                required_color_len,
                color_data.len()
            )));
        }

        Self::validate_finite_f64("zoom_x", zoom_x)?;
        Self::validate_finite_f64("zoom_y", zoom_y)?;
        Self::validate_finite_f64("offset_x", offset_x)?;
        Self::validate_finite_f64("offset_y", offset_y)?;
        Self::validate_finite_value("alpha", alpha)?;

        if zoom_x.abs() <= f64::EPSILON || zoom_y.abs() <= f64::EPSILON {
            return Err(JsValue::from_str("Camera zoom must be non-zero"));
        }

        if !(0.0..=1.0).contains(&alpha) {
            return Err(JsValue::from_str("Alpha must be between 0.0 and 1.0"));
        }

        Self::validate_finite_slice("color data", color_data)?;

        Ok(())
    }

    fn validate_blend_modes(active_layer_ids: &[u32], blend_modes: &[u8]) -> Result<(), JsValue> {
        if blend_modes.len() != active_layer_ids.len() {
            return Err(JsValue::from_str(&format!(
                "Blend mode data length mismatch: expected {}, got {}",
                active_layer_ids.len(),
                blend_modes.len()
            )));
        }
        if blend_modes.iter().any(|&mode| mode > 2) {
            return Err(JsValue::from_str("Blend mode must be 0, 1, or 2"));
        }
        Ok(())
    }

    fn blend_mode_at(blend_modes: Option<&[u8]>, index: usize) -> u8 {
        blend_modes
            .and_then(|modes| modes.get(index))
            .copied()
            .unwrap_or(0)
    }

    fn color_data_stride(active_layer_ids: &[u32], color_data: &[f32]) -> usize {
        let rgba_len = active_layer_ids.len().saturating_mul(4);
        if color_data.len() >= rgba_len {
            4
        } else {
            3
        }
    }

    /// Draw a specific FBO texture to the current framebuffer
    fn draw_fbo_texture(
        &self,
        texture: &WebGlTexture,
        color: &[f32; 4],
        mask_is_red: bool,
    ) -> Result<(), JsValue> {
        let program = &self.programs.texture;
        self.gl.use_program(Some(&program.program));
        self.bind_fullscreen_quad(program)?;

        self.gl.active_texture(WebGl2RenderingContext::TEXTURE0);
        self.gl
            .bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(texture));
        self.gl.uniform1i(program.uniforms.get("u_texture"), 0);
        self.gl
            .uniform4fv_with_f32_array(program.uniforms.get("u_color"), color);
        self.gl.uniform1i(
            program.uniforms.get("u_mask_is_red"),
            i32::from(mask_is_red),
        );

        self.gl.draw_arrays(TRIANGLES, 0, 6);

        Ok(())
    }

    fn bind_fullscreen_quad(&self, program: &ShaderProgram) -> Result<(), JsValue> {
        self.gl
            .bind_vertex_array(Some(&self.fullscreen_vertex_array));
        self.gl.bind_buffer(ARRAY_BUFFER, Some(&self.quad_buffer));
        let position = Self::shader_attribute(program, "position")?;
        self.gl.enable_vertex_attrib_array(position);
        self.gl
            .vertex_attrib_pointer_with_i32(position, 2, FLOAT, false, 0, 0);
        self.gl.vertex_attrib_divisor(position, 0);
        Ok(())
    }

    fn draw_composite_texture(
        &self,
        texture: &WebGlTexture,
        color: &[f32; 4],
        mask_is_red: bool,
    ) -> Result<(), JsValue> {
        let program = &self.programs.composite_texture;
        self.gl.use_program(Some(&program.program));
        self.bind_fullscreen_quad(program)?;
        self.gl.active_texture(WebGl2RenderingContext::TEXTURE0);
        self.gl
            .bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(texture));
        self.gl.uniform1i(program.uniforms.get("u_texture"), 0);
        self.gl
            .uniform4fv_with_f32_array(program.uniforms.get("u_color"), color);
        self.gl.uniform1i(
            program.uniforms.get("u_mask_is_red"),
            i32::from(mask_is_red),
        );
        self.gl.draw_arrays(TRIANGLES, 0, 6);
        Ok(())
    }

    fn ensure_highlight_resources(&mut self) -> Result<(), JsValue> {
        if self.highlight_program.is_some()
            && self.highlight_stencil_program.is_some()
            && self.highlight_buffer.is_some()
            && self.highlight_vertex_array.is_some()
        {
            return Ok(());
        }

        self.delete_highlight_resources();

        let highlight_program = compile_program(
            &self.gl,
            HIGHLIGHT_VERTEX_SHADER,
            HIGHLIGHT_FRAGMENT_SHADER,
            &["position_hi", "position_lo"],
            &["transform", "u_eye_hi", "u_eye_lo"],
        )?;
        let stencil_program = match compile_program(
            &self.gl,
            HIGHLIGHT_VERTEX_SHADER,
            HIGHLIGHT_STENCIL_FRAGMENT_SHADER,
            &["position_hi", "position_lo"],
            &["transform", "u_eye_hi", "u_eye_lo"],
        ) {
            Ok(program) => program,
            Err(error) => {
                self.gl.delete_program(Some(&highlight_program.program));
                return Err(error);
            }
        };
        let buffer = match self.gl.create_buffer() {
            Some(buffer) => buffer,
            None => {
                self.gl.delete_program(Some(&highlight_program.program));
                self.gl.delete_program(Some(&stencil_program.program));
                return Err(JsValue::from_str("Failed to create highlight buffer"));
            }
        };
        let buffer_lo = match self.gl.create_buffer() {
            Some(buffer_lo) => buffer_lo,
            None => {
                self.gl.delete_buffer(Some(&buffer));
                self.gl.delete_program(Some(&highlight_program.program));
                self.gl.delete_program(Some(&stencil_program.program));
                return Err(JsValue::from_str("Failed to create highlight lo buffer"));
            }
        };
        let vertex_array = match self.gl.create_vertex_array() {
            Some(vertex_array) => vertex_array,
            None => {
                self.gl.delete_buffer(Some(&buffer));
                self.gl.delete_buffer(Some(&buffer_lo));
                self.gl.delete_program(Some(&highlight_program.program));
                self.gl.delete_program(Some(&stencil_program.program));
                return Err(JsValue::from_str("Failed to create highlight VAO"));
            }
        };

        self.highlight_program = Some(highlight_program);
        self.highlight_stencil_program = Some(stencil_program);
        self.highlight_buffer = Some(buffer);
        self.highlight_buffer_lo = Some(buffer_lo);
        self.highlight_vertex_array = Some(vertex_array);
        Ok(())
    }

    fn delete_highlight_resources(&mut self) {
        Self::delete_highlight_resources_from(
            &self.gl,
            &mut self.highlight_program,
            &mut self.highlight_stencil_program,
            &mut self.highlight_buffer,
            &mut self.highlight_buffer_lo,
            &mut self.highlight_vertex_array,
        );
    }

    fn delete_highlight_resources_from(
        gl: &WebGl2RenderingContext,
        highlight_program: &mut Option<ShaderProgram>,
        highlight_stencil_program: &mut Option<ShaderProgram>,
        highlight_buffer: &mut Option<WebGlBuffer>,
        highlight_buffer_lo: &mut Option<WebGlBuffer>,
        highlight_vertex_array: &mut Option<WebGlVertexArrayObject>,
    ) {
        if let Some(program) = highlight_program.take() {
            gl.delete_program(Some(&program.program));
        }
        if let Some(program) = highlight_stencil_program.take() {
            gl.delete_program(Some(&program.program));
        }
        if let Some(buffer) = highlight_buffer.take() {
            gl.delete_buffer(Some(&buffer));
        }
        if let Some(buffer) = highlight_buffer_lo.take() {
            gl.delete_buffer(Some(&buffer));
        }
        if let Some(vertex_array) = highlight_vertex_array.take() {
            gl.delete_vertex_array(Some(&vertex_array));
        }
    }

    fn draw_highlight_vertices(
        &self,
        program: &ShaderProgram,
        vertices_nm: &[i32],
        transform: &[f32; 9],
        eye_nm: [i32; 2],
    ) -> Result<(), JsValue> {
        if vertices_nm.len() < 6 {
            return Ok(());
        }
        if !vertices_nm.len().is_multiple_of(2) {
            return Err(JsValue::from_str(
                "Highlight vertex buffer has an odd coordinate count",
            ));
        }
        let vertex_count = vertices_nm.len() / 2;
        if !vertex_count.is_multiple_of(3) {
            return Err(JsValue::from_str(
                "Highlight vertex count is not divisible by 3",
            ));
        }
        let vertex_count = Self::checked_usize_to_i32("highlight vertex count", vertex_count)?;

        let (hi, lo) = Self::split_i32_slice_hi_lo(vertices_nm);
        self.gl.use_program(Some(&program.program));
        self.gl.uniform_matrix3fv_with_f32_array(
            program.uniforms.get("transform"),
            false,
            transform,
        );
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        self.gl
            .bind_vertex_array(self.highlight_vertex_array.as_ref());
        self.gl
            .bind_buffer(ARRAY_BUFFER, self.highlight_buffer.as_ref());
        Self::upload_f32_slice_to_bound_buffer_with_usage(&self.gl, &hi, STREAM_DRAW)?;
        let position_hi = Self::shader_attribute(program, "position_hi")?;
        self.gl.enable_vertex_attrib_array(position_hi);
        self.gl
            .vertex_attrib_pointer_with_i32(position_hi, 2, FLOAT, false, 0, 0);
        self.gl.vertex_attrib_divisor(position_hi, 0);

        if let Some(lo_data) = lo {
            self.gl
                .bind_buffer(ARRAY_BUFFER, self.highlight_buffer_lo.as_ref());
            Self::upload_f32_slice_to_bound_buffer_with_usage(&self.gl, &lo_data, STREAM_DRAW)?;
            let position_lo = Self::shader_attribute(program, "position_lo")?;
            self.gl.enable_vertex_attrib_array(position_lo);
            self.gl
                .vertex_attrib_pointer_with_i32(position_lo, 2, FLOAT, false, 0, 0);
            self.gl.vertex_attrib_divisor(position_lo, 0);
        } else {
            Self::use_constant_vertex_attrib_2f(&self.gl, program, "position_lo", 0.0, 0.0)?;
        }

        self.gl.draw_arrays(TRIANGLES, 0, vertex_count);
        Ok(())
    }

    fn apply_highlight_batches_to_mask(
        &self,
        batches: &[HighlightBatch],
        raw_transform: &[f64; 9],
        stencil_program: &ShaderProgram,
    ) -> Result<(), JsValue> {
        if batches.is_empty() {
            return Ok(());
        }

        self.gl.color_mask(false, false, false, false);
        self.gl.disable(BLEND);
        self.gl.enable(STENCIL_TEST);
        self.gl.stencil_mask(0x01);
        self.gl.stencil_op(KEEP, KEEP, REPLACE);

        for batch in batches {
            if batch.vertices_nm.len() < 6 {
                continue;
            }
            let (transform_rte, eye_nm) =
                compute_rte_transform_and_eye_for_origin(raw_transform, batch.origin_nm);
            let stencil_value = if batch.clear { 0 } else { 1 };
            self.gl.stencil_func(ALWAYS, stencil_value, 0x01);
            self.draw_highlight_vertices(
                stencil_program,
                &batch.vertices_nm,
                &transform_rte,
                eye_nm,
            )?;
        }

        Ok(())
    }

    fn apply_coverage_batches_to_highlight_mask(
        &self,
        batches: &[HighlightBatch],
        raw_transform: &[f64; 9],
        stencil_program: &ShaderProgram,
    ) -> Result<(), JsValue> {
        if batches.is_empty() {
            return Ok(());
        }

        self.gl.color_mask(false, false, false, false);
        self.gl.disable(BLEND);
        self.gl.enable(STENCIL_TEST);

        // Bit 1 is a temporary coverage mask. Clear it without touching the
        // accumulated selected-feature mask in bit 0.
        self.gl.stencil_mask(0x02);
        self.gl.clear_stencil(0);
        self.gl.clear(STENCIL_BUFFER_BIT);

        self.gl.stencil_op(KEEP, KEEP, REPLACE);
        for batch in batches {
            if batch.vertices_nm.len() < 6 {
                continue;
            }
            let (transform_rte, eye_nm) =
                compute_rte_transform_and_eye_for_origin(raw_transform, batch.origin_nm);
            let stencil_value = if batch.clear { 0 } else { 0x02 };
            self.gl.stencil_func(ALWAYS, stencil_value, 0x02);
            self.draw_highlight_vertices(
                stencil_program,
                &batch.vertices_nm,
                &transform_rte,
                eye_nm,
            )?;
        }

        self.gl.stencil_mask(0x01);
        self.gl.stencil_func(EQUAL, 0x02, 0x02);
        self.gl.stencil_op(KEEP, KEEP, ZERO);
        for batch in batches {
            if batch.vertices_nm.len() < 6 {
                continue;
            }
            let (transform_rte, eye_nm) =
                compute_rte_transform_and_eye_for_origin(raw_transform, batch.origin_nm);
            self.draw_highlight_vertices(
                stencil_program,
                &batch.vertices_nm,
                &transform_rte,
                eye_nm,
            )?;
        }

        self.gl.stencil_mask(0x02);
        self.gl.clear_stencil(0);
        self.gl.clear(STENCIL_BUFFER_BIT);

        Ok(())
    }

    fn ensure_layer_path_region_gpu_cache(
        &mut self,
        layer_id: usize,
        sublayer_idx: usize,
    ) -> Result<(), JsValue> {
        let gl = &self.gl;
        let programs = &self.programs;
        let layer = self
            .layers
            .get_mut(layer_id)
            .and_then(Option::as_mut)
            .ok_or_else(|| JsValue::from_str("Layer not found"))?;
        if sublayer_idx >= layer.gerber_data.len() {
            return Err(JsValue::from_str(
                "Interaction path region sublayer not found",
            ));
        }
        let path_regions = &layer.gerber_data[sublayer_idx].path_regions;
        if path_regions.region_count() == 0 {
            return Ok(());
        }

        if !Self::path_region_cache_complete(&layer.buffer_caches[sublayer_idx], path_regions) {
            Self::validate_path_region_data(path_regions, sublayer_idx)?;
            Self::delete_path_region_cache(gl, &mut layer.buffer_caches[sublayer_idx]);
            let mut pending_cache = BufferCacheBuildGuard::new(gl);
            Self::create_path_region_gpu_cache(
                gl,
                programs,
                &mut pending_cache.cache,
                path_regions,
            )?;
            let cache = &mut layer.buffer_caches[sublayer_idx];
            Self::install_path_region_cache_fields(cache, pending_cache.commit());
            if !Self::path_region_cache_complete(cache, path_regions) {
                return Err(JsValue::from_str(
                    "Interaction path region GPU cache is incomplete",
                ));
            }
            layer.gerber_data[sublayer_idx]
                .path_regions
                .release_cpu_geometry();
            layer.cpu_geometry_released = true;
        }

        Ok(())
    }

    fn apply_layer_path_region_ref_to_highlight_mask(
        &mut self,
        layer_id: usize,
        path_region_ref: PathRegionRef,
        raw_transform: &[f64; 9],
        set_mask: bool,
    ) -> Result<(), JsValue> {
        self.ensure_layer_path_region_gpu_cache(layer_id, path_region_ref.sublayer_idx as usize)?;
        let layer = self.get_layer(layer_id)?;
        let data = &layer.gerber_data[path_region_ref.sublayer_idx as usize];
        let (transform, eye_nm) =
            compute_rte_transform_and_eye_for_origin(raw_transform, data.origin_nm);
        let path_regions = &data.path_regions;
        let buffer_cache = &layer.buffer_caches[path_region_ref.sublayer_idx as usize];
        self.apply_path_region_range_to_highlight_mask(
            path_regions,
            buffer_cache,
            path_region_ref.region_start as usize,
            path_region_ref.region_count as usize,
            &transform,
            eye_nm,
            set_mask,
        )
    }

    fn apply_path_region_range_to_highlight_mask(
        &self,
        path_regions: &PathRegions,
        buffer_cache: &BufferCache,
        region_start: usize,
        region_count: usize,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        set_mask: bool,
    ) -> Result<(), JsValue> {
        if region_count == 0 {
            return Ok(());
        }
        let region_end = region_start
            .checked_add(region_count)
            .ok_or_else(|| JsValue::from_str("Interaction path region range overflow"))?;
        if region_end > path_regions.region_count() {
            return Err(JsValue::from_str(
                "Interaction path region range is invalid",
            ));
        }
        let solid_color = [1.0, 1.0, 1.0, 1.0];

        for region_idx in region_start..region_end {
            let quad_start = Self::checked_path_region_quad_start(region_idx)?;

            self.gl.color_mask(false, false, false, false);
            self.gl.disable(BLEND);
            self.gl.enable(STENCIL_TEST);

            // Bit 1 is a temporary parity mask for this path region. Keep
            // bit 0, the accumulated highlight mask, untouched.
            self.gl.stencil_mask(0x02);
            self.gl.stencil_func(ALWAYS, 0, 0xff);
            self.gl.stencil_op(ZERO, ZERO, ZERO);
            self.draw_path_solid_range(
                transform,
                eye_nm,
                &solid_color,
                buffer_cache.path_clear_vao.as_ref(),
                buffer_cache.path_clear_vertex_lo_buffer.is_some(),
                quad_start,
                6,
                0.0,
            )?;

            self.gl.stencil_mask(0x02);
            self.gl.stencil_func(ALWAYS, 0, 0xff);
            self.gl.stencil_op(KEEP, KEEP, INVERT);

            let wedge_start = Self::checked_u32_to_i32(
                "highlight path wedge vertex start",
                path_regions.wedge_vertex_offsets[region_idx],
            )?;
            let wedge_end = Self::checked_u32_to_i32(
                "highlight path wedge vertex end",
                path_regions.wedge_vertex_offsets[region_idx + 1],
            )?;
            if wedge_end > wedge_start {
                self.draw_path_solid_range(
                    transform,
                    eye_nm,
                    &solid_color,
                    buffer_cache.path_wedge_vao.as_ref(),
                    buffer_cache.path_wedge_vertex_lo_buffer.is_some(),
                    wedge_start,
                    wedge_end - wedge_start,
                    0.0,
                )?;
            }

            let sector_start = Self::checked_u32_to_i32(
                "highlight path sector vertex start",
                path_regions.sector_vertex_offsets[region_idx],
            )?;
            let sector_end = Self::checked_u32_to_i32(
                "highlight path sector vertex end",
                path_regions.sector_vertex_offsets[region_idx + 1],
            )?;
            if sector_end > sector_start {
                self.draw_path_sector_range(
                    transform,
                    eye_nm,
                    buffer_cache,
                    sector_start,
                    sector_end - sector_start,
                )?;
            }

            self.gl.stencil_mask(0x01);
            if set_mask {
                self.gl.stencil_func(EQUAL, 0x03, 0x02);
                self.gl.stencil_op(KEEP, KEEP, REPLACE);
            } else {
                self.gl.stencil_func(EQUAL, 0x02, 0x02);
                self.gl.stencil_op(KEEP, KEEP, ZERO);
            }
            self.draw_path_solid_range(
                transform,
                eye_nm,
                &solid_color,
                buffer_cache.path_cover_vao.as_ref(),
                buffer_cache.path_cover_vertex_lo_buffer.is_some(),
                quad_start,
                6,
                0.0,
            )?;

            self.gl.stencil_mask(0x02);
            self.gl.stencil_func(ALWAYS, 0, 0xff);
            self.gl.stencil_op(ZERO, ZERO, ZERO);
            self.draw_path_solid_range(
                transform,
                eye_nm,
                &solid_color,
                buffer_cache.path_clear_vao.as_ref(),
                buffer_cache.path_clear_vertex_lo_buffer.is_some(),
                quad_start,
                6,
                0.0,
            )?;
        }

        Ok(())
    }

    fn bounds_rect_triangles_nm(bounds: &Boundary) -> ([i32; 12], [i64; 2]) {
        let min_x_nm = (bounds.min_x() as f64 * 1_000_000.0).round() as i64;
        let max_x_nm = (bounds.max_x() as f64 * 1_000_000.0).round() as i64;
        let min_y_nm = (bounds.min_y() as f64 * 1_000_000.0).round() as i64;
        let max_y_nm = (bounds.max_y() as f64 * 1_000_000.0).round() as i64;
        let origin_nm = [
            min_x_nm + (max_x_nm.saturating_sub(min_x_nm) + 1) / 2,
            min_y_nm + (max_y_nm.saturating_sub(min_y_nm) + 1) / 2,
        ];
        let x0 = (min_x_nm - origin_nm[0]).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let x1 = (max_x_nm - origin_nm[0]).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let y0 = (min_y_nm - origin_nm[1]).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let y1 = (max_y_nm - origin_nm[1]).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        ([x0, y0, x1, y0, x0, y1, x0, y1, x1, y0, x1, y1], origin_nm)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_interaction_highlight(
        &mut self,
        layer_id: usize,
        feature: &InteractionFeature,
        clear_features: &[&InteractionFeature],
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<(), JsValue> {
        Self::validate_finite_f64("highlight zoom_x", zoom_x)?;
        Self::validate_finite_f64("highlight zoom_y", zoom_y)?;
        Self::validate_finite_f64("highlight offset_x", offset_x)?;
        Self::validate_finite_f64("highlight offset_y", offset_y)?;
        Self::validate_finite_value("highlight bounds.min_x", feature.bounds.min_x())?;
        Self::validate_finite_value("highlight bounds.max_x", feature.bounds.max_x())?;
        Self::validate_finite_value("highlight bounds.min_y", feature.bounds.min_y())?;
        Self::validate_finite_value("highlight bounds.max_y", feature.bounds.max_y())?;

        let batches = feature.highlight_batches();
        let has_primitive_batches = batches.iter().any(|batch| batch.vertices_nm.len() >= 6);
        let path_region_ref = feature.path_region_ref;
        let has_path_regions = path_region_ref.is_some();
        if !has_primitive_batches && !has_path_regions {
            return Ok(());
        }

        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        if width == 0 || height == 0 {
            return Err(JsValue::from_str(
                "Cannot render highlight to a zero-sized canvas",
            ));
        }
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        let raw_transform = self.camera.get_transform_matrix(width, height);
        let (bounds_vertices, bounds_origin_nm) = Self::bounds_rect_triangles_nm(&feature.bounds);
        let (bounds_transform, bounds_eye_nm) =
            compute_rte_transform_and_eye_for_origin(&raw_transform, bounds_origin_nm);
        self.ensure_highlight_resources()?;

        let stencil_bits = self
            .gl
            .get_parameter(WebGl2RenderingContext::STENCIL_BITS)?
            .as_f64()
            .unwrap_or(0.0) as i32;

        self.gl
            .bind_framebuffer(WebGl2RenderingContext::FRAMEBUFFER, None);
        self.gl.viewport(0, 0, width_i32, height_i32);
        self.gl.disable(WebGl2RenderingContext::DEPTH_TEST);
        self.gl.disable(WebGl2RenderingContext::CULL_FACE);
        self.gl.color_mask(true, true, true, true);

        let render_result = (|| -> Result<(), JsValue> {
            if stencil_bits <= 0 {
                // Accurate dark/clear clipping needs stencil. Without it, skip the
                // highlight instead of drawing cleared holes as selected.
                return Ok(());
            }

            self.gl.clear_stencil(0);
            self.gl.stencil_mask(0xff);
            self.gl.clear(STENCIL_BUFFER_BIT);
            self.gl.enable(STENCIL_TEST);
            self.gl.disable(BLEND);

            if has_primitive_batches {
                let stencil_program = self
                    .highlight_stencil_program
                    .as_ref()
                    .ok_or_else(|| JsValue::from_str("Highlight stencil program unavailable"))?;
                self.apply_highlight_batches_to_mask(&batches, &raw_transform, stencil_program)?;
            }

            if let Some(path_region_ref) = path_region_ref {
                self.apply_layer_path_region_ref_to_highlight_mask(
                    layer_id,
                    path_region_ref,
                    &raw_transform,
                    true,
                )?;
            }

            for clear_feature in clear_features {
                let clear_batches = clear_feature.coverage_batches();
                if !clear_batches.is_empty() {
                    let stencil_program =
                        self.highlight_stencil_program.as_ref().ok_or_else(|| {
                            JsValue::from_str("Highlight stencil program unavailable")
                        })?;
                    self.apply_coverage_batches_to_highlight_mask(
                        &clear_batches,
                        &raw_transform,
                        stencil_program,
                    )?;
                }
                if let Some(path_region_ref) = clear_feature.path_region_ref {
                    self.apply_layer_path_region_ref_to_highlight_mask(
                        layer_id,
                        path_region_ref,
                        &raw_transform,
                        false,
                    )?;
                }
            }

            self.gl.color_mask(true, true, true, true);
            self.gl.enable(BLEND);
            self.gl.blend_equation(FUNC_ADD);
            self.gl
                .blend_func_separate(SRC_ALPHA, ONE_MINUS_SRC_ALPHA, ONE, ONE_MINUS_SRC_ALPHA);
            self.gl.stencil_func(EQUAL, 0x01, 0x01);
            self.gl.stencil_mask(0x00);
            self.gl.stencil_op(KEEP, KEEP, KEEP);
            let highlight_program = self
                .highlight_program
                .as_ref()
                .ok_or_else(|| JsValue::from_str("Highlight program unavailable"))?;
            self.draw_highlight_vertices(
                highlight_program,
                &bounds_vertices,
                &bounds_transform,
                bounds_eye_nm,
            )?;
            Ok(())
        })();

        self.gl.disable(STENCIL_TEST);
        self.gl.disable(BLEND);
        self.gl.stencil_mask(0xff);
        self.gl.color_mask(true, true, true, true);
        self.gl.bind_buffer(ARRAY_BUFFER, None);
        self.gl.bind_vertex_array(None);
        self.gl.blend_equation(FUNC_ADD);
        self.gl.blend_func(SRC_ALPHA, ONE_MINUS_SRC_ALPHA);

        render_result
    }

    /// Draw instanced triangles
    fn draw_instanced_triangles(
        &mut self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        layer_id: usize,
        sublayer_idx: usize,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Result<(), JsValue> {
        // Validate layer exists
        if layer_id >= self.layers.len() {
            return Err(JsValue::from_str("Invalid layer index"));
        }

        let program = &self.programs.triangle;
        self.gl.use_program(Some(&program.program));

        // Buffer creation/update phase (scoped to end borrow early)
        let vertex_count = {
            let layer = if let Some(l) = &mut self.layers[layer_id] {
                l
            } else {
                return Err(JsValue::from_str("Layer deallocated"));
            };

            // Check if VAO is cached for this sublayer
            if layer.buffer_caches[sublayer_idx].triangle_vao.is_none() {
                let triangles = &layer.gerber_data[sublayer_idx].triangles;
                if triangles.vertices_nm.is_empty() {
                    return Ok(());
                }
                let vertex_count = Self::checked_usize_to_i32(
                    "triangle vertex count",
                    triangles.vertices_nm.len() / 2,
                )?;
                let vertices_nm = triangles.vertices_nm.clone();
                let mut pending_cache = BufferCacheBuildGuard::new(&self.gl);

                // Create VAO
                let vao = self
                    .gl
                    .create_vertex_array()
                    .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
                self.gl.bind_vertex_array(Some(&vao));
                pending_cache.cache.triangle_vao = Some(vao);

                // Create and bind vertex buffer (hi + optional lo)
                let (vertex_buffer, vertex_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &vertices_nm,
                        program,
                        "position_hi",
                        "position_lo",
                        2,
                        0,
                    )?;
                pending_cache.cache.triangle_vertex_buffer = Some(vertex_buffer);
                pending_cache.cache.triangle_vertex_lo_buffer = vertex_lo_buffer;

                if triangles.hole_radius_nm.is_empty() {
                    Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_x_hi", 0.0)?;
                    Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_x_lo", 0.0)?;
                    Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_y_hi", 0.0)?;
                    Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_y_lo", 0.0)?;
                    Self::use_constant_vertex_attrib_1f(
                        &self.gl,
                        program,
                        "hole_radius_instance",
                        0.0,
                    )?;
                } else {
                    let (hx, hy, hr) = (
                        triangles.hole_x_nm.clone(),
                        triangles.hole_y_nm.clone(),
                        triangles.hole_radius_nm.clone(),
                    );
                    let (hole_x_buffer, hole_x_lo_buffer) =
                        Self::create_hi_lo_attrib_buffers_from_slice(
                            &self.gl,
                            &hx,
                            program,
                            "hole_x_hi",
                            "hole_x_lo",
                            1,
                            0,
                        )?;
                    pending_cache.cache.triangle_hole_x_buffer = Some(hole_x_buffer);
                    pending_cache.cache.triangle_hole_x_lo_buffer = hole_x_lo_buffer;
                    let (hole_y_buffer, hole_y_lo_buffer) =
                        Self::create_hi_lo_attrib_buffers_from_slice(
                            &self.gl,
                            &hy,
                            program,
                            "hole_y_hi",
                            "hole_y_lo",
                            1,
                            0,
                        )?;
                    pending_cache.cache.triangle_hole_y_buffer = Some(hole_y_buffer);
                    pending_cache.cache.triangle_hole_y_lo_buffer = hole_y_lo_buffer;
                    let hole_radius_buffer = Self::create_dim_f32_buffer_from_slice(
                        &self.gl,
                        &hr,
                        program,
                        "hole_radius_instance",
                        1,
                        0,
                    )?;
                    pending_cache.cache.triangle_hole_radius_buffer = Some(hole_radius_buffer);
                }

                // Unbind VAO
                self.gl.bind_vertex_array(None);
                let mut built_cache = pending_cache.commit();

                // Cache VAO and buffers for this sublayer
                let buffer_cache = &mut layer.buffer_caches[sublayer_idx];
                buffer_cache.triangle_vao = built_cache.triangle_vao.take();
                buffer_cache.triangle_vertex_count = vertex_count;
                buffer_cache.triangle_vertex_buffer = built_cache.triangle_vertex_buffer.take();
                buffer_cache.triangle_vertex_lo_buffer =
                    built_cache.triangle_vertex_lo_buffer.take();
                buffer_cache.triangle_hole_x_buffer = built_cache.triangle_hole_x_buffer.take();
                buffer_cache.triangle_hole_x_lo_buffer =
                    built_cache.triangle_hole_x_lo_buffer.take();
                buffer_cache.triangle_hole_y_buffer = built_cache.triangle_hole_y_buffer.take();
                buffer_cache.triangle_hole_y_lo_buffer =
                    built_cache.triangle_hole_y_lo_buffer.take();
                buffer_cache.triangle_hole_radius_buffer =
                    built_cache.triangle_hole_radius_buffer.take();
                layer.gerber_data[sublayer_idx]
                    .triangles
                    .release_cpu_geometry();
                layer.cpu_geometry_released = true;
            }

            layer.buffer_caches[sublayer_idx].triangle_vertex_count
        }; // Borrow ends here
        if vertex_count == 0 {
            return Ok(());
        }

        // Rendering phase (new borrow)
        let layer = self.get_layer(layer_id)?;
        let buffer_cache = &layer.buffer_caches[sublayer_idx];

        // Bind cached VAO for this sublayer
        self.gl
            .bind_vertex_array(buffer_cache.triangle_vao.as_ref());
        if buffer_cache.triangle_vertex_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_2f(&self.gl, program, "position_lo", 0.0, 0.0)?;
        }
        if buffer_cache.triangle_hole_radius_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_x_hi", 0.0)?;
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_x_lo", 0.0)?;
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_y_hi", 0.0)?;
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_y_lo", 0.0)?;
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_radius_instance", 0.0)?;
        } else {
            if buffer_cache.triangle_hole_x_lo_buffer.is_none() {
                Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_x_lo", 0.0)?;
            }
            if buffer_cache.triangle_hole_y_lo_buffer.is_none() {
                Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_y_lo", 0.0)?;
            }
        }

        // Set uniforms (only these change per frame)
        if let Some(loc) = program.uniforms.get("transform") {
            self.gl
                .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
        }
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        if let Some(loc) = program.uniforms.get("color") {
            self.gl.uniform4fv_with_f32_array(Some(loc), color);
        }
        self.set_view_feature_uniforms(
            program,
            transform,
            viewport_width,
            viewport_height,
            layer.inner_outline_pixels,
            layer.inner_outline_world,
        );

        // Draw
        self.gl.draw_arrays(TRIANGLES, 0, vertex_count);

        // Unbind VAO to prevent state leakage
        self.gl.bind_vertex_array(None);

        Ok(())
    }

    /// Draw repeated triangle mesh templates.
    fn draw_instanced_triangle_templates(
        &mut self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        layer_id: usize,
        sublayer_idx: usize,
    ) -> Result<(), JsValue> {
        if layer_id >= self.layers.len() {
            return Err(JsValue::from_str("Invalid layer index"));
        }

        let program = &self.programs.triangle_template;
        self.gl.use_program(Some(&program.program));

        let template_count = self.get_layer(layer_id)?.gerber_data[sublayer_idx]
            .triangle_templates
            .len();

        for template_idx in 0..template_count {
            let (vertex_count, instance_count) = {
                let layer = if let Some(l) = &mut self.layers[layer_id] {
                    l
                } else {
                    return Err(JsValue::from_str("Layer deallocated"));
                };

                let buffer_cache = &mut layer.buffer_caches[sublayer_idx];
                if buffer_cache.triangle_template_caches.len() < template_count {
                    buffer_cache
                        .triangle_template_caches
                        .resize_with(template_count, TriangleTemplateBufferCache::default);
                }

                if buffer_cache.triangle_template_caches[template_idx]
                    .vao
                    .is_none()
                {
                    let template =
                        &layer.gerber_data[sublayer_idx].triangle_templates[template_idx];
                    if template.vertices.is_empty() || template.instance_x_nm.is_empty() {
                        continue;
                    }

                    let vertex_count = Self::checked_usize_to_i32(
                        "triangle template vertex count",
                        template.vertices.len() / 2,
                    )?;
                    let instance_count = Self::checked_usize_to_i32(
                        "triangle template instance count",
                        template.instance_x_nm.len(),
                    )?;
                    let ix = template.instance_x_nm.clone();
                    let iy = template.instance_y_nm.clone();
                    let mut pending_cache = BufferCacheBuildGuard::new(&self.gl);
                    pending_cache
                        .cache
                        .triangle_template_caches
                        .resize_with(1, TriangleTemplateBufferCache::default);

                    let vao = self
                        .gl
                        .create_vertex_array()
                        .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
                    self.gl.bind_vertex_array(Some(&vao));
                    pending_cache.cache.triangle_template_caches[0].vao = Some(vao);

                    let vertex_buffer = self
                        .gl
                        .create_buffer()
                        .ok_or_else(|| JsValue::from_str("Failed to create vertex buffer"))?;
                    self.gl.bind_buffer(ARRAY_BUFFER, Some(&vertex_buffer));
                    pending_cache.cache.triangle_template_caches[0].vertex_buffer =
                        Some(vertex_buffer);
                    Self::upload_f32_slice_to_bound_buffer(&self.gl, &template.vertices)?;

                    let position_loc = Self::shader_attribute(program, "position")?;
                    self.gl.enable_vertex_attrib_array(position_loc);
                    self.gl
                        .vertex_attrib_pointer_with_i32(position_loc, 2, FLOAT, false, 0, 0);
                    self.gl.vertex_attrib_divisor(position_loc, 0);

                    let (instance_x_buffer, instance_x_lo_buffer) =
                        Self::create_hi_lo_attrib_buffers_from_slice(
                            &self.gl,
                            &ix,
                            program,
                            "instance_x_hi",
                            "instance_x_lo",
                            1,
                            1,
                        )?;
                    pending_cache.cache.triangle_template_caches[0].instance_x_buffer =
                        Some(instance_x_buffer);
                    pending_cache.cache.triangle_template_caches[0].instance_x_lo_buffer =
                        instance_x_lo_buffer;
                    let (instance_y_buffer, instance_y_lo_buffer) =
                        Self::create_hi_lo_attrib_buffers_from_slice(
                            &self.gl,
                            &iy,
                            program,
                            "instance_y_hi",
                            "instance_y_lo",
                            1,
                            1,
                        )?;
                    pending_cache.cache.triangle_template_caches[0].instance_y_buffer =
                        Some(instance_y_buffer);
                    pending_cache.cache.triangle_template_caches[0].instance_y_lo_buffer =
                        instance_y_lo_buffer;

                    self.gl.bind_vertex_array(None);
                    let mut built_cache = pending_cache.commit();

                    let template_cache = &mut layer.buffer_caches[sublayer_idx]
                        .triangle_template_caches[template_idx];
                    let built_template_cache = &mut built_cache.triangle_template_caches[0];
                    template_cache.vao = built_template_cache.vao.take();
                    template_cache.vertex_count = vertex_count;
                    template_cache.instance_count = instance_count;
                    template_cache.vertex_buffer = built_template_cache.vertex_buffer.take();
                    template_cache.instance_x_buffer =
                        built_template_cache.instance_x_buffer.take();
                    template_cache.instance_x_lo_buffer =
                        built_template_cache.instance_x_lo_buffer.take();
                    template_cache.instance_y_buffer =
                        built_template_cache.instance_y_buffer.take();
                    template_cache.instance_y_lo_buffer =
                        built_template_cache.instance_y_lo_buffer.take();

                    layer.gerber_data[sublayer_idx].triangle_templates[template_idx]
                        .release_cpu_geometry();
                    layer.cpu_geometry_released = true;
                }

                let template_cache =
                    &layer.buffer_caches[sublayer_idx].triangle_template_caches[template_idx];
                (template_cache.vertex_count, template_cache.instance_count)
            };

            if vertex_count == 0 || instance_count == 0 {
                continue;
            }

            let layer = self.get_layer(layer_id)?;
            let template_cache =
                &layer.buffer_caches[sublayer_idx].triangle_template_caches[template_idx];

            self.gl.bind_vertex_array(template_cache.vao.as_ref());
            if template_cache.instance_x_lo_buffer.is_none() {
                Self::use_constant_vertex_attrib_1f(&self.gl, program, "instance_x_lo", 0.0)?;
            }
            if template_cache.instance_y_lo_buffer.is_none() {
                Self::use_constant_vertex_attrib_1f(&self.gl, program, "instance_y_lo", 0.0)?;
            }
            if let Some(loc) = program.uniforms.get("transform") {
                self.gl
                    .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
            }
            Self::set_eye_uniforms(&self.gl, program, eye_nm);
            if let Some(loc) = program.uniforms.get("color") {
                self.gl.uniform4fv_with_f32_array(Some(loc), color);
            }

            self.gl
                .draw_arrays_instanced(TRIANGLES, 0, vertex_count, instance_count);
            self.gl.bind_vertex_array(None);
        }

        Ok(())
    }

    /// Draw instanced straight line bodies.
    fn draw_instanced_lines(
        &mut self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        layer_id: usize,
        sublayer_idx: usize,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Result<(), JsValue> {
        let program = &self.programs.line;
        self.gl.use_program(Some(&program.program));

        let instance_count = {
            let layer = self.layers[layer_id]
                .as_mut()
                .ok_or_else(|| JsValue::from_str("Layer not found"))?;

            if layer.buffer_caches[sublayer_idx].line_vao.is_none() {
                let lines = &layer.gerber_data[sublayer_idx].lines;
                if lines.start_x_nm.is_empty() {
                    return Ok(());
                }
                let instance_count =
                    Self::checked_usize_to_i32("line instance count", lines.start_x_nm.len())?;
                let sx = lines.start_x_nm.clone();
                let sy = lines.start_y_nm.clone();
                let ex = lines.end_x_nm.clone();
                let ey = lines.end_y_nm.clone();
                let w = lines.width_nm.clone();
                let mut pending_cache = BufferCacheBuildGuard::new(&self.gl);

                let vao = self
                    .gl
                    .create_vertex_array()
                    .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
                self.gl.bind_vertex_array(Some(&vao));
                pending_cache.cache.line_vao = Some(vao);
                self.gl.bind_buffer(ARRAY_BUFFER, Some(&self.quad_buffer));
                let position_loc = Self::shader_attribute(program, "position")?;
                self.gl.enable_vertex_attrib_array(position_loc);
                self.gl
                    .vertex_attrib_pointer_with_i32(position_loc, 2, FLOAT, false, 0, 0);
                self.gl.vertex_attrib_divisor(position_loc, 0);

                let (start_x_buffer, start_x_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &sx,
                        program,
                        "start_x_hi",
                        "start_x_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.line_start_x_buffer = Some(start_x_buffer);
                pending_cache.cache.line_start_x_lo_buffer = start_x_lo_buffer;
                let (start_y_buffer, start_y_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &sy,
                        program,
                        "start_y_hi",
                        "start_y_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.line_start_y_buffer = Some(start_y_buffer);
                pending_cache.cache.line_start_y_lo_buffer = start_y_lo_buffer;
                let (end_x_buffer, end_x_lo_buffer) = Self::create_hi_lo_attrib_buffers_from_slice(
                    &self.gl, &ex, program, "end_x_hi", "end_x_lo", 1, 1,
                )?;
                pending_cache.cache.line_end_x_buffer = Some(end_x_buffer);
                pending_cache.cache.line_end_x_lo_buffer = end_x_lo_buffer;
                let (end_y_buffer, end_y_lo_buffer) = Self::create_hi_lo_attrib_buffers_from_slice(
                    &self.gl, &ey, program, "end_y_hi", "end_y_lo", 1, 1,
                )?;
                pending_cache.cache.line_end_y_buffer = Some(end_y_buffer);
                pending_cache.cache.line_end_y_lo_buffer = end_y_lo_buffer;
                let width_buffer = Self::create_dim_f32_buffer_from_slice(
                    &self.gl,
                    &w,
                    program,
                    "width_instance",
                    1,
                    1,
                )?;
                pending_cache.cache.line_width_buffer = Some(width_buffer);

                self.gl.bind_vertex_array(None);
                let mut built_cache = pending_cache.commit();

                let buffer_cache = &mut layer.buffer_caches[sublayer_idx];
                buffer_cache.line_vao = built_cache.line_vao.take();
                buffer_cache.line_instance_count = instance_count;
                buffer_cache.line_start_x_buffer = built_cache.line_start_x_buffer.take();
                buffer_cache.line_start_x_lo_buffer = built_cache.line_start_x_lo_buffer.take();
                buffer_cache.line_start_y_buffer = built_cache.line_start_y_buffer.take();
                buffer_cache.line_start_y_lo_buffer = built_cache.line_start_y_lo_buffer.take();
                buffer_cache.line_end_x_buffer = built_cache.line_end_x_buffer.take();
                buffer_cache.line_end_x_lo_buffer = built_cache.line_end_x_lo_buffer.take();
                buffer_cache.line_end_y_buffer = built_cache.line_end_y_buffer.take();
                buffer_cache.line_end_y_lo_buffer = built_cache.line_end_y_lo_buffer.take();
                buffer_cache.line_width_buffer = built_cache.line_width_buffer.take();
                layer.gerber_data[sublayer_idx].lines.release_cpu_geometry();
                layer.cpu_geometry_released = true;
            }

            layer.buffer_caches[sublayer_idx].line_instance_count
        };
        if instance_count == 0 {
            return Ok(());
        }

        let layer = self.get_layer(layer_id)?;
        let buffer_cache = &layer.buffer_caches[sublayer_idx];
        self.gl.bind_vertex_array(buffer_cache.line_vao.as_ref());
        if buffer_cache.line_start_x_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "start_x_lo", 0.0)?;
        }
        if buffer_cache.line_start_y_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "start_y_lo", 0.0)?;
        }
        if buffer_cache.line_end_x_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "end_x_lo", 0.0)?;
        }
        if buffer_cache.line_end_y_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "end_y_lo", 0.0)?;
        }

        if let Some(loc) = program.uniforms.get("transform") {
            self.gl
                .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
        }
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        if let Some(loc) = program.uniforms.get("color") {
            self.gl.uniform4fv_with_f32_array(Some(loc), color);
        }
        let layer = self.get_layer(layer_id)?;
        self.set_view_feature_uniforms(
            program,
            transform,
            viewport_width,
            viewport_height,
            layer.inner_outline_pixels,
            layer.inner_outline_world,
        );

        let analytic = self.mask_pass_analytic_edges;
        if analytic {
            self.gl
                .disable(WebGl2RenderingContext::SAMPLE_ALPHA_TO_COVERAGE);
        }
        self.gl
            .draw_arrays_instanced(TRIANGLES, 0, 6, instance_count);
        if analytic {
            self.gl
                .enable(WebGl2RenderingContext::SAMPLE_ALPHA_TO_COVERAGE);
        }
        self.gl.bind_vertex_array(None);

        Ok(())
    }

    /// Draw instanced circles
    fn draw_instanced_circles(
        &mut self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        layer_id: usize,
        sublayer_idx: usize,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Result<(), JsValue> {
        let instance_count = {
            let layer = self.layers[layer_id]
                .as_mut()
                .ok_or_else(|| JsValue::from_str("Layer not found"))?;

            if layer.buffer_caches[sublayer_idx].circle_vao.is_none() {
                let circles = &layer.gerber_data[sublayer_idx].circles;
                if circles.x_nm.is_empty() {
                    return Ok(());
                }
                let instance_count =
                    Self::checked_usize_to_i32("circle instance count", circles.x_nm.len())?;
                let cx = circles.x_nm.clone();
                let cy = circles.y_nm.clone();
                let rad = circles.radius_nm.clone();
                let hx = circles.hole_x_nm.clone();
                let hy = circles.hole_y_nm.clone();
                let hr = circles.hole_radius_nm.clone();
                let has_holes = !hr.is_empty();
                let program = if has_holes {
                    &self.programs.circle_holed
                } else {
                    &self.programs.circle
                };
                self.gl.use_program(Some(&program.program));
                let mut pending_cache = BufferCacheBuildGuard::new(&self.gl);

                // Create VAO
                let vao = self
                    .gl
                    .create_vertex_array()
                    .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
                self.gl.bind_vertex_array(Some(&vao));
                pending_cache.cache.circle_vao = Some(vao);

                // Bind shared quad buffer for position attribute
                self.gl.bind_buffer(ARRAY_BUFFER, Some(&self.quad_buffer));
                let position_loc = Self::shader_attribute(program, "position")?;
                self.gl.enable_vertex_attrib_array(position_loc);
                self.gl
                    .vertex_attrib_pointer_with_i32(position_loc, 2, FLOAT, false, 0, 0);
                self.gl.vertex_attrib_divisor(position_loc, 0);

                let (center_x_buffer, center_x_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &cx,
                        program,
                        "center_x_hi",
                        "center_x_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.circle_center_x_buffer = Some(center_x_buffer);
                pending_cache.cache.circle_center_x_lo_buffer = center_x_lo_buffer;
                let (center_y_buffer, center_y_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &cy,
                        program,
                        "center_y_hi",
                        "center_y_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.circle_center_y_buffer = Some(center_y_buffer);
                pending_cache.cache.circle_center_y_lo_buffer = center_y_lo_buffer;
                let radius_buffer = Self::create_dim_f32_buffer_from_slice(
                    &self.gl,
                    &rad,
                    program,
                    "radius_instance",
                    1,
                    1,
                )?;
                pending_cache.cache.circle_radius_buffer = Some(radius_buffer);
                if has_holes {
                    let (hole_x_buffer, hole_x_lo_buffer) =
                        Self::create_hi_lo_attrib_buffers_from_slice(
                            &self.gl,
                            &hx,
                            program,
                            "hole_x_hi",
                            "hole_x_lo",
                            1,
                            1,
                        )?;
                    pending_cache.cache.circle_hole_x_buffer = Some(hole_x_buffer);
                    pending_cache.cache.circle_hole_x_lo_buffer = hole_x_lo_buffer;
                    let (hole_y_buffer, hole_y_lo_buffer) =
                        Self::create_hi_lo_attrib_buffers_from_slice(
                            &self.gl,
                            &hy,
                            program,
                            "hole_y_hi",
                            "hole_y_lo",
                            1,
                            1,
                        )?;
                    pending_cache.cache.circle_hole_y_buffer = Some(hole_y_buffer);
                    pending_cache.cache.circle_hole_y_lo_buffer = hole_y_lo_buffer;
                    let hole_radius_buffer = Self::create_dim_f32_buffer_from_slice(
                        &self.gl,
                        &hr,
                        program,
                        "hole_radius_instance",
                        1,
                        1,
                    )?;
                    pending_cache.cache.circle_hole_radius_buffer = Some(hole_radius_buffer);
                }

                // Unbind VAO
                self.gl.bind_vertex_array(None);
                let mut built_cache = pending_cache.commit();

                // Cache VAO and buffers for this sublayer
                let buffer_cache = &mut layer.buffer_caches[sublayer_idx];
                buffer_cache.circle_vao = built_cache.circle_vao.take();
                buffer_cache.circle_instance_count = instance_count;
                buffer_cache.circle_center_x_buffer = built_cache.circle_center_x_buffer.take();
                buffer_cache.circle_center_x_lo_buffer =
                    built_cache.circle_center_x_lo_buffer.take();
                buffer_cache.circle_center_y_buffer = built_cache.circle_center_y_buffer.take();
                buffer_cache.circle_center_y_lo_buffer =
                    built_cache.circle_center_y_lo_buffer.take();
                buffer_cache.circle_radius_buffer = built_cache.circle_radius_buffer.take();
                buffer_cache.circle_hole_x_buffer = built_cache.circle_hole_x_buffer.take();
                buffer_cache.circle_hole_x_lo_buffer = built_cache.circle_hole_x_lo_buffer.take();
                buffer_cache.circle_hole_y_buffer = built_cache.circle_hole_y_buffer.take();
                buffer_cache.circle_hole_y_lo_buffer = built_cache.circle_hole_y_lo_buffer.take();
                buffer_cache.circle_hole_radius_buffer =
                    built_cache.circle_hole_radius_buffer.take();
                layer.gerber_data[sublayer_idx]
                    .circles
                    .release_cpu_geometry();
                layer.cpu_geometry_released = true;
            }

            layer.buffer_caches[sublayer_idx].circle_instance_count
        };
        if instance_count == 0 {
            return Ok(());
        }

        // Re-get immutable reference for rendering
        let layer = self.get_layer(layer_id)?;
        let buffer_cache = &layer.buffer_caches[sublayer_idx];
        let has_holes = buffer_cache.circle_hole_radius_buffer.is_some();
        let program = if has_holes {
            &self.programs.circle_holed
        } else {
            &self.programs.circle
        };
        self.gl.use_program(Some(&program.program));

        // Bind cached VAO for this sublayer
        self.gl.bind_vertex_array(buffer_cache.circle_vao.as_ref());
        if buffer_cache.circle_center_x_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "center_x_lo", 0.0)?;
        }
        if buffer_cache.circle_center_y_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "center_y_lo", 0.0)?;
        }
        if has_holes {
            if buffer_cache.circle_hole_x_lo_buffer.is_none() {
                Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_x_lo", 0.0)?;
            }
            if buffer_cache.circle_hole_y_lo_buffer.is_none() {
                Self::use_constant_vertex_attrib_1f(&self.gl, program, "hole_y_lo", 0.0)?;
            }
        }

        // Set uniforms (only these change per frame)
        if let Some(loc) = program.uniforms.get("transform") {
            self.gl
                .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
        }
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        if let Some(loc) = program.uniforms.get("color") {
            self.gl.uniform4fv_with_f32_array(Some(loc), color);
        }
        let layer = self.get_layer(layer_id)?;
        self.set_view_feature_uniforms(
            program,
            transform,
            viewport_width,
            viewport_height,
            layer.inner_outline_pixels,
            layer.inner_outline_world,
        );

        // Draw
        self.gl
            .draw_arrays_instanced(TRIANGLES, 0, 6, instance_count);

        // Unbind VAO to prevent state leakage
        self.gl.bind_vertex_array(None);

        Ok(())
    }

    /// Draw instanced arcs
    fn draw_instanced_arcs(
        &mut self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        layer_id: usize,
        sublayer_idx: usize,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Result<(), JsValue> {
        let program = &self.programs.arc;
        self.gl.use_program(Some(&program.program));

        let instance_count = {
            let layer = self.layers[layer_id]
                .as_mut()
                .ok_or_else(|| JsValue::from_str("Layer not found"))?;

            if layer.buffer_caches[sublayer_idx].arc_vao.is_none() {
                let arcs = &layer.gerber_data[sublayer_idx].arcs;
                if arcs.x_nm.is_empty() {
                    return Ok(());
                }
                let instance_count =
                    Self::checked_usize_to_i32("arc instance count", arcs.x_nm.len())?;
                let cx = arcs.x_nm.clone();
                let cy = arcs.y_nm.clone();
                let rad = arcs.radius_nm.clone();
                let thick = arcs.thickness_nm.clone();
                let sa = arcs.start_angle.clone();
                let sw = arcs.sweep_angle.clone();
                let mut pending_cache = BufferCacheBuildGuard::new(&self.gl);

                // Create VAO
                let vao = self
                    .gl
                    .create_vertex_array()
                    .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
                self.gl.bind_vertex_array(Some(&vao));
                pending_cache.cache.arc_vao = Some(vao);

                // Bind shared quad buffer for position attribute
                self.gl.bind_buffer(ARRAY_BUFFER, Some(&self.quad_buffer));
                let position_loc = Self::shader_attribute(program, "position")?;
                self.gl.enable_vertex_attrib_array(position_loc);
                self.gl
                    .vertex_attrib_pointer_with_i32(position_loc, 2, FLOAT, false, 0, 0);
                self.gl.vertex_attrib_divisor(position_loc, 0);

                let (center_x_buffer, center_x_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &cx,
                        program,
                        "center_x_hi",
                        "center_x_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.arc_center_x_buffer = Some(center_x_buffer);
                pending_cache.cache.arc_center_x_lo_buffer = center_x_lo_buffer;
                let (center_y_buffer, center_y_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &cy,
                        program,
                        "center_y_hi",
                        "center_y_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.arc_center_y_buffer = Some(center_y_buffer);
                pending_cache.cache.arc_center_y_lo_buffer = center_y_lo_buffer;
                let radius_buffer = Self::create_dim_f32_buffer_from_slice(
                    &self.gl,
                    &rad,
                    program,
                    "radius_instance",
                    1,
                    1,
                )?;
                pending_cache.cache.arc_radius_buffer = Some(radius_buffer);
                let start_angle_buffer =
                    Self::create_instance_buffer(&self.gl, &sa, program, "startAngle_instance", 1)?;
                pending_cache.cache.arc_start_angle_buffer = Some(start_angle_buffer);
                let sweep_angle_buffer =
                    Self::create_instance_buffer(&self.gl, &sw, program, "sweepAngle_instance", 1)?;
                pending_cache.cache.arc_sweep_angle_buffer = Some(sweep_angle_buffer);
                let thickness_buffer = Self::create_dim_f32_buffer_from_slice(
                    &self.gl,
                    &thick,
                    program,
                    "thickness_instance",
                    1,
                    1,
                )?;
                pending_cache.cache.arc_thickness_buffer = Some(thickness_buffer);

                // Unbind VAO
                self.gl.bind_vertex_array(None);
                let mut built_cache = pending_cache.commit();

                // Cache VAO and buffers for this sublayer
                let buffer_cache = &mut layer.buffer_caches[sublayer_idx];
                buffer_cache.arc_vao = built_cache.arc_vao.take();
                buffer_cache.arc_instance_count = instance_count;
                buffer_cache.arc_center_x_buffer = built_cache.arc_center_x_buffer.take();
                buffer_cache.arc_center_x_lo_buffer = built_cache.arc_center_x_lo_buffer.take();
                buffer_cache.arc_center_y_buffer = built_cache.arc_center_y_buffer.take();
                buffer_cache.arc_center_y_lo_buffer = built_cache.arc_center_y_lo_buffer.take();
                buffer_cache.arc_radius_buffer = built_cache.arc_radius_buffer.take();
                buffer_cache.arc_start_angle_buffer = built_cache.arc_start_angle_buffer.take();
                buffer_cache.arc_sweep_angle_buffer = built_cache.arc_sweep_angle_buffer.take();
                buffer_cache.arc_thickness_buffer = built_cache.arc_thickness_buffer.take();
                layer.gerber_data[sublayer_idx].arcs.release_cpu_geometry();
                layer.cpu_geometry_released = true;
            }

            layer.buffer_caches[sublayer_idx].arc_instance_count
        };
        if instance_count == 0 {
            return Ok(());
        }

        // Re-get immutable reference for rendering
        let layer = self.get_layer(layer_id)?;
        let buffer_cache = &layer.buffer_caches[sublayer_idx];

        // Bind cached VAO for this sublayer
        self.gl.bind_vertex_array(buffer_cache.arc_vao.as_ref());
        if buffer_cache.arc_center_x_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "center_x_lo", 0.0)?;
        }
        if buffer_cache.arc_center_y_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "center_y_lo", 0.0)?;
        }

        // Set uniforms (only these change per frame)
        if let Some(loc) = program.uniforms.get("transform") {
            self.gl
                .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
        }
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        if let Some(loc) = program.uniforms.get("color") {
            self.gl.uniform4fv_with_f32_array(Some(loc), color);
        }
        let layer = self.get_layer(layer_id)?;
        self.set_view_feature_uniforms(
            program,
            transform,
            viewport_width,
            viewport_height,
            layer.inner_outline_pixels,
            layer.inner_outline_world,
        );

        // Draw
        self.gl
            .draw_arrays_instanced(TRIANGLES, 0, 6, instance_count);

        // Unbind VAO to prevent state leakage
        self.gl.bind_vertex_array(None);

        Ok(())
    }

    /// Draw instanced thermals
    fn draw_instanced_thermals(
        &mut self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        layer_id: usize,
        sublayer_idx: usize,
    ) -> Result<(), JsValue> {
        let program = &self.programs.thermal;
        self.gl.use_program(Some(&program.program));

        let instance_count = {
            let layer = self.layers[layer_id]
                .as_mut()
                .ok_or_else(|| JsValue::from_str("Layer not found"))?;

            if layer.buffer_caches[sublayer_idx].thermal_vao.is_none() {
                let thermals = &layer.gerber_data[sublayer_idx].thermals;
                if thermals.x_nm.is_empty() {
                    return Ok(());
                }
                let instance_count =
                    Self::checked_usize_to_i32("thermal instance count", thermals.x_nm.len())?;
                let cx = thermals.x_nm.clone();
                let cy = thermals.y_nm.clone();
                let od = thermals.outer_diameter_nm.clone();
                let id = thermals.inner_diameter_nm.clone();
                let gap = thermals.gap_thickness_nm.clone();
                let rot = thermals.rotation.clone();
                let mut pending_cache = BufferCacheBuildGuard::new(&self.gl);

                // Create VAO
                let vao = self
                    .gl
                    .create_vertex_array()
                    .ok_or_else(|| JsValue::from_str("Failed to create VAO"))?;
                self.gl.bind_vertex_array(Some(&vao));
                pending_cache.cache.thermal_vao = Some(vao);

                // Bind shared quad buffer for position attribute
                self.gl.bind_buffer(ARRAY_BUFFER, Some(&self.quad_buffer));
                let position_loc = Self::shader_attribute(program, "position")?;
                self.gl.enable_vertex_attrib_array(position_loc);
                self.gl
                    .vertex_attrib_pointer_with_i32(position_loc, 2, FLOAT, false, 0, 0);
                self.gl.vertex_attrib_divisor(position_loc, 0);

                let (center_x_buffer, center_x_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &cx,
                        program,
                        "center_x_hi",
                        "center_x_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.thermal_center_x_buffer = Some(center_x_buffer);
                pending_cache.cache.thermal_center_x_lo_buffer = center_x_lo_buffer;
                let (center_y_buffer, center_y_lo_buffer) =
                    Self::create_hi_lo_attrib_buffers_from_slice(
                        &self.gl,
                        &cy,
                        program,
                        "center_y_hi",
                        "center_y_lo",
                        1,
                        1,
                    )?;
                pending_cache.cache.thermal_center_y_buffer = Some(center_y_buffer);
                pending_cache.cache.thermal_center_y_lo_buffer = center_y_lo_buffer;
                let outer_diameter_buffer = Self::create_dim_f32_buffer_from_slice(
                    &self.gl,
                    &od,
                    program,
                    "outer_diameter_instance",
                    1,
                    1,
                )?;
                pending_cache.cache.thermal_outer_diameter_buffer = Some(outer_diameter_buffer);
                let inner_diameter_buffer = Self::create_dim_f32_buffer_from_slice(
                    &self.gl,
                    &id,
                    program,
                    "inner_diameter_instance",
                    1,
                    1,
                )?;
                pending_cache.cache.thermal_inner_diameter_buffer = Some(inner_diameter_buffer);
                let gap_thickness_buffer = Self::create_dim_f32_buffer_from_slice(
                    &self.gl,
                    &gap,
                    program,
                    "gap_thickness_instance",
                    1,
                    1,
                )?;
                pending_cache.cache.thermal_gap_thickness_buffer = Some(gap_thickness_buffer);
                let rotation_buffer =
                    Self::create_instance_buffer(&self.gl, &rot, program, "rotation_instance", 1)?;
                pending_cache.cache.thermal_rotation_buffer = Some(rotation_buffer);

                // Unbind VAO
                self.gl.bind_vertex_array(None);
                let mut built_cache = pending_cache.commit();

                // Cache VAO and buffers for this sublayer
                let buffer_cache = &mut layer.buffer_caches[sublayer_idx];
                buffer_cache.thermal_vao = built_cache.thermal_vao.take();
                buffer_cache.thermal_instance_count = instance_count;
                buffer_cache.thermal_center_x_buffer = built_cache.thermal_center_x_buffer.take();
                buffer_cache.thermal_center_x_lo_buffer =
                    built_cache.thermal_center_x_lo_buffer.take();
                buffer_cache.thermal_center_y_buffer = built_cache.thermal_center_y_buffer.take();
                buffer_cache.thermal_center_y_lo_buffer =
                    built_cache.thermal_center_y_lo_buffer.take();
                buffer_cache.thermal_outer_diameter_buffer =
                    built_cache.thermal_outer_diameter_buffer.take();
                buffer_cache.thermal_inner_diameter_buffer =
                    built_cache.thermal_inner_diameter_buffer.take();
                buffer_cache.thermal_gap_thickness_buffer =
                    built_cache.thermal_gap_thickness_buffer.take();
                buffer_cache.thermal_rotation_buffer = built_cache.thermal_rotation_buffer.take();
                layer.gerber_data[sublayer_idx]
                    .thermals
                    .release_cpu_geometry();
                layer.cpu_geometry_released = true;
            }

            layer.buffer_caches[sublayer_idx].thermal_instance_count
        };
        if instance_count == 0 {
            return Ok(());
        }

        // Re-get immutable reference for rendering
        let layer = self.get_layer(layer_id)?;
        let buffer_cache = &layer.buffer_caches[sublayer_idx];

        // Bind cached VAO for this sublayer
        self.gl.bind_vertex_array(buffer_cache.thermal_vao.as_ref());
        if buffer_cache.thermal_center_x_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "center_x_lo", 0.0)?;
        }
        if buffer_cache.thermal_center_y_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_1f(&self.gl, program, "center_y_lo", 0.0)?;
        }

        // Set uniforms (only transform, u_eye_hi/u_eye_lo, and color)
        if let Some(loc) = program.uniforms.get("transform") {
            self.gl
                .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
        }
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        if let Some(loc) = program.uniforms.get("color") {
            self.gl.uniform4fv_with_f32_array(Some(loc), color);
        }

        // Draw
        self.gl
            .draw_arrays_instanced(TRIANGLES, 0, 6, instance_count);

        // Unbind VAO to prevent state leakage
        self.gl.bind_vertex_array(None);

        Ok(())
    }

    fn draw_path_regions(
        &mut self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        layer_id: usize,
        sublayer_idx: usize,
    ) -> Result<(), JsValue> {
        let region_count = {
            let layer = self.layers[layer_id]
                .as_mut()
                .ok_or_else(|| JsValue::from_str("Layer not found"))?;
            let path_regions = &layer.gerber_data[sublayer_idx].path_regions;
            let region_count = path_regions.region_count();
            if region_count == 0 {
                return Ok(());
            }

            if !Self::path_region_cache_complete(&layer.buffer_caches[sublayer_idx], path_regions) {
                Self::validate_path_region_data(path_regions, sublayer_idx)?;
                Self::delete_path_region_cache(&self.gl, &mut layer.buffer_caches[sublayer_idx]);
                let mut pending_cache = BufferCacheBuildGuard::new(&self.gl);
                Self::create_path_region_gpu_cache(
                    &self.gl,
                    &self.programs,
                    &mut pending_cache.cache,
                    path_regions,
                )?;
                let cache = &mut layer.buffer_caches[sublayer_idx];
                Self::install_path_region_cache_fields(cache, pending_cache.commit());
                if !Self::path_region_cache_complete(cache, path_regions) {
                    return Err(JsValue::from_str("Path region GPU cache is incomplete"));
                }
                layer.gerber_data[sublayer_idx]
                    .path_regions
                    .release_cpu_geometry();
                layer.cpu_geometry_released = true;
            }

            region_count
        };

        let layer = self.get_layer(layer_id)?;
        let path_regions = &layer.gerber_data[sublayer_idx].path_regions;
        let buffer_cache = &layer.buffer_caches[sublayer_idx];

        let bounds_padding = if self.mask_pass_analytic_edges {
            let (width, height) = self.get_canvas_size()?;
            0.5 / weakest_pixels_per_world(transform, width, height)
        } else {
            0.0
        };
        self.gl.enable(STENCIL_TEST);
        self.gl.stencil_mask(0xff);
        self.gl.clear_stencil(0);
        self.gl.clear(STENCIL_BUFFER_BIT);

        let result = (|| {
            for region_idx in 0..region_count {
                self.gl.color_mask(false, false, false, false);
                self.gl.stencil_func(ALWAYS, 0, 0xff);
                self.gl.stencil_op(KEEP, KEEP, INVERT);

                let wedge_start = Self::checked_u32_to_i32(
                    "path wedge vertex start",
                    path_regions.wedge_vertex_offsets[region_idx],
                )?;
                let wedge_end = Self::checked_u32_to_i32(
                    "path wedge vertex end",
                    path_regions.wedge_vertex_offsets[region_idx + 1],
                )?;
                if wedge_end > wedge_start {
                    self.draw_path_solid_range(
                        transform,
                        eye_nm,
                        color,
                        buffer_cache.path_wedge_vao.as_ref(),
                        buffer_cache.path_wedge_vertex_lo_buffer.is_some(),
                        wedge_start,
                        wedge_end - wedge_start,
                        0.0,
                    )?;
                }

                let sector_start = Self::checked_u32_to_i32(
                    "path sector vertex start",
                    path_regions.sector_vertex_offsets[region_idx],
                )?;
                let sector_end = Self::checked_u32_to_i32(
                    "path sector vertex end",
                    path_regions.sector_vertex_offsets[region_idx + 1],
                )?;
                if sector_end > sector_start {
                    self.draw_path_sector_range(
                        transform,
                        eye_nm,
                        buffer_cache,
                        sector_start,
                        sector_end - sector_start,
                    )?;
                }

                self.gl.color_mask(true, true, true, true);
                self.gl.stencil_func(NOTEQUAL, 0, 0xff);
                self.gl.stencil_op(KEEP, KEEP, KEEP);

                self.draw_path_solid_range(
                    transform,
                    eye_nm,
                    color,
                    buffer_cache.path_clear_vao.as_ref(),
                    buffer_cache.path_clear_vertex_lo_buffer.is_some(),
                    Self::checked_path_region_quad_start(region_idx)?,
                    6,
                    bounds_padding,
                )?;

                self.gl.color_mask(false, false, false, false);
                self.gl.stencil_func(ALWAYS, 0, 0xff);
                self.gl.stencil_op(ZERO, ZERO, ZERO);
                self.draw_path_solid_range(
                    transform,
                    eye_nm,
                    color,
                    buffer_cache.path_clear_vao.as_ref(),
                    buffer_cache.path_clear_vertex_lo_buffer.is_some(),
                    Self::checked_path_region_quad_start(region_idx)?,
                    6,
                    bounds_padding,
                )?;
            }

            Ok(())
        })();

        self.gl.disable(STENCIL_TEST);
        self.gl.color_mask(true, true, true, true);
        self.gl.bind_vertex_array(None);
        result
    }

    fn create_path_region_gpu_cache(
        gl: &WebGl2RenderingContext,
        programs: &ShaderPrograms,
        buffer_cache: &mut BufferCache,
        path_regions: &PathRegions,
    ) -> Result<(), JsValue> {
        if !path_regions.wedge_vertices_nm.is_empty() {
            buffer_cache.path_wedge_vertex_count = Self::checked_usize_to_i32(
                "path region wedge vertex count",
                path_regions.wedge_vertices_nm.len() / 2,
            )?;
            let vao = gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path wedge VAO"))?;
            gl.bind_vertex_array(Some(&vao));
            buffer_cache.path_wedge_vao = Some(vao);
            let (hi_buffer, lo_buffer) = Self::create_hi_lo_attrib_buffers_from_slice(
                gl,
                &path_regions.wedge_vertices_nm,
                &programs.path_solid,
                "position_hi",
                "position_lo",
                2,
                0,
            )?;
            buffer_cache.path_wedge_vertex_buffer = Some(hi_buffer);
            buffer_cache.path_wedge_vertex_lo_buffer = lo_buffer;
        }

        if !path_regions.sector_vertices_nm.is_empty() {
            buffer_cache.path_sector_vertex_count = Self::checked_usize_to_i32(
                "path region sector vertex count",
                path_regions.sector_vertices_nm.len() / PATH_SECTOR_VERTEX_FLOATS,
            )?;
            let vao = gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path sector VAO"))?;
            gl.bind_vertex_array(Some(&vao));
            buffer_cache.path_sector_vao = Some(vao);
            let (hi_buffer, lo_buffer) = Self::create_path_sector_buffers_from_slice(
                gl,
                &programs.path_sector,
                &path_regions.sector_vertices_nm,
            )?;
            buffer_cache.path_sector_vertex_buffer = Some(hi_buffer);
            buffer_cache.path_sector_vertex_lo_buffer = lo_buffer;
        }

        if !path_regions.cover_vertices_nm.is_empty() {
            buffer_cache.path_cover_vertex_count = Self::checked_usize_to_i32(
                "path region cover vertex count",
                path_regions.cover_vertices_nm.len() / 2,
            )?;
            let vao = gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path cover VAO"))?;
            gl.bind_vertex_array(Some(&vao));
            buffer_cache.path_cover_vao = Some(vao);
            let (hi_buffer, lo_buffer) = Self::create_hi_lo_attrib_buffers_from_slice(
                gl,
                &path_regions.cover_vertices_nm,
                &programs.path_solid,
                "position_hi",
                "position_lo",
                2,
                0,
            )?;
            buffer_cache.path_cover_vertex_buffer = Some(hi_buffer);
            buffer_cache.path_cover_vertex_lo_buffer = lo_buffer;
        }

        if !path_regions.clear_vertices_nm.is_empty() {
            buffer_cache.path_clear_vertex_count = Self::checked_usize_to_i32(
                "path region clear vertex count",
                path_regions.clear_vertices_nm.len() / 2,
            )?;
            let vao = gl
                .create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create path clear VAO"))?;
            gl.bind_vertex_array(Some(&vao));
            buffer_cache.path_clear_vao = Some(vao);
            let (hi_buffer, lo_buffer) = Self::create_hi_lo_attrib_buffers_from_slice(
                gl,
                &path_regions.clear_vertices_nm,
                &programs.path_solid,
                "position_hi",
                "position_lo",
                2,
                0,
            )?;
            buffer_cache.path_clear_vertex_buffer = Some(hi_buffer);
            buffer_cache.path_clear_vertex_lo_buffer = lo_buffer;
        }

        gl.bind_vertex_array(None);
        Ok(())
    }

    fn create_path_sector_buffers_from_slice(
        gl: &WebGl2RenderingContext,
        program: &ShaderProgram,
        data: &[i32],
    ) -> Result<(WebGlBuffer, Option<WebGlBuffer>), JsValue> {
        let (hi, lo) = Self::split_path_sector_hi_lo(data);
        let hi_buffer = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("Failed to create path sector buffer"))?;
        gl.bind_buffer(ARRAY_BUFFER, Some(&hi_buffer));
        let stride = (PATH_SECTOR_VERTEX_FLOATS * 4) as i32;
        let hi_result = (|| {
            Self::upload_f32_slice_to_bound_buffer(gl, &hi)?;
            Self::enable_interleaved_f32_attribute(gl, program, "position_hi", 2, stride, 0)?;
            Self::enable_interleaved_f32_attribute(gl, program, "center_hi", 2, stride, 2 * 4)?;
            Self::enable_interleaved_f32_attribute(gl, program, "radius", 1, stride, 4 * 4)?;
            Ok(())
        })();
        if let Err(error) = hi_result {
            gl.bind_buffer(ARRAY_BUFFER, None);
            gl.delete_buffer(Some(&hi_buffer));
            return Err(error);
        }

        let lo_buffer = if let Some(lo_data) = lo {
            let buffer = match gl.create_buffer() {
                Some(b) => b,
                None => {
                    gl.bind_buffer(ARRAY_BUFFER, None);
                    gl.delete_buffer(Some(&hi_buffer));
                    return Err(JsValue::from_str("Failed to create path sector lo buffer"));
                }
            };
            gl.bind_buffer(ARRAY_BUFFER, Some(&buffer));
            let lo_stride = 4 * 4;
            let lo_result = (|| {
                Self::upload_f32_slice_to_bound_buffer(gl, &lo_data)?;
                Self::enable_interleaved_f32_attribute(
                    gl,
                    program,
                    "position_lo",
                    2,
                    lo_stride,
                    0,
                )?;
                Self::enable_interleaved_f32_attribute(
                    gl,
                    program,
                    "center_lo",
                    2,
                    lo_stride,
                    2 * 4,
                )?;
                Ok(())
            })();
            if let Err(error) = lo_result {
                gl.bind_buffer(ARRAY_BUFFER, None);
                gl.delete_buffer(Some(&buffer));
                gl.delete_buffer(Some(&hi_buffer));
                return Err(error);
            }
            Some(buffer)
        } else {
            if let Err(error) =
                Self::use_constant_vertex_attrib_2f(gl, program, "position_lo", 0.0, 0.0).and_then(
                    |()| Self::use_constant_vertex_attrib_2f(gl, program, "center_lo", 0.0, 0.0),
                )
            {
                gl.bind_buffer(ARRAY_BUFFER, None);
                gl.delete_buffer(Some(&hi_buffer));
                return Err(error);
            }
            None
        };

        Ok((hi_buffer, lo_buffer))
    }

    fn enable_interleaved_f32_attribute(
        gl: &WebGl2RenderingContext,
        program: &ShaderProgram,
        attr_name: &str,
        components: i32,
        stride: i32,
        offset: i32,
    ) -> Result<(), JsValue> {
        let loc = Self::shader_attribute(program, attr_name)?;
        gl.enable_vertex_attrib_array(loc);
        gl.vertex_attrib_pointer_with_i32(loc, components, FLOAT, false, stride, offset);
        gl.vertex_attrib_divisor(loc, 0);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_path_solid_range(
        &self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        color: &[f32; 4],
        vao: Option<&web_sys::WebGlVertexArrayObject>,
        has_lo: bool,
        start: i32,
        count: i32,
        bounds_padding: f32,
    ) -> Result<(), JsValue> {
        if count <= 0 {
            return Ok(());
        }
        let Some(vao) = vao else {
            return Ok(());
        };
        let program = &self.programs.path_solid;
        self.gl.use_program(Some(&program.program));
        self.gl.bind_vertex_array(Some(vao));
        if !has_lo {
            Self::use_constant_vertex_attrib_2f(&self.gl, program, "position_lo", 0.0, 0.0)?;
        }
        if let Some(loc) = program.uniforms.get("bounds_padding") {
            self.gl.uniform1f(Some(loc), bounds_padding);
        }
        if let Some(loc) = program.uniforms.get("transform") {
            self.gl
                .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
        }
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        if let Some(loc) = program.uniforms.get("color") {
            self.gl.uniform4fv_with_f32_array(Some(loc), color);
        }
        self.gl.draw_arrays(TRIANGLES, start, count);
        Ok(())
    }

    fn draw_path_sector_range(
        &self,
        transform: &[f32; 9],
        eye_nm: [i32; 2],
        buffer_cache: &BufferCache,
        start: i32,
        count: i32,
    ) -> Result<(), JsValue> {
        if count <= 0 {
            return Ok(());
        }
        let Some(vao) = buffer_cache.path_sector_vao.as_ref() else {
            return Ok(());
        };
        let program = &self.programs.path_sector;
        self.gl.use_program(Some(&program.program));
        self.gl.bind_vertex_array(Some(vao));
        if buffer_cache.path_sector_vertex_lo_buffer.is_none() {
            Self::use_constant_vertex_attrib_2f(&self.gl, program, "position_lo", 0.0, 0.0)?;
            Self::use_constant_vertex_attrib_2f(&self.gl, program, "center_lo", 0.0, 0.0)?;
        }
        // Selection/highlight masks stay point-sampled. Only the layer-mask
        // MSAA pass has alpha-to-coverage enabled for stencil writes.
        if let Some(loc) = program.uniforms.get("anti_aliasing") {
            self.gl.uniform1f(
                Some(loc),
                if self.mask_pass_analytic_edges {
                    1.0
                } else {
                    0.0
                },
            );
        }
        if self.mask_pass_analytic_edges {
            let (width, height) = self.get_canvas_size()?;
            if let Some(loc) = program.uniforms.get("pixels_per_world") {
                self.gl.uniform1f(
                    Some(loc),
                    weakest_pixels_per_world(transform, width, height),
                );
            }
        }
        if let Some(loc) = program.uniforms.get("transform") {
            self.gl
                .uniform_matrix3fv_with_f32_array(Some(loc), false, transform);
        }
        Self::set_eye_uniforms(&self.gl, program, eye_nm);
        self.gl.draw_arrays(TRIANGLES, start, count);
        Ok(())
    }

    /// Render all geometry from a specific user layer (with polarity sublayers)
    fn render_layer_geometry(
        &mut self,
        layer_id: usize,
        transform: &[f64; 9],
        viewport_width: u32,
        viewport_height: u32,
    ) -> Result<(), JsValue> {
        if layer_id >= self.layers.len() || self.layers[layer_id].is_none() {
            return Ok(());
        }

        let white_color = [1.0, 1.0, 1.0, 1.0];
        // With per-sample coverage the fragment alpha selects the samples and
        // the colour is the value they take: black for a clear sublayer. Its
        // alpha of one keeps the hard-edged shaders fully covered.
        let clear_color = [0.0, 0.0, 0.0, 1.0];
        let analytic_edges = self.mask_pass_analytic_edges;

        // Get sublayer count
        let sublayer_count = self.get_layer(layer_id)?.gerber_data.len();

        if analytic_edges {
            self.gl
                .enable(WebGl2RenderingContext::SAMPLE_ALPHA_TO_COVERAGE);
        }
        let result = (|| {
            // Render each polarity sublayer with appropriate blending
            for sublayer_idx in 0..sublayer_count {
                let (is_negative, origin_nm) = {
                    let data = &self.get_layer(layer_id)?.gerber_data[sublayer_idx];
                    (data.is_negative, data.origin_nm)
                };
                let (transform_rte, eye_nm) =
                    compute_rte_transform_and_eye_for_origin(transform, origin_nm);
                let mask_in_red = self.get_layer(layer_id)?.mask_in_red;

                // Set polarity blending mode.
                //
                // With per-sample coverage every sample is written as one or
                // zero, exactly as the option-off path writes pixels, so a
                // shape drawn dark and then clear cancels, a clear drawn twice
                // is a clear drawn once, and sublayer order is kept; the
                // resolve averages the samples into the edge coverage.
                //
                // Without it, positive coverage combines as a union (MAX): a
                // pixel is as covered as the most covering piece on it, which
                // with coverage of 0 or 1 gives the same mask as the previous
                // clamped addition. Negative polarity keeps the multiplicative
                // erase. Every branch sets both blend equations.
                let mask_color = if analytic_edges && is_negative {
                    &clear_color
                } else {
                    &white_color
                };
                self.gl.enable(BLEND);
                if analytic_edges && is_negative {
                    // Covered samples become zero whatever they held.
                    self.gl.blend_func(ZERO, ZERO);
                    self.gl.blend_equation(FUNC_ADD);
                } else if analytic_edges {
                    // Covered samples become one (the mask is R8, in red).
                    self.gl.blend_func(ONE, ONE);
                    self.gl.blend_equation(WebGl2RenderingContext::MAX);
                } else if mask_in_red && is_negative {
                    // R8 masks accumulate polarity in red rather than alpha.
                    // Clear coverage erases destination red.
                    self.gl.blend_func(ZERO, ONE_MINUS_SRC_ALPHA);
                    self.gl.blend_equation(FUNC_ADD);
                } else if mask_in_red {
                    self.gl.blend_func(ONE, ONE);
                    self.gl.blend_equation(WebGl2RenderingContext::MAX);
                } else if is_negative {
                    // Negative polarity: erase alpha
                    self.gl
                        .blend_func_separate(ZERO, ONE, ZERO, ONE_MINUS_SRC_ALPHA);
                    self.gl.blend_equation(FUNC_ADD);
                } else {
                    // Positive polarity: colour untouched, alpha is the coverage
                    self.gl.blend_func_separate(ZERO, ONE, ONE, ONE);
                    self.gl
                        .blend_equation_separate(FUNC_ADD, WebGl2RenderingContext::MAX);
                }

                // Render all shapes (empty checks done inside draw methods)
                self.draw_instanced_triangles(
                    &transform_rte,
                    eye_nm,
                    mask_color,
                    layer_id,
                    sublayer_idx,
                    viewport_width,
                    viewport_height,
                )?;
                self.draw_instanced_triangle_templates(
                    &transform_rte,
                    eye_nm,
                    mask_color,
                    layer_id,
                    sublayer_idx,
                )?;
                self.draw_instanced_lines(
                    &transform_rte,
                    eye_nm,
                    mask_color,
                    layer_id,
                    sublayer_idx,
                    viewport_width,
                    viewport_height,
                )?;
                self.draw_instanced_circles(
                    &transform_rte,
                    eye_nm,
                    mask_color,
                    layer_id,
                    sublayer_idx,
                    viewport_width,
                    viewport_height,
                )?;
                self.draw_instanced_arcs(
                    &transform_rte,
                    eye_nm,
                    mask_color,
                    layer_id,
                    sublayer_idx,
                    viewport_width,
                    viewport_height,
                )?;
                self.draw_instanced_thermals(
                    &transform_rte,
                    eye_nm,
                    mask_color,
                    layer_id,
                    sublayer_idx,
                )?;
                self.draw_path_regions(&transform_rte, eye_nm, mask_color, layer_id, sublayer_idx)?;
            }
            Ok(())
        })();

        self.gl.blend_equation(FUNC_ADD);
        self.gl.disable(BLEND);
        if analytic_edges {
            self.gl
                .disable(WebGl2RenderingContext::SAMPLE_ALPHA_TO_COVERAGE);
        }
        result
    }

    /// Set active layers and colors (stores state for FBO reuse)
    /// Render geometry to FBOs and composite to canvas
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
    ) -> Result<(), JsValue> {
        Self::validate_render_inputs(
            active_layer_ids,
            color_data,
            zoom_x,
            zoom_y,
            offset_x,
            offset_y,
            alpha,
        )?;
        self.ensure_composite_selection_inactive()?;

        // Update camera state
        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);

        // Get canvas dimensions
        let (width, height) = self.get_canvas_size()?;
        if width == 0 || height == 0 {
            return Err(JsValue::from_str("Cannot render to a zero-sized canvas"));
        }

        // Get transform matrix
        let transform = self.camera.get_transform_matrix(width, height);

        self.render_with_transform(
            active_layer_ids,
            color_data,
            alpha,
            transform,
            true,
            None,
            MaskRenderMode::Frame,
        )
    }

    /// Render geometry and optionally preserve the existing canvas contents.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_clear(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
        clear_canvas: bool,
    ) -> Result<(), JsValue> {
        Self::validate_render_inputs(
            active_layer_ids,
            color_data,
            zoom_x,
            zoom_y,
            offset_x,
            offset_y,
            alpha,
        )?;
        self.ensure_composite_selection_inactive()?;

        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        if width == 0 || height == 0 {
            return Err(JsValue::from_str("Cannot render to a zero-sized canvas"));
        }
        Self::validate_texture_size(&self.gl, width, height)?;

        let transform = self.camera.get_transform_matrix(width, height);

        self.render_with_transform(
            active_layer_ids,
            color_data,
            alpha,
            transform,
            clear_canvas,
            None,
            MaskRenderMode::Frame,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_with_clear_and_blend_modes(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        blend_modes: &[u8],
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
        clear_canvas: bool,
    ) -> Result<(), JsValue> {
        Self::validate_render_inputs(
            active_layer_ids,
            color_data,
            zoom_x,
            zoom_y,
            offset_x,
            offset_y,
            alpha,
        )?;
        Self::validate_blend_modes(active_layer_ids, blend_modes)?;
        self.ensure_composite_selection_inactive()?;

        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        if width == 0 || height == 0 {
            return Err(JsValue::from_str("Cannot render to a zero-sized canvas"));
        }
        Self::validate_texture_size(&self.gl, width, height)?;

        let transform = self.camera.get_transform_matrix(width, height);

        self.render_with_transform(
            active_layer_ids,
            color_data,
            alpha,
            transform,
            clear_canvas,
            Some(blend_modes),
            MaskRenderMode::Frame,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_composite_selection(
        &mut self,
        composite_id: usize,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<(), JsValue> {
        if self
            .composites
            .get(composite_id)
            .is_none_or(Option::is_none)
        {
            return Err(JsValue::from_str("Invalid composite layer ID"));
        }
        Self::validate_selection_camera(zoom_x, zoom_y, offset_x, offset_y)?;
        // Selection ownership is transactional. Once a refresh starts, the
        // previous preview must no longer be pickable unless the membership
        // scratch and canvas preview both finish successfully.
        self.selection_composite_id = None;
        let _raster_write_guard = RasterWriteStateGuard::normalize(&self.gl)?;
        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        let transform = self.camera.get_transform_matrix(width, height);
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        let mut sources = [ResolvedMaskSource::default(); MAX_COMPOSITE_SOURCES];
        let (source_count, outline_id, previous_transform, initially_dirty) = {
            let composite = self.composites[composite_id].as_ref().unwrap();
            let source_count = composite.sources.len();
            sources[..source_count].copy_from_slice(&composite.sources);
            (
                source_count,
                composite.outline_mask_id,
                composite.transform,
                composite.dirty,
            )
        };
        let sources = &sources[..source_count];
        let outline_source = ResolvedMaskSource::new(outline_id, MaskSourceKind::InternalOutline);
        self.with_consistent_masks(&[composite_id as u32], width, height, |renderer| {
            for source in sources.iter().copied() {
                renderer.ensure_mask_source_rendered(
                    source, transform, width, height, width_i32, height_i32,
                )?;
            }
            renderer.ensure_mask_source_rendered(
                outline_source,
                transform,
                width,
                height,
                width_i32,
                height_i32,
            )
        })?;
        let mut source_generations = [0u64; MAX_COMPOSITE_SOURCES];
        for (index, &source) in sources.iter().enumerate() {
            source_generations[index] = self.mask_source_generation(source)?;
        }
        let source_generations = &source_generations[..source_count];
        let outline_generation = self.mask_source_generation(outline_source)?;
        self.ensure_composite_resources(composite_id, width, height)?;
        let (membership_dirty, source_changed, outline_changed) = {
            let composite = self.composites[composite_id].as_ref().unwrap();
            (
                composite.membership_dirty,
                composite.source_generations.as_slice() != source_generations,
                composite.outline_generation != Some(outline_generation),
            )
        };
        let scratch_matches =
            self.membership_scratch_owner
                .as_ref()
                .is_some_and(|(owner_id, owner_transform)| {
                    *owner_id == composite_id && owner_transform == &transform
                });
        let encoded = membership_dirty || source_changed || !scratch_matches;
        if encoded {
            Self::reserve_generation_snapshot(
                &mut self.composites[composite_id]
                    .as_mut()
                    .unwrap()
                    .source_generations,
                source_count,
            )?;
            self.membership_scratch_owner = None;
            self.encode_composite_membership(composite_id, width, height)?;
            self.membership_scratch_owner = Some((composite_id, transform));
            let composite = self.composites[composite_id].as_mut().unwrap();
            composite.membership_dirty = false;
            composite.source_generations.clear();
            composite
                .source_generations
                .extend_from_slice(source_generations);
        }
        let output_dirty = initially_dirty
            || previous_transform.as_ref() != Some(&transform)
            || outline_changed
            || encoded
            || self.composites[composite_id]
                .as_ref()
                .is_some_and(|composite| composite.dirty);
        if output_dirty {
            self.render_composite_lookup(composite_id, width, height)?;
        }
        if let Some(composite) = self.composites[composite_id].as_mut() {
            composite.dirty = false;
            composite.outline_generation = Some(outline_generation);
            composite.transform = Some(transform);
        }
        self.draw_composite_preview(composite_id, width, height)?;
        self.selection_composite_id = Some(composite_id);
        Ok(())
    }

    fn validate_selection_camera(
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<(), JsValue> {
        Self::validate_finite_f64("zoom_x", zoom_x)?;
        Self::validate_finite_f64("zoom_y", zoom_y)?;
        Self::validate_finite_f64("offset_x", offset_x)?;
        Self::validate_finite_f64("offset_y", offset_y)?;
        if zoom_x.abs() <= f64::EPSILON || zoom_y.abs() <= f64::EPSILON {
            return Err(JsValue::from_str("Camera zoom must be non-zero"));
        }
        Ok(())
    }

    fn draw_composite_preview(
        &self,
        composite_id: usize,
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let composite = self.composites[composite_id].as_ref().unwrap();
        let lookup = composite
            .lookup_texture
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite lookup texture is unavailable"))?;
        let scratch = self
            .membership_scratch
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite membership scratch is unavailable"))?;
        let outline_source =
            ResolvedMaskSource::new(composite.outline_mask_id, MaskSourceKind::InternalOutline);
        let outline_is_red = self.mask_source_is_red(outline_source)?;
        let outline = self.mask_source_texture(outline_source)?;
        Self::drain_gl_errors(&self.gl);
        Self::bind_draw_target(&self.gl, None);
        self.gl.viewport(0, 0, width as i32, height as i32);
        self.gl.disable(BLEND);
        self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
        self.gl.clear(COLOR_BUFFER_BIT);
        let program = &self.programs.composite_preview;
        self.gl.use_program(Some(&program.program));
        self.bind_fullscreen_quad(program)?;
        for (unit, (uniform, texture)) in [
            ("u_membership", &scratch.texture),
            ("u_lookup", lookup),
            ("u_outline", &outline),
        ]
        .into_iter()
        .enumerate()
        {
            self.gl
                .active_texture(WebGl2RenderingContext::TEXTURE0 + unit as u32);
            self.gl
                .bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(texture));
            self.gl
                .uniform1i(program.uniforms.get(uniform), unit as i32);
        }
        self.gl.uniform1i(
            program.uniforms.get("u_lookup_width"),
            composite.lookup_width,
        );
        self.gl.uniform1i(
            program.uniforms.get("u_outline_is_red"),
            i32::from(outline_is_red),
        );
        self.gl.draw_arrays(TRIANGLES, 0, 6);
        Self::check_gl_stage(&self.gl, "Composite selection preview rendering")?;
        Ok(())
    }

    pub fn end_composite_selection(&mut self) {
        self.selection_composite_id = None;
        self.composite_area_scan = None;
    }

    fn ensure_composite_selection_inactive(&self) -> Result<(), JsValue> {
        if self.selection_composite_id.is_some() {
            return Err(JsValue::from_str(
                "Cannot render layers while a composite selection preview is active",
            ));
        }
        Ok(())
    }

    fn ensure_composite_membership_scratch_owner(
        &mut self,
        composite_id: usize,
        transform: [f64; 9],
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let scratch_matches =
            self.membership_scratch_owner
                .as_ref()
                .is_some_and(|(owner_id, owner_transform)| {
                    *owner_id == composite_id && owner_transform == &transform
                });
        if scratch_matches {
            return Ok(());
        }

        self.membership_scratch_owner = None;
        self.encode_composite_membership(composite_id, width, height)?;
        self.membership_scratch_owner = Some((composite_id, transform));
        Ok(())
    }

    fn read_composite_output_active(
        &self,
        composite_id: usize,
        x: i32,
        y: i32,
    ) -> Result<bool, JsValue> {
        let composite = self
            .composites
            .get(composite_id)
            .and_then(Option::as_ref)
            .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
        let output = composite
            .output_fbo
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite output framebuffer is unavailable"))?;
        Self::drain_gl_errors(&self.gl);
        Self::bind_read_target(&self.gl, &output.framebuffer);
        // RGBA/UNSIGNED_BYTE is the portable normalized-framebuffer readback
        // pair in WebGL2, including when the attachment itself is R8.
        let mut pixel = [0u8; 4];
        let read = self.gl.read_pixels_with_opt_u8_array(
            x,
            y,
            1,
            1,
            WebGl2RenderingContext::RGBA,
            WebGl2RenderingContext::UNSIGNED_BYTE,
            Some(&mut pixel),
        );
        let gl_result = Self::check_gl_stage(&self.gl, "Composite output pick readback");
        read?;
        gl_result?;
        Ok(pixel[0] >= 128)
    }

    fn read_composite_membership_code(&self, x: i32, y: i32) -> Result<i32, JsValue> {
        let scratch = self
            .membership_scratch
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite membership scratch is unavailable"))?;
        let mut pixel = [0u8; 4];
        Self::drain_gl_errors(&self.gl);
        Self::bind_read_target(&self.gl, &scratch.framebuffer);
        let read = self.gl.read_pixels_with_opt_u8_array(
            x,
            y,
            1,
            1,
            WebGl2RenderingContext::RGBA,
            WebGl2RenderingContext::UNSIGNED_BYTE,
            Some(&mut pixel),
        );
        let gl_result = Self::check_gl_stage(&self.gl, "Composite membership pick readback");
        read?;
        gl_result?;
        Ok(pixel[0] as i32 | ((pixel[1] as i32) << 8) | ((pixel[2] as i32) << 16))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pick_composite_area(
        &mut self,
        composite_id: usize,
        x: i32,
        y: i32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<i32, JsValue> {
        self.ensure_composite_selection_inactive()?;
        if self
            .composites
            .get(composite_id)
            .is_none_or(Option::is_none)
        {
            return Err(JsValue::from_str("Invalid composite layer ID"));
        }
        Self::validate_selection_camera(zoom_x, zoom_y, offset_x, offset_y)?;
        let _raster_write_guard = RasterWriteStateGuard::normalize(&self.gl)?;
        let _pack_alignment_guard = PixelStorePackAlignmentGuard::set_one(&self.gl)?;
        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
            return Ok(-1);
        }
        let transform = self.camera.get_transform_matrix(width, height);
        self.with_consistent_masks(&[composite_id as u32], width, height, |renderer| {
            renderer.render_composite_fbo(composite_id, transform, width, height)
        })?;
        if !self.read_composite_output_active(composite_id, x, y)? {
            return Ok(-1);
        }
        self.ensure_composite_membership_scratch_owner(composite_id, transform, width, height)?;
        self.read_composite_membership_code(x, y)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_composite_area_highlight(
        &mut self,
        composite_id: usize,
        selected_code: u32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<bool, JsValue> {
        self.ensure_composite_selection_inactive()?;
        Self::validate_selection_camera(zoom_x, zoom_y, offset_x, offset_y)?;
        let (inverted, selected_by_lookup, outline_mask_id) = {
            let composite = self
                .composites
                .get(composite_id)
                .and_then(Option::as_ref)
                .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
            let source_count = composite.sources.len();
            if selected_code as usize >= (1usize << source_count) {
                return Err(JsValue::from_str(
                    "Composite coverage code exceeds the source bit width",
                ));
            }
            (
                composite.inverted,
                composite_get_bit(&composite.visible_bits, selected_code as usize),
                composite.outline_mask_id,
            )
        };
        let effectively_visible = if inverted {
            !selected_by_lookup
        } else {
            selected_by_lookup
        };
        if !effectively_visible {
            return Ok(false);
        }

        let _raster_write_guard = RasterWriteStateGuard::normalize(&self.gl)?;
        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        let transform = self.camera.get_transform_matrix(width, height);
        self.with_consistent_masks(&[composite_id as u32], width, height, |renderer| {
            renderer.render_composite_fbo(composite_id, transform, width, height)
        })?;
        self.ensure_composite_membership_scratch_owner(composite_id, transform, width, height)?;

        let membership = self
            .membership_scratch
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite membership scratch is unavailable"))?
            .texture
            .clone();
        let outline_source =
            ResolvedMaskSource::new(outline_mask_id, MaskSourceKind::InternalOutline);
        let outline_is_red = self.mask_source_is_red(outline_source)?;
        let outline = self.mask_source_texture(outline_source)?;
        Self::drain_gl_errors(&self.gl);
        Self::bind_draw_target(&self.gl, None);
        self.gl.viewport(0, 0, width_i32, height_i32);
        self.gl.disable(WebGl2RenderingContext::DEPTH_TEST);
        self.gl.disable(WebGl2RenderingContext::CULL_FACE);
        self.gl.color_mask(true, true, true, true);
        self.gl.enable(BLEND);
        self.gl.blend_equation(FUNC_ADD);
        self.gl
            .blend_func_separate(SRC_ALPHA, ONE_MINUS_SRC_ALPHA, ONE, ONE_MINUS_SRC_ALPHA);

        let program = &self.programs.composite_highlight;
        self.gl.use_program(Some(&program.program));
        self.bind_fullscreen_quad(program)?;
        for (unit, (uniform, texture)) in [("u_membership", &membership), ("u_outline", &outline)]
            .into_iter()
            .enumerate()
        {
            self.gl
                .active_texture(WebGl2RenderingContext::TEXTURE0 + unit as u32);
            self.gl
                .bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(texture));
            self.gl
                .uniform1i(program.uniforms.get(uniform), unit as i32);
        }
        self.gl
            .uniform1ui(program.uniforms.get("u_selected_code"), selected_code);
        self.gl.uniform1i(
            program.uniforms.get("u_clip_to_outline"),
            i32::from(inverted || selected_code == 0),
        );
        self.gl.uniform1i(
            program.uniforms.get("u_outline_is_red"),
            i32::from(outline_is_red),
        );
        self.gl.draw_arrays(TRIANGLES, 0, 6);
        Self::check_gl_stage(&self.gl, "Composite area highlight rendering")?;
        Ok(true)
    }

    pub fn pick_composite_code(&self, composite_id: usize, x: i32, y: i32) -> Result<i32, JsValue> {
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        let _pack_alignment = PixelStorePackAlignmentGuard::set_one(&self.gl)?;
        if self.selection_composite_id != Some(composite_id) {
            return Err(JsValue::from_str(
                "Composite selection preview is not active",
            ));
        }
        let composite = self
            .composites
            .get(composite_id)
            .and_then(Option::as_ref)
            .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
        let scratch_matches =
            self.membership_scratch_owner
                .as_ref()
                .is_some_and(|(owner_id, owner_transform)| {
                    *owner_id == composite_id
                        && composite.transform.as_ref() == Some(owner_transform)
                });
        if !scratch_matches {
            return Err(JsValue::from_str(
                "Composite selection membership is stale; render the preview again",
            ));
        }
        let (width, height) = self.get_canvas_size()?;
        if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
            return Ok(-1);
        }
        let scratch = self
            .membership_scratch
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite membership scratch is unavailable"))?;
        let mut pixel = [0u8; 4];
        Self::drain_gl_errors(&self.gl);
        Self::bind_read_target(&self.gl, &scratch.framebuffer);
        let membership_read = self.gl.read_pixels_with_opt_u8_array(
            x,
            y,
            1,
            1,
            WebGl2RenderingContext::RGBA,
            WebGl2RenderingContext::UNSIGNED_BYTE,
            Some(&mut pixel),
        );
        let membership_gl_result = Self::check_gl_stage(&self.gl, "Composite membership readback");
        membership_read?;
        membership_gl_result?;
        let code = pixel[0] as i32 | ((pixel[1] as i32) << 8) | ((pixel[2] as i32) << 16);
        if code != 0 {
            return Ok(code);
        }

        let outline = self.get_layer(composite.outline_mask_id)?;
        let mut outline_pixel = [0u8; 4];
        Self::drain_gl_errors(&self.gl);
        Self::bind_read_target(&self.gl, &outline.fbo.framebuffer);
        let outline_read = self.gl.read_pixels_with_opt_u8_array(
            x,
            y,
            1,
            1,
            WebGl2RenderingContext::RGBA,
            WebGl2RenderingContext::UNSIGNED_BYTE,
            Some(&mut outline_pixel),
        );
        let outline_gl_result = Self::check_gl_stage(&self.gl, "Composite outline readback");
        outline_read?;
        outline_gl_result?;
        Ok(
            if outline_pixel[usize::from(!outline.mask_in_red) * 3] >= 128 {
                0
            } else {
                -1
            },
        )
    }

    pub fn get_composite_area_codes(&self, composite_id: usize) -> Result<Vec<u32>, JsValue> {
        let (_, height) = self.get_canvas_size()?;
        self.get_composite_area_codes_range(composite_id, 0, height)
    }

    pub fn get_composite_area_codes_band(
        &self,
        composite_id: usize,
        start_y: u32,
        row_count: u32,
    ) -> Result<Vec<u32>, JsValue> {
        self.get_composite_area_codes_range(composite_id, start_y, row_count)
    }

    fn get_composite_area_codes_range(
        &self,
        composite_id: usize,
        start_y: u32,
        row_count: u32,
    ) -> Result<Vec<u32>, JsValue> {
        let mut scan = self.create_composite_area_scan_state(composite_id)?;
        self.accumulate_composite_area_presence_range(
            composite_id,
            start_y,
            row_count,
            &mut scan.present,
            &mut scan.membership_pixels,
            &mut scan.outline_pixels,
        )?;
        Self::composite_area_codes_from_presence(&scan.present)
    }

    pub fn begin_composite_area_scan(&mut self, composite_id: usize) -> Result<(), JsValue> {
        self.composite_area_scan = None;
        self.composite_area_scan = Some(self.create_composite_area_scan_state(composite_id)?);
        Ok(())
    }

    pub fn scan_composite_area_band(
        &mut self,
        composite_id: usize,
        start_y: u32,
        row_count: u32,
    ) -> Result<(), JsValue> {
        let mut scan = self
            .composite_area_scan
            .take()
            .ok_or_else(|| JsValue::from_str("Composite area scan is not active"))?;
        let result = (|| {
            if scan.composite_id != composite_id {
                return Err(JsValue::from_str(
                    "Composite area scan belongs to another layer",
                ));
            }
            let (transform, width, height, _) =
                self.composite_area_scan_descriptor(composite_id)?;
            if scan.transform != transform || scan.width != width || scan.height != height {
                return Err(JsValue::from_str(
                    "Composite area scan preview changed; restart the scan",
                ));
            }
            if start_y != scan.next_row {
                return Err(JsValue::from_str(
                    "Composite area scan bands must be contiguous and ordered",
                ));
            }
            self.accumulate_composite_area_presence_range(
                composite_id,
                start_y,
                row_count,
                &mut scan.present,
                &mut scan.membership_pixels,
                &mut scan.outline_pixels,
            )?;
            scan.next_row = start_y.saturating_add(row_count).min(height);
            Ok(())
        })();
        if result.is_ok() {
            self.composite_area_scan = Some(scan);
        }
        result
    }

    pub fn finish_composite_area_scan(&mut self, composite_id: usize) -> Result<Vec<u32>, JsValue> {
        let scan = self
            .composite_area_scan
            .take()
            .ok_or_else(|| JsValue::from_str("Composite area scan is not active"))?;
        if scan.composite_id != composite_id {
            return Err(JsValue::from_str(
                "Composite area scan belongs to another layer",
            ));
        }
        let (transform, width, height, _) = self.composite_area_scan_descriptor(composite_id)?;
        if scan.transform != transform || scan.width != width || scan.height != height {
            return Err(JsValue::from_str(
                "Composite area scan preview changed; restart the scan",
            ));
        }
        if scan.next_row != height {
            return Err(JsValue::from_str("Composite area scan is incomplete"));
        }
        Self::composite_area_codes_from_presence(&scan.present)
    }

    pub fn cancel_composite_area_scan(&mut self, composite_id: usize) {
        if self
            .composite_area_scan
            .as_ref()
            .is_some_and(|scan| scan.composite_id == composite_id)
        {
            self.composite_area_scan = None;
        }
    }

    fn create_composite_area_scan_state(
        &self,
        composite_id: usize,
    ) -> Result<CompositeAreaScanState, JsValue> {
        let (transform, width, height, presence_len) =
            self.composite_area_scan_descriptor(composite_id)?;
        let band_rows = height.min(128);
        let pixel_bytes = usize::try_from(
            width
                .checked_mul(band_rows)
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| JsValue::from_str("Composite area scan byte size overflow"))?,
        )
        .map_err(|_| JsValue::from_str("Composite area scan byte size is too large"))?;
        Ok(CompositeAreaScanState {
            composite_id,
            transform,
            width,
            height,
            next_row: 0,
            present: Self::try_zeroed_composite_scan_buffer(presence_len, "presence bits")?,
            membership_pixels: Self::try_zeroed_composite_scan_buffer(
                pixel_bytes,
                "membership pixels",
            )?,
            outline_pixels: Self::try_zeroed_composite_scan_buffer(pixel_bytes, "outline pixels")?,
        })
    }

    fn try_zeroed_composite_scan_buffer(len: usize, label: &str) -> Result<Vec<u8>, JsValue> {
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(len).map_err(|_| {
            JsValue::from_str(&format!("Unable to allocate composite area scan {label}"))
        })?;
        buffer.resize(len, 0);
        Ok(buffer)
    }

    fn composite_area_scan_descriptor(
        &self,
        composite_id: usize,
    ) -> Result<([f64; 9], u32, u32, usize), JsValue> {
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        if self.selection_composite_id != Some(composite_id) {
            return Err(JsValue::from_str(
                "Composite selection preview is not active",
            ));
        }
        let composite = self
            .composites
            .get(composite_id)
            .and_then(Option::as_ref)
            .ok_or_else(|| JsValue::from_str("Invalid composite layer ID"))?;
        let scratch_matches =
            self.membership_scratch_owner
                .as_ref()
                .is_some_and(|(owner_id, owner_transform)| {
                    *owner_id == composite_id
                        && composite.transform.as_ref() == Some(owner_transform)
                });
        if !scratch_matches {
            return Err(JsValue::from_str(
                "Composite selection membership is stale; render the preview again",
            ));
        }
        let transform = composite
            .transform
            .ok_or_else(|| JsValue::from_str("Composite selection transform is unavailable"))?;
        let (width, height) = self.get_canvas_size()?;
        Ok((transform, width, height, composite.visible_bits.len()))
    }

    #[allow(clippy::too_many_arguments)]
    fn accumulate_composite_area_presence_range(
        &self,
        composite_id: usize,
        start_y: u32,
        row_count: u32,
        present: &mut [u8],
        membership: &mut [u8],
        outline: &mut [u8],
    ) -> Result<(), JsValue> {
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        let _pack_alignment = PixelStorePackAlignmentGuard::set_one(&self.gl)?;
        let (_, width, height, presence_len) = self.composite_area_scan_descriptor(composite_id)?;
        if present.len() != presence_len {
            return Err(JsValue::from_str(
                "Composite area scan presence buffer has the wrong size",
            ));
        }

        let composite = self.composites[composite_id].as_ref().unwrap();
        let scratch_framebuffer = self
            .membership_scratch
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite membership scratch is unavailable"))?
            .framebuffer
            .clone();
        let outline_framebuffer = self
            .get_layer(composite.outline_mask_id)?
            .fbo
            .framebuffer
            .clone();
        let outline_channel =
            usize::from(!self.get_layer(composite.outline_mask_id)?.mask_in_red) * 3;
        if row_count == 0 || start_y >= height {
            return Err(JsValue::from_str(
                "Composite area scan range is outside the canvas",
            ));
        }
        let end_y = start_y.saturating_add(row_count).min(height);
        let band_height = (end_y - start_y).min(128);
        let required_capacity = usize::try_from(
            width
                .checked_mul(band_height)
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| JsValue::from_str("Composite area scan byte size overflow"))?,
        )
        .map_err(|_| JsValue::from_str("Composite area scan byte size is too large"))?;
        if membership.len() < required_capacity || outline.len() < required_capacity {
            return Err(JsValue::from_str(
                "Composite area scan pixel buffer is too small",
            ));
        }

        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let mut band_y = start_y;
        while band_y < end_y {
            let rows = (end_y - band_y).min(band_height);
            let pixels = usize::try_from(width.checked_mul(rows).ok_or_else(|| {
                JsValue::from_str("Composite area scan band dimensions overflow")
            })?)
            .map_err(|_| JsValue::from_str("Composite area scan band is too large"))?;
            let membership_len = pixels
                .checked_mul(4)
                .ok_or_else(|| JsValue::from_str("Composite area scan band size overflow"))?;
            let band_y_i32 = Self::checked_u32_to_i32("composite scan y", band_y)?;
            let rows_i32 = Self::checked_u32_to_i32("composite scan height", rows)?;

            Self::drain_gl_errors(&self.gl);
            Self::bind_read_target(&self.gl, &scratch_framebuffer);
            let membership_read = self.gl.read_pixels_with_opt_u8_array(
                0,
                band_y_i32,
                width_i32,
                rows_i32,
                WebGl2RenderingContext::RGBA,
                WebGl2RenderingContext::UNSIGNED_BYTE,
                Some(&mut membership[..membership_len]),
            );
            let membership_result =
                Self::check_gl_stage(&self.gl, "Composite area list membership readback");
            membership_read?;
            membership_result?;

            Self::drain_gl_errors(&self.gl);
            Self::bind_read_target(&self.gl, &outline_framebuffer);
            let outline_read = self.gl.read_pixels_with_opt_u8_array(
                0,
                band_y_i32,
                width_i32,
                rows_i32,
                WebGl2RenderingContext::RGBA,
                WebGl2RenderingContext::UNSIGNED_BYTE,
                Some(&mut outline[..membership_len]),
            );
            let outline_result =
                Self::check_gl_stage(&self.gl, "Composite area list outline readback");
            outline_read?;
            outline_result?;

            for (pixel_index, outline_pixel) in
                outline[..membership_len].chunks_exact(4).enumerate()
            {
                let membership_index = pixel_index * 4;
                let code = membership[membership_index] as u32
                    | ((membership[membership_index + 1] as u32) << 8)
                    | ((membership[membership_index + 2] as u32) << 16);
                if code != 0 || outline_pixel[outline_channel] >= 128 {
                    let code_index = code as usize;
                    present[code_index >> 3] |= 1 << (code_index & 7);
                }
            }
            band_y += rows;
        }

        Ok(())
    }

    fn composite_area_codes_from_presence(present: &[u8]) -> Result<Vec<u32>, JsValue> {
        let area_count = present.iter().map(|byte| byte.count_ones() as usize).sum();
        let mut codes = Vec::new();
        codes
            .try_reserve_exact(area_count)
            .map_err(|_| JsValue::from_str("Unable to allocate composite area code list"))?;
        for (byte_index, &byte) in present.iter().enumerate() {
            let mut remaining = byte;
            while remaining != 0 {
                let bit_index = remaining.trailing_zeros() as usize;
                codes.push((byte_index * 8 + bit_index) as u32);
                remaining &= remaining - 1;
            }
        }
        Ok(codes)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_tile(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        export_width: u32,
        export_height: u32,
        tile_x: u32,
        tile_y: u32,
        tile_width: u32,
        tile_height: u32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
    ) -> Result<(), JsValue> {
        Self::validate_render_inputs(
            active_layer_ids,
            color_data,
            zoom_x,
            zoom_y,
            offset_x,
            offset_y,
            alpha,
        )?;
        Self::validate_tile_inputs(
            export_width,
            export_height,
            tile_x,
            tile_y,
            tile_width,
            tile_height,
        )?;
        self.ensure_composite_selection_inactive()?;

        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let transform = Self::tile_transform_matrix(
            self.camera
                .get_transform_matrix(export_width, export_height),
            export_width,
            export_height,
            tile_x,
            tile_y,
            tile_width,
            tile_height,
        );

        self.render_with_transform(
            active_layer_ids,
            color_data,
            alpha,
            transform,
            true,
            None,
            MaskRenderMode::Tile,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_tile_with_blend_modes(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        blend_modes: &[u8],
        export_width: u32,
        export_height: u32,
        tile_x: u32,
        tile_y: u32,
        tile_width: u32,
        tile_height: u32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
    ) -> Result<(), JsValue> {
        Self::validate_render_inputs(
            active_layer_ids,
            color_data,
            zoom_x,
            zoom_y,
            offset_x,
            offset_y,
            alpha,
        )?;
        Self::validate_blend_modes(active_layer_ids, blend_modes)?;
        Self::validate_tile_inputs(
            export_width,
            export_height,
            tile_x,
            tile_y,
            tile_width,
            tile_height,
        )?;
        self.ensure_composite_selection_inactive()?;

        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let transform = Self::tile_transform_matrix(
            self.camera
                .get_transform_matrix(export_width, export_height),
            export_width,
            export_height,
            tile_x,
            tile_y,
            tile_width,
            tile_height,
        );

        self.render_with_transform(
            active_layer_ids,
            color_data,
            alpha,
            transform,
            true,
            Some(blend_modes),
            MaskRenderMode::Tile,
        )
    }

    /// Render to an offscreen framebuffer and return bottom-up RGBA pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn render_pixels_with_clear(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
        _clear_canvas: bool,
    ) -> Result<Vec<u8>, JsValue> {
        Self::validate_render_inputs(
            active_layer_ids,
            color_data,
            zoom_x,
            zoom_y,
            offset_x,
            offset_y,
            alpha,
        )?;
        self.ensure_composite_selection_inactive()?;
        let _raster_write_guard = RasterWriteStateGuard::normalize(&self.gl)?;
        let _pack_alignment = PixelStorePackAlignmentGuard::set_one(&self.gl)?;

        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        if width == 0 || height == 0 {
            return Err(JsValue::from_str("Cannot render to a zero-sized canvas"));
        }
        Self::validate_texture_size(&self.gl, width, height)?;

        let transform = self.camera.get_transform_matrix(width, height);
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        let pixel_count = Self::checked_u32_to_usize("render output width", width)?
            .checked_mul(Self::checked_u32_to_usize("render output height", height)?)
            .and_then(|value| value.checked_mul(4))
            .ok_or_else(|| JsValue::from_str("Render output size exceeds platform limits"))?;
        let mut pixels = Self::reserved_vec("render output pixels", pixel_count)?;
        pixels.resize(pixel_count, 0);

        let output_fbo = Self::create_fbo(&self.gl, width, height, false)?;
        let result = (|| {
            self.render_layer_fbos(
                active_layer_ids,
                transform,
                width,
                height,
                MaskRenderMode::Frame,
            )?;
            self.composite_layers_to_target(
                active_layer_ids,
                color_data,
                alpha,
                // This target is newly allocated for every call, so retaining
                // its prior contents is impossible and leaving it uncleared
                // would expose implementation-defined texture memory.
                true,
                None,
                Some(&output_fbo.framebuffer),
            )?;
            Self::bind_read_target(&self.gl, &output_fbo.framebuffer);
            Self::drain_gl_errors(&self.gl);
            let read_result = self
                .gl
                .read_pixels_with_opt_u8_array(
                    0,
                    0,
                    width_i32,
                    height_i32,
                    WebGl2RenderingContext::RGBA,
                    WebGl2RenderingContext::UNSIGNED_BYTE,
                    Some(&mut pixels),
                )
                .map_err(|error| {
                    if error.is_string() {
                        error
                    } else {
                        JsValue::from_str("Failed to read rendered pixels")
                    }
                });
            let gl_result = Self::check_gl_stage(&self.gl, "Rendered output readback");
            read_result?;
            gl_result?;
            Ok(pixels)
        })();

        Self::delete_fbo(&self.gl, output_fbo);
        result
    }

    /// Render to an offscreen framebuffer with per-layer composite modes.
    #[allow(clippy::too_many_arguments)]
    pub fn render_pixels_with_clear_and_blend_modes(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        blend_modes: &[u8],
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
        alpha: f32,
        _clear_canvas: bool,
    ) -> Result<Vec<u8>, JsValue> {
        Self::validate_render_inputs(
            active_layer_ids,
            color_data,
            zoom_x,
            zoom_y,
            offset_x,
            offset_y,
            alpha,
        )?;
        Self::validate_blend_modes(active_layer_ids, blend_modes)?;
        self.ensure_composite_selection_inactive()?;
        let _raster_write_guard = RasterWriteStateGuard::normalize(&self.gl)?;
        let _pack_alignment = PixelStorePackAlignmentGuard::set_one(&self.gl)?;

        self.update_camera(zoom_x, zoom_y, offset_x, offset_y);
        let (width, height) = self.get_canvas_size()?;
        if width == 0 || height == 0 {
            return Err(JsValue::from_str("Cannot render to a zero-sized canvas"));
        }
        Self::validate_texture_size(&self.gl, width, height)?;

        let transform = self.camera.get_transform_matrix(width, height);
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        let pixel_count = Self::checked_u32_to_usize("render output width", width)?
            .checked_mul(Self::checked_u32_to_usize("render output height", height)?)
            .and_then(|value| value.checked_mul(4))
            .ok_or_else(|| JsValue::from_str("Render output size exceeds platform limits"))?;
        let mut pixels = Self::reserved_vec("render output pixels", pixel_count)?;
        pixels.resize(pixel_count, 0);

        let output_fbo = Self::create_fbo(&self.gl, width, height, false)?;
        let result = (|| {
            self.render_layer_fbos(
                active_layer_ids,
                transform,
                width,
                height,
                MaskRenderMode::Frame,
            )?;
            self.composite_layers_to_target(
                active_layer_ids,
                color_data,
                alpha,
                // See render_pixels_with_clear: a fresh offscreen target must
                // always start from deterministic transparent black.
                true,
                Some(blend_modes),
                Some(&output_fbo.framebuffer),
            )?;
            Self::bind_read_target(&self.gl, &output_fbo.framebuffer);
            Self::drain_gl_errors(&self.gl);
            let read_result = self
                .gl
                .read_pixels_with_opt_u8_array(
                    0,
                    0,
                    width_i32,
                    height_i32,
                    WebGl2RenderingContext::RGBA,
                    WebGl2RenderingContext::UNSIGNED_BYTE,
                    Some(&mut pixels),
                )
                .map_err(|error| {
                    if error.is_string() {
                        error
                    } else {
                        JsValue::from_str("Failed to read rendered pixels")
                    }
                });
            let gl_result = Self::check_gl_stage(&self.gl, "Rendered output readback");
            read_result?;
            gl_result?;
            Ok(pixels)
        })();

        Self::delete_fbo(&self.gl, output_fbo);
        result
    }

    fn render_with_transform(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        alpha: f32,
        transform: [f64; 9],
        clear_canvas: bool,
        blend_modes: Option<&[u8]>,
        mode: MaskRenderMode,
    ) -> Result<(), JsValue> {
        let (width, height) = self.get_canvas_size()?;
        if width == 0 || height == 0 {
            return Err(JsValue::from_str("Cannot render to a zero-sized canvas"));
        }
        let _raster_write_guard = RasterWriteStateGuard::normalize(&self.gl)?;

        // STEP 1: Render active layer geometry to FBOs only when geometry/camera state changed.
        self.render_layer_fbos(active_layer_ids, transform, width, height, mode)?;

        // STEP 2: Composite FBOs to canvas
        self.composite_layers(
            active_layer_ids,
            color_data,
            alpha,
            clear_canvas,
            blend_modes,
        )?;

        Ok(())
    }

    fn render_layer_fbos(
        &mut self,
        active_layer_ids: &[u32],
        transform: [f64; 9],
        width: u32,
        height: u32,
        mode: MaskRenderMode,
    ) -> Result<(), JsValue> {
        self.ensure_composite_selection_inactive()?;
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;

        let active_composite_count = active_layer_ids
            .iter()
            .map(|&id| id as usize)
            .filter(|&id| self.composites.get(id).is_some_and(Option::is_some))
            .count();
        self.active_composite_scratch.clear();
        let previous_capacity = self.active_composite_scratch.capacity();
        self.active_composite_scratch
            .try_reserve(active_composite_count)
            .map_err(|_| JsValue::from_str("Unable to reserve active composite render scratch"))?;
        if self.active_composite_scratch.capacity() > previous_capacity {
            self.render_scratch_growth_count = self.render_scratch_growth_count.wrapping_add(1);
        }
        for &layer_id in active_layer_ids {
            let layer_idx = layer_id as usize;
            if self.composites.get(layer_idx).is_some_and(Option::is_some) {
                self.active_composite_scratch.insert(layer_idx);
            }
        }
        // A failed composite render must be recordable without allocating
        // after any GPU/cache mutation has begun.
        self.composite_errors
            .try_reserve(active_composite_count)
            .map_err(|_| JsValue::from_str("Unable to reserve composite diagnostic state"))?;
        for (id, composite) in self.composites.iter_mut().enumerate() {
            if self.active_composite_scratch.contains(&id)
                || self.selection_composite_id == Some(id)
            {
                continue;
            }
            if let Some(composite) = composite {
                if let Some(fbo) = composite.output_fbo.take() {
                    Self::delete_fbo(&self.gl, fbo);
                }
                if let Some(texture) = composite.lookup_texture.take() {
                    self.gl.delete_texture(Some(&texture));
                }
                composite.lookup_width = 0;
                composite.dirty = true;
                composite.transform = None;
            }
        }

        // A tile of an export must match the tiles already produced, which
        // came out in the mode the masks were last drawn in. When that was
        // multisampled, any loss of multisampling during this call is an
        // error rather than a point-sampled tile. When nothing multisampled
        // has been drawn yet the call may fall back.
        let must_stay_multisampled = mode == MaskRenderMode::Tile && self.batch_multisampled;

        // Decide the mode of this batch before any mask is drawn, so neither
        // an allocation failure nor a layer that cannot multisample leaves
        // the batch half multisampled.
        if self.preflight_msaa(active_layer_ids, width, height)? && must_stay_multisampled {
            return Err(JsValue::from_str(MSAA_TILE_MODE_CHANGED));
        }
        self.render_active_masks(
            active_layer_ids,
            transform,
            width,
            height,
            width_i32,
            height_i32,
        )?;
        if self.msaa_fell_back {
            // Multisampling stopped part-way (a resolve failed): the masks
            // drawn so far in this batch are multisampled and the rest are
            // not. Drop them all; the batch continues point-sampled.
            self.mark_all_layers_dirty();
            self.batch_multisampled = false;
            if must_stay_multisampled {
                return Err(JsValue::from_str(MSAA_TILE_MODE_CHANGED));
            }
            // Point-sampled from here on, so one more pass gives a
            // consistent batch.
            self.render_active_masks(
                active_layer_ids,
                transform,
                width,
                height,
                width_i32,
                height_i32,
            )?;
        }

        Ok(())
    }

    fn render_active_masks(
        &mut self,
        active_layer_ids: &[u32],
        transform: [f64; 9],
        width: u32,
        height: u32,
        width_i32: i32,
        height_i32: i32,
    ) -> Result<(), JsValue> {
        for &layer_id in active_layer_ids {
            let layer_idx = layer_id as usize;
            if self.composites.get(layer_idx).is_some_and(Option::is_some) {
                match self.render_composite_fbo(layer_idx, transform, width, height) {
                    Ok(()) => {
                        self.composite_errors.remove(&layer_idx);
                    }
                    Err(error) => {
                        let message = js_value_message(&error);
                        let _ = self.release_composite_cache(layer_idx);
                        self.composite_errors.insert(layer_idx, message);
                    }
                }
            } else {
                self.render_gerber_fbo(layer_idx, transform, width, height, width_i32, height_i32)?;
            }
        }

        Ok(())
    }

    /// Decides the mode for the masks `ids` need (a composite's sources and
    /// outline mask included), runs `render`, and if multisampling stopped
    /// being available during it, invalidates every mask and runs it once
    /// more so the masks it produced are all point-sampled.
    fn with_consistent_masks(
        &mut self,
        ids: &[u32],
        width: u32,
        height: u32,
        mut render: impl FnMut(&mut Self) -> Result<(), JsValue>,
    ) -> Result<(), JsValue> {
        self.preflight_msaa(ids, width, height)?;
        render(self)?;
        if self.msaa_fell_back {
            self.mark_all_layers_dirty();
            self.batch_multisampled = false;
            render(self)?;
        }
        Ok(())
    }

    /// Makes the multisample target (and its stencil, when a layer with path
    /// regions is among the masks to draw) available before the first mask
    /// of a batch is drawn. Nothing is allocated when the current target
    /// already fits. If the allocation fails, or a fallback from an earlier
    /// batch is still pending, every cached mask is dropped so the batch is
    /// point-sampled from the start, and `true` is returned so the caller
    /// knows the mode changed. Costs one bool read with the option off.
    fn preflight_msaa(
        &mut self,
        active_layer_ids: &[u32],
        width: u32,
        height: u32,
    ) -> Result<bool, JsValue> {
        let previous_multisampled = self.batch_multisampled;
        let previous_samples = self.batch_samples;
        let multisampled = if !self.anti_aliasing {
            // The option-off path decides nothing and walks nothing.
            false
        } else {
            let (r8_masks, other_masks, needs_stencil) = self.frame_mask_needs(active_layer_ids);
            if !r8_masks && !other_masks {
                // Nothing to draw decides nothing.
                self.batch_multisampled
            } else if other_masks {
                // A mask that cannot multisample makes the whole batch
                // point-sampled, so no frame mixes the two.
                false
            } else {
                // Errors left by earlier work are not this allocation's; the
                // mask pass drains them the same way before drawing.
                Self::drain_gl_errors(&self.gl);
                self.ensure_msaa_target(width, height, needs_stencil, None);
                if self.msaa_target.is_none() && self.gl.is_context_lost() {
                    // Not a fallback: nothing is recorded and the batch is
                    // abandoned until the context is restored.
                    return Err(JsValue::from_str(
                        "WebGL context lost while rendering layer masks",
                    ));
                }
                self.msaa_target.is_some()
            }
        };
        let samples = if multisampled {
            self.msaa_target
                .as_ref()
                .map_or(self.batch_samples, |target| target.samples)
        } else {
            0
        };
        let changed = previous_multisampled && previous_samples != samples;
        if self.msaa_fell_back
            || previous_multisampled != multisampled
            || previous_samples != samples
        {
            self.mark_all_layers_dirty();
        }
        self.batch_multisampled = multisampled;
        self.batch_samples = samples;
        Ok(changed)
    }

    /// The masks this batch draws: whether any is R8 (can multisample),
    /// whether any is not (cannot), and whether an R8 one needs the stencil.
    /// The active Gerber layers in draw order, with the sources and outline
    /// mask of each active composite. Walks the existing structures without
    /// allocating.
    fn frame_mask_needs(&self, active_layer_ids: &[u32]) -> (bool, bool, bool) {
        let mut needs = MaskNeeds::default();
        for &id in active_layer_ids {
            self.visit_mask_needs(id as usize, 0, &mut needs);
        }
        (needs.r8, needs.other, needs.stencil)
    }

    fn visit_mask_needs(&self, idx: usize, depth: usize, needs: &mut MaskNeeds) {
        // Composites nest through their sources; the depth guard only
        // bounds a malformed cycle, which composite creation already rejects.
        const MAX_COMPOSITE_NESTING: usize = 16;
        if let Some(composite) = self.composites.get(idx).and_then(Option::as_ref) {
            if depth >= MAX_COMPOSITE_NESTING {
                return;
            }
            for source in &composite.sources {
                self.visit_mask_needs(source.layer_id(), depth + 1, needs);
            }
            self.visit_mask_needs(composite.outline_mask_id, depth + 1, needs);
            return;
        }
        if let Some(layer) = self.layers.get(idx).and_then(Option::as_ref) {
            if Self::mask_multisamples(layer.fbo.color_format) {
                needs.r8 = true;
                needs.stencil |= layer.has_path_regions;
            } else {
                needs.other = true;
            }
        }
    }

    pub fn anti_aliasing_diagnostics(&self) -> AntiAliasingDiagnostics {
        let status = if !self.anti_aliasing {
            "off"
        } else if self.msaa_unsupported {
            "unsupported"
        } else if self.msaa_unexpected_error.is_some() {
            "unexpected"
        } else if self.msaa_failed_size.is_some() {
            "size-limited"
        } else if self.msaa_target.is_some() {
            "ready"
        } else {
            "pending"
        };
        AntiAliasingDiagnostics {
            enabled: self.anti_aliasing,
            requested_samples: self.msaa_samples,
            samples: if self.batch_multisampled {
                self.msaa_target.as_ref().map_or(0, |target| target.samples)
            } else {
                0
            },
            status,
            target_allocated: self.msaa_target.is_some(),
            stencil_allocated: self
                .msaa_target
                .as_ref()
                .is_some_and(|target| target.stencil.is_some()),
            failed_size: self.msaa_failed_size,
            unexpected_error: self.msaa_unexpected_error,
            mode: if self.batch_multisampled {
                "multisampled"
            } else {
                "point-sampled"
            },
        }
    }

    fn render_gerber_fbo(
        &mut self,
        layer_idx: usize,
        transform: [f64; 9],
        width: u32,
        height: u32,
        width_i32: i32,
        height_i32: i32,
    ) -> Result<bool, JsValue> {
        let should_redraw = {
            let layer = self.get_layer(layer_idx)?;
            layer.fbo_dirty || layer.fbo_transform.as_ref() != Some(&transform)
        };
        if !should_redraw {
            return Ok(false);
        }

        Self::drain_gl_errors(&self.gl);
        let (framebuffer, color_format, needs_stencil) = {
            let layer = self.get_layer(layer_idx)?;
            (
                layer.fbo.framebuffer.clone(),
                layer.fbo.color_format,
                layer.has_path_regions,
            )
        };
        // The batch mode was decided by preflight_msaa: multisampled only
        // when every mask it draws is R8 (an RGBA8 fallback mask keeps its
        // coverage in alpha, which alpha-to-coverage would consume, and a
        // multisampled RGBA8 target would exceed the two bytes per sample the
        // export budget counts). A point-sampled batch renders exactly as
        // with the option off.
        let msaa_framebuffer = if self.batch_multisampled && Self::mask_multisamples(color_format) {
            self.ensure_msaa_target(width, height, needs_stencil, Some(self.batch_samples))
                .map(|target| target.framebuffer.clone())
        } else {
            None
        };
        if self.batch_multisampled && msaa_framebuffer.is_none() && self.gl.is_context_lost() {
            return Err(JsValue::from_str(
                "WebGL context lost while rendering layer masks",
            ));
        }
        if let Some(msaa_framebuffer) = &msaa_framebuffer {
            self.render_layer_mask_into(
                layer_idx,
                msaa_framebuffer,
                &transform,
                width,
                height,
                true,
            )?;
            // A geometry draw error is a rendering error like before, not a
            // reason to give up multisampling.
            Self::check_gl_stage(&self.gl, "Gerber mask rendering")?;
            // Resolve the multisampled mask into the layer texture.
            Self::bind_read_target(&self.gl, msaa_framebuffer);
            Self::bind_draw_target(&self.gl, Some(&framebuffer));
            self.gl.blit_framebuffer(
                0,
                0,
                width_i32,
                height_i32,
                0,
                0,
                width_i32,
                height_i32,
                COLOR_BUFFER_BIT,
                WebGl2RenderingContext::NEAREST,
            );
            self.gl
                .bind_framebuffer(WebGl2RenderingContext::READ_FRAMEBUFFER, None);
            if self.gl.get_error() != WebGl2RenderingContext::NO_ERROR {
                if self.gl.is_context_lost() {
                    return Err(JsValue::from_str(
                        "WebGL context lost while rendering layer masks",
                    ));
                }
                // This context cannot resolve the multisampled mask; render
                // directly from now on. The caller sees the fallback and
                // redraws the masks already multisampled in this batch.
                Self::drain_gl_errors(&self.gl);
                self.disable_msaa();
                self.render_layer_mask_into(
                    layer_idx,
                    &framebuffer,
                    &transform,
                    width,
                    height,
                    false,
                )?;
            }
        } else {
            // Point-sampled, exactly as with the option off.
            self.render_layer_mask_into(layer_idx, &framebuffer, &transform, width, height, false)?;
        }
        Self::check_gl_stage(&self.gl, "Gerber mask rendering")?;

        if let Some(layer) = &mut self.layers[layer_idx] {
            layer.fbo_dirty = false;
            layer.fbo_transform = Some(transform);
            layer.fbo_generation = layer.fbo_generation.wrapping_add(1);
        }
        Ok(true)
    }

    /// Draws one layer's mask into `framebuffer`, with per-sample analytic
    /// edge coverage when `analytic_edges` is set (a multisample R8 target)
    /// and exactly as with the option off otherwise.
    fn render_layer_mask_into(
        &mut self,
        layer_idx: usize,
        framebuffer: &WebGlFramebuffer,
        transform: &[f64; 9],
        width: u32,
        height: u32,
        analytic_edges: bool,
    ) -> Result<(), JsValue> {
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        Self::bind_draw_target(&self.gl, Some(framebuffer));
        self.gl.viewport(0, 0, width_i32, height_i32);
        self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
        self.gl.clear(COLOR_BUFFER_BIT);
        self.mask_pass_analytic_edges = analytic_edges;
        let result = self.render_layer_geometry(layer_idx, transform, width, height);
        self.mask_pass_analytic_edges = false;
        result
    }

    /// Whether a layer mask of this format is drawn through the multisample
    /// target: only R8, whose resolve needs a matching R8 target.
    fn mask_multisamples(color_format: &str) -> bool {
        color_format == "R8"
    }

    fn ensure_msaa_target(
        &mut self,
        width: u32,
        height: u32,
        needs_stencil: bool,
        pinned_samples: Option<i32>,
    ) -> Option<&MsaaTarget> {
        if !self.anti_aliasing
            || self.msaa_unsupported
            || self.msaa_unexpected_error.is_some()
            || self.msaa_failed_size == Some((width, height))
        {
            return None;
        }
        let (color_samples, stencil_samples) =
            *self.msaa_supported_samples.get_or_insert_with(|| {
                (
                    Self::format_sample_mask(&self.gl, WebGl2RenderingContext::R8),
                    Self::format_sample_mask(&self.gl, WebGl2RenderingContext::STENCIL_INDEX8),
                )
            });
        let supported = if needs_stencil {
            color_samples & stencil_samples
        } else {
            color_samples
        };
        let samples = pinned_samples
            .unwrap_or_else(|| Self::select_msaa_samples(supported, self.msaa_samples));
        if samples < 2 {
            self.release_msaa_target();
            self.note_msaa_failure(MsaaFailure::Unsupported, width, height);
            return None;
        }
        let matches = self.msaa_target.as_ref().is_some_and(|target| {
            target.width == width && target.height == height && target.samples == samples
        });
        if !matches {
            if let Some(old) = self.msaa_target.take() {
                Self::delete_msaa_target(&self.gl, old);
            }
            match Self::create_msaa_target(&self.gl, width, height, samples) {
                Ok(target) => {
                    self.msaa_failed_size = None;
                    self.msaa_target = Some(target);
                }
                Err(failure) => {
                    self.note_msaa_failure(failure, width, height);
                    return None;
                }
            }
        }
        if needs_stencil {
            let failure = self
                .msaa_target
                .as_mut()
                .filter(|target| target.stencil.is_none())
                .and_then(|target| Self::attach_msaa_stencil(&self.gl, target).err());
            if let Some(failure) = failure {
                // Rendering this layer's paths needs the stencil; without it
                // the whole target is dropped and the masks render
                // point-sampled rather than anti-aliasing some layers and
                // not others, or growing the target with another format.
                self.release_msaa_target();
                self.note_msaa_failure(failure, width, height);
                return None;
            }
        }
        self.msaa_target.as_ref()
    }

    fn note_msaa_failure(&mut self, failure: MsaaFailure, width: u32, height: u32) {
        match failure {
            MsaaFailure::Unsupported => self.msaa_unsupported = true,
            MsaaFailure::SizeLimited => self.msaa_failed_size = Some((width, height)),
            MsaaFailure::ContextLost => return,
            MsaaFailure::Unexpected(code) => self.msaa_unexpected_error = Some(code),
        }
        self.msaa_fell_back = true;
    }

    /// Give up multisampling on this context after a resolve failure.
    fn disable_msaa(&mut self) {
        if let Some(target) = self.msaa_target.take() {
            Self::delete_msaa_target(&self.gl, target);
        }
        self.msaa_unsupported = true;
        self.msaa_fell_back = true;
    }

    fn release_msaa_target(&mut self) {
        if let Some(target) = self.msaa_target.take() {
            Self::delete_msaa_target(&self.gl, target);
        }
        // Callers release the target together with the cached masks (option
        // off, clear, resize), so no multisampled masks remain to match.
        self.batch_multisampled = false;
    }

    /// The failure a GL call just reported, if any: context loss first, then
    /// the error flag. Callers check right after each allocation, so the
    /// error read here belongs to that allocation.
    fn msaa_gl_failure(gl: &WebGl2RenderingContext) -> Option<MsaaFailure> {
        if gl.is_context_lost() {
            return Some(MsaaFailure::ContextLost);
        }
        match gl.get_error() {
            WebGl2RenderingContext::NO_ERROR => None,
            WebGl2RenderingContext::OUT_OF_MEMORY | WebGl2RenderingContext::INVALID_VALUE => {
                Some(MsaaFailure::SizeLimited)
            }
            WebGl2RenderingContext::CONTEXT_LOST_WEBGL => Some(MsaaFailure::ContextLost),
            code => Some(MsaaFailure::Unexpected(code)),
        }
    }

    /// `renderbufferStorageMultisample` reports a sample count the format
    /// cannot take as `INVALID_OPERATION`: a format/sample-count
    /// incompatibility rather than an unexpected error.
    fn msaa_storage_failure(gl: &WebGl2RenderingContext) -> Option<MsaaFailure> {
        match Self::msaa_gl_failure(gl) {
            Some(MsaaFailure::Unexpected(WebGl2RenderingContext::INVALID_OPERATION)) => {
                Some(MsaaFailure::Unsupported)
            }
            other => other,
        }
    }

    /// Framebuffer status after attaching a candidate: complete, a format or
    /// sample-count incompatibility, or unexpected.
    fn msaa_status_failure(status: u32) -> Option<MsaaFailure> {
        match status {
            WebGl2RenderingContext::FRAMEBUFFER_COMPLETE => None,
            WebGl2RenderingContext::FRAMEBUFFER_UNSUPPORTED
            | WebGl2RenderingContext::FRAMEBUFFER_INCOMPLETE_MULTISAMPLE => {
                Some(MsaaFailure::Unsupported)
            }
            status => Some(MsaaFailure::Unexpected(status)),
        }
    }

    fn format_sample_mask(gl: &WebGl2RenderingContext, format: u32) -> u32 {
        let Ok(values) = gl.get_internalformat_parameter(
            WebGl2RenderingContext::RENDERBUFFER,
            format,
            WebGl2RenderingContext::SAMPLES,
        ) else {
            return 0;
        };
        let mut mask = 0;
        if let Some(values) = values.dyn_ref::<js_sys::Int32Array>() {
            for index in 0..values.length() {
                let samples = values.get_index(index);
                if (2..=16).contains(&samples) {
                    mask |= 1 << samples;
                }
            }
        } else if Array::is_array(&values) {
            // Native WebGL bindings may return an ordinary array. Read it
            // directly instead of allocating a converted typed array.
            let values: &Array = values.unchecked_ref();
            for index in 0..values.length() {
                if let Some(samples) = values.get(index).as_f64() {
                    if samples.fract() == 0.0 && (2.0..=16.0).contains(&samples) {
                        mask |= 1 << samples as u32;
                    }
                }
            }
        }
        mask
    }

    fn select_msaa_samples(supported: u32, requested: i32) -> i32 {
        (2..=requested)
            .rev()
            .find(|samples| supported & (1 << samples) != 0)
            .unwrap_or(0)
    }

    /// A colour-only R8 multisample target. The stencil is added later by
    /// `attach_msaa_stencil`, only for layers that need it.
    fn create_msaa_target(
        gl: &WebGl2RenderingContext,
        width: u32,
        height: u32,
        samples: i32,
    ) -> Result<MsaaTarget, MsaaFailure> {
        // Start from a clean error state so a failure below is this
        // allocation's; an error already pending is reported, not dropped.
        if let Some(failure) = Self::msaa_gl_failure(gl) {
            return Err(failure);
        }
        if samples < 2 {
            return Err(MsaaFailure::Unsupported);
        }
        let width_i32 =
            Self::checked_u32_to_i32("MSAA width", width).map_err(|_| MsaaFailure::SizeLimited)?;
        let height_i32 = Self::checked_u32_to_i32("MSAA height", height)
            .map_err(|_| MsaaFailure::SizeLimited)?;

        // WebGL returns no object only when the context is lost.
        let framebuffer = gl.create_framebuffer().ok_or(MsaaFailure::ContextLost)?;
        let Some(color) = gl.create_renderbuffer() else {
            gl.delete_framebuffer(Some(&framebuffer));
            return Err(MsaaFailure::ContextLost);
        };
        let target = MsaaTarget {
            framebuffer,
            color,
            stencil: None,
            width,
            height,
            samples,
        };

        gl.bind_renderbuffer(WebGl2RenderingContext::RENDERBUFFER, Some(&target.color));
        gl.renderbuffer_storage_multisample(
            WebGl2RenderingContext::RENDERBUFFER,
            samples,
            WebGl2RenderingContext::R8,
            width_i32,
            height_i32,
        );
        gl.bind_renderbuffer(WebGl2RenderingContext::RENDERBUFFER, None);
        if let Some(failure) = Self::msaa_storage_failure(gl) {
            Self::delete_msaa_target(gl, target);
            return Err(failure);
        }

        gl.bind_framebuffer(
            WebGl2RenderingContext::FRAMEBUFFER,
            Some(&target.framebuffer),
        );
        gl.framebuffer_renderbuffer(
            WebGl2RenderingContext::FRAMEBUFFER,
            WebGl2RenderingContext::COLOR_ATTACHMENT0,
            WebGl2RenderingContext::RENDERBUFFER,
            Some(&target.color),
        );
        let status = gl.check_framebuffer_status(WebGl2RenderingContext::FRAMEBUFFER);
        gl.bind_framebuffer(WebGl2RenderingContext::FRAMEBUFFER, None);
        if let Some(failure) =
            Self::msaa_gl_failure(gl).or_else(|| Self::msaa_status_failure(status))
        {
            Self::delete_msaa_target(gl, target);
            return Err(failure);
        }
        Ok(target)
    }

    /// Adds a `STENCIL_INDEX8` renderbuffer at the target's size and sample
    /// count. There is no larger fallback format: the export budget counts
    /// two bytes per sample per pixel for the whole target, so a context that cannot
    /// multisample this stencil gives up multisampling and the masks render
    /// point-sampled. The caller drops the target on any error.
    fn attach_msaa_stencil(
        gl: &WebGl2RenderingContext,
        target: &mut MsaaTarget,
    ) -> Result<(), MsaaFailure> {
        if let Some(failure) = Self::msaa_gl_failure(gl) {
            return Err(failure);
        }
        let width_i32 = Self::checked_u32_to_i32("MSAA width", target.width)
            .map_err(|_| MsaaFailure::SizeLimited)?;
        let height_i32 = Self::checked_u32_to_i32("MSAA height", target.height)
            .map_err(|_| MsaaFailure::SizeLimited)?;
        let stencil = gl.create_renderbuffer().ok_or(MsaaFailure::ContextLost)?;
        gl.bind_renderbuffer(WebGl2RenderingContext::RENDERBUFFER, Some(&stencil));
        gl.renderbuffer_storage_multisample(
            WebGl2RenderingContext::RENDERBUFFER,
            target.samples,
            WebGl2RenderingContext::STENCIL_INDEX8,
            width_i32,
            height_i32,
        );
        gl.bind_renderbuffer(WebGl2RenderingContext::RENDERBUFFER, None);
        if let Some(failure) = Self::msaa_storage_failure(gl) {
            gl.delete_renderbuffer(Some(&stencil));
            return Err(failure);
        }

        gl.bind_framebuffer(
            WebGl2RenderingContext::FRAMEBUFFER,
            Some(&target.framebuffer),
        );
        gl.framebuffer_renderbuffer(
            WebGl2RenderingContext::FRAMEBUFFER,
            WebGl2RenderingContext::STENCIL_ATTACHMENT,
            WebGl2RenderingContext::RENDERBUFFER,
            Some(&stencil),
        );
        let status = gl.check_framebuffer_status(WebGl2RenderingContext::FRAMEBUFFER);
        gl.bind_framebuffer(WebGl2RenderingContext::FRAMEBUFFER, None);
        if let Some(failure) =
            Self::msaa_gl_failure(gl).or_else(|| Self::msaa_status_failure(status))
        {
            gl.delete_renderbuffer(Some(&stencil));
            return Err(failure);
        }
        target.stencil = Some(stencil);
        Ok(())
    }

    fn delete_msaa_target(gl: &WebGl2RenderingContext, target: MsaaTarget) {
        gl.delete_framebuffer(Some(&target.framebuffer));
        gl.delete_renderbuffer(Some(&target.color));
        if let Some(stencil) = &target.stencil {
            gl.delete_renderbuffer(Some(stencil));
        }
    }

    fn render_composite_fbo(
        &mut self,
        composite_id: usize,
        transform: [f64; 9],
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        let mut sources = [ResolvedMaskSource::default(); MAX_COMPOSITE_SOURCES];
        let (source_count, outline_mask_id, previous_transform, initially_dirty) = {
            let composite = self
                .composites
                .get(composite_id)
                .and_then(Option::as_ref)
                .ok_or_else(|| JsValue::from_str("Composite layer is deallocated"))?;
            let source_count = composite.sources.len();
            sources[..source_count].copy_from_slice(&composite.sources);
            (
                source_count,
                composite.outline_mask_id,
                composite.transform,
                composite.dirty,
            )
        };

        let sources = &sources[..source_count];
        for source in sources.iter().copied() {
            self.ensure_mask_source_rendered(
                source, transform, width, height, width_i32, height_i32,
            )?;
        }
        let outline_source =
            ResolvedMaskSource::new(outline_mask_id, MaskSourceKind::InternalOutline);
        self.ensure_mask_source_rendered(
            outline_source,
            transform,
            width,
            height,
            width_i32,
            height_i32,
        )?;
        let mut source_generations = [0u64; MAX_COMPOSITE_SOURCES];
        for (index, &source) in sources.iter().enumerate() {
            source_generations[index] = self.mask_source_generation(source)?;
        }
        let source_generations = &source_generations[..source_count];
        let outline_generation = self.mask_source_generation(outline_source)?;

        self.ensure_composite_resources(composite_id, width, height)?;
        let (source_changed, outline_changed) = {
            let composite = self.composites[composite_id].as_ref().unwrap();
            (
                composite.source_generations.as_slice() != source_generations,
                composite.outline_generation != Some(outline_generation),
            )
        };
        let should_redraw = initially_dirty
            || previous_transform.as_ref() != Some(&transform)
            || outline_changed
            || source_changed
            || self.composites[composite_id]
                .as_ref()
                .is_some_and(|composite| composite.dirty);
        if should_redraw {
            let membership_dirty = self.composites[composite_id]
                .as_ref()
                .is_some_and(|composite| composite.membership_dirty);
            let scratch_matches = self.membership_scratch_owner.as_ref().is_some_and(
                |(owner_id, owner_transform)| {
                    *owner_id == composite_id && owner_transform == &transform
                },
            );
            if membership_dirty || source_changed || !scratch_matches {
                Self::reserve_generation_snapshot(
                    &mut self.composites[composite_id]
                        .as_mut()
                        .unwrap()
                        .source_generations,
                    source_count,
                )?;
                self.membership_scratch_owner = None;
                self.encode_composite_membership(composite_id, width, height)?;
                self.membership_scratch_owner = Some((composite_id, transform));
                let composite = self.composites[composite_id].as_mut().unwrap();
                composite.membership_dirty = false;
                composite.source_generations.clear();
                composite
                    .source_generations
                    .extend_from_slice(source_generations);
            }
            self.render_composite_lookup(composite_id, width, height)?;
            if let Some(composite) = self.composites[composite_id].as_mut() {
                composite.dirty = false;
                composite.outline_generation = Some(outline_generation);
                composite.transform = Some(transform);
            }
        }
        Ok(())
    }

    fn ensure_composite_resources(
        &mut self,
        composite_id: usize,
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let needs_output = self.composites[composite_id]
            .as_ref()
            .is_some_and(|composite| composite.output_fbo.is_none());
        let needs_lookup = self.composites[composite_id]
            .as_ref()
            .is_some_and(|composite| composite.lookup_texture.is_none());
        let mut pending_output = if needs_output {
            Some(Self::create_composite_output_fbo(&self.gl, width, height)?)
        } else {
            None
        };
        let pending_lookup = if needs_lookup {
            let bits = &self.composites[composite_id].as_ref().unwrap().visible_bits;
            match Self::create_composite_lookup_texture(&self.gl, bits) {
                Ok(value) => Some(value),
                Err(error) => {
                    if let Some((fbo, _)) = pending_output.take() {
                        Self::delete_fbo(&self.gl, fbo);
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        let pending_scratch = if self.membership_scratch.is_none() {
            match Self::create_nearest_rgba_fbo(&self.gl, width, height) {
                Ok(value) => Some(value),
                Err(error) => {
                    if let Some((fbo, _)) = pending_output.take() {
                        Self::delete_fbo(&self.gl, fbo);
                    }
                    if let Some((texture, _)) = pending_lookup {
                        self.gl.delete_texture(Some(&texture));
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };

        if let Some((fbo, is_r8)) = pending_output {
            let composite = self.composites[composite_id].as_mut().unwrap();
            composite.output_fbo = Some(fbo);
            composite.output_is_r8 = is_r8;
            composite.dirty = true;
        }
        if let Some((texture, lookup_width)) = pending_lookup {
            let composite = self.composites[composite_id].as_mut().unwrap();
            composite.lookup_texture = Some(texture);
            composite.lookup_width = lookup_width;
            composite.dirty = true;
        }
        if let Some(scratch) = pending_scratch {
            self.membership_scratch = Some(scratch);
            self.membership_scratch_owner = None;
        }
        Ok(())
    }

    fn encode_composite_membership(
        &mut self,
        composite_id: usize,
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let mut sources = [ResolvedMaskSource::default(); MAX_COMPOSITE_SOURCES];
        let source_count = {
            let composite = self.composites[composite_id]
                .as_ref()
                .ok_or_else(|| JsValue::from_str("Composite layer is deallocated"))?;
            let source_count = composite.sources.len();
            sources[..source_count].copy_from_slice(&composite.sources);
            source_count
        };
        let mut source_textures: [Option<WebGlTexture>; MAX_COMPOSITE_SOURCES] =
            std::array::from_fn(|_| None);
        let mut source_is_red = [false; MAX_COMPOSITE_SOURCES];
        for (index, source) in sources[..source_count].iter().copied().enumerate() {
            source_textures[index] = Some(self.mask_source_texture(source)?);
            source_is_red[index] = self.mask_source_is_red(source)?;
        }
        let scratch = self
            .membership_scratch
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite membership scratch is unavailable"))?;
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;
        let _dither_guard = GlCapabilityGuard::disable(&self.gl, WebGl2RenderingContext::DITHER);
        Self::drain_gl_errors(&self.gl);
        Self::bind_draw_target(&self.gl, Some(&scratch.framebuffer));
        self.gl.viewport(0, 0, width_i32, height_i32);
        self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
        self.gl.clear(COLOR_BUFFER_BIT);
        self.gl.enable(BLEND);
        self.gl.blend_equation(FUNC_ADD);
        self.gl.blend_func(ONE, ONE);

        let mut completed_passes = 0usize;
        let result = (|| {
            let program = &self.programs.composite_membership;
            self.gl.use_program(Some(&program.program));
            self.bind_fullscreen_quad(program)?;
            let texture_units = self
                .gl
                .get_parameter(WebGl2RenderingContext::MAX_TEXTURE_IMAGE_UNITS)?
                .as_f64()
                .unwrap_or(0.0) as usize;
            let batch_size = texture_units.min(8);
            if batch_size == 0 {
                return Err(JsValue::from_str(
                    "Composite rendering requires fragment texture units",
                ));
            }

            for (batch_index, batch) in source_textures[..source_count]
                .chunks(batch_size)
                .enumerate()
            {
                let batch_start = batch_index * batch_size;
                let mut red_source_mask = 0i32;
                for local_slot in 0..batch.len() {
                    if source_is_red[batch_start + local_slot] {
                        red_source_mask |= 1 << local_slot;
                    }
                }
                for local_slot in 0..8usize {
                    let unit = if local_slot < batch.len() {
                        local_slot
                    } else {
                        0
                    };
                    self.gl.uniform1i(
                        program.uniforms.get(COMPOSITE_SOURCE_UNIFORMS[local_slot]),
                        unit as i32,
                    );
                    if local_slot < batch.len() {
                        self.gl
                            .active_texture(WebGl2RenderingContext::TEXTURE0 + unit as u32);
                        self.gl.bind_texture(
                            WebGl2RenderingContext::TEXTURE_2D,
                            batch[local_slot].as_ref(),
                        );
                    }
                }
                self.gl
                    .uniform1i(program.uniforms.get("u_source_count"), batch.len() as i32);
                self.gl
                    .uniform1i(program.uniforms.get("u_base_slot"), batch_start as i32);
                self.gl
                    .uniform1i(program.uniforms.get("u_red_source_mask"), red_source_mask);
                self.gl.draw_arrays(TRIANGLES, 0, 6);
                completed_passes += 1;
            }
            Self::check_gl_stage(&self.gl, "Composite membership rendering")?;
            Ok(())
        })();
        self.gl.disable(BLEND);
        if result.is_ok() {
            let composite = self.composites[composite_id].as_mut().unwrap();
            composite.membership_encode_count = composite.membership_encode_count.wrapping_add(1);
            composite.membership_encode_pass_count = composite
                .membership_encode_pass_count
                .wrapping_add(completed_passes as u64);
            composite.last_membership_encode_pass_count = completed_passes;
        }
        result
    }

    fn render_composite_lookup(
        &mut self,
        composite_id: usize,
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        let composite = self.composites[composite_id]
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite layer is deallocated"))?;
        let output = composite
            .output_fbo
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite output framebuffer is unavailable"))?;
        let lookup = composite
            .lookup_texture
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite lookup texture is unavailable"))?;
        let scratch = self
            .membership_scratch
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Composite membership scratch is unavailable"))?;
        let outline_source =
            ResolvedMaskSource::new(composite.outline_mask_id, MaskSourceKind::InternalOutline);
        let outline_is_red = self.mask_source_is_red(outline_source)?;
        let outline = self.mask_source_texture(outline_source)?;
        Self::drain_gl_errors(&self.gl);
        Self::bind_draw_target(&self.gl, Some(&output.framebuffer));
        self.gl.viewport(0, 0, width as i32, height as i32);
        self.gl.disable(BLEND);
        self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
        self.gl.clear(COLOR_BUFFER_BIT);

        let program = &self.programs.composite_lookup;
        self.gl.use_program(Some(&program.program));
        self.bind_fullscreen_quad(program)?;
        for (unit, (uniform, texture)) in [
            ("u_membership", &scratch.texture),
            ("u_lookup", lookup),
            ("u_outline", &outline),
        ]
        .into_iter()
        .enumerate()
        {
            self.gl
                .active_texture(WebGl2RenderingContext::TEXTURE0 + unit as u32);
            self.gl
                .bind_texture(WebGl2RenderingContext::TEXTURE_2D, Some(texture));
            self.gl
                .uniform1i(program.uniforms.get(uniform), unit as i32);
        }
        self.gl.uniform1i(
            program.uniforms.get("u_lookup_width"),
            composite.lookup_width,
        );
        self.gl.uniform1i(
            program.uniforms.get("u_inverted"),
            i32::from(composite.inverted),
        );
        self.gl.uniform1i(
            program.uniforms.get("u_outline_is_red"),
            i32::from(outline_is_red),
        );
        self.gl.draw_arrays(TRIANGLES, 0, 6);
        Self::check_gl_stage(&self.gl, "Composite lookup rendering")?;
        let composite = self.composites[composite_id].as_mut().unwrap();
        composite.lookup_render_count = composite.lookup_render_count.wrapping_add(1);
        Ok(())
    }

    fn validate_tile_inputs(
        export_width: u32,
        export_height: u32,
        tile_x: u32,
        tile_y: u32,
        tile_width: u32,
        tile_height: u32,
    ) -> Result<(), &'static str> {
        const MAX_EXACT_F32_INTEGER: u32 = 1 << 24;
        if export_width == 0 || export_height == 0 || tile_width == 0 || tile_height == 0 {
            return Err("Tile dimensions must be non-zero");
        }
        if export_width > MAX_EXACT_F32_INTEGER || export_height > MAX_EXACT_F32_INTEGER {
            return Err("Tile export dimensions exceed exact WebGL coordinate precision");
        }

        let tile_right = tile_x
            .checked_add(tile_width)
            .ok_or("Tile width overflows export bounds")?;
        let tile_bottom = tile_y
            .checked_add(tile_height)
            .ok_or("Tile height overflows export bounds")?;

        if tile_right > export_width || tile_bottom > export_height {
            return Err("Tile is outside export bounds");
        }

        Ok(())
    }

    fn tile_transform_matrix(
        mut transform: [f64; 9],
        export_width: u32,
        export_height: u32,
        tile_x: u32,
        tile_y: u32,
        tile_width: u32,
        tile_height: u32,
    ) -> [f64; 9] {
        let export_width = export_width as f64;
        let export_height = export_height as f64;
        let tile_x = tile_x as f64;
        let tile_y = tile_y as f64;
        let tile_width = tile_width as f64;
        let tile_height = tile_height as f64;

        let scale_x = export_width / tile_width;
        let offset_x = (export_width - 2.0 * tile_x) / tile_width - 1.0;
        let scale_y = export_height / tile_height;
        let offset_y = 1.0 - export_height / tile_height + 2.0 * tile_y / tile_height;

        transform[0] *= scale_x;
        transform[3] *= scale_x;
        transform[6] = transform[6] * scale_x + offset_x;
        transform[1] *= scale_y;
        transform[4] *= scale_y;
        transform[7] = transform[7] * scale_y + offset_y;
        transform
    }

    fn composite_layers(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        alpha: f32,
        clear_canvas: bool,
        blend_modes: Option<&[u8]>,
    ) -> Result<(), JsValue> {
        self.composite_layers_to_target(
            active_layer_ids,
            color_data,
            alpha,
            clear_canvas,
            blend_modes,
            None,
        )
    }

    fn composite_layers_to_target(
        &mut self,
        active_layer_ids: &[u32],
        color_data: &[f32],
        alpha: f32,
        clear_canvas: bool,
        blend_modes: Option<&[u8]>,
        target_framebuffer: Option<&WebGlFramebuffer>,
    ) -> Result<(), JsValue> {
        // Get canvas dimensions
        let (width, height) = self.get_canvas_size()?;
        let width_i32 = Self::checked_u32_to_i32("canvas width", width)?;
        let height_i32 = Self::checked_u32_to_i32("canvas height", height)?;

        // Bind output framebuffer
        Self::drain_gl_errors(&self.gl);
        Self::bind_draw_target(&self.gl, target_framebuffer);
        self.gl.viewport(0, 0, width_i32, height_i32);

        if clear_canvas {
            self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
            self.gl.clear(COLOR_BUFFER_BIT);
        }
        Self::check_gl_stage(&self.gl, "Final render target preparation")?;

        self.gl.enable(BLEND);
        self.gl.blend_equation(FUNC_ADD);

        // Render each active layer's FBO to canvas with its color/alpha
        let color_stride = Self::color_data_stride(active_layer_ids, color_data);
        for (color_index, &layer_id) in active_layer_ids.iter().enumerate() {
            let layer_idx = layer_id as usize;

            let color_offset = color_index * color_stride;
            if color_offset + color_stride <= color_data.len() {
                let layer_alpha = if color_stride == 4 {
                    color_data[color_offset + 3] * alpha
                } else {
                    alpha
                };
                let color = [
                    color_data[color_offset],
                    color_data[color_offset + 1],
                    color_data[color_offset + 2],
                    layer_alpha,
                ];
                Self::drain_gl_errors(&self.gl);
                match Self::blend_mode_at(blend_modes, color_index) {
                    1 => {
                        self.gl.blend_func_separate(
                            ONE,
                            ONE_MINUS_SRC_ALPHA,
                            ONE,
                            ONE_MINUS_SRC_ALPHA,
                        );
                    }
                    2 => {
                        self.gl.blend_func_separate(
                            ZERO,
                            ONE_MINUS_SRC_ALPHA,
                            ZERO,
                            ONE_MINUS_SRC_ALPHA,
                        );
                    }
                    _ => self.gl.blend_func(ONE, ONE),
                }
                let is_composite = self.composites.get(layer_idx).is_some_and(Option::is_some);
                let draw_result = if let Some(composite) =
                    self.composites.get(layer_idx).and_then(Option::as_ref)
                {
                    if let Some(output) = &composite.output_fbo {
                        self.draw_composite_texture(&output.texture, &color, composite.output_is_r8)
                    } else {
                        continue;
                    }
                } else if let Some(layer) = self.layers.get(layer_idx).and_then(Option::as_ref) {
                    self.draw_fbo_texture(&layer.fbo.texture, &color, layer.mask_in_red)
                } else {
                    continue;
                };
                let gl_result = Self::check_gl_stage(
                    &self.gl,
                    if is_composite {
                        "Composite final draw"
                    } else {
                        "Gerber final draw"
                    },
                );
                if let Err(error) = draw_result.and(gl_result) {
                    if is_composite {
                        self.composite_errors
                            .insert(layer_idx, js_value_message(&error));
                        continue;
                    }
                    self.gl.disable(BLEND);
                    return Err(error);
                }
            }
        }

        self.gl.disable(BLEND);

        Ok(())
    }

    /// Get the combined boundary from all layers
    pub fn get_boundary(&self) -> Boundary {
        if self.layer_count == 0 {
            return Boundary::new(0.0, 0.0, 0.0, 0.0);
        }

        // Combine boundaries from all active layers
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for (id, layer) in self.layers.iter().enumerate() {
            if self.internal_layer_ids.contains(&id) {
                continue;
            }
            let Some(layer) = layer else { continue };
            let b = &layer.boundary;
            min_x = min_x.min(b.min_x);
            max_x = max_x.max(b.max_x);
            min_y = min_y.min(b.min_y);
            max_y = max_y.max(b.max_y);
        }
        for composite in self.composites.iter().flatten() {
            let b = &composite.boundary;
            min_x = min_x.min(b.min_x);
            max_x = max_x.max(b.max_x);
            min_y = min_y.min(b.min_y);
            max_y = max_y.max(b.max_y);
        }

        Boundary::new(min_x, max_x, min_y, max_y)
    }

    /// Get the boundary for one active user layer.
    pub fn get_layer_boundary(&self, layer_id: usize) -> Result<Boundary, JsValue> {
        if self.internal_layer_ids.contains(&layer_id) {
            return Err(JsValue::from_str("Invalid layer index"));
        }
        let boundary =
            if let Some(composite) = self.composites.get(layer_id).and_then(Option::as_ref) {
                &composite.boundary
            } else {
                &self.get_layer(layer_id)?.boundary
            };
        Ok(Boundary::new(
            boundary.min_x,
            boundary.max_x,
            boundary.min_y,
            boundary.max_y,
        ))
    }

    /// Resize framebuffers when canvas size changes
    pub fn resize(&mut self) -> Result<(), JsValue> {
        let (width, height) = self.get_canvas_size()?;
        self.resize_to(width, height)
    }

    /// Resize framebuffers to explicit dimensions.
    pub fn resize_to(&mut self, width: u32, height: u32) -> Result<(), JsValue> {
        Self::validate_framebuffer_size(width, height)?;
        let _object_bindings = GlObjectBindingStateGuard::capture(&self.gl)?;
        let mut pending_fbos = FboListBuildGuard::new(&self.gl, self.layers.len())?;

        for (layer_id, layer) in self.layers.iter().enumerate() {
            let fbo = match layer {
                Some(layer) => Some(if self.internal_layer_ids.contains(&layer_id) {
                    Self::create_red_mask_fbo(&self.gl, width, height, layer.has_path_regions)?
                } else {
                    Self::create_layer_mask_fbo(&self.gl, width, height, layer.has_path_regions)?
                }),
                None => None,
            };
            pending_fbos.push(fbo);
        }

        let replacements = pending_fbos.commit();
        self.release_msaa_target();
        self.msaa_failed_size = None;
        if self.explicit_size.is_some() {
            self.explicit_size = Some((width, height));
        }
        for (layer, replacement) in self.layers.iter_mut().zip(replacements) {
            if let (Some(layer), Some(replacement)) = (layer, replacement) {
                layer.mask_in_red = replacement.color_format == "R8";
                let old_fbo = std::mem::replace(&mut layer.fbo, replacement);
                Self::delete_fbo(&self.gl, old_fbo);
                layer.fbo_dirty = true;
                layer.fbo_transform = None;
            }
        }
        for composite in self.composites.iter_mut().flatten() {
            if let Some(output) = composite.output_fbo.take() {
                Self::delete_fbo(&self.gl, output);
            }
            composite.dirty = true;
            composite.membership_dirty = true;
            composite.transform = None;
        }
        if let Some(scratch) = self.membership_scratch.take() {
            Self::delete_fbo(&self.gl, scratch);
        }
        self.membership_scratch_owner = None;
        self.composite_area_scan = None;
        self.composite_errors.clear();

        Ok(())
    }

    /// Recreate WebGL-owned resources after the browser restores a lost context.
    /// Parsed Gerber geometry and stable layer IDs are preserved.
    pub fn restore_context(&mut self, gl: WebGl2RenderingContext) -> Result<(), JsValue> {
        self.restore_context_for_size(gl, self.explicit_size)
    }

    pub fn restore_context_with_size(
        &mut self,
        gl: WebGl2RenderingContext,
        width: u32,
        height: u32,
    ) -> Result<(), JsValue> {
        Self::validate_framebuffer_size(width, height)?;
        self.restore_context_for_size(gl, Some((width, height)))
    }

    fn restore_context_for_size(
        &mut self,
        gl: WebGl2RenderingContext,
        next_explicit_size: Option<(u32, u32)>,
    ) -> Result<(), JsValue> {
        if self
            .layers
            .iter()
            .flatten()
            .any(|layer| layer.cpu_geometry_released)
        {
            return Err(JsValue::from_str(
                "Layer geometry has been released from WebAssembly memory; rebuild layers from source files to restore WebGL context",
            ));
        }
        // The replacement context can be shared with an embedding
        // application just like the original one. Resource reconstruction
        // must not leak its framebuffer/texture/buffer bindings on either a
        // successful commit or any partial-build error path.
        let _object_bindings = GlObjectBindingStateGuard::capture(&gl)?;

        let mut new_buffer_caches =
            Self::reserved_vec("restored buffer caches", self.layers.len())?;
        for layer in &self.layers {
            new_buffer_caches.push(match layer {
                Some(layer) => Some(Self::create_buffer_caches(layer.gerber_data.len())?),
                None => None,
            });
        }

        let (width, height) = match next_explicit_size {
            Some(size) => size,
            None => Self::get_canvas_size_from_gl(&gl)?,
        };
        let mut pending = RendererResourcesBuildGuard::new(&gl, self.layers.len())?;
        pending.programs = Some(ShaderPrograms::new(&gl)?);
        pending.quad_buffer = Some(Self::create_quad_buffer(&gl)?);
        pending.fullscreen_vertex_array = Some(
            gl.create_vertex_array()
                .ok_or_else(|| JsValue::from_str("Failed to create fullscreen vertex array"))?,
        );

        for (layer_id, layer) in self.layers.iter().enumerate() {
            if layer.is_some() {
                let layer = layer.as_ref().unwrap();
                pending
                    .fbos
                    .push(Some(if self.internal_layer_ids.contains(&layer_id) {
                        Self::create_red_mask_fbo(&gl, width, height, layer.has_path_regions)?
                    } else {
                        Self::create_layer_mask_fbo(&gl, width, height, layer.has_path_regions)?
                    }));
            } else {
                pending.fbos.push(None);
            }
        }
        let (programs, quad_buffer, fullscreen_vertex_array, new_fbos) = pending.commit();

        let old_gl = self.gl.clone();
        // Release the multisample target on the context that owns it (a
        // no-op if that context is already lost) and start over on the new
        // one.
        if let Some(target) = self.msaa_target.take() {
            Self::delete_msaa_target(&old_gl, target);
        }
        self.msaa_unsupported = false;
        self.msaa_failed_size = None;
        self.msaa_unexpected_error = None;
        self.msaa_supported_samples = None;
        self.batch_multisampled = false;
        let old_programs = std::mem::replace(&mut self.programs, programs);
        let old_quad_buffer = std::mem::replace(&mut self.quad_buffer, quad_buffer);
        let old_fullscreen_vertex_array =
            std::mem::replace(&mut self.fullscreen_vertex_array, fullscreen_vertex_array);

        for ((layer, new_fbo), new_caches) in
            self.layers.iter_mut().zip(new_fbos).zip(new_buffer_caches)
        {
            if let (Some(layer), Some(new_fbo), Some(new_caches)) = (layer, new_fbo, new_caches) {
                layer.mask_in_red = new_fbo.color_format == "R8";
                let old_fbo = std::mem::replace(&mut layer.fbo, new_fbo);
                Self::delete_fbo(&old_gl, old_fbo);

                for cache in std::mem::take(&mut layer.buffer_caches) {
                    Self::delete_buffer_cache(&old_gl, cache);
                }
                layer.buffer_caches = new_caches;
                layer.fbo_dirty = true;
                layer.fbo_transform = None;
            }
        }

        old_gl.delete_buffer(Some(&old_quad_buffer));
        old_gl.delete_vertex_array(Some(&old_fullscreen_vertex_array));
        Self::delete_shader_programs(&old_gl, &old_programs);
        Self::delete_highlight_resources_from(
            &old_gl,
            &mut self.highlight_program,
            &mut self.highlight_stencil_program,
            &mut self.highlight_buffer,
            &mut self.highlight_buffer_lo,
            &mut self.highlight_vertex_array,
        );
        for composite in self.composites.iter_mut().flatten() {
            if let Some(output) = composite.output_fbo.take() {
                Self::delete_fbo(&old_gl, output);
            }
            if let Some(lookup) = composite.lookup_texture.take() {
                old_gl.delete_texture(Some(&lookup));
            }
            composite.lookup_width = 0;
            composite.output_is_r8 = false;
            composite.dirty = true;
            composite.membership_dirty = true;
            composite.transform = None;
        }
        if let Some(scratch) = self.membership_scratch.take() {
            Self::delete_fbo(&old_gl, scratch);
        }
        self.membership_scratch_owner = None;
        self.selection_composite_id = None;
        self.composite_area_scan = None;
        self.composite_errors.clear();
        self.explicit_size = next_explicit_size;
        self.gl = gl;

        Ok(())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.release_msaa_target();
        self.clear_all();
        self.delete_highlight_resources();
        self.gl
            .delete_vertex_array(Some(&self.fullscreen_vertex_array));
        self.gl.delete_buffer(Some(&self.quad_buffer));
        Self::delete_shader_programs(&self.gl, &self.programs);
    }
}

/// Screen pixels per world unit along the weaker axis of a view transform
/// (column-major 3x3, world to clip space): the smaller singular value of
/// its 2x2 part scaled to pixels. Clamped away from zero so shaders can
/// divide by it.
fn weakest_pixels_per_world(
    transform: &[f32; 9],
    viewport_width: u32,
    viewport_height: u32,
) -> f32 {
    let half_width = viewport_width.max(1) as f64 * 0.5;
    let half_height = viewport_height.max(1) as f64 * 0.5;
    let axis_x = [
        transform[0] as f64 * half_width,
        transform[1] as f64 * half_height,
    ];
    let axis_y = [
        transform[3] as f64 * half_width,
        transform[4] as f64 * half_height,
    ];
    let a = axis_x[0] * axis_x[0] + axis_x[1] * axis_x[1];
    let b = axis_x[0] * axis_y[0] + axis_x[1] * axis_y[1];
    let d = axis_y[0] * axis_y[0] + axis_y[1] * axis_y[1];
    let discriminant = ((a - d) * (a - d) + 4.0 * b * b).max(0.0).sqrt();
    let weakest_squared = ((a + d - discriminant) * 0.5).max(0.0);
    let pixels_per_world = weakest_squared.sqrt() as f32;
    if pixels_per_world.is_finite() {
        pixels_per_world.max(0.000001)
    } else {
        0.000001
    }
}

#[cfg(test)]
mod tests;
