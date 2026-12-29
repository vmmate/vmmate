// SM 6.0 pull-model attribute evaluation (EvaluateAttributeAtSample / Centroid / Snapped)
float4 main(float4 c : COLOR0, uint si : SV_SampleIndex) : SV_Target {
    return EvaluateAttributeAtSample(c, si) + EvaluateAttributeCentroid(c)
         + EvaluateAttributeSnapped(c, int2(1, -1));
}
