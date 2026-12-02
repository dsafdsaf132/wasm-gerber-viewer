use super::{compute_rte_transform_and_eye, compute_rte_transform_and_eye_for_origin, Camera};

#[test]
fn transform_matrix_preserves_signed_axis_zoom() {
    let camera = Camera {
        zoom_x: -4.0,
        zoom_y: 3.0,
        offset_x: 1.0,
        offset_y: -2.0,
    };

    let transform = camera.get_transform_matrix(200, 100);

    assert_eq!(transform[0], -2.0);
    assert_eq!(transform[4], 3.0);
    assert_eq!(transform[6], 0.5);
    assert_eq!(transform[7], -2.0);
}

#[test]
fn transform_matrix_handles_zero_canvas_dimensions() {
    let camera = Camera::default();
    let transform = camera.get_transform_matrix(0, 0);

    assert!(transform.iter().all(|value| value.is_finite()));
}

#[test]
fn rte_transform_matches_standard_transform_with_extreme_precision() {
    // Simulate camera centered at a large coordinate on Zaius board (e.g. 350.5 mm, 280.25 mm)
    let world_x = 350.5_f64;
    let world_y = 280.25_f64;
    let world_x_nm = (world_x * 1_000_000.0).round() as i32;
    let world_y_nm = (world_y * 1_000_000.0).round() as i32;

    let zoom = 50.0_f64; // zoomed in
    let camera = Camera {
        zoom_x: zoom,
        zoom_y: zoom,
        offset_x: -world_x * zoom,
        offset_y: -world_y * zoom,
    };

    let transform = camera.get_transform_matrix(1920, 1080);
    let (rte_transform, eye_nm) = camera.get_rte_transform_and_eye(1920, 1080);
    let (rte_direct, eye_direct) = compute_rte_transform_and_eye(&transform);
    assert_eq!(eye_nm, eye_direct);
    assert_eq!(rte_transform, rte_direct);

    // Eye in nanometers should be within a couple nanometers of the camera center
    assert!((eye_nm[0] - world_x_nm).abs() <= 2);
    assert!((eye_nm[1] - world_y_nm).abs() <= 2);

    // For any nearby test point (e.g. +1.5 mm, -2.3 mm)
    let test_x_nm = world_x_nm + 1_500_000;
    let test_y_nm = world_y_nm - 2_300_000;
    let test_x_mm = (test_x_nm as f64 * 1e-6) as f32;
    let test_y_mm = (test_y_nm as f64 * 1e-6) as f32;

    // Standard clip position
    let clip_x = (transform[0] * test_x_mm as f64 + transform[6]) as f32;
    let clip_y = (transform[4] * test_y_mm as f64 + transform[7]) as f32;

    // RTE clip position: (pos_nm - eye_nm) * 1e-6 in shader
    let rel_x = ((test_x_nm - eye_nm[0]) as f64 * 1e-6) as f32;
    let rel_y = ((test_y_nm - eye_nm[1]) as f64 * 1e-6) as f32;
    let rte_clip_x = rte_transform[0] * rel_x + rte_transform[6];
    let rte_clip_y = rte_transform[4] * rel_y + rte_transform[7];

    // The standard transform suffers 32-bit catastrophic cancellation (~1e-3)
    // when subtracting large world coordinates, whereas RTE is mathematically exact.
    assert!(
        (clip_x - rte_clip_x).abs() < 2e-3,
        "X mismatch: {} vs {}",
        clip_x,
        rte_clip_x
    );
    assert!(
        (clip_y - rte_clip_y).abs() < 2e-3,
        "Y mismatch: {} vs {}",
        clip_y,
        rte_clip_y
    );
}

#[test]
fn rte_transform_for_origin_handles_large_world_offset() {
    // Small board located at X = 5000 mm (beyond i32::MAX nm = 2147.48 mm)
    let origin_nm = [5_000_000_000_i64, -3_000_000_000_i64];
    let zoom = 50.0_f64;
    let camera = Camera {
        zoom_x: zoom,
        zoom_y: zoom,
        offset_x: -5000.0 * zoom,
        offset_y: 3000.0 * zoom,
    };

    let transform = camera.get_transform_matrix(1920, 1080);
    let (rte_transform, eye_rel) = compute_rte_transform_and_eye_for_origin(&transform, origin_nm);

    // eye_rel should be near 0 relative to origin_nm
    assert!(eye_rel[0].abs() <= 1_000_000);
    assert!(eye_rel[1].abs() <= 1_000_000);
    assert!(rte_transform[6].abs() < 1.0);
    assert!(rte_transform[7].abs() < 1.0);
}

#[test]
fn rte_transform_for_origin_preserves_subnanometer_camera_precision_at_tens_of_meters() {
    // Board placed 50 m (50,000 mm) and 100 m (-100,000 mm) from origin,
    // viewed at 1000x zoom. In f32, offset_x = -50,000,000.0 would quantize
    // by 4.0 NDC units (~2x full screen width); f64 cancels to ~0.
    let origin_nm = [50_000_000_000_i64, -100_000_000_000_i64];
    let zoom = 1000.0_f64;
    let target_x_mm = 50_000.123_456_f64;
    let target_y_mm = -100_000.654_321_f64;
    let camera = Camera {
        zoom_x: zoom,
        zoom_y: zoom,
        offset_x: -target_x_mm * zoom,
        offset_y: -target_y_mm * zoom,
    };

    let transform = camera.get_transform_matrix(1920, 1080);
    let (rte_transform, eye_rel) = compute_rte_transform_and_eye_for_origin(&transform, origin_nm);

    assert_eq!(eye_rel, [123_456, -654_321]);
    // Residual RTE offset should be practically zero (< 1e-6 NDC)
    assert!(
        rte_transform[6].abs() < 1e-6,
        "unexpected X residual: {}",
        rte_transform[6]
    );
    assert!(
        rte_transform[7].abs() < 1e-6,
        "unexpected Y residual: {}",
        rte_transform[7]
    );
}
