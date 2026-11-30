#version 300 es
precision highp float;
in vec2 position;
in float center_x_hi;
in float center_x_lo;
in float center_y_hi;
in float center_y_lo;
in float radius_instance;
in float hole_x_hi;
in float hole_x_lo;
in float hole_y_hi;
in float hole_y_lo;
in float hole_radius_instance;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;
uniform float pixels_per_world;
uniform float anti_aliasing;
out highp vec2 vPosition;
out highp vec2 vHoleCenter;
out highp float vHoleRadius;
out highp float vEdgeWidth;

void main() {
    vec2 center_hi = vec2(center_x_hi, center_y_hi);
    vec2 center_lo = vec2(center_x_lo, center_y_lo);
    vec2 center = ((center_hi - u_eye_hi) + (center_lo - u_eye_lo)) * 0.000001;
    float effectiveRadius = max(radius_instance * 0.000001, 0.0);
    float drawnRadius = effectiveRadius;
    vPosition = position;
    vEdgeWidth = 0.0;
    float safeRadius = max(effectiveRadius, 0.000000001);
    if (anti_aliasing > 0.5) {
        drawnRadius = effectiveRadius + 0.5 / pixels_per_world;
        vPosition = position * (drawnRadius / safeRadius);
        vEdgeWidth = 1.0 / max(effectiveRadius * pixels_per_world, 0.000001);
    }
    vec2 scaledPos = position * drawnRadius + center;
    vec3 transformed = transform * vec3(scaledPos, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
    if (hole_radius_instance > 0.0) {
        vec2 hole_rel = (vec2(hole_x_hi, hole_y_hi) - center_hi) + (vec2(hole_x_lo, hole_y_lo) - center_lo);
        vHoleCenter = (hole_rel * 0.000001) / safeRadius;
        vHoleRadius = (hole_radius_instance * 0.000001) / safeRadius;
    } else {
        vHoleCenter = vec2(0.0);
        vHoleRadius = 0.0;
    }
}
