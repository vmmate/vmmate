#version 450
layout(location = 0) in vec4 smooth_pos;
layout(location = 1) flat in int flat_id;
layout(location = 2) flat in vec4 flat_color;
layout(location = 0) out vec4 frag;
void main() { frag = smooth_pos + flat_color * float(flat_id); }
