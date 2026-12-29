#version 450
#extension GL_ARB_shader_viewport_layer_array : require
layout(location = 0) in vec4 pos;
void main() {
    gl_Position = pos;
    gl_Layer = gl_VertexIndex % 2;
}
