#version 450
layout(location = 4) in Iface { smooth vec4 col; flat vec4 fcol; } i;
layout(location = 0) out vec4 frag;
void main() { frag = i.col + i.fcol; }
