#version 450
#extension GL_EXT_fragment_shader_barycentric : require
layout(location = 0) in vec4 smooth_pos;
layout(location = 0) out vec4 frag;
void main() { frag = smooth_pos * gl_BaryCoordEXT.x; }
