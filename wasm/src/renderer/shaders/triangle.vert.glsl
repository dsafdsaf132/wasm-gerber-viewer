#version 300 es
precision highp float;
in vec2 position_hi;
in vec2 position_lo;
in vec2 hole_hi;
in vec2 hole_lo;
in float hole_radius_instance;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;
uniform float pixels_per_world;
uniform float anti_aliasing;
out highp vec2 vPosition;
out highp vec2 vHoleCenter;
out highp float vHoleRadius;
out highp float vWorldPerPixel;

void main() {
    vec2 pos_rel = ((position_hi - u_eye_hi) + (position_lo - u_eye_lo)) * 0.000001;
    vec3 transformed = transform * vec3(pos_rel, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
    vPosition = pos_rel;
    if (hole_radius_instance > 0.0) {
        vHoleCenter = ((hole_hi - u_eye_hi) + (hole_lo - u_eye_lo)) * 0.000001;
        vHoleRadius = hole_radius_instance * 0.000001;
    } else {
        vHoleCenter = vec2(0.0);
        vHoleRadius = 0.0;
    }
    vWorldPerPixel = anti_aliasing > 0.5 ? 1.0 / pixels_per_world : 0.0;
}
