#version 300 es
precision highp float;
in vec2 position;
in float instance_x_hi;
in float instance_x_lo;
in float instance_y_hi;
in float instance_y_lo;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;

void main() {
    vec2 instance_rel = ((vec2(instance_x_hi, instance_y_hi) - u_eye_hi) + (vec2(instance_x_lo, instance_y_lo) - u_eye_lo)) * 0.000001;
    vec2 worldPosition = position + instance_rel;
    vec3 transformed = transform * vec3(worldPosition, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
}
