#version 450
#extension GL_EXT_multiview : require

// Textured device models (--models). Vertices come from a vertex buffer;
// the per-eye view-projection comes from the same scene storage buffer the
// boxes use, and the per-draw data from push constants.

layout(std430, set = 0, binding = 0) readonly buffer Scene {
    mat4 view_proj[2];  // per eye; gl_ViewIndex picks one (multiview)
} scene;

layout(push_constant) uniform Draw {
    mat4 model;   // model coordinates -> base space
    vec4 tint;    // rgb multiplier, straight alpha
    vec4 params;  // x: 0 = textured, 1 = flat grey (untracked)
} draw;

layout(location = 0) in vec3 a_pos;
layout(location = 1) in vec3 a_normal;
layout(location = 2) in vec2 a_uv;

layout(location = 0) out vec3 v_normal;
layout(location = 1) out vec2 v_uv;

void main() {
    // The model matrix only rotates and scales uniformly, so mat3(model)
    // keeps normals perpendicular (the fragment shader renormalizes).
    v_normal = mat3(draw.model) * a_normal;
    v_uv = a_uv;
    gl_Position = scene.view_proj[gl_ViewIndex] * draw.model * vec4(a_pos, 1.0);
}
