#version 450
layout(location = 0) in vec4 pos;
layout(std430, set = 0, binding = 0) buffer B { vec4 data[]; } buf;
layout(push_constant) uniform P { vec4 c; } pc;
layout(location = 1) flat out vec4 a;
layout(location = 2) flat out vec4 b;
void main() {
    gl_Position = pos;
    buf.data[gl_VertexIndex] = pos;
    a = buf.data[0];
    b = pc.c;
}
