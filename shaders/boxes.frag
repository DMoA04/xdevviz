#version 450

layout(location = 0) in vec4 v_color;
layout(location = 1) in vec2 v_uv;
layout(location = 2) in float v_edge;
layout(location = 3) in vec2 v_face_size;

layout(location = 0) out vec4 o_color;

// Border width in meters.
const float BORDER = 0.003;

void main() {
    // Distance to the nearest face edge, in meters.
    vec2 d = (1.0 - abs(v_uv)) * 0.5 * v_face_size;
    float to_edge = min(d.x, d.y);
    float border = (1.0 - smoothstep(BORDER * 0.5, BORDER, to_edge)) * v_edge;

    vec3 color = mix(v_color.rgb, vec3(1.0), border * 0.7);
    // Borders are more opaque than faces, but scale with the box's alpha so
    // fading a device (WayVR hidden) fades its edges too.
    float alpha = clamp(v_color.a * (1.0 + border * 0.6), 0.0, 1.0);

    // Monado's compositor treats layer alpha as premultiplied unless the
    // layer sets XR_COMPOSITION_LAYER_UNPREMULTIPLIED_ALPHA_BIT, so output
    // premultiplied color.
    o_color = vec4(color * alpha, alpha);
}
