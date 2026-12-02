use crate::geometry::{RegionContour, RegionSegment};
use crate::util::checked_u32_len;
use js_sys::{Array, Float32Array, Float64Array, Int32Array, Object, Reflect, Uint32Array};
use wasm_bindgen::prelude::*;

pub(crate) const MAX_SAFE_NM_SPAN: i64 = 1_i64 << 53;
const EXACT_F32_NM_LIMIT_I64: i64 = 16_777_216;

/// Nanometer coordinate/dimension buffer: compact `i32` (`Int32Array`) for normal
/// layers (`span <= 4.29 m`), with automatic `f64` (`Float64Array`) fallback for
/// wide layers (`span > 4.29 m`) preserving exact 1 nm integers up to `±2^53 nm`.
#[derive(Clone, Debug, PartialEq)]
pub enum NmCoords {
    I32(Vec<i32>),
    F64(Vec<f64>),
}

impl Default for NmCoords {
    fn default() -> Self {
        Self::I32(Vec::new())
    }
}

impl From<Vec<i32>> for NmCoords {
    fn from(values: Vec<i32>) -> Self {
        Self::I32(values)
    }
}

impl From<Vec<f64>> for NmCoords {
    fn from(values: Vec<f64>) -> Self {
        Self::F64(values)
    }
}

impl NmCoords {
    pub fn empty() -> Self {
        Self::I32(Vec::new())
    }

    pub fn new(wide: bool) -> Self {
        if wide {
            Self::F64(Vec::new())
        } else {
            Self::I32(Vec::new())
        }
    }

    pub fn with_capacity(wide: bool, capacity: usize) -> Self {
        if wide {
            Self::F64(Vec::with_capacity(capacity))
        } else {
            Self::I32(Vec::with_capacity(capacity))
        }
    }

    pub(crate) fn try_reserve_exact(
        &mut self,
        additional: usize,
        context: &str,
    ) -> Result<(), JsValue> {
        let failed = match self {
            Self::I32(v) => v.try_reserve_exact(additional).is_err(),
            Self::F64(v) => v.try_reserve_exact(additional).is_err(),
        };
        if failed {
            Err(JsValue::from_str(&format!(
                "Gerber file is too large to parse: not enough memory for {context} ({additional} entries)"
            )))
        } else {
            Ok(())
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::I32(v) => v.len(),
            Self::F64(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn at(&self, index: usize) -> i64 {
        match self {
            Self::I32(v) => v[index] as i64,
            Self::F64(v) => v[index] as i64,
        }
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = i64> + '_ {
        (0..self.len()).map(move |i| self.at(i))
    }

    #[cfg(test)]
    pub(crate) fn chunks_exact(&self, chunk_size: usize) -> impl Iterator<Item = Vec<i64>> + '_ {
        (0..self.len() / chunk_size).map(move |chunk_idx| {
            let start = chunk_idx * chunk_size;
            (start..start + chunk_size).map(|i| self.at(i)).collect()
        })
    }

    pub(crate) fn push_i64(&mut self, value: i64) {
        match self {
            Self::I32(v) => v.push(value as i32),
            Self::F64(v) => v.push(value as f64),
        }
    }

    pub fn from_f32_mm_slice(values: &[f32]) -> Self {
        Self::I32(
            values
                .iter()
                .map(|&v| (v as f64 * 1_000_000.0).round() as i32)
                .collect(),
        )
    }

    pub fn to_f32_vec(&self) -> Vec<f32> {
        match self {
            Self::I32(v) => v.iter().map(|&x| x as f32).collect(),
            Self::F64(v) => v.iter().map(|&x| x as f32).collect(),
        }
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        match self {
            Self::I32(values) => i32_vec_into_js(values),
            Self::F64(values) => f64_vec_into_js(values),
        }
    }

    pub(crate) fn to_js(&self) -> Result<JsValue, JsValue> {
        match self {
            Self::I32(values) => i32_slice_to_js(values),
            Self::F64(values) => f64_slice_to_js(values),
        }
    }

    pub(crate) fn from_js(value: &JsValue, key: &str) -> Result<Self, JsValue> {
        match get_property(value, key) {
            Ok(prop) if !prop.is_undefined() && !prop.is_null() => {
                if let Some(arr) = prop.dyn_ref::<Float64Array>() {
                    Ok(Self::F64(arr.to_vec()))
                } else {
                    Ok(Self::I32(Int32Array::new(&prop).to_vec()))
                }
            }
            _ => Ok(Self::empty()),
        }
    }

    #[inline]
    fn split_i64_hi_lo(v: i64) -> (f32, f32) {
        let hi = v as f32;
        let lo = (v as f64 - hi as f64) as f32;
        (hi, lo)
    }

    pub(crate) fn split_slice_hi_lo(&self) -> (Vec<f32>, Option<Vec<f32>>) {
        let len = self.len();
        let mut hi = Vec::with_capacity(len);
        let mut needs_lo = false;
        for i in 0..len {
            let v = self.at(i);
            hi.push(v as f32);
            if v.saturating_abs() > EXACT_F32_NM_LIMIT_I64 {
                needs_lo = true;
            }
        }
        if !needs_lo {
            return (hi, None);
        }
        let mut lo = Vec::with_capacity(len);
        for (i, &h) in hi.iter().enumerate() {
            let v = self.at(i);
            lo.push((v as f64 - h as f64) as f32);
        }
        (hi, Some(lo))
    }

    pub(crate) fn split_pairs_hi_lo(x: &Self, y: &Self) -> (Vec<f32>, Option<Vec<f32>>) {
        let len = x.len().min(y.len());
        let mut hi = Vec::with_capacity(len * 2);
        let mut needs_lo = false;
        for i in 0..len {
            let vx = x.at(i);
            let vy = y.at(i);
            hi.push(vx as f32);
            hi.push(vy as f32);
            if vx.saturating_abs() > EXACT_F32_NM_LIMIT_I64
                || vy.saturating_abs() > EXACT_F32_NM_LIMIT_I64
            {
                needs_lo = true;
            }
        }
        if !needs_lo {
            return (hi, None);
        }
        let mut lo = Vec::with_capacity(len * 2);
        for (i, h) in hi.chunks_exact(2).enumerate() {
            let (_, lx) = Self::split_i64_hi_lo(x.at(i));
            let (_, ly) = Self::split_i64_hi_lo(y.at(i));
            let _ = h;
            lo.push(lx);
            lo.push(ly);
        }
        (hi, Some(lo))
    }

    pub(crate) fn split_quads_hi_lo(
        sx: &Self,
        sy: &Self,
        ex: &Self,
        ey: &Self,
    ) -> (Vec<f32>, Option<Vec<f32>>) {
        let len = sx.len().min(sy.len()).min(ex.len()).min(ey.len());
        let mut hi = Vec::with_capacity(len * 4);
        let mut needs_lo = false;
        for i in 0..len {
            let (vsx, vsy, vex, vey) = (sx.at(i), sy.at(i), ex.at(i), ey.at(i));
            hi.push(vsx as f32);
            hi.push(vsy as f32);
            hi.push(vex as f32);
            hi.push(vey as f32);
            if vsx.saturating_abs() > EXACT_F32_NM_LIMIT_I64
                || vsy.saturating_abs() > EXACT_F32_NM_LIMIT_I64
                || vex.saturating_abs() > EXACT_F32_NM_LIMIT_I64
                || vey.saturating_abs() > EXACT_F32_NM_LIMIT_I64
            {
                needs_lo = true;
            }
        }
        if !needs_lo {
            return (hi, None);
        }
        let mut lo = Vec::with_capacity(len * 4);
        for (i, h) in (0..len).zip(hi.chunks_exact(4)) {
            lo.push((sx.at(i) as f64 - h[0] as f64) as f32);
            lo.push((sy.at(i) as f64 - h[1] as f64) as f32);
            lo.push((ex.at(i) as f64 - h[2] as f64) as f32);
            lo.push((ey.at(i) as f64 - h[3] as f64) as f32);
        }
        (hi, Some(lo))
    }

    pub(crate) fn split_path_sector_hi_lo(&self) -> (Vec<f32>, Option<Vec<f32>>) {
        let vertex_count = self.len() / PATH_SECTOR_VERTEX_FLOATS;
        let mut hi = Vec::with_capacity(vertex_count * PATH_SECTOR_VERTEX_FLOATS);
        let mut needs_lo = false;
        for idx in 0..vertex_count {
            let base = idx * PATH_SECTOR_VERTEX_FLOATS;
            let (v0, v1, v2, v3, v4) = (
                self.at(base),
                self.at(base + 1),
                self.at(base + 2),
                self.at(base + 3),
                self.at(base + 4),
            );
            hi.push(v0 as f32);
            hi.push(v1 as f32);
            hi.push(v2 as f32);
            hi.push(v3 as f32);
            hi.push(v4 as f32);
            if v0.saturating_abs() > EXACT_F32_NM_LIMIT_I64
                || v1.saturating_abs() > EXACT_F32_NM_LIMIT_I64
                || v2.saturating_abs() > EXACT_F32_NM_LIMIT_I64
                || v3.saturating_abs() > EXACT_F32_NM_LIMIT_I64
            {
                needs_lo = true;
            }
        }
        if !needs_lo {
            return (hi, None);
        }
        let mut lo = Vec::with_capacity(vertex_count * 4);
        for (idx, hi_chunk) in (0..vertex_count).zip(hi.chunks_exact(PATH_SECTOR_VERTEX_FLOATS)) {
            let base = idx * PATH_SECTOR_VERTEX_FLOATS;
            lo.push((self.at(base) as f64 - hi_chunk[0] as f64) as f32);
            lo.push((self.at(base + 1) as f64 - hi_chunk[1] as f64) as f32);
            lo.push((self.at(base + 2) as f64 - hi_chunk[2] as f64) as f32);
            lo.push((self.at(base + 3) as f64 - hi_chunk[3] as f64) as f32);
        }
        (hi, Some(lo))
    }
}

fn set_property(object: &Object, key: &str, value: &JsValue) -> Result<(), JsValue> {
    Reflect::set(object, &JsValue::from_str(key), value)
        .map(|_| ())
        .map_err(|_| JsValue::from_str(&format!("Failed to set parsed layer field `{key}`")))
}

fn get_property(value: &JsValue, key: &str) -> Result<JsValue, JsValue> {
    Reflect::get(value, &JsValue::from_str(key))
        .map_err(|_| JsValue::from_str(&format!("Missing parsed layer field `{key}`")))
}

fn typed_array_length(len: usize) -> Result<u32, JsValue> {
    checked_u32_len(len, "a parsed geometry array").map_err(|message| JsValue::from_str(&message))
}

fn f32_vec_into_js(values: Vec<f32>) -> Result<JsValue, JsValue> {
    let array = Float32Array::new_with_length(typed_array_length(values.len())?);
    array.copy_from(&values);
    Ok(array.into())
}

fn f32_array_from_js(value: &JsValue, key: &str) -> Result<Vec<f32>, JsValue> {
    Ok(Float32Array::new(&get_property(value, key)?).to_vec())
}

fn i32_slice_to_js(values: &[i32]) -> Result<JsValue, JsValue> {
    let array = Int32Array::new_with_length(typed_array_length(values.len())?);
    array.copy_from(values);
    Ok(array.into())
}

fn i32_vec_into_js(values: Vec<i32>) -> Result<JsValue, JsValue> {
    i32_slice_to_js(&values)
}

fn f64_slice_to_js(values: &[f64]) -> Result<JsValue, JsValue> {
    let array = Float64Array::new_with_length(typed_array_length(values.len())?);
    array.copy_from(values);
    Ok(array.into())
}

fn f64_vec_into_js(values: Vec<f64>) -> Result<JsValue, JsValue> {
    f64_slice_to_js(&values)
}

fn u32_vec_into_js(values: Vec<u32>) -> Result<JsValue, JsValue> {
    let array = Uint32Array::new_with_length(typed_array_length(values.len())?);
    array.copy_from(&values);
    Ok(array.into())
}

fn u32_array_from_js(value: &JsValue, key: &str) -> Result<Vec<u32>, JsValue> {
    Ok(Uint32Array::new(&get_property(value, key)?).to_vec())
}

fn f32_property_from_js(value: &JsValue, key: &str) -> Result<f32, JsValue> {
    let number = get_property(value, key)?
        .as_f64()
        .ok_or_else(|| JsValue::from_str(&format!("Parsed layer field `{key}` is not numeric")))?;
    let value = number as f32;
    if value.is_finite() {
        Ok(value)
    } else {
        Err(JsValue::from_str(&format!(
            "Parsed layer field `{key}` must be finite"
        )))
    }
}

fn usize_property_from_js(value: &JsValue, key: &str) -> Result<usize, JsValue> {
    let number = get_property(value, key)?
        .as_f64()
        .ok_or_else(|| JsValue::from_str(&format!("Parsed layer field `{key}` is not numeric")))?;
    if !number.is_finite() || number < 0.0 || number.fract() != 0.0 {
        return Err(JsValue::from_str(&format!(
            "Parsed layer field `{key}` must be a non-negative integer"
        )));
    }
    Ok(number as usize)
}

/// Triangle mesh data structure
pub struct Triangles {
    pub(crate) vertices_nm: NmCoords,
    pub(crate) hole_x_nm: NmCoords,
    pub(crate) hole_y_nm: NmCoords,
    pub(crate) hole_radius_nm: NmCoords,
}

impl Triangles {
    pub fn new(
        vertices: Vec<f32>,
        hole_x: Vec<f32>,
        hole_y: Vec<f32>,
        hole_radius: Vec<f32>,
    ) -> Triangles {
        Triangles {
            vertices_nm: NmCoords::from_f32_mm_slice(&vertices),
            hole_x_nm: NmCoords::from_f32_mm_slice(&hole_x),
            hole_y_nm: NmCoords::from_f32_mm_slice(&hole_y),
            hole_radius_nm: NmCoords::from_f32_mm_slice(&hole_radius),
        }
    }

    pub fn new_with_nm(
        vertices_nm: impl Into<NmCoords>,
        hole_x_nm: impl Into<NmCoords>,
        hole_y_nm: impl Into<NmCoords>,
        hole_radius_nm: impl Into<NmCoords>,
    ) -> Triangles {
        Triangles {
            vertices_nm: vertices_nm.into(),
            hole_x_nm: hole_x_nm.into(),
            hole_y_nm: hole_y_nm.into(),
            hole_radius_nm: hole_radius_nm.into(),
        }
    }

    pub(crate) fn release_cpu_geometry(&mut self) {
        self.vertices_nm = NmCoords::empty();
        self.hole_x_nm = NmCoords::empty();
        self.hole_y_nm = NmCoords::empty();
        self.hole_radius_nm = NmCoords::empty();
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "vertices", &self.vertices_nm.into_js()?)?;
        set_property(&object, "holeX", &self.hole_x_nm.into_js()?)?;
        set_property(&object, "holeY", &self.hole_y_nm.into_js()?)?;
        set_property(&object, "holeRadius", &self.hole_radius_nm.into_js()?)?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<Triangles, JsValue> {
        Ok(Triangles::new_with_nm(
            NmCoords::from_js(value, "vertices")?,
            NmCoords::from_js(value, "holeX")?,
            NmCoords::from_js(value, "holeY")?,
            NmCoords::from_js(value, "holeRadius")?,
        ))
    }
}

/// Triangle mesh template rendered at many flash positions.
pub struct TriangleTemplateInstances {
    pub(crate) vertices: Vec<f32>,
    pub(crate) instance_x_nm: NmCoords,
    pub(crate) instance_y_nm: NmCoords,
}

impl TriangleTemplateInstances {
    pub fn new(
        vertices: Vec<f32>,
        instance_x: Vec<f32>,
        instance_y: Vec<f32>,
    ) -> TriangleTemplateInstances {
        TriangleTemplateInstances {
            vertices,
            instance_x_nm: NmCoords::from_f32_mm_slice(&instance_x),
            instance_y_nm: NmCoords::from_f32_mm_slice(&instance_y),
        }
    }

    pub fn new_with_nm(
        vertices: Vec<f32>,
        instance_x_nm: impl Into<NmCoords>,
        instance_y_nm: impl Into<NmCoords>,
    ) -> TriangleTemplateInstances {
        TriangleTemplateInstances {
            vertices,
            instance_x_nm: instance_x_nm.into(),
            instance_y_nm: instance_y_nm.into(),
        }
    }

    pub(crate) fn release_cpu_geometry(&mut self) {
        self.vertices = Vec::new();
        self.instance_x_nm = NmCoords::empty();
        self.instance_y_nm = NmCoords::empty();
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "vertices", &f32_vec_into_js(self.vertices)?)?;
        set_property(&object, "instanceX", &self.instance_x_nm.into_js()?)?;
        set_property(&object, "instanceY", &self.instance_y_nm.into_js()?)?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<TriangleTemplateInstances, JsValue> {
        Ok(TriangleTemplateInstances::new_with_nm(
            f32_array_from_js(value, "vertices")?,
            NmCoords::from_js(value, "instanceX")?,
            NmCoords::from_js(value, "instanceY")?,
        ))
    }
}

/// Instanced straight line body rendered between two round caps.
pub struct Lines {
    pub(crate) start_x_nm: NmCoords,
    pub(crate) start_y_nm: NmCoords,
    pub(crate) end_x_nm: NmCoords,
    pub(crate) end_y_nm: NmCoords,
    pub(crate) width_nm: NmCoords,
}

impl Lines {
    pub fn new(
        start_x: Vec<f32>,
        start_y: Vec<f32>,
        end_x: Vec<f32>,
        end_y: Vec<f32>,
        width: Vec<f32>,
    ) -> Lines {
        Lines {
            start_x_nm: NmCoords::from_f32_mm_slice(&start_x),
            start_y_nm: NmCoords::from_f32_mm_slice(&start_y),
            end_x_nm: NmCoords::from_f32_mm_slice(&end_x),
            end_y_nm: NmCoords::from_f32_mm_slice(&end_y),
            width_nm: NmCoords::from_f32_mm_slice(&width),
        }
    }

    pub fn new_with_nm(
        start_x_nm: impl Into<NmCoords>,
        start_y_nm: impl Into<NmCoords>,
        end_x_nm: impl Into<NmCoords>,
        end_y_nm: impl Into<NmCoords>,
        width_nm: impl Into<NmCoords>,
    ) -> Lines {
        Lines {
            start_x_nm: start_x_nm.into(),
            start_y_nm: start_y_nm.into(),
            end_x_nm: end_x_nm.into(),
            end_y_nm: end_y_nm.into(),
            width_nm: width_nm.into(),
        }
    }

    pub(crate) fn release_cpu_geometry(&mut self) {
        self.start_x_nm = NmCoords::empty();
        self.start_y_nm = NmCoords::empty();
        self.end_x_nm = NmCoords::empty();
        self.end_y_nm = NmCoords::empty();
        self.width_nm = NmCoords::empty();
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "startX", &self.start_x_nm.into_js()?)?;
        set_property(&object, "startY", &self.start_y_nm.into_js()?)?;
        set_property(&object, "endX", &self.end_x_nm.into_js()?)?;
        set_property(&object, "endY", &self.end_y_nm.into_js()?)?;
        set_property(&object, "width", &self.width_nm.into_js()?)?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<Lines, JsValue> {
        Ok(Lines::new_with_nm(
            NmCoords::from_js(value, "startX")?,
            NmCoords::from_js(value, "startY")?,
            NmCoords::from_js(value, "endX")?,
            NmCoords::from_js(value, "endY")?,
            NmCoords::from_js(value, "width")?,
        ))
    }
}

/// Circle primitive data structure
pub struct Circles {
    pub(crate) x_nm: NmCoords,
    pub(crate) y_nm: NmCoords,
    pub(crate) radius_nm: NmCoords,
    pub(crate) hole_x_nm: NmCoords,
    pub(crate) hole_y_nm: NmCoords,
    pub(crate) hole_radius_nm: NmCoords,
}

impl Circles {
    pub fn new(
        x: Vec<f32>,
        y: Vec<f32>,
        radius: Vec<f32>,
        hole_x: Vec<f32>,
        hole_y: Vec<f32>,
        hole_radius: Vec<f32>,
    ) -> Circles {
        Circles {
            x_nm: NmCoords::from_f32_mm_slice(&x),
            y_nm: NmCoords::from_f32_mm_slice(&y),
            radius_nm: NmCoords::from_f32_mm_slice(&radius),
            hole_x_nm: NmCoords::from_f32_mm_slice(&hole_x),
            hole_y_nm: NmCoords::from_f32_mm_slice(&hole_y),
            hole_radius_nm: NmCoords::from_f32_mm_slice(&hole_radius),
        }
    }

    pub fn new_with_nm(
        x_nm: impl Into<NmCoords>,
        y_nm: impl Into<NmCoords>,
        radius_nm: impl Into<NmCoords>,
        hole_x_nm: impl Into<NmCoords>,
        hole_y_nm: impl Into<NmCoords>,
        hole_radius_nm: impl Into<NmCoords>,
    ) -> Circles {
        Circles {
            x_nm: x_nm.into(),
            y_nm: y_nm.into(),
            radius_nm: radius_nm.into(),
            hole_x_nm: hole_x_nm.into(),
            hole_y_nm: hole_y_nm.into(),
            hole_radius_nm: hole_radius_nm.into(),
        }
    }

    pub(crate) fn release_cpu_geometry(&mut self) {
        self.x_nm = NmCoords::empty();
        self.y_nm = NmCoords::empty();
        self.radius_nm = NmCoords::empty();
        self.hole_x_nm = NmCoords::empty();
        self.hole_y_nm = NmCoords::empty();
        self.hole_radius_nm = NmCoords::empty();
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "x", &self.x_nm.into_js()?)?;
        set_property(&object, "y", &self.y_nm.into_js()?)?;
        set_property(&object, "radius", &self.radius_nm.into_js()?)?;
        set_property(&object, "holeX", &self.hole_x_nm.into_js()?)?;
        set_property(&object, "holeY", &self.hole_y_nm.into_js()?)?;
        set_property(&object, "holeRadius", &self.hole_radius_nm.into_js()?)?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<Circles, JsValue> {
        Ok(Circles::new_with_nm(
            NmCoords::from_js(value, "x")?,
            NmCoords::from_js(value, "y")?,
            NmCoords::from_js(value, "radius")?,
            NmCoords::from_js(value, "holeX")?,
            NmCoords::from_js(value, "holeY")?,
            NmCoords::from_js(value, "holeRadius")?,
        ))
    }
}

/// Arc primitive data structure
pub struct Arcs {
    pub(crate) x_nm: NmCoords,
    pub(crate) y_nm: NmCoords,
    pub(crate) radius_nm: NmCoords,
    pub(crate) start_angle: Vec<f32>,
    pub(crate) sweep_angle: Vec<f32>,
    pub(crate) thickness_nm: NmCoords,
}

impl Arcs {
    pub fn new(
        x: Vec<f32>,
        y: Vec<f32>,
        radius: Vec<f32>,
        start_angle: Vec<f32>,
        sweep_angle: Vec<f32>,
        thickness: Vec<f32>,
    ) -> Arcs {
        Arcs {
            x_nm: NmCoords::from_f32_mm_slice(&x),
            y_nm: NmCoords::from_f32_mm_slice(&y),
            radius_nm: NmCoords::from_f32_mm_slice(&radius),
            start_angle,
            sweep_angle,
            thickness_nm: NmCoords::from_f32_mm_slice(&thickness),
        }
    }

    pub fn new_with_nm(
        x_nm: impl Into<NmCoords>,
        y_nm: impl Into<NmCoords>,
        radius_nm: impl Into<NmCoords>,
        start_angle: Vec<f32>,
        sweep_angle: Vec<f32>,
        thickness_nm: impl Into<NmCoords>,
    ) -> Arcs {
        Arcs {
            x_nm: x_nm.into(),
            y_nm: y_nm.into(),
            radius_nm: radius_nm.into(),
            start_angle,
            sweep_angle,
            thickness_nm: thickness_nm.into(),
        }
    }

    pub(crate) fn release_cpu_geometry(&mut self) {
        self.x_nm = NmCoords::empty();
        self.y_nm = NmCoords::empty();
        self.radius_nm = NmCoords::empty();
        self.start_angle = Vec::new();
        self.sweep_angle = Vec::new();
        self.thickness_nm = NmCoords::empty();
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "x", &self.x_nm.into_js()?)?;
        set_property(&object, "y", &self.y_nm.into_js()?)?;
        set_property(&object, "radius", &self.radius_nm.into_js()?)?;
        set_property(&object, "startAngle", &f32_vec_into_js(self.start_angle)?)?;
        set_property(&object, "sweepAngle", &f32_vec_into_js(self.sweep_angle)?)?;
        set_property(&object, "thickness", &self.thickness_nm.into_js()?)?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<Arcs, JsValue> {
        Ok(Arcs::new_with_nm(
            NmCoords::from_js(value, "x")?,
            NmCoords::from_js(value, "y")?,
            NmCoords::from_js(value, "radius")?,
            f32_array_from_js(value, "startAngle")?,
            f32_array_from_js(value, "sweepAngle")?,
            NmCoords::from_js(value, "thickness")?,
        ))
    }
}

/// Thermal primitive data structure
pub struct Thermals {
    pub(crate) x_nm: NmCoords,
    pub(crate) y_nm: NmCoords,
    pub(crate) outer_diameter_nm: NmCoords,
    pub(crate) inner_diameter_nm: NmCoords,
    pub(crate) gap_thickness_nm: NmCoords,
    pub(crate) rotation: Vec<f32>,
}

impl Thermals {
    pub fn new(
        x: Vec<f32>,
        y: Vec<f32>,
        outer_diameter: Vec<f32>,
        inner_diameter: Vec<f32>,
        gap_thickness: Vec<f32>,
        rotation: Vec<f32>,
    ) -> Thermals {
        Thermals {
            x_nm: NmCoords::from_f32_mm_slice(&x),
            y_nm: NmCoords::from_f32_mm_slice(&y),
            outer_diameter_nm: NmCoords::from_f32_mm_slice(&outer_diameter),
            inner_diameter_nm: NmCoords::from_f32_mm_slice(&inner_diameter),
            gap_thickness_nm: NmCoords::from_f32_mm_slice(&gap_thickness),
            rotation,
        }
    }

    pub fn new_with_nm(
        x_nm: impl Into<NmCoords>,
        y_nm: impl Into<NmCoords>,
        outer_diameter_nm: impl Into<NmCoords>,
        inner_diameter_nm: impl Into<NmCoords>,
        gap_thickness_nm: impl Into<NmCoords>,
        rotation: Vec<f32>,
    ) -> Thermals {
        Thermals {
            x_nm: x_nm.into(),
            y_nm: y_nm.into(),
            outer_diameter_nm: outer_diameter_nm.into(),
            inner_diameter_nm: inner_diameter_nm.into(),
            gap_thickness_nm: gap_thickness_nm.into(),
            rotation,
        }
    }

    pub(crate) fn release_cpu_geometry(&mut self) {
        self.x_nm = NmCoords::empty();
        self.y_nm = NmCoords::empty();
        self.outer_diameter_nm = NmCoords::empty();
        self.inner_diameter_nm = NmCoords::empty();
        self.gap_thickness_nm = NmCoords::empty();
        self.rotation = Vec::new();
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "x", &self.x_nm.into_js()?)?;
        set_property(&object, "y", &self.y_nm.into_js()?)?;
        set_property(&object, "outerDiameter", &self.outer_diameter_nm.into_js()?)?;
        set_property(&object, "innerDiameter", &self.inner_diameter_nm.into_js()?)?;
        set_property(&object, "gapThickness", &self.gap_thickness_nm.into_js()?)?;
        set_property(&object, "rotation", &f32_vec_into_js(self.rotation)?)?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<Thermals, JsValue> {
        Ok(Thermals::new_with_nm(
            NmCoords::from_js(value, "x")?,
            NmCoords::from_js(value, "y")?,
            NmCoords::from_js(value, "outerDiameter")?,
            NmCoords::from_js(value, "innerDiameter")?,
            NmCoords::from_js(value, "gapThickness")?,
            f32_array_from_js(value, "rotation")?,
        ))
    }
}

/// Arc-containing region path data rendered by the WebGL stencil path renderer.
///
/// Large regions are stored in flat `i32` nanometer buffers relative to the layer `origin_nm`:
/// - `wedge_vertices_nm`: one or two stencil fan triangles per path segment
/// - `sector_vertices_nm`: analytic arc cap quads, 5 `i32` values per vertex
/// - `cover_vertices_nm`: one screen-coverable bounding quad per region
/// - `clear_vertices_nm`: one quad covering all stencil writes per region
#[derive(Clone, Debug)]
pub struct PathRegions {
    pub(crate) wedge_vertex_offsets: Vec<u32>,
    pub(crate) sector_vertex_offsets: Vec<u32>,
    pub(crate) wedge_vertices_nm: NmCoords,
    pub(crate) sector_vertices_nm: NmCoords,
    pub(crate) cover_vertices_nm: NmCoords,
    pub(crate) clear_vertices_nm: NmCoords,
    pub(crate) pick_contours: Vec<Vec<Vec<[f32; 2]>>>,
    pub(crate) source_contours: Vec<Vec<RegionContour>>,
}

/// Staging builder for `PathRegions` that accumulates world-space `i64` nanometer
/// coordinates before the layer-wide `origin_nm` and `4.29 m` span check are finalized.
#[derive(Clone, Debug)]
pub struct PathRegionsBuilder {
    pub(crate) wedge_vertex_offsets: Vec<u32>,
    pub(crate) sector_vertex_offsets: Vec<u32>,
    pub(crate) wedge_vertices_nm: Vec<i64>,
    pub(crate) sector_vertices_nm: Vec<i64>,
    pub(crate) cover_vertices_nm: Vec<i64>,
    pub(crate) clear_vertices_nm: Vec<i64>,
    pub(crate) pick_contours: Vec<Vec<Vec<[f32; 2]>>>,
    pub(crate) source_contours: Vec<Vec<RegionContour>>,
}

pub(crate) const PATH_SECTOR_VERTEX_FLOATS: usize = 5;

fn try_reserve_path_values<T>(
    values: &mut Vec<T>,
    additional: usize,
    context: &str,
) -> Result<(), String> {
    values.try_reserve(additional).map_err(|_| {
        format!(
            "Gerber region is too large to parse: not enough memory for {context} ({additional} values)"
        )
    })
}

/// Vertex count already in a buffer as the `u32` base for appended offsets,
/// checked so that the base plus the largest appended offset still fits.
fn rebase_start(existing_vertices: usize, offsets: &[u32], kind: &str) -> Result<u32, String> {
    let too_many = || {
        format!("Gerber region is too large to parse: path region {kind} vertex offsets exceed the u32 range")
    };
    let base = u32::try_from(existing_vertices).map_err(|_| too_many())?;
    let largest = offsets.iter().copied().max().unwrap_or(0);
    base.checked_add(largest).ok_or_else(too_many)?;
    Ok(base)
}

impl PathRegions {
    pub fn new(
        wedge_vertices: Vec<f32>,
        wedge_vertex_offsets: Vec<u32>,
        sector_vertices: Vec<f32>,
        sector_vertex_offsets: Vec<u32>,
        cover_vertices: Vec<f32>,
        clear_vertices: Vec<f32>,
    ) -> PathRegions {
        PathRegions {
            wedge_vertex_offsets: normalize_offsets(wedge_vertex_offsets),
            sector_vertex_offsets: normalize_offsets(sector_vertex_offsets),
            wedge_vertices_nm: NmCoords::from_f32_mm_slice(&wedge_vertices),
            sector_vertices_nm: NmCoords::from_f32_mm_slice(&sector_vertices),
            cover_vertices_nm: NmCoords::from_f32_mm_slice(&cover_vertices),
            clear_vertices_nm: NmCoords::from_f32_mm_slice(&clear_vertices),
            pick_contours: Vec::new(),
            source_contours: Vec::new(),
        }
    }

    pub fn new_with_nm(
        wedge_vertices_nm: impl Into<NmCoords>,
        wedge_vertex_offsets: Vec<u32>,
        sector_vertices_nm: impl Into<NmCoords>,
        sector_vertex_offsets: Vec<u32>,
        cover_vertices_nm: impl Into<NmCoords>,
        clear_vertices_nm: impl Into<NmCoords>,
    ) -> PathRegions {
        PathRegions {
            wedge_vertex_offsets: normalize_offsets(wedge_vertex_offsets),
            sector_vertex_offsets: normalize_offsets(sector_vertex_offsets),
            wedge_vertices_nm: wedge_vertices_nm.into(),
            sector_vertices_nm: sector_vertices_nm.into(),
            cover_vertices_nm: cover_vertices_nm.into(),
            clear_vertices_nm: clear_vertices_nm.into(),
            pick_contours: Vec::new(),
            source_contours: Vec::new(),
        }
    }

    pub fn empty() -> PathRegions {
        PathRegions {
            wedge_vertex_offsets: vec![0],
            sector_vertex_offsets: vec![0],
            wedge_vertices_nm: NmCoords::empty(),
            sector_vertices_nm: NmCoords::empty(),
            cover_vertices_nm: NmCoords::empty(),
            clear_vertices_nm: NmCoords::empty(),
            pick_contours: Vec::new(),
            source_contours: Vec::new(),
        }
    }

    pub(crate) fn region_count(&self) -> usize {
        self.wedge_vertex_offsets.len().saturating_sub(1)
    }

    pub(crate) fn has_geometry(&self) -> bool {
        self.region_count() > 0
            && (!self.wedge_vertices_nm.is_empty()
                || !self.sector_vertices_nm.is_empty()
                || !self.cover_vertices_nm.is_empty()
                || !self.clear_vertices_nm.is_empty())
    }

    pub(crate) fn release_cpu_geometry(&mut self) {
        self.wedge_vertices_nm = NmCoords::empty();
        self.sector_vertices_nm = NmCoords::empty();
        self.cover_vertices_nm = NmCoords::empty();
        self.clear_vertices_nm = NmCoords::empty();
        self.pick_contours = Vec::new();
        self.source_contours = Vec::new();
    }

    pub(crate) fn has_source_contours(&self) -> bool {
        !self.source_contours.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn clone_for_interaction_pick(&self) -> PathRegions {
        PathRegions {
            wedge_vertex_offsets: vec![0],
            sector_vertex_offsets: vec![0],
            wedge_vertices_nm: NmCoords::empty(),
            sector_vertices_nm: NmCoords::empty(),
            cover_vertices_nm: NmCoords::empty(),
            clear_vertices_nm: NmCoords::empty(),
            pick_contours: self.pick_contours.clone(),
            source_contours: Vec::new(),
        }
    }

    pub(crate) fn translate(&mut self, dx: f32, dy: f32) {
        for region in &mut self.pick_contours {
            for contour in region {
                for point in contour {
                    point[0] += dx;
                    point[1] += dy;
                }
            }
        }
        translate_region_contours(&mut self.source_contours, dx, dy);
    }

    pub(crate) fn transform_pick_for_flash(
        &mut self,
        scale: f32,
        mirror_x: bool,
        mirror_y: bool,
        rotation: f32,
        dx: f32,
        dy: f32,
    ) {
        for region in &mut self.pick_contours {
            for contour in region {
                for point in contour {
                    let (x, y) = transformed_point_for_flash(
                        point[0], point[1], scale, mirror_x, mirror_y, rotation, dx, dy,
                    );
                    point[0] = x;
                    point[1] = y;
                }
            }
        }
        transform_region_contours_for_flash(
            &mut self.source_contours,
            scale,
            mirror_x,
            mirror_y,
            rotation,
            dx,
            dy,
        );
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "wedgeVertices", &self.wedge_vertices_nm.into_js()?)?;
        set_property(
            &object,
            "wedgeVertexOffsets",
            &u32_vec_into_js(self.wedge_vertex_offsets)?,
        )?;
        set_property(
            &object,
            "sectorVertices",
            &self.sector_vertices_nm.into_js()?,
        )?;
        set_property(
            &object,
            "sectorVertexStride",
            &JsValue::from_f64(PATH_SECTOR_VERTEX_FLOATS as f64),
        )?;
        set_property(
            &object,
            "sectorVertexOffsets",
            &u32_vec_into_js(self.sector_vertex_offsets)?,
        )?;
        set_property(&object, "coverVertices", &self.cover_vertices_nm.into_js()?)?;
        set_property(&object, "clearVertices", &self.clear_vertices_nm.into_js()?)?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<PathRegions, JsValue> {
        let sector_vertex_stride = usize_property_from_js(value, "sectorVertexStride")?;
        if sector_vertex_stride != PATH_SECTOR_VERTEX_FLOATS {
            return Err(JsValue::from_str(
                "Parsed layer path sector vertex stride is unsupported",
            ));
        }
        Ok(PathRegions::new_with_nm(
            NmCoords::from_js(value, "wedgeVertices")?,
            u32_array_from_js(value, "wedgeVertexOffsets")?,
            NmCoords::from_js(value, "sectorVertices")?,
            u32_array_from_js(value, "sectorVertexOffsets")?,
            NmCoords::from_js(value, "coverVertices")?,
            NmCoords::from_js(value, "clearVertices")?,
        ))
    }
}

impl Default for PathRegions {
    fn default() -> Self {
        PathRegions::empty()
    }
}

impl PathRegionsBuilder {
    pub fn empty() -> PathRegionsBuilder {
        PathRegionsBuilder {
            wedge_vertex_offsets: vec![0],
            sector_vertex_offsets: vec![0],
            wedge_vertices_nm: Vec::new(),
            sector_vertices_nm: Vec::new(),
            cover_vertices_nm: Vec::new(),
            clear_vertices_nm: Vec::new(),
            pick_contours: Vec::new(),
            source_contours: Vec::new(),
        }
    }

    pub(crate) fn region_count(&self) -> usize {
        self.wedge_vertex_offsets.len().saturating_sub(1)
    }

    pub(crate) fn work_item_count(&self) -> usize {
        self.wedge_vertices_nm
            .len()
            .saturating_add(self.sector_vertices_nm.len())
            .saturating_add(self.cover_vertices_nm.len())
            .saturating_add(self.clear_vertices_nm.len())
            .saturating_add(
                self.pick_contours
                    .iter()
                    .flat_map(|region| region.iter())
                    .map(Vec::len)
                    .sum::<usize>(),
            )
            .saturating_add(
                self.source_contours
                    .iter()
                    .flat_map(|region| region.iter())
                    .map(|contour| contour.points.len().saturating_add(contour.segments.len()))
                    .sum::<usize>(),
            )
    }

    pub(crate) fn has_geometry(&self) -> bool {
        self.region_count() > 0
            && (!self.wedge_vertices_nm.is_empty()
                || !self.sector_vertices_nm.is_empty()
                || !self.cover_vertices_nm.is_empty()
                || !self.clear_vertices_nm.is_empty())
    }

    pub(crate) fn has_source_contours(&self) -> bool {
        !self.source_contours.is_empty()
    }

    pub(crate) fn has_geometry_or_source_contours(&self) -> bool {
        self.has_geometry() || self.has_source_contours()
    }

    pub(crate) fn append_source_contours(&mut self, contours: Vec<RegionContour>) {
        if !contours.is_empty() {
            self.source_contours.push(contours);
        }
    }

    pub(crate) fn append(&mut self, other: PathRegionsBuilder) -> Result<(), String> {
        if !other.has_geometry() && !other.has_source_contours() {
            return Ok(());
        }

        let wedge_base = rebase_start(
            self.wedge_vertices_nm.len() / 2,
            &other.wedge_vertex_offsets,
            "wedge",
        )?;
        let sector_base = rebase_start(
            self.sector_vertices_nm.len() / PATH_SECTOR_VERTEX_FLOATS,
            &other.sector_vertex_offsets,
            "sector",
        )?;
        let new_wedge_offsets = other.wedge_vertex_offsets.len().saturating_sub(1);
        let new_sector_offsets = other.sector_vertex_offsets.len().saturating_sub(1);
        try_reserve_path_values(
            &mut self.wedge_vertices_nm,
            other.wedge_vertices_nm.len(),
            "path region wedge vertices",
        )?;
        try_reserve_path_values(
            &mut self.sector_vertices_nm,
            other.sector_vertices_nm.len(),
            "path region sector vertices",
        )?;
        try_reserve_path_values(
            &mut self.cover_vertices_nm,
            other.cover_vertices_nm.len(),
            "path region cover vertices",
        )?;
        try_reserve_path_values(
            &mut self.clear_vertices_nm,
            other.clear_vertices_nm.len(),
            "path region clear vertices",
        )?;
        try_reserve_path_values(
            &mut self.pick_contours,
            other.pick_contours.len(),
            "path region pick contours",
        )?;
        try_reserve_path_values(
            &mut self.source_contours,
            other.source_contours.len(),
            "path region source contours",
        )?;
        try_reserve_path_values(
            &mut self.wedge_vertex_offsets,
            new_wedge_offsets,
            "path region wedge offsets",
        )?;
        try_reserve_path_values(
            &mut self.sector_vertex_offsets,
            new_sector_offsets,
            "path region sector offsets",
        )?;

        self.wedge_vertices_nm.extend(other.wedge_vertices_nm);
        self.sector_vertices_nm.extend(other.sector_vertices_nm);
        self.cover_vertices_nm.extend(other.cover_vertices_nm);
        self.clear_vertices_nm.extend(other.clear_vertices_nm);
        self.pick_contours.extend(other.pick_contours);
        self.source_contours.extend(other.source_contours);

        for offset in other.wedge_vertex_offsets.iter().skip(1) {
            self.wedge_vertex_offsets.push(wedge_base + offset);
        }
        for offset in other.sector_vertex_offsets.iter().skip(1) {
            self.sector_vertex_offsets.push(sector_base + offset);
        }
        Ok(())
    }

    pub(crate) fn clone_for_interaction_pick(&self) -> PathRegions {
        PathRegions {
            wedge_vertex_offsets: vec![0],
            sector_vertex_offsets: vec![0],
            wedge_vertices_nm: NmCoords::empty(),
            sector_vertices_nm: NmCoords::empty(),
            cover_vertices_nm: NmCoords::empty(),
            clear_vertices_nm: NmCoords::empty(),
            pick_contours: self.pick_contours.clone(),
            source_contours: Vec::new(),
        }
    }

    pub(crate) fn bounds(&self) -> Option<Boundary> {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for point in self.cover_vertices_nm.chunks_exact(2) {
            let x = (point[0] as f64 * 1e-6) as f32;
            let y = (point[1] as f64 * 1e-6) as f32;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        for region in &self.pick_contours {
            for contour in region {
                for point in contour {
                    min_x = min_x.min(point[0]);
                    max_x = max_x.max(point[0]);
                    min_y = min_y.min(point[1]);
                    max_y = max_y.max(point[1]);
                }
            }
        }
        min_x
            .is_finite()
            .then_some(Boundary::new(min_x, max_x, min_y, max_y))
    }

    #[allow(dead_code)]
    pub(crate) fn transform_for_flash(
        &mut self,
        scale: f32,
        mirror_x: bool,
        mirror_y: bool,
        rotation: f32,
        dx: f32,
        dy: f32,
    ) {
        self.transform_for_flash_with_nm(
            scale,
            mirror_x,
            mirror_y,
            rotation,
            dx,
            dy,
            (dx as f64 * 1_000_000.0).round() as i64,
            (dy as f64 * 1_000_000.0).round() as i64,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn transform_for_flash_with_nm(
        &mut self,
        scale: f32,
        mirror_x: bool,
        mirror_y: bool,
        rotation: f32,
        dx: f32,
        dy: f32,
        dx_nm: i64,
        dy_nm: i64,
    ) {
        let scale_f64 = scale as f64;
        let (sin_r, cos_r) = (rotation as f64).sin_cos();
        let transform_nm = |x_nm: i64, y_nm: i64| -> (i64, i64) {
            let mut tx = (x_nm as f64) * scale_f64;
            let mut ty = (y_nm as f64) * scale_f64;
            if mirror_x {
                tx = -tx;
            }
            if mirror_y {
                ty = -ty;
            }
            let rotated_x = tx * cos_r - ty * sin_r;
            let rotated_y = tx * sin_r + ty * cos_r;
            (
                rotated_x.round() as i64 + dx_nm,
                rotated_y.round() as i64 + dy_nm,
            )
        };

        for point in self.wedge_vertices_nm.chunks_exact_mut(2) {
            let (x, y) = transform_nm(point[0], point[1]);
            point[0] = x;
            point[1] = y;
        }
        for vertex in self
            .sector_vertices_nm
            .chunks_exact_mut(PATH_SECTOR_VERTEX_FLOATS)
        {
            let (px, py) = transform_nm(vertex[0], vertex[1]);
            vertex[0] = px;
            vertex[1] = py;
            let (cx, cy) = transform_nm(vertex[2], vertex[3]);
            vertex[2] = cx;
            vertex[3] = cy;
            vertex[4] = (vertex[4] as f64 * scale.abs() as f64).round() as i64;
        }
        for point in self.cover_vertices_nm.chunks_exact_mut(2) {
            let (x, y) = transform_nm(point[0], point[1]);
            point[0] = x;
            point[1] = y;
        }
        for point in self.clear_vertices_nm.chunks_exact_mut(2) {
            let (x, y) = transform_nm(point[0], point[1]);
            point[0] = x;
            point[1] = y;
        }

        for region in &mut self.pick_contours {
            for contour in region {
                for point in contour {
                    let (x, y) = transformed_point_for_flash(
                        point[0], point[1], scale, mirror_x, mirror_y, rotation, dx, dy,
                    );
                    point[0] = x;
                    point[1] = y;
                }
            }
        }
        transform_region_contours_for_flash(
            &mut self.source_contours,
            scale,
            mirror_x,
            mirror_y,
            rotation,
            dx,
            dy,
        );
    }

    pub(crate) fn finalize_origin_nm(
        self,
        origin_nm: [i64; 2],
        wide_coords: bool,
    ) -> Result<PathRegions, String> {
        let to_rel_i32 = |nm: i64, origin: i64| -> Result<i32, String> {
            i32::try_from(nm - origin).map_err(|_| {
                "Layer dimensions exceed maximum supported span (4.29 m) for i32 nanometer coordinates"
                    .to_string()
            })
        };
        let to_dim_i32 = |nm: i64| -> Result<i32, String> {
            i32::try_from(nm).map_err(|_| {
                "Feature dimension exceeds maximum supported size (2.14 m) for i32 nanometer coordinates"
                    .to_string()
            })
        };
        let convert_pairs = |src: Vec<i64>| -> Result<NmCoords, String> {
            let mut out = NmCoords::with_capacity(wide_coords, src.len());
            if wide_coords {
                for pair in src.chunks_exact(2) {
                    out.push_i64(pair[0] - origin_nm[0]);
                    out.push_i64(pair[1] - origin_nm[1]);
                }
            } else {
                for pair in src.chunks_exact(2) {
                    out.push_i64(to_rel_i32(pair[0], origin_nm[0])? as i64);
                    out.push_i64(to_rel_i32(pair[1], origin_nm[1])? as i64);
                }
            }
            Ok(out)
        };

        let wedge_vertices_nm = convert_pairs(self.wedge_vertices_nm)?;
        let cover_vertices_nm = convert_pairs(self.cover_vertices_nm)?;
        let clear_vertices_nm = convert_pairs(self.clear_vertices_nm)?;
        let mut sector_vertices_nm =
            NmCoords::with_capacity(wide_coords, self.sector_vertices_nm.len());
        for vertex in self
            .sector_vertices_nm
            .chunks_exact(PATH_SECTOR_VERTEX_FLOATS)
        {
            if wide_coords {
                sector_vertices_nm.push_i64(vertex[0] - origin_nm[0]);
                sector_vertices_nm.push_i64(vertex[1] - origin_nm[1]);
                sector_vertices_nm.push_i64(vertex[2] - origin_nm[0]);
                sector_vertices_nm.push_i64(vertex[3] - origin_nm[1]);
                sector_vertices_nm.push_i64(vertex[4]);
            } else {
                sector_vertices_nm.push_i64(to_rel_i32(vertex[0], origin_nm[0])? as i64);
                sector_vertices_nm.push_i64(to_rel_i32(vertex[1], origin_nm[1])? as i64);
                sector_vertices_nm.push_i64(to_rel_i32(vertex[2], origin_nm[0])? as i64);
                sector_vertices_nm.push_i64(to_rel_i32(vertex[3], origin_nm[1])? as i64);
                sector_vertices_nm.push_i64(to_dim_i32(vertex[4])? as i64);
            }
        }

        Ok(PathRegions {
            wedge_vertex_offsets: self.wedge_vertex_offsets,
            sector_vertex_offsets: self.sector_vertex_offsets,
            wedge_vertices_nm,
            sector_vertices_nm,
            cover_vertices_nm,
            clear_vertices_nm,
            pick_contours: self.pick_contours,
            source_contours: self.source_contours,
        })
    }
}

impl Default for PathRegionsBuilder {
    fn default() -> Self {
        PathRegionsBuilder::empty()
    }
}

fn normalize_offsets(mut offsets: Vec<u32>) -> Vec<u32> {
    if offsets.is_empty() {
        offsets.push(0);
    }
    offsets
}

fn transformed_point_for_flash(
    x: f32,
    y: f32,
    scale: f32,
    mirror_x: bool,
    mirror_y: bool,
    rotation: f32,
    dx: f32,
    dy: f32,
) -> (f32, f32) {
    let mut tx = x * scale;
    let mut ty = y * scale;

    if mirror_x {
        tx = -tx;
    }
    if mirror_y {
        ty = -ty;
    }

    let cos_r = rotation.cos();
    let sin_r = rotation.sin();
    let rotated_x = tx * cos_r - ty * sin_r;
    let rotated_y = tx * sin_r + ty * cos_r;

    (rotated_x + dx, rotated_y + dy)
}

fn transform_arc_angles(
    start_angle: f32,
    sweep_angle: f32,
    scale: f32,
    mirror_x: bool,
    mirror_y: bool,
    rotation: f32,
) -> (f32, f32) {
    let mut start = start_angle;
    let mut end = start_angle + sweep_angle;

    if scale < 0.0 {
        start += std::f32::consts::PI;
        end += std::f32::consts::PI;
    }
    if mirror_x {
        start = std::f32::consts::PI - start;
        end = std::f32::consts::PI - end;
    }
    if mirror_y {
        start = -start;
        end = -end;
    }

    start += rotation;
    end += rotation;
    (start, end - start)
}

fn translate_region_contours(region_groups: &mut [Vec<RegionContour>], dx: f32, dy: f32) {
    for contours in region_groups {
        for contour in contours {
            for point in &mut contour.points {
                point[0] += dx;
                point[1] += dy;
            }
            for segment in &mut contour.segments {
                match segment {
                    RegionSegment::Line { start, end } => {
                        start[0] += dx;
                        start[1] += dy;
                        end[0] += dx;
                        end[1] += dy;
                    }
                    RegionSegment::Arc {
                        start, end, center, ..
                    } => {
                        start[0] += dx;
                        start[1] += dy;
                        end[0] += dx;
                        end[1] += dy;
                        center[0] += dx;
                        center[1] += dy;
                    }
                }
            }
        }
    }
}

fn transform_region_contours_for_flash(
    region_groups: &mut [Vec<RegionContour>],
    scale: f32,
    mirror_x: bool,
    mirror_y: bool,
    rotation: f32,
    dx: f32,
    dy: f32,
) {
    for contours in region_groups {
        for contour in contours {
            for point in &mut contour.points {
                let (x, y) = transformed_point_for_flash(
                    point[0], point[1], scale, mirror_x, mirror_y, rotation, dx, dy,
                );
                point[0] = x;
                point[1] = y;
            }
            for segment in &mut contour.segments {
                match segment {
                    RegionSegment::Line { start, end } => {
                        *start = transformed_array_point_for_flash(
                            *start, scale, mirror_x, mirror_y, rotation, dx, dy,
                        );
                        *end = transformed_array_point_for_flash(
                            *end, scale, mirror_x, mirror_y, rotation, dx, dy,
                        );
                    }
                    RegionSegment::Arc {
                        start,
                        end,
                        center,
                        radius,
                        start_angle,
                        sweep_angle,
                        ..
                    } => {
                        *start = transformed_array_point_for_flash(
                            *start, scale, mirror_x, mirror_y, rotation, dx, dy,
                        );
                        *end = transformed_array_point_for_flash(
                            *end, scale, mirror_x, mirror_y, rotation, dx, dy,
                        );
                        *center = transformed_array_point_for_flash(
                            *center, scale, mirror_x, mirror_y, rotation, dx, dy,
                        );
                        *radius *= scale.abs();
                        let (next_start, next_sweep) = transform_arc_angles(
                            *start_angle,
                            *sweep_angle,
                            scale,
                            mirror_x,
                            mirror_y,
                            rotation,
                        );
                        *start_angle = next_start;
                        *sweep_angle = next_sweep;
                    }
                }
            }
        }
    }
}

fn transformed_array_point_for_flash(
    point: [f32; 2],
    scale: f32,
    mirror_x: bool,
    mirror_y: bool,
    rotation: f32,
    dx: f32,
    dy: f32,
) -> [f32; 2] {
    let (x, y) = transformed_point_for_flash(
        point[0], point[1], scale, mirror_x, mirror_y, rotation, dx, dy,
    );
    [x, y]
}

/// Boundary information for the entire Gerber layer
#[wasm_bindgen]
#[derive(Clone, Debug)]
pub struct Boundary {
    pub(crate) min_x: f32,
    pub(crate) max_x: f32,
    pub(crate) min_y: f32,
    pub(crate) max_y: f32,
}

#[wasm_bindgen]
impl Boundary {
    #[wasm_bindgen(constructor)]
    pub fn new(min_x: f32, max_x: f32, min_y: f32, max_y: f32) -> Boundary {
        Boundary {
            min_x,
            max_x,
            min_y,
            max_y,
        }
    }

    #[wasm_bindgen(getter)]
    pub fn min_x(&self) -> f32 {
        self.min_x
    }

    #[wasm_bindgen(getter)]
    pub fn max_x(&self) -> f32 {
        self.max_x
    }

    #[wasm_bindgen(getter)]
    pub fn min_y(&self) -> f32 {
        self.min_y
    }

    #[wasm_bindgen(getter)]
    pub fn max_y(&self) -> f32 {
        self.max_y
    }

    pub(crate) fn translate(&mut self, dx: f32, dy: f32) {
        self.min_x += dx;
        self.max_x += dx;
        self.min_y += dy;
        self.max_y += dy;
    }

    pub(crate) fn include_boundary(&mut self, other: &Boundary) {
        self.min_x = self.min_x.min(other.min_x);
        self.max_x = self.max_x.max(other.max_x);
        self.min_y = self.min_y.min(other.min_y);
        self.max_y = self.max_y.max(other.max_y);
    }

    pub(crate) fn intersects(&self, other: &Boundary) -> bool {
        self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }

    pub(crate) fn to_js(&self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        set_property(&object, "minX", &JsValue::from_f64(self.min_x as f64))?;
        set_property(&object, "maxX", &JsValue::from_f64(self.max_x as f64))?;
        set_property(&object, "minY", &JsValue::from_f64(self.min_y as f64))?;
        set_property(&object, "maxY", &JsValue::from_f64(self.max_y as f64))?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<Boundary, JsValue> {
        Ok(Boundary::new(
            f32_property_from_js(value, "minX")?,
            f32_property_from_js(value, "maxX")?,
            f32_property_from_js(value, "minY")?,
            f32_property_from_js(value, "maxY")?,
        ))
    }
}

/// Container for all parsed Gerber data
pub struct GerberData {
    pub(crate) triangles: Triangles,
    pub(crate) triangle_templates: Vec<TriangleTemplateInstances>,
    pub(crate) lines: Lines,
    pub(crate) circles: Circles,
    pub(crate) arcs: Arcs,
    pub(crate) thermals: Thermals,
    pub(crate) path_regions: PathRegions,
    pub(crate) boundary: Boundary,
    pub(crate) is_negative: bool,
    pub(crate) origin_nm: [i64; 2],
}

impl GerberData {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        triangles: Triangles,
        triangle_templates: Vec<TriangleTemplateInstances>,
        lines: Lines,
        circles: Circles,
        arcs: Arcs,
        thermals: Thermals,
        path_regions: PathRegions,
        boundary: Boundary,
        is_negative: bool,
    ) -> GerberData {
        Self::new_with_origin(
            triangles,
            triangle_templates,
            lines,
            circles,
            arcs,
            thermals,
            path_regions,
            boundary,
            is_negative,
            [0, 0],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_origin(
        triangles: Triangles,
        triangle_templates: Vec<TriangleTemplateInstances>,
        lines: Lines,
        circles: Circles,
        arcs: Arcs,
        thermals: Thermals,
        path_regions: PathRegions,
        boundary: Boundary,
        is_negative: bool,
        origin_nm: [i64; 2],
    ) -> GerberData {
        GerberData {
            triangles,
            triangle_templates,
            lines,
            circles,
            arcs,
            thermals,
            path_regions,
            boundary,
            is_negative,
            origin_nm,
        }
    }

    /// Check if this GerberData contains any geometry
    pub fn has_geometry(&self) -> bool {
        !self.triangles.vertices_nm.is_empty()
            || self
                .triangle_templates
                .iter()
                .any(|template| !template.vertices.is_empty() && !template.instance_x_nm.is_empty())
            || !self.lines.start_x_nm.is_empty()
            || !self.circles.x_nm.is_empty()
            || !self.arcs.x_nm.is_empty()
            || !self.thermals.x_nm.is_empty()
            || self.path_regions.has_geometry()
    }

    #[allow(dead_code)]
    pub fn translate(&mut self, dx: f32, dy: f32) {
        self.translate_f64(dx as f64, dy as f64);
    }

    pub fn translate_f64(&mut self, dx: f64, dy: f64) {
        let dx_nm = (dx * 1_000_000.0).round() as i64;
        let dy_nm = (dy * 1_000_000.0).round() as i64;
        self.origin_nm[0] = self.origin_nm[0].saturating_add(dx_nm);
        self.origin_nm[1] = self.origin_nm[1].saturating_add(dy_nm);
        self.path_regions.translate(dx as f32, dy as f32);
        self.boundary.translate(dx as f32, dy as f32);
    }

    pub(crate) fn into_js(self) -> Result<JsValue, JsValue> {
        let object = Object::new();
        let templates = Array::new();
        for template in self.triangle_templates {
            templates.push(&template.into_js()?);
        }

        set_property(&object, "triangles", &self.triangles.into_js()?)?;
        set_property(&object, "triangleTemplates", &templates.into())?;
        set_property(&object, "lines", &self.lines.into_js()?)?;
        set_property(&object, "circles", &self.circles.into_js()?)?;
        set_property(&object, "arcs", &self.arcs.into_js()?)?;
        set_property(&object, "thermals", &self.thermals.into_js()?)?;
        set_property(&object, "pathRegions", &self.path_regions.into_js()?)?;
        set_property(&object, "boundary", &self.boundary.to_js()?)?;
        set_property(&object, "isNegative", &JsValue::from_bool(self.is_negative))?;
        set_property(
            &object,
            "originNmX",
            &JsValue::from_f64(self.origin_nm[0] as f64),
        )?;
        set_property(
            &object,
            "originNmY",
            &JsValue::from_f64(self.origin_nm[1] as f64),
        )?;
        Ok(object.into())
    }

    pub(crate) fn from_js(value: &JsValue) -> Result<GerberData, JsValue> {
        let template_values = Array::from(&get_property(value, "triangleTemplates")?);
        let mut triangle_templates = Vec::with_capacity(template_values.length() as usize);
        for template_value in template_values.iter() {
            triangle_templates.push(TriangleTemplateInstances::from_js(&template_value)?);
        }

        let origin_nm_x = get_property(value, "originNmX")
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64)
            .unwrap_or(0);
        let origin_nm_y = get_property(value, "originNmY")
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64)
            .unwrap_or(0);

        Ok(GerberData::new_with_origin(
            Triangles::from_js(&get_property(value, "triangles")?)?,
            triangle_templates,
            Lines::from_js(&get_property(value, "lines")?)?,
            Circles::from_js(&get_property(value, "circles")?)?,
            Arcs::from_js(&get_property(value, "arcs")?)?,
            Thermals::from_js(&get_property(value, "thermals")?)?,
            PathRegions::from_js(&get_property(value, "pathRegions")?)?,
            Boundary::from_js(&get_property(value, "boundary")?)?,
            get_property(value, "isNegative")?
                .as_bool()
                .unwrap_or(false),
            [origin_nm_x, origin_nm_y],
        ))
    }
}

pub(crate) fn gerber_data_layers_into_js(layers: Vec<GerberData>) -> Result<JsValue, JsValue> {
    let object = Object::new();
    let sublayers = Array::new();
    for layer in layers {
        sublayers.push(&layer.into_js()?);
    }

    set_property(&object, "sublayers", &sublayers.into())?;
    Ok(object.into())
}

pub(crate) fn gerber_data_layers_from_js(value: &JsValue) -> Result<Vec<GerberData>, JsValue> {
    let sublayer_values = Array::from(&get_property(value, "sublayers")?);
    let mut layers = Vec::with_capacity(sublayer_values.length() as usize);
    for sublayer_value in sublayer_values.iter() {
        layers.push(GerberData::from_js(&sublayer_value)?);
    }

    Ok(layers)
}

#[cfg(test)]
mod path_region_append_tests {
    use super::{rebase_start, PathRegionsBuilder, PATH_SECTOR_VERTEX_FLOATS};

    fn one_region(sector_quads: usize) -> PathRegionsBuilder {
        PathRegionsBuilder {
            wedge_vertex_offsets: vec![0, 3],
            sector_vertex_offsets: vec![0, (sector_quads * 6) as u32],
            wedge_vertices_nm: vec![0; 6],
            sector_vertices_nm: vec![0; sector_quads * 6 * PATH_SECTOR_VERTEX_FLOATS],
            cover_vertices_nm: vec![0; 12],
            clear_vertices_nm: vec![0; 12],
            pick_contours: Vec::new(),
            source_contours: Vec::new(),
        }
    }

    #[test]
    fn append_rebases_offsets_onto_the_accumulated_buffers() {
        let mut regions = PathRegionsBuilder::empty();
        regions.append(one_region(0)).unwrap();
        regions.append(one_region(1)).unwrap();
        regions.append(one_region(2)).unwrap();

        assert_eq!(regions.region_count(), 3);
        assert_eq!(regions.wedge_vertex_offsets, vec![0, 3, 6, 9]);
        assert_eq!(regions.sector_vertex_offsets, vec![0, 0, 6, 18]);
        assert_eq!(regions.wedge_vertices_nm.len(), 18);
        assert_eq!(
            regions.sector_vertices_nm.len(),
            18 * PATH_SECTOR_VERTEX_FLOATS
        );
        assert_eq!(regions.cover_vertices_nm.len(), 36);

        // An empty region set is a no-op.
        regions.append(PathRegionsBuilder::empty()).unwrap();
        assert_eq!(regions.region_count(), 3);
    }

    #[test]
    fn offsets_past_u32_are_an_error_not_a_wrap() {
        assert_eq!(rebase_start(10, &[0, 3], "wedge"), Ok(10));
        assert!(rebase_start(u32::MAX as usize, &[0, 3], "wedge").is_err());
        assert!(rebase_start(u32::MAX as usize + 1, &[0], "sector").is_err());
        let message = rebase_start(u32::MAX as usize - 1, &[0, 2], "wedge").unwrap_err();
        assert!(message.contains("too large to parse"), "{message}");
    }
}
