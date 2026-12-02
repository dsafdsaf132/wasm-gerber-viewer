#version 300 es
precision highp float;
in vec2 position_hi;
in vec2 position_lo;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;
uniform float bounds_padding;

void main() {
    vec2 drawnPosition = ((position_hi - u_eye_hi) + (position_lo - u_eye_lo)) * 0.000001;
    if (bounds_padding > 0.0) {
        // Bounds quads use [LL, RL, LU, LU, RL, RU]. Do not pad wedges.
        int corner = gl_VertexID % 6;
        drawnPosition += bounds_padding * vec2(
            corner == 0 || corner == 2 || corner == 3 ? -1.0 : 1.0,
            corner == 0 || corner == 1 || corner == 4 ? -1.0 : 1.0);
    }
    vec3 transformed = transform * vec3(drawnPosition, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
}
