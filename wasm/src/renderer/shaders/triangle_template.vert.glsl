#version 300 es
precision highp float;
in vec2 position;
in vec2 instance_hi;
in vec2 instance_lo;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;

void main() {
    vec2 instance_rel = ((instance_hi - u_eye_hi) + (instance_lo - u_eye_lo)) * 0.000001;
    vec2 worldPosition = position + instance_rel;
    vec3 transformed = transform * vec3(worldPosition, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
}
