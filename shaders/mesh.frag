#version 450

layout(set = 1, binding = 0) uniform sampler2D albedo_tex;

layout(push_constant) uniform Draw {
    mat4 model;
    vec4 tint;
    vec4 params;  // x: 0 = textured, 1 = flat grey (untracked)
} draw;

layout(location = 0) in vec3 v_normal;
layout(location = 1) in vec2 v_uv;

layout(location = 0) out vec4 out_color;

// A fixed light from above and slightly in front, plus a strong ambient
// term: enough to read the shape, and dark plastic stays visible.
const vec3 LIGHT = normalize(vec3(0.3, 1.0, 0.5));

void main() {
    vec3 albedo = texture(albedo_tex, v_uv).rgb;
    // Untracked: flat light grey like the untracked boxes (a greyscale
    // texture would be nearly invisible on dark plastic).
    albedo = mix(albedo, vec3(0.6), draw.params.x);

    // The model's own normals point outward; trust them rather than the
    // triangle winding (faces aren't culled, see gfx.rs).
    vec3 n = normalize(v_normal);
    float light = 0.55 + 0.45 * max(dot(n, LIGHT), 0.0);

    float a = draw.tint.a;
    // Premultiplied alpha, as Monado's compositor expects.
    out_color = vec4(albedo * draw.tint.rgb * light * a, a);
}
