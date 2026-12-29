#version 450
layout(location = 0) in vec4 pos;
layout(location = 1) flat out int flat_id;
void main() {
    gl_Position = pos;
    flat_id = gl_VertexIndex;
}
