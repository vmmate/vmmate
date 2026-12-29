#version 450
layout(location = 0) in vec4 pos;
layout(set = 0, binding = 0) uniform U { vec4 tint; } u;
layout(location = 4) out Iface { smooth vec4 col; flat vec4 fcol; } o;
void main() {
    gl_Position = pos;
    o.col = pos;
    o.fcol = u.tint;
}
