#version 300 es
precision highp float;
in vec2 position_hi;
in vec2 position_lo;
in vec2 center_hi;
in vec2 center_lo;
in float radius;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;
uniform float anti_aliasing;
uniform float pixels_per_world;
out highp vec2 vPosition;
out highp float vEdgeWidth;

void main() {
    float safeRadius = max(radius * 0.000001, 0.0);
    vec2 pos_rel = ((position_hi - u_eye_hi) + (position_lo - u_eye_lo)) * 0.000001;
    vec2 center_rel = ((center_hi - u_eye_hi) + (center_lo - u_eye_lo)) * 0.000001;
    vec2 drawnPosition = pos_rel;
    int corner = gl_VertexID % 6;
    if (anti_aliasing > 0.5 && (corner == 2 || corner == 4 || corner == 5)) {
        drawnPosition = center_rel + (pos_rel - center_rel)
            * (1.0 + 0.5 / max(safeRadius * pixels_per_world, 0.000001));
    }
    vec3 transformed = transform * vec3(drawnPosition, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
    vPosition = safeRadius > 0.0 ? (drawnPosition - center_rel) / safeRadius : vec2(2.0, 2.0);
    vEdgeWidth = anti_aliasing > 0.5
        ? 1.0 / max(safeRadius * pixels_per_world, 0.000001)
        : 0.0;
}
