#version 450
layout(location = 0) in vec4 pos;
layout(set = 0, binding = 0) uniform U { vec4 tint; } u;
layout(location = 0) out vec4 smooth_pos;
layout(location = 1) flat out int flat_id;
layout(location = 2) flat out vec4 flat_color;
void main() {
    gl_Position = pos;
    smooth_pos = pos;
    int v = 0;
    if (gl_VertexIndex > 2) {
        v = 1;
    }
    flat_id = v;
    flat_color = u.tint;
}
