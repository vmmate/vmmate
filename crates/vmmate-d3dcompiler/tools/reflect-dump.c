#define COBJMACROS
#include <stdio.h>
#include <stdlib.h>
#include <windows.h>
#include <d3dcompiler.h>
#include <d3d11shader.h>

static void dump_type(ID3D11ShaderReflectionType *t, int depth)
{
    D3D11_SHADER_TYPE_DESC d;
    UINT i;
    if (depth > 6) return;
    if (FAILED(t->lpVtbl->GetDesc(t, &d))) { printf("%*stype fail\n", depth * 2, ""); return; }
    printf("%*stype class %u type %u r%u c%u el%u mem%u off%u name %s\n", depth * 2, "", d.Class, d.Type, d.Rows, d.Columns,
            d.Elements, d.Members, d.Offset, d.Name ? d.Name : "(null)");
    for (i = 0; i < d.Members; ++i)
    {
        const char *n = t->lpVtbl->GetMemberTypeName(t, i);
        printf("%*smember %u %s\n", depth * 2, "", i, n ? n : "(null)");
        dump_type(t->lpVtbl->GetMemberTypeByIndex(t, i), depth + 1);
    }
}

int main(int argc, char **argv)
{
    HMODULE m = LoadLibraryA(argv[1]);
    HRESULT (WINAPI *reflect)(const void *, SIZE_T, REFIID, void **) = (void *)GetProcAddress(m, "D3DReflect");
    int f;
    for (f = 2; f < argc; ++f)
    {
        FILE *fp = fopen(argv[f], "rb");
        long size; void *buf; ID3D11ShaderReflection *r = NULL; HRESULT hr;
        D3D11_SHADER_DESC sd; UINT i, j, x, y, z;
        if (!fp) continue;
        fseek(fp, 0, SEEK_END); size = ftell(fp); fseek(fp, 0, SEEK_SET);
        buf = malloc(size); fread(buf, 1, size, fp); fclose(fp);
        printf("== %s\n", argv[f]);
        hr = reflect(buf, size, &IID_ID3D11ShaderReflection, (void **)&r);
        printf("hr %#lx\n", hr);
        if (FAILED(hr)) { free(buf); continue; }
        hr = r->lpVtbl->GetDesc(r, &sd);
        printf("desc hr %#lx ver %#x creator %s flags %#x cb %u res %u in %u out %u instr %u temp %u tarr %u def %u dcl %u tex %u/%u/%u/%u/%u cut %u emit %u topo %u maxv %u prim %u patch %u gsinst %u cp %u hsout %u part %u tess %u bar %u intr %u float %u int %u uint %u static %u dyn %u macro %u arr %u\n",
            hr, sd.Version, sd.Creator ? sd.Creator : "(null)", sd.Flags, sd.ConstantBuffers, sd.BoundResources, sd.InputParameters,
            sd.OutputParameters, sd.InstructionCount, sd.TempRegisterCount, sd.TempArrayCount, sd.DefCount, sd.DclCount,
            sd.TextureNormalInstructions, sd.TextureLoadInstructions, sd.TextureCompInstructions, sd.TextureBiasInstructions,
            sd.TextureGradientInstructions, sd.CutInstructionCount, sd.EmitInstructionCount, sd.GSOutputTopology,
            sd.GSMaxOutputVertexCount, sd.InputPrimitive, sd.PatchConstantParameters, sd.cGSInstanceCount,
            sd.cControlPoints, sd.HSOutputPrimitive, sd.HSPartitioning, sd.TessellatorDomain, sd.cBarrierInstructions,
            sd.cInterlockedInstructions, sd.FloatInstructionCount, sd.IntInstructionCount, sd.UintInstructionCount,
            sd.StaticFlowControlCount, sd.DynamicFlowControlCount, sd.MacroInstructionCount, sd.ArrayInstructionCount);
        for (i = 0; i < sd.InputParameters + sd.OutputParameters + sd.PatchConstantParameters; ++i)
        {
            D3D11_SIGNATURE_PARAMETER_DESC p;
            UINT k = i; const char *w = "in";
            if (k >= sd.InputParameters) { k -= sd.InputParameters; w = "out";
                if (k >= sd.OutputParameters) { k -= sd.OutputParameters; w = "pc"; } }
            hr = w[0] == 'i' ? r->lpVtbl->GetInputParameterDesc(r, k, &p)
                : w[0] == 'o' ? r->lpVtbl->GetOutputParameterDesc(r, k, &p)
                : r->lpVtbl->GetPatchConstantParameterDesc(r, k, &p);
            if (FAILED(hr)) { printf("%s %u hr %#lx\n", w, k, hr); continue; }
            printf("%s %u %s %u reg %u sv %u ct %u mask %#x rw %#x stream %u prec %u\n", w, k, p.SemanticName, p.SemanticIndex,
                p.Register, p.SystemValueType, p.ComponentType, p.Mask, p.ReadWriteMask, p.Stream, p.MinPrecision);
        }
        for (i = 0; i < sd.BoundResources; ++i)
        {
            D3D11_SHADER_INPUT_BIND_DESC b;
            hr = r->lpVtbl->GetResourceBindingDesc(r, i, &b);
            if (FAILED(hr)) { printf("res %u hr %#lx\n", i, hr); continue; }
            printf("res %u %s type %u bp %u cnt %u flags %#x rt %u dim %u samples %u\n", i, b.Name, b.Type, b.BindPoint,
                b.BindCount, b.uFlags, b.ReturnType, b.Dimension, b.NumSamples);
        }
        for (i = 0; i < sd.ConstantBuffers; ++i)
        {
            ID3D11ShaderReflectionConstantBuffer *cb = r->lpVtbl->GetConstantBufferByIndex(r, i);
            D3D11_SHADER_BUFFER_DESC b;
            hr = cb->lpVtbl->GetDesc(cb, &b);
            if (FAILED(hr)) { printf("cb %u hr %#lx\n", i, hr); continue; }
            printf("cb %u %s type %u vars %u size %u flags %#x\n", i, b.Name, b.Type, b.Variables, b.Size, b.uFlags);
            for (j = 0; j < b.Variables; ++j)
            {
                ID3D11ShaderReflectionVariable *v = cb->lpVtbl->GetVariableByIndex(cb, j);
                D3D11_SHADER_VARIABLE_DESC vd;
                hr = v->lpVtbl->GetDesc(v, &vd);
                if (FAILED(hr)) { printf(" var %u hr %#lx\n", j, hr); continue; }
                printf(" var %u %s off %u size %u flags %#x def %d tex %d/%u samp %d/%u\n", j, vd.Name, vd.StartOffset, vd.Size,
                    vd.uFlags, !!vd.DefaultValue, (int)vd.StartTexture, vd.TextureSize, (int)vd.StartSampler, vd.SamplerSize);
                dump_type(v->lpVtbl->GetType(v), 2);
            }
        }
        x = y = z = 0;
        printf("tgs %u %u %u %u\n", r->lpVtbl->GetThreadGroupSize(r, &x, &y, &z), x, y, z);
        printf("movi %u movc %u conv %u bitwise %u slots %u\n", r->lpVtbl->GetMovInstructionCount(r),
            r->lpVtbl->GetMovcInstructionCount(r), r->lpVtbl->GetConversionInstructionCount(r),
            r->lpVtbl->GetBitwiseInstructionCount(r), r->lpVtbl->GetNumInterfaceSlots(r));
        {
            D3D_FEATURE_LEVEL fl = 0;
            hr = r->lpVtbl->GetMinFeatureLevel(r, &fl);
            printf("minfl hr %#lx %#x req %#llx sample %d\n", hr, fl,
                (unsigned long long)r->lpVtbl->GetRequiresFlags(r), r->lpVtbl->IsSampleFrequencyShader(r));
        }
        r->lpVtbl->Release(r);
        free(buf);
    }
    return 0;
}
