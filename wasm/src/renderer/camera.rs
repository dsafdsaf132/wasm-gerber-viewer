/// Camera transformation for viewport control
pub struct Camera {
    pub zoom_x: f64,
    pub zoom_y: f64,
    pub offset_x: f64,
    pub offset_y: f64,
}

impl Camera {
    /// Create a new camera with default settings
    pub fn new() -> Camera {
        Camera {
            zoom_x: 2.0,
            zoom_y: 2.0,
            offset_x: 0.0,
            offset_y: 0.0,
        }
    }

    /// Get the transformation matrix for the camera
    ///
    /// # Arguments
    /// * `canvas_width` - Canvas width in pixels
    /// * `canvas_height` - Canvas height in pixels
    ///
    /// # Returns
    /// A 3x3 transformation matrix as [f64; 9]
    pub fn get_transform_matrix(&self, canvas_width: u32, canvas_height: u32) -> [f64; 9] {
        let width = canvas_width.max(1) as f64;
        let height = canvas_height.max(1) as f64;
        let aspect = width / height;

        let (scale_x, scale_y) = if aspect > 1.0 {
            (self.zoom_x / aspect, self.zoom_y)
        } else {
            (self.zoom_x, self.zoom_y * aspect)
        };

        let (offset_x, offset_y) = if aspect > 1.0 {
            (self.offset_x / aspect, self.offset_y)
        } else {
            (self.offset_x, self.offset_y * aspect)
        };

        [
            scale_x, 0.0, 0.0, 0.0, scale_y, 0.0, offset_x, offset_y, 1.0,
        ]
    }

    /// Get the RTE transformation matrix and eye coordinates in nanometers.
    #[cfg(test)]
    pub fn get_rte_transform_and_eye(
        &self,
        canvas_width: u32,
        canvas_height: u32,
    ) -> ([f32; 9], [i64; 2]) {
        self.get_rte_transform_and_eye_for_origin(canvas_width, canvas_height, [0, 0])
    }

    /// Get the RTE transformation matrix and eye coordinates relative to `origin_nm`.
    #[cfg(test)]
    pub fn get_rte_transform_and_eye_for_origin(
        &self,
        canvas_width: u32,
        canvas_height: u32,
        origin_nm: [i64; 2],
    ) -> ([f32; 9], [i64; 2]) {
        let transform = self.get_transform_matrix(canvas_width, canvas_height);
        compute_rte_transform_and_eye_for_origin(&transform, origin_nm)
    }
}

/// Compute RTE (Relative-To-Eye) transformation matrix and eye coordinates in nanometers.
#[cfg(test)]
pub fn compute_rte_transform_and_eye(transform: &[f64; 9]) -> ([f32; 9], [i64; 2]) {
    compute_rte_transform_and_eye_for_origin(transform, [0, 0])
}

/// Compute RTE transformation matrix and eye coordinates relative to `origin_nm`.
pub fn compute_rte_transform_and_eye_for_origin(
    transform: &[f64; 9],
    origin_nm: [i64; 2],
) -> ([f32; 9], [i64; 2]) {
    let scale_x = transform[0];
    let scale_y = transform[4];
    let offset_x = transform[6];
    let offset_y = transform[7];

    let eye_x_nm_abs = if scale_x.abs() > 1e-12 {
        ((-offset_x / scale_x) * 1_000_000.0).round() as i64
    } else {
        0
    };
    let eye_y_nm_abs = if scale_y.abs() > 1e-12 {
        ((-offset_y / scale_y) * 1_000_000.0).round() as i64
    } else {
        0
    };

    let eye_x_rel = eye_x_nm_abs - origin_nm[0];
    let eye_y_rel = eye_y_nm_abs - origin_nm[1];

    let actual_eye_x_mm = (origin_nm[0] + eye_x_rel) as f64 * 1e-6;
    let actual_eye_y_mm = (origin_nm[1] + eye_y_rel) as f64 * 1e-6;

    let offset_x_rte = (offset_x + scale_x * actual_eye_x_mm) as f32;
    let offset_y_rte = (offset_y + scale_y * actual_eye_y_mm) as f32;

    let rte_transform = [
        scale_x as f32,
        transform[1] as f32,
        transform[2] as f32,
        transform[3] as f32,
        scale_y as f32,
        transform[5] as f32,
        offset_x_rte,
        offset_y_rte,
        transform[8] as f32,
    ];

    (rte_transform, [eye_x_rel, eye_y_rel])
}

/// Decompose a signed 64-bit nanometer integer into an exact `(hi, lo)` `f32` pair
/// such that `hi as i64 + lo as i64 == v` for `|v| <= 2^47` (`±140 km`) and `lo == 0.0`
/// for `|v| <= 16_777_216`.
#[inline]
pub fn split_i64_to_hi_lo(v: i64) -> (f32, f32) {
    let hi = v as f32;
    let lo = (v as f64 - hi as f64) as f32;
    (hi, lo)
}

/// Decompose a signed 32-bit nanometer integer into an exact `(hi, lo)` `f32` pair.
#[cfg(test)]
#[inline]
pub fn split_i32_to_hi_lo(v: i32) -> (f32, f32) {
    split_i64_to_hi_lo(v as i64)
}

/// Decompose `[eye_x_nm, eye_y_nm]` into `(u_eye_hi, u_eye_lo)` uniform pairs.
#[inline]
pub fn eye_nm_to_hi_lo(eye_nm: [i64; 2]) -> ([f32; 2], [f32; 2]) {
    let (hx, lx) = split_i64_to_hi_lo(eye_nm[0]);
    let (hy, ly) = split_i64_to_hi_lo(eye_nm[1]);
    ([hx, hy], [lx, ly])
}

impl Default for Camera {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
