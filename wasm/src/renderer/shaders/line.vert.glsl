#version 300 es
precision highp float;
in vec2 position;
in float start_x_hi;
in float start_x_lo;
in float start_y_hi;
in float start_y_lo;
in float end_x_hi;
in float end_x_lo;
in float end_y_hi;
in float end_y_lo;
in float width_instance;
uniform mat3 transform;
uniform vec2 u_eye_hi;
uniform vec2 u_eye_lo;
uniform vec2 viewport_size;
uniform float minimum_feature_pixels;
uniform float inner_outline_pixels;
uniform float inner_outline_world;
out highp float vSide;
out highp float vInnerSide;

void main() {
    // Relative-To-Eye: hi + lo subtraction preserves exact 1nm deltas via Sterbenz's Lemma
    vec2 start = ((vec2(start_x_hi, start_y_hi) - u_eye_hi) + (vec2(start_x_lo, start_y_lo) - u_eye_lo)) * 0.000001;
    vec2 end = ((vec2(end_x_hi, end_y_hi) - u_eye_hi) + (vec2(end_x_lo, end_y_lo) - u_eye_lo)) * 0.000001;

    // Compute line segment direction and normal in world space
    vec2 lineWorld = end - start;
    float worldLength = length(lineWorld);
    vec2 worldNormal = worldLength > 0.000001
        ? vec2(-lineWorld.y, lineWorld.x) / worldLength
        : vec2(0.0, 1.0);

    // Screen pixel scale along the normal
    vec2 normalClip = mat2(transform) * worldNormal;
    float pixelsPerWorld = length(normalClip * viewport_size * 0.5);

    float baseHalfWidthWorld = width_instance * 0.0000005;
    float halfWidthPixels = baseHalfWidthWorld * pixelsPerWorld;

    // Minimum feature clamping and outline calculations
    float clampedHalfWidthPixels = max(halfWidthPixels, minimum_feature_pixels * 0.5);
    float effectiveHalfWidthWorld = (clampedHalfWidthPixels > halfWidthPixels && pixelsPerWorld > 0.000001)
        ? clampedHalfWidthPixels / pixelsPerWorld
        : baseHalfWidthWorld;

    float outlineWorld = inner_outline_world
        + (inner_outline_pixels > 0.0 && pixelsPerWorld > 0.000001 ? inner_outline_pixels / pixelsPerWorld : 0.0);
    float totalHalfWidthWorld = effectiveHalfWidthWorld + outlineWorld;

    vSide = position.y;
    vInnerSide = outlineWorld > 0.0 && totalHalfWidthWorld > 0.000001
        ? effectiveHalfWidthWorld / totalHalfWidthWorld
        : 0.0;

    // Compute vertex in world coordinates
    float t = position.x * 0.5 + 0.5;
    vec2 centerWorld = mix(start, end, t);
    vec2 vertexWorld = centerWorld + worldNormal * (position.y * totalHalfWidthWorld);

    // Transform directly to clip space
    vec3 transformed = transform * vec3(vertexWorld, 1.0);
    gl_Position = vec4(transformed.xy, 0.0, 1.0);
}
