#version 450
layout(location = 0) in vec4 pos;
layout(location = 1) in vec4 attr1;
layout(set = 0, binding = 0) uniform U { vec4 tint; } u;
layout(location = 1) flat out vec4 a;
layout(location = 2) flat out vec4 b;
void scale(inout vec4 x, in float s) { x = x * s; }
vec4 pick(vec4 p, vec4 q) { return p.x > 0.0 ? p : q; }
void main() {
    gl_Position = pos;
    vec4 t = u.tint;
    scale(t, 2.0);
    a = t;
    vec4 c = attr1;
    scale(c, u.tint.y);
    b = pick(c, u.tint);
}
