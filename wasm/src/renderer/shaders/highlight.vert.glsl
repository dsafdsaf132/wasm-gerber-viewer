#version 300 es
precision highp float;

in vec2 position_hi;
in vec2 position_lo;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;

void main() {
    vec2 pos_rel = ((position_hi - u_eye_hi) + (position_lo - u_eye_lo)) * 0.000001;
    vec3 transformed = transform * vec3(pos_rel, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
}
