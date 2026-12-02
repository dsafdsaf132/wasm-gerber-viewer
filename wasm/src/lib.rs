#![cfg_attr(
    all(target_arch = "wasm64", target_feature = "simd128"),
    feature(simd_wasm64)
)]

#[cfg(any(target_arch = "wasm32", target_arch = "wasm64", test))]
mod allocator;
mod drill;
mod geometry;
mod interaction;
mod odb;
mod parser;
mod renderer;
mod util;

use crate::drill::{
    parse_drill_with_offset, parse_drill_with_offset_and_interactions, DrillParseResult,
};
use crate::geometry::{
    gerber_data_layers_from_js, gerber_data_layers_into_js, Boundary, GerberData,
};
use crate::interaction::InteractionLayer;
use crate::parser::{
    parse_gerber_payload_with_progress, GerberParser, ParseProgress, ParseStage, ParsedGerberLayer,
};
use crate::renderer::Renderer;
use crate::util::format_bytes;
use js_sys::{Object, Reflect, Uint32Array};
use wasm_bindgen::prelude::*;
use web_sys::WebGl2RenderingContext;

const DRILL_OUTLINE_WIDTH_MM: f32 = 0.0;

/// Initialize panic hook for better error messages in browser console
#[wasm_bindgen]
pub fn init_panic_hook() {
    #[cfg(feature = "console_error_panic_hook")]
    console_error_panic_hook::set_once();
    #[cfg(target_arch = "wasm64")]
    set_wasm64_panic_hook_once();
}

/// `console_error_panic_hook` only reports on wasm32 and writes to a stderr
/// that does not exist anywhere else, so a memory64 build logs its own panics.
#[cfg(target_arch = "wasm64")]
fn set_wasm64_panic_hook_once() {
    static SET_HOOK: std::sync::Once = std::sync::Once::new();
    SET_HOOK.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let mut message = info.to_string();
            let stack = Reflect::get(&js_sys::Error::new(""), &JsValue::from_str("stack"))
                .ok()
                .and_then(|stack| stack.as_string());
            if let Some(stack) = stack {
                message.push_str("\n\nStack:\n\n");
                message.push_str(&stack);
            }
            web_sys::console::error_1(&JsValue::from_str(&message));
        }));
    });
}

/// Width of this build's linear-memory addresses in bits: 32 for the wasm32
/// package, 64 for the memory64 package.
#[wasm_bindgen]
pub fn memory_address_bits() -> u32 {
    usize::BITS
}

/// Bound allocator spare capacity to the viewer's active linear-memory limit.
/// Required allocations may still grow beyond it; this is not a hard limit.
#[cfg(any(target_arch = "wasm32", target_arch = "wasm64"))]
#[wasm_bindgen]
pub fn set_speculative_growth_limit_pages(page_count: u32) {
    allocator::set_speculative_growth_limit_pages(page_count);
}

#[cfg(test)]
mod tests;

/// Preflight a large JS-to-WASM input copy with catchable allocation failure.
#[wasm_bindgen]
pub fn reserve_input_capacity(byte_count: usize) -> Result<(), JsValue> {
    let mut buffer = Vec::<u8>::new();
    buffer.try_reserve_exact(byte_count).map_err(|_| {
        JsValue::from_str(&format!(
            "Not enough WebAssembly memory to load file input ({})",
            format_bytes(byte_count)
        ))
    })?;
    Ok(())
}

fn parse_layer_data(
    content: &str,
    offset_x: f64,
    offset_y: f64,
    preserve_arc_regions: bool,
    arc_tessellation_quality: u32,
    preserve_region_source_contours: bool,
) -> Result<Vec<GerberData>, JsValue> {
    if !offset_x.is_finite() || !offset_y.is_finite() {
        return Err(JsValue::from_str("Layer offset must be finite"));
    }

    let mut parser = GerberParser::with_options(preserve_arc_regions, arc_tessellation_quality);
    parser.preserve_region_source_contours = preserve_region_source_contours;
    let mut gerber_data_layers = parser.parse(content)?;

    if offset_x != 0.0 || offset_y != 0.0 {
        for layer in &mut gerber_data_layers {
            layer.translate_f64(offset_x, offset_y);
        }
    }

    let non_empty_layers: Vec<_> = gerber_data_layers
        .into_iter()
        .filter(|layer| layer.has_geometry())
        .collect();

    if non_empty_layers.is_empty() {
        return Err(JsValue::from_str(
            "File does not contain valid Gerber data (no geometry found)",
        ));
    }

    Ok(non_empty_layers)
}

fn parse_layer_payload_data(
    content: &str,
    offset_x: f64,
    offset_y: f64,
    preserve_arc_regions: bool,
    arc_tessellation_quality: u32,
    collect_interactions: bool,
    progress: Option<ParseProgress>,
) -> Result<ParsedGerberLayer, JsValue> {
    if !offset_x.is_finite() || !offset_y.is_finite() {
        return Err(JsValue::from_str("Layer offset must be finite"));
    }

    let mut payload = parse_gerber_payload_with_progress(
        content,
        preserve_arc_regions,
        arc_tessellation_quality,
        collect_interactions,
        progress,
    )?;

    if offset_x != 0.0 || offset_y != 0.0 {
        for layer in &mut payload.render_layers {
            layer.translate_f64(offset_x, offset_y);
        }
        if let Some(interaction_layer) = &mut payload.interaction_layer {
            interaction_layer.translate_f64(offset_x, offset_y);
        }
    }

    payload.render_layers.retain(|layer| layer.has_geometry());

    if payload.render_layers.is_empty() {
        return Err(JsValue::from_str(
            "File does not contain valid Gerber data (no geometry found)",
        ));
    }

    Ok(payload)
}

#[wasm_bindgen]
pub fn parse_gerber_layer(
    content: String,
    offset_x: f64,
    offset_y: f64,
) -> Result<JsValue, JsValue> {
    let gerber_data_layers = parse_layer_data(&content, offset_x, offset_y, true, 1, false)?;
    drop(content);
    gerber_data_layers_into_js(gerber_data_layers)
}

#[wasm_bindgen]
pub fn parse_gerber_layer_with_options(
    content: String,
    offset_x: f64,
    offset_y: f64,
    preserve_arc_regions: bool,
    arc_tessellation_quality: u32,
) -> Result<JsValue, JsValue> {
    let gerber_data_layers = parse_layer_data(
        &content,
        offset_x,
        offset_y,
        preserve_arc_regions,
        arc_tessellation_quality,
        false,
    )?;
    drop(content);
    gerber_data_layers_into_js(gerber_data_layers)
}

#[wasm_bindgen]
pub fn parse_gerber_layer_payload_with_options(
    content: String,
    offset_x: f64,
    offset_y: f64,
    preserve_arc_regions: bool,
    arc_tessellation_quality: u32,
) -> Result<JsValue, JsValue> {
    let payload = parse_layer_payload_data(
        &content,
        offset_x,
        offset_y,
        preserve_arc_regions,
        arc_tessellation_quality,
        true,
        None,
    )?;
    drop(content);
    parsed_layer_payload_to_js(payload)
}

/// `parse_gerber_layer_payload_with_options` that calls
/// `on_progress(stage, done, total)` while it works: `"commands"` counts the
/// bytes of the file read, `"geometry"` the parsed shapes that have become
/// render buffers, a polarity layer at a time, and `"packing"` (0 of 1) starts
/// the copy of the result into JS.
/// What the callback throws is ignored. Without `collect_interactions` the
/// result has no picking data (`interactionPayload` is null).
#[wasm_bindgen]
pub fn parse_gerber_layer_payload_with_progress(
    content: String,
    offset_x: f64,
    offset_y: f64,
    preserve_arc_regions: bool,
    arc_tessellation_quality: u32,
    collect_interactions: bool,
    on_progress: js_sys::Function,
) -> Result<JsValue, JsValue> {
    let report = move |stage: &str, done: usize, total: usize| {
        let _ = on_progress.call3(
            &JsValue::NULL,
            &JsValue::from_str(stage),
            &JsValue::from_f64(done as f64),
            &JsValue::from_f64(total as f64),
        );
    };
    let parse_report = report.clone();
    let payload = parse_layer_payload_data(
        &content,
        offset_x,
        offset_y,
        preserve_arc_regions,
        arc_tessellation_quality,
        collect_interactions,
        Some(Box::new(move |stage: ParseStage, done, total| {
            parse_report(stage.as_str(), done, total)
        })),
    )?;
    drop(content);
    report("packing", 0, 1);
    parsed_layer_payload_to_js(payload)
}

fn parsed_layer_payload_to_js(payload: ParsedGerberLayer) -> Result<JsValue, JsValue> {
    let object = Object::new();
    let render_js = gerber_data_layers_into_js(payload.render_layers)?;
    Reflect::set(&object, &JsValue::from_str("renderPayload"), &render_js)?;
    let interaction_js = match payload.interaction_layer {
        Some(layer) => layer.to_compact_js()?,
        None => JsValue::NULL,
    };
    Reflect::set(
        &object,
        &JsValue::from_str("interactionPayload"),
        &interaction_js,
    )?;
    Ok(object.into())
}

fn drill_parse_result_to_js(drill: DrillParseResult) -> Result<JsValue, JsValue> {
    let object = Object::new();
    Reflect::set(
        &object,
        &JsValue::from_str("outlineLayer"),
        &gerber_data_layers_into_js(vec![drill.outline_layer])?,
    )?;
    Reflect::set(
        &object,
        &JsValue::from_str("fillLayer"),
        &gerber_data_layers_into_js(vec![drill.fill_layer])?,
    )?;
    Reflect::set(
        &object,
        &JsValue::from_str("metadata"),
        &drill.metadata.to_js()?,
    )?;
    Reflect::set(
        &object,
        &JsValue::from_str("interactionPayload"),
        &match drill.interaction_layer {
            Some(layer) => layer.to_compact_js()?,
            None => JsValue::NULL,
        },
    )?;
    Ok(object.into())
}

/// Decompress a UNIX `compress` (`.Z`) stream, the per-file compression many
/// CAM tools apply to ODB++ `features` files. The output is capped at
/// `max_output_bytes`; the viewer charges it to the archive byte budget.
#[wasm_bindgen]
pub fn decompress_unix_z(bytes: &[u8], max_output_bytes: usize) -> Result<Vec<u8>, JsValue> {
    crate::odb::decompress_unix_z(bytes, max_output_bytes)
        .map_err(|message| JsValue::from_str(&message))
}

/// Diagnostics of the most recent ODB++ layer parsed by this module instance
/// ("Skipped or approximated: ..."), or `undefined` when there were none.
/// Read it right after a parse or add call for an ODB++ layer envelope.
#[wasm_bindgen]
pub fn take_last_odb_diagnostics() -> Option<String> {
    crate::odb::take_last_diagnostics()
}

#[wasm_bindgen]
pub fn parse_drill_layer(
    content: String,
    offset_x: f64,
    offset_y: f64,
) -> Result<JsValue, JsValue> {
    let drill = parse_drill_with_offset(&content, DRILL_OUTLINE_WIDTH_MM, offset_x, offset_y)?;
    drill_parse_result_to_js(drill)
}

/// Parse a drill layer in a worker, optionally including feature picking data.
#[wasm_bindgen]
pub fn parse_drill_layer_payload(
    content: String,
    offset_x: f64,
    offset_y: f64,
    collect_interactions: bool,
) -> Result<JsValue, JsValue> {
    let drill = if collect_interactions {
        parse_drill_with_offset_and_interactions(
            &content,
            DRILL_OUTLINE_WIDTH_MM,
            offset_x,
            offset_y,
        )?
    } else {
        parse_drill_with_offset(&content, DRILL_OUTLINE_WIDTH_MM, offset_x, offset_y)?
    };
    drill_parse_result_to_js(drill)
}

/// Main Gerber processor with stateful WebGL renderer
#[wasm_bindgen]
pub struct GerberProcessor {
    renderer: Option<Renderer>,
    preserve_arc_regions: bool,
    arc_tessellation_quality: u32,
    minimum_feature_pixels: f32,
    anti_aliasing: bool,
    msaa_samples: u32,
    drill_outline_pixels: f32,
    drill_outline_layer_ids: Vec<u32>,
    drill_layer_ids: Vec<u32>,
    interaction_enabled: bool,
    interaction_layers: Vec<Option<InteractionLayer>>,
}

impl Default for GerberProcessor {
    fn default() -> Self {
        Self {
            renderer: None,
            preserve_arc_regions: true,
            arc_tessellation_quality: 1,
            minimum_feature_pixels: 0.0,
            anti_aliasing: false,
            msaa_samples: 4,
            drill_outline_pixels: 0.0,
            drill_outline_layer_ids: Vec::new(),
            drill_layer_ids: Vec::new(),
            interaction_enabled: false,
            interaction_layers: Vec::new(),
        }
    }
}

impl GerberProcessor {
    fn reset_renderer_generation_state(&mut self) {
        self.drill_outline_layer_ids.clear();
        self.drill_layer_ids.clear();
        self.interaction_layers.clear();
    }

    fn add_parsed_layers(&mut self, gerber_data_layers: Vec<GerberData>) -> Result<u32, JsValue> {
        let non_empty_layers: Vec<_> = gerber_data_layers
            .into_iter()
            .filter(|layer| layer.has_geometry())
            .collect();

        // If no non-empty layers found, reject the file as invalid Gerber
        if non_empty_layers.is_empty() {
            return Err(JsValue::from_str(
                "File does not contain valid Gerber data (no geometry found)",
            ));
        }

        // Add to renderer
        if let Some(renderer) = &mut self.renderer {
            let layer_index = renderer.add_layer(non_empty_layers)?;

            // For now, layer_id matches layer_index
            // In a more complex implementation, we could maintain a mapping
            Ok(layer_index as u32)
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    fn add_parsed_layer_payload(&mut self, payload: ParsedGerberLayer) -> Result<u32, JsValue> {
        let interaction_layer = payload.interaction_layer;
        let layer_id = self.add_parsed_layers(payload.render_layers)?;
        self.set_interaction_layer(layer_id as usize, interaction_layer);
        Ok(layer_id)
    }

    fn add_drill_parse_result(&mut self, drill: DrillParseResult) -> Result<JsValue, JsValue> {
        let DrillParseResult {
            outline_layer,
            fill_layer,
            metadata,
            interaction_layer,
        } = drill;
        let result = self.add_drill_geometry(outline_layer, fill_layer, interaction_layer)?;
        Reflect::set(&result, &JsValue::from_str("metadata"), &metadata.to_js()?)?;
        Ok(result)
    }

    fn add_drill_geometry(
        &mut self,
        outline_layer: GerberData,
        fill_layer: GerberData,
        interaction_layer: Option<InteractionLayer>,
    ) -> Result<JsValue, JsValue> {
        if !fill_layer.has_geometry() {
            return Err(JsValue::from_str(
                "File does not contain valid drill data (no holes found)",
            ));
        }
        self.drill_outline_layer_ids
            .try_reserve(1)
            .map_err(|_| JsValue::from_str("Unable to reserve drill outline layer bookkeeping"))?;
        self.drill_layer_ids
            .try_reserve(2)
            .map_err(|_| JsValue::from_str("Unable to reserve drill layer bookkeeping"))?;

        let (outline_layer_id, fill_layer_id) = {
            let Some(renderer) = &mut self.renderer else {
                return Err(JsValue::from_str(
                    "Renderer not initialized. Call init() first.",
                ));
            };

            let outline_layer_id = renderer.add_layer(vec![outline_layer])?;
            renderer.set_layer_inner_outline(outline_layer_id, self.drill_outline_pixels, 0.0)?;
            let fill_layer_id = match renderer.add_layer(vec![fill_layer]) {
                Ok(layer_id) => layer_id,
                Err(error) => {
                    let _ = renderer.remove_layer(outline_layer_id);
                    return Err(error);
                }
            };
            (outline_layer_id, fill_layer_id)
        };

        self.drill_outline_layer_ids.push(outline_layer_id as u32);
        self.drill_layer_ids.push(outline_layer_id as u32);
        self.drill_layer_ids.push(fill_layer_id as u32);
        self.set_interaction_layer(outline_layer_id, interaction_layer);
        self.set_interaction_layer(fill_layer_id, None);

        let object = Object::new();
        Reflect::set(
            &object,
            &JsValue::from_str("outlineLayerId"),
            &JsValue::from_f64(outline_layer_id as f64),
        )?;
        Reflect::set(
            &object,
            &JsValue::from_str("fillLayerId"),
            &JsValue::from_f64(fill_layer_id as f64),
        )?;
        Ok(object.into())
    }

    fn set_interaction_layer(
        &mut self,
        layer_id: usize,
        interaction_layer: Option<InteractionLayer>,
    ) {
        if !self.interaction_enabled {
            return;
        }

        if self.interaction_layers.len() <= layer_id {
            self.interaction_layers.resize_with(layer_id + 1, || None);
        }
        self.interaction_layers[layer_id] = interaction_layer;
    }

    fn remove_interaction_layer(&mut self, layer_id: usize) {
        if let Some(slot) = self.interaction_layers.get_mut(layer_id) {
            *slot = None;
        }
    }

    fn pick_interaction_feature_internal(
        &self,
        layer_ids: &[u32],
        x: f32,
        y: f32,
        tolerance: f32,
        after: Option<(u32, usize)>,
    ) -> Result<JsValue, JsValue> {
        if !self.interaction_enabled {
            return Ok(JsValue::NULL);
        }
        if !x.is_finite() || !y.is_finite() || !tolerance.is_finite() {
            return Err(JsValue::from_str("Pick coordinates must be finite"));
        }

        let mut first_hit = None;
        let mut found_after = after.is_none();

        for &layer_id in layer_ids.iter().rev() {
            let Some(Some(interaction_layer)) = self.interaction_layers.get(layer_id as usize)
            else {
                continue;
            };

            if let Some((after_layer_id, after_feature_id)) = after {
                if layer_id == after_layer_id && !found_after {
                    if first_hit.is_none() {
                        first_hit = interaction_layer
                            .pick(x, y, tolerance)
                            .map(|(feature_id, feature)| (layer_id, feature_id, feature));
                    }

                    let (hit, saw_after) =
                        interaction_layer.pick_after(x, y, tolerance, Some(after_feature_id));
                    if let Some((feature_id, feature)) = hit {
                        return feature.info_to_js(layer_id, feature_id);
                    }
                    if saw_after {
                        found_after = true;
                    }
                    continue;
                }
            }

            if let Some((feature_id, feature)) = interaction_layer.pick(x, y, tolerance) {
                if first_hit.is_none() {
                    first_hit = Some((layer_id, feature_id, feature));
                }
                if found_after {
                    return feature.info_to_js(layer_id, feature_id);
                }
            }
        }

        if let Some((layer_id, feature_id, feature)) = first_hit {
            return feature.info_to_js(layer_id, feature_id);
        }

        Ok(JsValue::NULL)
    }
}

#[wasm_bindgen]
impl GerberProcessor {
    /// Create a new GerberProcessor instance
    #[wasm_bindgen(constructor)]
    pub fn new() -> GerberProcessor {
        GerberProcessor::default()
    }

    /// Initialize with WebGL 2.0 context
    ///
    /// # Arguments
    /// * `gl` - WebGL 2.0 rendering context from canvas
    ///
    /// # Returns
    /// * `"init_done"` signal on success
    pub fn init(&mut self, gl: WebGl2RenderingContext) -> Result<String, JsValue> {
        // Create renderer with WebGL context (initially no layers)
        let mut renderer = Renderer::new(gl)?;
        renderer.set_minimum_feature_pixels(self.minimum_feature_pixels);
        renderer.set_anti_aliasing(self.anti_aliasing);
        renderer.set_msaa_samples(self.msaa_samples)?;
        self.renderer = Some(renderer);
        self.reset_renderer_generation_state();
        Ok("init_done".to_string())
    }

    /// Initialize with WebGL 2.0 context and explicit framebuffer size.
    ///
    /// This is intended for headless contexts that do not expose an HTML canvas.
    pub fn init_with_size(
        &mut self,
        gl: WebGl2RenderingContext,
        width: u32,
        height: u32,
    ) -> Result<String, JsValue> {
        let mut renderer = Renderer::new_headless(gl, width, height)?;
        renderer.set_minimum_feature_pixels(self.minimum_feature_pixels);
        renderer.set_anti_aliasing(self.anti_aliasing);
        renderer.set_msaa_samples(self.msaa_samples)?;
        self.renderer = Some(renderer);
        self.reset_renderer_generation_state();
        Ok("init_done".to_string())
    }

    /// Configure how regions containing arcs are parsed.
    ///
    /// When true, arc-containing regions are preserved for analytic WebGL rendering.
    /// When false, arcs are approximated into contour points before triangulation.
    pub fn set_preserve_arc_regions(&mut self, preserve_arc_regions: bool) {
        self.preserve_arc_regions = preserve_arc_regions;
    }

    /// Configure arc tessellation quality for legacy approximated region arcs.
    ///
    /// `0` = low, `1` = normal, `2` = high.
    pub fn set_arc_tessellation_quality(&mut self, arc_tessellation_quality: u32) {
        self.arc_tessellation_quality = arc_tessellation_quality.min(2);
    }

    /// Configure minimum display size for tiny rendered features.
    ///
    /// `0.0` disables the adjustment. Current implementation applies to
    /// analytic line and arc strokes in the WebGL renderer.
    pub fn set_minimum_feature_pixels(&mut self, pixels: f32) {
        self.minimum_feature_pixels = if pixels.is_finite() {
            pixels.clamp(0.0, 8.0)
        } else {
            0.0
        };

        if let Some(renderer) = &mut self.renderer {
            renderer.set_minimum_feature_pixels(self.minimum_feature_pixels);
        }
    }

    /// Turn anti-aliased layer masks on or off (default off). Independent of
    /// the minimum line width; applies to the viewer, screenshots and the
    /// renderer API alike because they all go through this processor.
    pub fn set_anti_aliasing(&mut self, enabled: bool) {
        self.anti_aliasing = enabled;
        if let Some(renderer) = &mut self.renderer {
            renderer.set_anti_aliasing(enabled);
        }
    }

    /// Requested mask sample count. Unsupported counts fall back to a lower
    /// supported count shared by the mask and stencil formats.
    pub fn set_msaa_samples(&mut self, samples: u32) -> Result<(), JsValue> {
        if !matches!(samples, 2 | 4 | 8 | 16) {
            return Err(JsValue::from_str("MSAA samples must be 2, 4, 8 or 16"));
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.set_msaa_samples(samples)?;
        }
        self.msaa_samples = samples;
        Ok(())
    }

    pub fn set_drill_outline_pixels(&mut self, pixels: f32) {
        self.drill_outline_pixels = if pixels.is_finite() {
            pixels.clamp(0.0, 8.0)
        } else {
            0.0
        };

        if let Some(renderer) = &mut self.renderer {
            self.drill_outline_layer_ids.retain(|&layer_id| {
                renderer
                    .set_layer_inner_outline(layer_id as usize, self.drill_outline_pixels, 0.0)
                    .is_ok()
            });
        }
    }

    pub fn set_interactions_enabled(&mut self, enabled: bool) {
        self.interaction_enabled = enabled;
        if !enabled {
            self.interaction_layers.clear();
        }
    }

    pub fn set_layer_inner_outline(
        &mut self,
        layer_id: u32,
        pixels: f32,
        world: f32,
    ) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.set_layer_inner_outline(layer_id as usize, pixels, world)?;
            Ok("layer_inner_outline_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    pub fn set_layer_feature_extra_pixels(
        &mut self,
        layer_id: u32,
        pixels: f32,
    ) -> Result<String, JsValue> {
        self.set_layer_inner_outline(layer_id, pixels, 0.0)
    }

    /// Recreate WebGL-owned resources after browser context restoration.
    ///
    /// This can recreate GPU resources only while parsed geometry is still retained.
    /// After geometry has been released to reduce WASM memory, JS should rebuild
    /// layers from the retained source file contents.
    pub fn restore_context(&mut self, gl: WebGl2RenderingContext) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.restore_context(gl)?;
        } else {
            let mut renderer = Renderer::new(gl)?;
            renderer.set_minimum_feature_pixels(self.minimum_feature_pixels);
            renderer.set_anti_aliasing(self.anti_aliasing);
            renderer.set_msaa_samples(self.msaa_samples)?;
            self.renderer = Some(renderer);
        }

        Ok("restore_done".to_string())
    }

    /// Recreate WebGL-owned resources with an explicit framebuffer size.
    pub fn restore_context_with_size(
        &mut self,
        gl: WebGl2RenderingContext,
        width: u32,
        height: u32,
    ) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.restore_context_with_size(gl, width, height)?;
        } else {
            let mut renderer = Renderer::new_headless(gl, width, height)?;
            renderer.set_minimum_feature_pixels(self.minimum_feature_pixels);
            renderer.set_anti_aliasing(self.anti_aliasing);
            renderer.set_msaa_samples(self.msaa_samples)?;
            self.renderer = Some(renderer);
        }

        Ok("restore_done".to_string())
    }

    /// Add a new layer to the renderer
    ///
    /// # Arguments
    /// * `content` - Gerber file content as string
    ///
    /// # Returns
    /// * Layer ID (u32) for tracking this layer
    pub fn add_layer(&mut self, content: String) -> Result<u32, JsValue> {
        if self.interaction_enabled {
            let payload = parse_layer_payload_data(
                &content,
                0.0,
                0.0,
                self.preserve_arc_regions,
                self.arc_tessellation_quality,
                true,
                None,
            )?;
            return self.add_parsed_layer_payload(payload);
        }

        let gerber_data_layers = parse_layer_data(
            &content,
            0.0,
            0.0,
            self.preserve_arc_regions,
            self.arc_tessellation_quality,
            false,
        )?;
        self.add_parsed_layers(gerber_data_layers)
    }

    /// Add a new layer after translating its parsed geometry.
    ///
    /// # Arguments
    /// * `content` - Gerber file content as string
    /// * `offset_x` - Horizontal offset in parsed Gerber world units
    /// * `offset_y` - Vertical offset in parsed Gerber world units
    ///
    /// # Returns
    /// * Layer ID (u32) for tracking this layer
    pub fn add_layer_with_offset(
        &mut self,
        content: String,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<u32, JsValue> {
        if self.interaction_enabled {
            let payload = parse_layer_payload_data(
                &content,
                offset_x,
                offset_y,
                self.preserve_arc_regions,
                self.arc_tessellation_quality,
                true,
                None,
            )?;
            return self.add_parsed_layer_payload(payload);
        }

        let gerber_data_layers = parse_layer_data(
            &content,
            offset_x,
            offset_y,
            self.preserve_arc_regions,
            self.arc_tessellation_quality,
            false,
        )?;
        self.add_parsed_layers(gerber_data_layers)
    }

    /// Add an inverted display layer by filling a board outline and clearing
    /// the target layer geometry from it.
    #[allow(clippy::too_many_arguments)]
    pub fn add_inverted_layer_with_outline(
        &mut self,
        target_content: String,
        outline_content: String,
        target_offset_x: f32,
        target_offset_y: f32,
        outline_offset_x: f32,
        outline_offset_y: f32,
    ) -> Result<u32, JsValue> {
        let preserve_arc_regions = self.preserve_arc_regions;
        let arc_tessellation_quality = self.arc_tessellation_quality;
        self.add_inverted_layer_with_outline_options(
            target_content,
            outline_content,
            target_offset_x,
            target_offset_y,
            preserve_arc_regions,
            arc_tessellation_quality,
            outline_offset_x,
            outline_offset_y,
            preserve_arc_regions,
            arc_tessellation_quality,
        )
    }

    /// Add an inverted display layer while preserving the parse settings of
    /// independently prepared target and outline sources.
    #[allow(clippy::too_many_arguments)]
    pub fn add_inverted_layer_with_outline_options(
        &mut self,
        target_content: String,
        outline_content: String,
        target_offset_x: f32,
        target_offset_y: f32,
        target_preserve_arc_regions: bool,
        target_arc_tessellation_quality: u32,
        outline_offset_x: f32,
        outline_offset_y: f32,
        outline_preserve_arc_regions: bool,
        outline_arc_tessellation_quality: u32,
    ) -> Result<u32, JsValue> {
        let target_layers = parse_layer_data(
            &target_content,
            target_offset_x.into(),
            target_offset_y.into(),
            target_preserve_arc_regions,
            target_arc_tessellation_quality,
            false,
        )?;
        let outline_layers = parse_layer_data(
            &outline_content,
            outline_offset_x.into(),
            outline_offset_y.into(),
            outline_preserve_arc_regions,
            outline_arc_tessellation_quality,
            true,
        )?;

        if let Some(renderer) = &mut self.renderer {
            let layer_id =
                renderer.add_inverted_layer_from_outline(&outline_layers, target_layers)?;
            Ok(layer_id as u32)
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    pub fn add_inverted_layer_with_bounds(
        &mut self,
        target_content: String,
        target_offset_x: f32,
        target_offset_y: f32,
        min_x: f32,
        max_x: f32,
        min_y: f32,
        max_y: f32,
    ) -> Result<u32, JsValue> {
        let preserve_arc_regions = self.preserve_arc_regions;
        let arc_tessellation_quality = self.arc_tessellation_quality;
        self.add_inverted_layer_with_bounds_options(
            target_content,
            target_offset_x,
            target_offset_y,
            preserve_arc_regions,
            arc_tessellation_quality,
            min_x,
            max_x,
            min_y,
            max_y,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_inverted_layer_with_bounds_options(
        &mut self,
        target_content: String,
        target_offset_x: f32,
        target_offset_y: f32,
        target_preserve_arc_regions: bool,
        target_arc_tessellation_quality: u32,
        min_x: f32,
        max_x: f32,
        min_y: f32,
        max_y: f32,
    ) -> Result<u32, JsValue> {
        let target_layers = parse_layer_data(
            &target_content,
            target_offset_x.into(),
            target_offset_y.into(),
            target_preserve_arc_regions,
            target_arc_tessellation_quality,
            false,
        )?;

        if let Some(renderer) = &mut self.renderer {
            let layer_id = renderer.add_inverted_layer_from_bounds(
                Boundary::new(min_x, max_x, min_y, max_y),
                target_layers,
            )?;
            Ok(layer_id as u32)
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    /// Add an Excellon / NC Drill file as a drill overlay.
    pub fn add_drill_layer(&mut self, content: String) -> Result<JsValue, JsValue> {
        let drill = if self.interaction_enabled {
            parse_drill_with_offset_and_interactions(&content, DRILL_OUTLINE_WIDTH_MM, 0.0, 0.0)?
        } else {
            parse_drill_with_offset(&content, DRILL_OUTLINE_WIDTH_MM, 0.0, 0.0)?
        };
        self.add_drill_parse_result(drill)
    }

    pub fn add_drill_layer_with_offset(
        &mut self,
        content: String,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<JsValue, JsValue> {
        let drill = if self.interaction_enabled {
            parse_drill_with_offset_and_interactions(
                &content,
                DRILL_OUTLINE_WIDTH_MM,
                offset_x,
                offset_y,
            )?
        } else {
            parse_drill_with_offset(&content, DRILL_OUTLINE_WIDTH_MM, offset_x, offset_y)?
        };
        self.add_drill_parse_result(drill)
    }

    /// Register worker-produced drill geometry using the same bookkeeping as a local parse.
    pub fn add_drill_render_payload(&mut self, payload: JsValue) -> Result<JsValue, JsValue> {
        let read_layer = |name: &str| -> Result<GerberData, JsValue> {
            let value = Reflect::get(&payload, &JsValue::from_str(name))?;
            let mut layers = gerber_data_layers_from_js(&value)?;
            if layers.len() != 1 {
                return Err(JsValue::from_str(
                    "Drill payload must contain one outline and one fill layer",
                ));
            }
            Ok(layers.pop().unwrap())
        };
        let outline = read_layer("outlineLayer")?;
        let fill = read_layer("fillLayer")?;
        self.add_drill_geometry(outline, fill, None)
    }

    /// Add a layer from geometry parsed in a worker or another WASM instance.
    pub fn add_parsed_layer(&mut self, parsed_layer: JsValue) -> Result<u32, JsValue> {
        let gerber_data_layers = gerber_data_layers_from_js(&parsed_layer)?;
        self.add_parsed_layers(gerber_data_layers)
    }

    /// Add a worker-produced render payload directly to WebGL buffers.
    pub fn add_render_payload(&mut self, render_payload: JsValue) -> Result<u32, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            let layer_id = renderer.add_layer_from_render_payload(&render_payload)?;
            Ok(layer_id as u32)
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    fn validate_composite_source_ids(&self, source_layer_ids: &[u32]) -> Result<(), JsValue> {
        if source_layer_ids
            .iter()
            .any(|source_id| self.drill_layer_ids.contains(source_id))
        {
            return Err(JsValue::from_str(
                "Drill layers cannot be used as composite sources",
            ));
        }
        Ok(())
    }

    pub fn add_composite_layer_with_bounds(
        &mut self,
        source_layer_ids: &[u32],
        visible_bits: &[u8],
        inverted: bool,
        min_x: f32,
        max_x: f32,
        min_y: f32,
        max_y: f32,
    ) -> Result<u32, JsValue> {
        self.validate_composite_source_ids(source_layer_ids)?;
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?;
        Ok(renderer.add_composite_layer_from_bounds(
            source_layer_ids,
            visible_bits,
            inverted,
            Boundary::new(min_x, max_x, min_y, max_y),
        )? as u32)
    }

    pub fn add_composite_preset_with_bounds(
        &mut self,
        source_layer_ids: &[u32],
        preset: String,
        inverted: bool,
        min_x: f32,
        max_x: f32,
        min_y: f32,
        max_y: f32,
    ) -> Result<u32, JsValue> {
        self.validate_composite_source_ids(source_layer_ids)?;
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?;
        Ok(renderer.add_composite_preset_from_bounds(
            source_layer_ids,
            &preset,
            inverted,
            Boundary::new(min_x, max_x, min_y, max_y),
        )? as u32)
    }

    pub fn add_composite_layer_with_outline(
        &mut self,
        source_layer_ids: &[u32],
        visible_bits: &[u8],
        inverted: bool,
        outline_layer_id: u32,
    ) -> Result<u32, JsValue> {
        self.validate_composite_source_ids(source_layer_ids)?;
        if self.drill_layer_ids.contains(&outline_layer_id) {
            return Err(JsValue::from_str(
                "Composite outlineLayerId must reference a Gerber layer",
            ));
        }
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?;
        Ok(renderer.add_composite_layer_from_outline(
            source_layer_ids,
            visible_bits,
            inverted,
            outline_layer_id as usize,
        )? as u32)
    }

    pub fn add_composite_layer_with_outline_content(
        &mut self,
        source_layer_ids: &[u32],
        visible_bits: &[u8],
        inverted: bool,
        outline_layer_id: u32,
        outline_content: String,
        outline_offset_x: f32,
        outline_offset_y: f32,
    ) -> Result<u32, JsValue> {
        let preserve_arc_regions = self.preserve_arc_regions;
        let arc_tessellation_quality = self.arc_tessellation_quality;
        self.add_composite_layer_with_outline_content_options(
            source_layer_ids,
            visible_bits,
            inverted,
            outline_layer_id,
            outline_content,
            outline_offset_x,
            outline_offset_y,
            preserve_arc_regions,
            arc_tessellation_quality,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_composite_layer_with_outline_content_options(
        &mut self,
        source_layer_ids: &[u32],
        visible_bits: &[u8],
        inverted: bool,
        outline_layer_id: u32,
        outline_content: String,
        outline_offset_x: f32,
        outline_offset_y: f32,
        outline_preserve_arc_regions: bool,
        outline_arc_tessellation_quality: u32,
    ) -> Result<u32, JsValue> {
        self.validate_composite_source_ids(source_layer_ids)?;
        if self.drill_layer_ids.contains(&outline_layer_id) {
            return Err(JsValue::from_str(
                "Composite outlineLayerId must reference a Gerber layer",
            ));
        }
        let outline_layers = parse_layer_data(
            &outline_content,
            outline_offset_x.into(),
            outline_offset_y.into(),
            outline_preserve_arc_regions,
            outline_arc_tessellation_quality,
            true,
        )?;
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?;
        Ok(renderer.add_composite_layer_from_outline_data(
            source_layer_ids,
            visible_bits,
            inverted,
            outline_layer_id as usize,
            &outline_content,
            outline_offset_x,
            outline_offset_y,
            outline_preserve_arc_regions,
            outline_arc_tessellation_quality,
            &outline_layers,
        )? as u32)
    }

    pub fn add_composite_preset_with_outline(
        &mut self,
        source_layer_ids: &[u32],
        preset: String,
        inverted: bool,
        outline_layer_id: u32,
    ) -> Result<u32, JsValue> {
        self.validate_composite_source_ids(source_layer_ids)?;
        if self.drill_layer_ids.contains(&outline_layer_id) {
            return Err(JsValue::from_str(
                "Composite outlineLayerId must reference a Gerber layer",
            ));
        }
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?;
        Ok(renderer.add_composite_preset_from_outline(
            source_layer_ids,
            &preset,
            inverted,
            outline_layer_id as usize,
        )? as u32)
    }

    pub fn update_composite_sources(
        &mut self,
        composite_id: u32,
        source_layer_ids: &[u32],
        visible_bits: &[u8],
    ) -> Result<(), JsValue> {
        self.validate_composite_source_ids(source_layer_ids)?;
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .update_composite_sources(composite_id as usize, source_layer_ids, visible_bits)
    }

    pub fn set_composite_visible_bits(
        &mut self,
        composite_id: u32,
        visible_bits: &[u8],
    ) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .set_composite_visible_bits(composite_id as usize, visible_bits)
    }

    pub fn set_composite_visible_byte(
        &mut self,
        composite_id: u32,
        byte_index: usize,
        value: u8,
    ) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .set_composite_visible_byte(composite_id as usize, byte_index, value)
    }

    pub fn set_composite_inverted(
        &mut self,
        composite_id: u32,
        inverted: bool,
    ) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .set_composite_inverted(composite_id as usize, inverted)
    }

    pub fn set_composite_bounds(
        &mut self,
        composite_id: u32,
        min_x: f32,
        max_x: f32,
        min_y: f32,
        max_y: f32,
    ) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .set_composite_bounds(
                composite_id as usize,
                Boundary::new(min_x, max_x, min_y, max_y),
            )
    }

    pub fn release_composite_cache(&mut self, composite_id: u32) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .release_composite_cache(composite_id as usize)
    }

    pub fn get_composite_error(&self, composite_id: u32) -> Result<Option<String>, JsValue> {
        self.renderer
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .get_composite_error(composite_id as usize)
    }

    /// Anti-aliasing state: `enabled`, `status` (off, pending, ready,
    /// size-limited, unsupported, unexpected), whether the shared multisample
    /// target and its stencil are allocated, the size a memory-limited
    /// allocation failed at, the code of an unexpected GL failure, and `mode`,
    /// the mode the masks were last drawn in ("multisampled" or
    /// "point-sampled"), which is uniform across a frame.
    pub fn get_anti_aliasing_diagnostics(&self) -> Result<JsValue, JsValue> {
        let diagnostics = self
            .renderer
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .anti_aliasing_diagnostics();
        let object = Object::new();
        let set = |name: &str, value: JsValue| {
            Reflect::set(&object, &JsValue::from_str(name), &value)
                .map(|_| ())
                .map_err(|_| JsValue::from_str("Failed to build anti-aliasing diagnostics"))
        };
        set("enabled", JsValue::from_bool(diagnostics.enabled))?;
        set(
            "requestedSamples",
            JsValue::from_f64(diagnostics.requested_samples as f64),
        )?;
        set("samples", JsValue::from_f64(diagnostics.samples as f64))?;
        set("status", JsValue::from_str(diagnostics.status))?;
        set("target", JsValue::from_bool(diagnostics.target_allocated))?;
        set("stencil", JsValue::from_bool(diagnostics.stencil_allocated))?;
        set(
            "failedSize",
            match diagnostics.failed_size {
                Some((width, height)) => {
                    let size = js_sys::Array::new();
                    size.push(&JsValue::from_f64(width as f64));
                    size.push(&JsValue::from_f64(height as f64));
                    size.into()
                }
                None => JsValue::NULL,
            },
        )?;
        set(
            "unexpectedError",
            diagnostics
                .unexpected_error
                .map_or(JsValue::NULL, |code| JsValue::from_f64(code as f64)),
        )?;
        set("mode", JsValue::from_str(diagnostics.mode))?;
        Ok(object.into())
    }

    pub fn get_composite_diagnostics(&self, composite_id: u32) -> Result<JsValue, JsValue> {
        let diagnostics = self
            .renderer
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .get_composite_diagnostics(composite_id as usize)?;
        let object = Object::new();
        for (name, value) in [
            ("viewportWidth", diagnostics.viewport_width as f64),
            ("viewportHeight", diagnostics.viewport_height as f64),
            ("sourceCount", diagnostics.source_count as f64),
            ("encodePassCount", diagnostics.encode_pass_count as f64),
            ("cpuBitsetBytes", diagnostics.cpu_bitset_bytes as f64),
            ("gpuLookupBytes", diagnostics.gpu_lookup_bytes as f64),
            ("outputMaskBytes", diagnostics.output_mask_bytes as f64),
            (
                "sharedMembershipBytes",
                diagnostics.shared_membership_bytes as f64,
            ),
            (
                "sharedOutlineBytes",
                diagnostics.shared_outline_bytes as f64,
            ),
            (
                "membershipEncodeCount",
                diagnostics.membership_encode_count as f64,
            ),
            (
                "membershipEncodePassCount",
                diagnostics.membership_encode_pass_count as f64,
            ),
            (
                "renderScratchGrowthCount",
                diagnostics.render_scratch_growth_count as f64,
            ),
            ("lookupRenderCount", diagnostics.lookup_render_count as f64),
        ] {
            Reflect::set(&object, &JsValue::from_str(name), &JsValue::from_f64(value))?;
        }
        Reflect::set(
            &object,
            &JsValue::from_str("outlineFormat"),
            &JsValue::from_str(diagnostics.outline_format),
        )?;
        Reflect::set(
            &object,
            &JsValue::from_str("outputFormat"),
            &JsValue::from_str(diagnostics.output_format),
        )?;
        Ok(object.into())
    }

    pub fn render_composite_selection(
        &mut self,
        composite_id: u32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<String, JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .render_composite_selection(
                composite_id as usize,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
            )?;
        Ok("render_selection_done".to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pick_composite_area(
        &mut self,
        composite_id: u32,
        x: i32,
        y: i32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<i32, JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .pick_composite_area(
                composite_id as usize,
                x,
                y,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
            )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_composite_area_highlight(
        &mut self,
        composite_id: u32,
        selected_code: u32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<String, JsValue> {
        let rendered = self
            .renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .render_composite_area_highlight(
                composite_id as usize,
                selected_code,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
            )?;
        Ok(if rendered {
            "highlight_done"
        } else {
            "highlight_skipped"
        }
        .to_string())
    }

    pub fn pick_composite_code(&self, composite_id: u32, x: i32, y: i32) -> Result<i32, JsValue> {
        self.renderer
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .pick_composite_code(composite_id as usize, x, y)
    }

    pub fn get_composite_area_codes(&self, composite_id: u32) -> Result<Uint32Array, JsValue> {
        let codes = self
            .renderer
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .get_composite_area_codes(composite_id as usize)?;
        Ok(Uint32Array::from(codes.as_slice()))
    }

    pub fn get_composite_area_codes_band(
        &self,
        composite_id: u32,
        start_y: u32,
        row_count: u32,
    ) -> Result<Uint32Array, JsValue> {
        let codes = self
            .renderer
            .as_ref()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .get_composite_area_codes_band(composite_id as usize, start_y, row_count)?;
        Ok(Uint32Array::from(codes.as_slice()))
    }

    pub fn begin_composite_area_scan(&mut self, composite_id: u32) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .begin_composite_area_scan(composite_id as usize)
    }

    pub fn scan_composite_area_band(
        &mut self,
        composite_id: u32,
        start_y: u32,
        row_count: u32,
    ) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .scan_composite_area_band(composite_id as usize, start_y, row_count)
    }

    pub fn finish_composite_area_scan(
        &mut self,
        composite_id: u32,
    ) -> Result<Uint32Array, JsValue> {
        let codes = self
            .renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .finish_composite_area_scan(composite_id as usize)?;
        Ok(Uint32Array::from(codes.as_slice()))
    }

    pub fn cancel_composite_area_scan(&mut self, composite_id: u32) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .cancel_composite_area_scan(composite_id as usize);
        Ok(())
    }

    pub fn end_composite_selection(&mut self) -> Result<(), JsValue> {
        self.renderer
            .as_mut()
            .ok_or_else(|| JsValue::from_str("Renderer not initialized. Call init() first."))?
            .end_composite_selection();
        Ok(())
    }

    pub fn add_interaction_payload(
        &mut self,
        layer_id: u32,
        interaction_payload: JsValue,
    ) -> Result<(), JsValue> {
        if !self.interaction_enabled
            || interaction_payload.is_null()
            || interaction_payload.is_undefined()
        {
            return Ok(());
        }
        let interaction_layer = InteractionLayer::from_compact_js(&interaction_payload)?;
        self.set_interaction_layer(layer_id as usize, Some(interaction_layer));
        Ok(())
    }

    /// Build and store the interaction layer for an already-loaded render layer.
    ///
    /// Call this after `add_render_payload` to attach interaction data without
    /// re-uploading render geometry. The gerber content is parsed a second time
    /// but no GPU buffers are allocated.
    pub fn build_layer_interactions(
        &mut self,
        layer_id: u32,
        content: String,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<(), JsValue> {
        if !self.interaction_enabled {
            return Ok(());
        }
        let payload = parse_layer_payload_data(
            &content,
            offset_x,
            offset_y,
            self.preserve_arc_regions,
            self.arc_tessellation_quality,
            true,
            None,
        )?;
        self.set_interaction_layer(layer_id as usize, payload.interaction_layer);
        Ok(())
    }

    /// Return true if an interaction layer is already stored for this layer id.
    pub fn has_interaction_layer(&self, layer_id: u32) -> bool {
        self.interaction_layers
            .get(layer_id as usize)
            .and_then(Option::as_ref)
            .is_some()
    }

    pub fn clear_interaction_layers(&mut self) {
        self.interaction_layers.clear();
    }

    /// Remove a layer from the renderer
    ///
    /// # Arguments
    /// * `layer_id` - Layer ID returned from add_layer()
    ///
    /// # Returns
    /// * `"remove_done"` signal on success
    pub fn remove_layer(&mut self, layer_id: u32) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.remove_layer(layer_id as usize)?;
            self.drill_outline_layer_ids
                .retain(|&outline_layer_id| outline_layer_id != layer_id);
            self.drill_layer_ids
                .retain(|&drill_layer_id| drill_layer_id != layer_id);
            self.remove_interaction_layer(layer_id as usize);
            Ok("remove_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    /// Clear all layers
    ///
    /// # Returns
    /// * `"clear_done"` signal on success
    pub fn clear(&mut self) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.clear_all();
            self.drill_outline_layer_ids.clear();
            self.drill_layer_ids.clear();
            self.interaction_layers.clear();
            Ok("clear_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    /// DEPRECATED: Use add_layer() instead
    /// Parse Gerber file data and create renderer
    ///
    /// # Arguments
    /// * `content` - Gerber file content as string
    ///
    /// # Returns
    /// * `"parse_done"` signal on success
    pub fn parse(&mut self, content: String) -> Result<String, JsValue> {
        // Backward compatibility: just call add_layer
        self.add_layer(content)?;
        Ok("parse_done".to_string())
    }

    /// Render geometry to FBOs and composite to canvas
    ///
    /// # Arguments
    /// * `active_layer_ids` - Array of layer IDs to render (in order)
    /// * `color_data` - Flat array of [r, g, b] or [r, g, b, a] for each active layer
    /// * `zoom_x` - Horizontal zoom factor
    /// * `zoom_y` - Vertical zoom factor
    /// * `offset_x` - Horizontal pan offset
    /// * `offset_y` - Vertical pan offset
    /// * `alpha` - Global alpha for all layers
    ///
    /// # Returns
    /// * `"render_done"` signal on success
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
    ) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.render(
                active_layer_ids,
                color_data,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
                alpha,
            )?;
            Ok("render_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    /// Render geometry to the canvas, optionally preserving existing canvas contents.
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
    ) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.render_with_clear(
                active_layer_ids,
                color_data,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
                alpha,
                clear_canvas,
            )?;
            Ok("render_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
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
    ) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.render_with_clear_and_blend_modes(
                active_layer_ids,
                color_data,
                blend_modes,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
                alpha,
                clear_canvas,
            )?;
            Ok("render_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    pub fn pick_interaction_feature(
        &self,
        layer_ids: &[u32],
        x: f32,
        y: f32,
        tolerance: f32,
    ) -> Result<JsValue, JsValue> {
        self.pick_interaction_feature_internal(layer_ids, x, y, tolerance, None)
    }

    pub fn pick_interaction_feature_after(
        &self,
        layer_ids: &[u32],
        x: f32,
        y: f32,
        tolerance: f32,
        after_layer_id: u32,
        after_feature_id: u32,
    ) -> Result<JsValue, JsValue> {
        self.pick_interaction_feature_internal(
            layer_ids,
            x,
            y,
            tolerance,
            Some((after_layer_id, after_feature_id as usize)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_interaction_highlight(
        &mut self,
        layer_id: u32,
        feature_id: u32,
        zoom_x: f64,
        zoom_y: f64,
        offset_x: f64,
        offset_y: f64,
    ) -> Result<String, JsValue> {
        if !self.interaction_enabled {
            return Ok("highlight_skipped".to_string());
        }

        let interaction_layer = self
            .interaction_layers
            .get(layer_id as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| JsValue::from_str("Interaction layer not found"))?;
        let feature = interaction_layer
            .feature(feature_id as usize)
            .ok_or_else(|| JsValue::from_str("Interaction feature not found"))?;
        let clear_features =
            interaction_layer.following_clear_features_for_highlight(feature_id as usize);

        if let Some(renderer) = &mut self.renderer {
            renderer.render_interaction_highlight(
                layer_id as usize,
                feature,
                &clear_features,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
            )?;
            Ok("highlight_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    /// Render into a fresh offscreen framebuffer and return bottom-up RGBA pixels.
    ///
    /// The target is always initialized to transparent black. `clear_canvas`
    /// remains in the ABI for compatibility but cannot preserve contents
    /// across calls because each call owns a new framebuffer.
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
        clear_canvas: bool,
    ) -> Result<Vec<u8>, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.render_pixels_with_clear(
                active_layer_ids,
                color_data,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
                alpha,
                clear_canvas,
            )
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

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
        clear_canvas: bool,
    ) -> Result<Vec<u8>, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.render_pixels_with_clear_and_blend_modes(
                active_layer_ids,
                color_data,
                blend_modes,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
                alpha,
                clear_canvas,
            )
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    /// Render one tile of a larger virtual canvas to the current WebGL canvas.
    ///
    /// The caller is expected to resize the WebGL canvas to `tile_width` x
    /// `tile_height` before calling this method, then copy the result into the
    /// final image at `tile_x`, `tile_y`.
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
    ) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.render_tile(
                active_layer_ids,
                color_data,
                export_width,
                export_height,
                tile_x,
                tile_y,
                tile_width,
                tile_height,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
                alpha,
            )?;
            Ok("render_tile_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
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
    ) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.render_tile_with_blend_modes(
                active_layer_ids,
                color_data,
                blend_modes,
                export_width,
                export_height,
                tile_x,
                tile_y,
                tile_width,
                tile_height,
                zoom_x,
                zoom_y,
                offset_x,
                offset_y,
                alpha,
            )?;
            Ok("render_tile_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() first.",
            ))
        }
    }

    /// Get the boundary of the parsed Gerber data for fitToView
    ///
    /// # Returns
    /// * `Boundary` containing min/max x/y coordinates
    ///
    /// # Errors
    /// * Returns error if parse() has not been called yet
    pub fn get_boundary(&self) -> Result<Boundary, JsValue> {
        if let Some(renderer) = &self.renderer {
            Ok(renderer.get_boundary())
        } else {
            Err(JsValue::from_str(
                "No data available. Call parse() first to parse Gerber content.",
            ))
        }
    }

    /// Get the boundary of one parsed user layer.
    pub fn get_layer_boundary(&self, layer_id: u32) -> Result<Boundary, JsValue> {
        if let Some(renderer) = &self.renderer {
            renderer.get_layer_boundary(layer_id as usize)
        } else {
            Err(JsValue::from_str(
                "No data available. Call add_layer() first to parse Gerber content.",
            ))
        }
    }

    /// Resize framebuffers when canvas dimensions change (e.g., fullscreen)
    ///
    /// # Returns
    /// * `"resize_done"` signal on success
    ///
    /// # Errors
    /// * Returns error if renderer is not initialized
    pub fn resize(&mut self) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.resize()?;
            Ok("resize_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() and parse() first.",
            ))
        }
    }

    /// Resize framebuffers to explicit dimensions.
    pub fn resize_to(&mut self, width: u32, height: u32) -> Result<String, JsValue> {
        if let Some(renderer) = &mut self.renderer {
            renderer.resize_to(width, height)?;
            Ok("resize_done".to_string())
        } else {
            Err(JsValue::from_str(
                "Renderer not initialized. Call init() and parse() first.",
            ))
        }
    }
}

// triangulate_polygon is accessed through parser module
