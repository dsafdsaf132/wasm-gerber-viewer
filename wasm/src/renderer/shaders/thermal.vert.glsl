#version 300 es
precision highp float;
in vec2 position;
in float center_x_hi;
in float center_x_lo;
in float center_y_hi;
in float center_y_lo;
in float outer_diameter_instance;
in float inner_diameter_instance;
in float gap_thickness_instance;
in float rotation_instance;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;
out highp vec2 vPosition;
out highp float vInnerDiameter;
out highp float vOuterDiameter;
out highp float vGapThickness;
out highp float vRotation;

void main() {
    float outer_diameter = outer_diameter_instance * 0.000001;
    float outer_radius = max(outer_diameter, 0.0) * 0.5;
    vec2 center = ((vec2(center_x_hi, center_y_hi) - u_eye_hi) + (vec2(center_x_lo, center_y_lo) - u_eye_lo)) * 0.000001;
    vec2 scaledPos = position * outer_radius + center;
    vec3 transformed = transform * vec3(scaledPos, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
    vPosition = position;
    vInnerDiameter = inner_diameter_instance * 0.000001;
    vOuterDiameter = outer_diameter;
    vGapThickness = gap_thickness_instance * 0.000001;
    vRotation = rotation_instance;
}
