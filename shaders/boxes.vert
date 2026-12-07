#version 450
#extension GL_EXT_multiview : require

// Instanced boxes: every shape xdevviz draws (device bodies, gizmo axes) is
// a unit cube transformed per instance. The 36 cube vertices are generated
// from gl_VertexIndex, so there is no vertex buffer; per-box data comes from
// the scene storage buffer, indexed by gl_InstanceIndex.

struct Box {
    mat4 model;  // unit cube (-0.5..0.5) -> base space
    vec4 color;  // straight (not premultiplied) RGBA
    float edge;  // 0..1: how much to brighten face borders
};

layout(std430, set = 0, binding = 0) readonly buffer Scene {
    mat4 view_proj[2];  // per eye; gl_ViewIndex picks one (multiview)
    Box boxes[];
} scene;

layout(location = 0) out vec4 v_color;
layout(location = 1) out vec2 v_uv;
layout(location = 2) out float v_edge;
layout(location = 3) out vec2 v_face_size;

// Per face: outward normal N, and in-plane axes T (right) and B (up) as seen
// from outside, with cross(T, B) == N. Walking the UV table below in order
// then gives counter-clockwise triangles seen from outside, which the pipeline
// treats as front faces (back faces are culled).
const vec3 N[6] = vec3[](vec3(1, 0, 0), vec3(-1, 0, 0), vec3(0, 1, 0),
                         vec3(0, -1, 0), vec3(0, 0, 1), vec3(0, 0, -1));
const vec3 T[6] = vec3[](vec3(0, 0, -1), vec3(0, 0, 1), vec3(1, 0, 0),
                         vec3(1, 0, 0), vec3(1, 0, 0), vec3(-1, 0, 0));
const vec3 B[6] = vec3[](vec3(0, 1, 0), vec3(0, 1, 0), vec3(0, 0, -1),
                         vec3(0, 0, 1), vec3(0, 1, 0), vec3(0, 1, 0));
const vec2 UV[6] = vec2[](vec2(-1, -1), vec2(1, -1), vec2(1, 1),
                          vec2(-1, -1), vec2(1, 1), vec2(-1, 1));
// Simple fixed shading so the faces of a box read as 3D: top brightest,
// bottom darkest, sides in between.
const float SHADE[6] = float[](0.8, 0.7, 1.0, 0.5, 0.9, 0.75);

void main() {
    Box b = scene.boxes[gl_InstanceIndex];
    int face = gl_VertexIndex / 6;
    vec2 uv = UV[gl_VertexIndex % 6];
    vec3 p = 0.5 * (N[face] + uv.x * T[face] + uv.y * B[face]);

    v_color = vec4(b.color.rgb * SHADE[face], b.color.a);
    v_uv = uv;
    v_edge = b.edge;
    // World size of this face's two axes, so the border has the same width
    // in meters on long thin boxes as on cubes.
    v_face_size = vec2(length(mat3(b.model) * T[face]), length(mat3(b.model) * B[face]));
    gl_Position = scene.view_proj[gl_ViewIndex] * b.model * vec4(p, 1.0);
}
