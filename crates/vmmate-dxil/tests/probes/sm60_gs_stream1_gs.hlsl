// SM 6.0 geometry shader writing vertex stream 1 (stream output beyond stream 0)
struct V { float4 p : SV_Position; };
[maxvertexcount(2)]
void main(point V i[1], inout PointStream<V> s0, inout PointStream<V> s1) {
    s0.Append(i[0]);
    V v = i[0];
    v.p.x += 1;
    s1.Append(v);
}
