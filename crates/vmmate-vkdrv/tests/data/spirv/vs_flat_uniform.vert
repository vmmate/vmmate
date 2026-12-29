#version 450
layout(location = 0) in vec4 pos;
layout(location = 3) in vec4 inst_color;
layout(set = 0, binding = 0) uniform U { vec4 tint; mat4 mvp; } u;
layout(push_constant) uniform P { int id; } pc;
layout(location = 0) out vec4 smooth_pos;
layout(location = 1) flat out int flat_id;
layout(location = 2) flat out vec4 flat_color;
void main() {
    gl_Position = u.mvp * pos;
    gl_PointSize = 1.0;
    smooth_pos = pos;
    flat_id = pc.id + int(u.tint.x) + gl_InstanceIndex;
    flat_color = inst_color * u.tint;
}
