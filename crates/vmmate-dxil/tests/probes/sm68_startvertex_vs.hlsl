// SM 6.8 SV_StartVertexLocation and SV_StartInstanceLocation (ExtendedCommandInfo)
float4 main(float4 p : POSITION, uint sv : SV_StartVertexLocation, uint si : SV_StartInstanceLocation) : SV_Position {
    return p + float4(sv, si, 0, 0);
}
