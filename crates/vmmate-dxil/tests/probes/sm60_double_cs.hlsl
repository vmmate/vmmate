// SM 6.0 doubles (Doubles, 11_1_DoubleExtensions)
RWStructuredBuffer<double> o : register(u0);
[numthreads(1, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    double a = o[i];
    o[i] = a * 3.0 / (a + 1.0) + fma(a, a, 2.0);
}
