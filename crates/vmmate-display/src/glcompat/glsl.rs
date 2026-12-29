//! Fixed-function built-ins of compatibility-profile GLSL (docs/designs/gl-compat.md,
//! step 4), declared by the shader prelude only when a source uses them, and mapped onto
//! the emulated state of `ff.rs`: vertex inputs at the fixed-function arrays' attribute
//! locations (gl_Vertex 0, gl_Normal 2, gl_Color 3, gl_SecondaryColor 4, gl_FogCoord 5,
//! gl_MultiTexCoordN 8+N), uniforms under the names the layer uploads (the same ones its
//! generated programs use), and the legacy varyings (gl_FrontColor, gl_TexCoord[], ...) as
//! ordinary outputs/inputs with matching names in both stages.

use super::ff::{COORDS, FOG_DECL, LIGHT_DECLS};

/// (built-in, declaration + macro) for vertex shaders' inputs.
const VS_INPUTS: &[(&str, &str)] = &[
    (
        "gl_Vertex",
        "layout(location = 0) in vec4 vmm_Vertex;\n#define gl_Vertex vmm_Vertex\n",
    ),
    (
        "gl_Normal",
        "layout(location = 2) in vec3 vmm_Normal;\n#define gl_Normal vmm_Normal\n",
    ),
    (
        "gl_Color",
        "layout(location = 3) in vec4 vmm_Color;\n#define gl_Color vmm_Color\n",
    ),
    (
        "gl_SecondaryColor",
        "layout(location = 4) in vec4 vmm_SecondaryColor;\n#define gl_SecondaryColor vmm_SecondaryColor\n",
    ),
    (
        "gl_FogCoord",
        "layout(location = 5) in float vmm_FogCoord;\n#define gl_FogCoord vmm_FogCoord\n",
    ),
];

/// Legacy varyings: (built-in, vertex-shader output, fragment-shader input).
const VARYINGS: &[(&str, &str, &str)] = &[
    (
        "gl_FrontColor",
        "out vec4 vmm_FrontColor;\n#define gl_FrontColor vmm_FrontColor\n",
        "",
    ),
    (
        "gl_BackColor",
        "out vec4 vmm_BackColor;\n#define gl_BackColor vmm_BackColor\n",
        "",
    ),
    (
        "gl_FrontSecondaryColor",
        "out vec4 vmm_FrontSecondaryColor;\n#define gl_FrontSecondaryColor vmm_FrontSecondaryColor\n",
        "",
    ),
    (
        "gl_BackSecondaryColor",
        "out vec4 vmm_BackSecondaryColor;\n#define gl_BackSecondaryColor vmm_BackSecondaryColor\n",
        "",
    ),
    (
        "gl_TexCoord",
        "out vec4 vmm_TexCoord[8];\n#define gl_TexCoord vmm_TexCoord\n",
        "in vec4 vmm_TexCoord[8];\n#define gl_TexCoord vmm_TexCoord\n",
    ),
    (
        "gl_FogFragCoord",
        "out float vmm_FogFragCoord;\n#define gl_FogFragCoord vmm_FogFragCoord\n",
        "in float vmm_FogFragCoord;\n#define gl_FogFragCoord vmm_FogFragCoord\n",
    ),
    (
        "gl_ClipVertex",
        "vec4 vmm_ClipVertex;\n#define gl_ClipVertex vmm_ClipVertex\n",
        "",
    ),
];

/// Fragment-shader inputs named like vertex inputs: the interpolated front colours.
const FS_INPUTS: &[(&str, &str)] = &[
    (
        "gl_Color",
        "in vec4 vmm_FrontColor;\n#define gl_Color vmm_FrontColor\n",
    ),
    (
        "gl_SecondaryColor",
        "in vec4 vmm_FrontSecondaryColor;\n#define gl_SecondaryColor vmm_FrontSecondaryColor\n",
    ),
];

/// Uniform built-ins: (built-in, declarations). Inverses and transposes are computed in
/// the shader from the uploaded matrices.
const MATRICES: &[(&str, &str)] = &[
    (
        "gl_ModelViewProjectionMatrix",
        "uniform mat4 vmm_ModelViewProjectionMatrix;\n#define gl_ModelViewProjectionMatrix vmm_ModelViewProjectionMatrix\n\
         #define gl_ModelViewProjectionMatrixInverse inverse(vmm_ModelViewProjectionMatrix)\n\
         #define gl_ModelViewProjectionMatrixTranspose transpose(vmm_ModelViewProjectionMatrix)\n\
         #define gl_ModelViewProjectionMatrixInverseTranspose transpose(inverse(vmm_ModelViewProjectionMatrix))\n",
    ),
    (
        "gl_ModelViewMatrix",
        "uniform mat4 vmm_ModelViewMatrix;\n#define gl_ModelViewMatrix vmm_ModelViewMatrix\n\
         #define gl_ModelViewMatrixInverse inverse(vmm_ModelViewMatrix)\n\
         #define gl_ModelViewMatrixTranspose transpose(vmm_ModelViewMatrix)\n\
         #define gl_ModelViewMatrixInverseTranspose transpose(inverse(vmm_ModelViewMatrix))\n",
    ),
    (
        "gl_ProjectionMatrix",
        "uniform mat4 vmm_ProjectionMatrix;\n#define gl_ProjectionMatrix vmm_ProjectionMatrix\n\
         #define gl_ProjectionMatrixInverse inverse(vmm_ProjectionMatrix)\n\
         #define gl_ProjectionMatrixTranspose transpose(vmm_ProjectionMatrix)\n\
         #define gl_ProjectionMatrixInverseTranspose transpose(inverse(vmm_ProjectionMatrix))\n",
    ),
    (
        "gl_NormalMatrix",
        "uniform mat3 vmm_NormalMatrix;\n#define gl_NormalMatrix vmm_NormalMatrix\n",
    ),
    (
        "gl_TextureMatrix",
        "uniform mat4 vmm_TextureMatrix[8];\n#define gl_TextureMatrix vmm_TextureMatrix\n",
    ),
    (
        "gl_TextureEnvColor",
        "uniform vec4 vmm_TextureEnvColor[4];\n#define gl_TextureEnvColor vmm_TextureEnvColor\n",
    ),
];

/// Append the declarations the source needs. `has` tells whether it mentions a name.
pub(super) fn builtins(has: impl Fn(&[u8]) -> bool, vertex: bool, out: &mut Vec<u8>) {
    let mut put = |s: &str| out.extend_from_slice(s.as_bytes());
    put("#define gl_MaxTextureCoords 8\n#define gl_MaxLights 8\n#define gl_MaxTextureUnits 4\n");
    debug_assert_eq!(COORDS, 8);
    let ftransform = vertex && has(b"ftransform");
    if vertex {
        for (name, decl) in VS_INPUTS {
            if has(name.as_bytes()) || (ftransform && *name == "gl_Vertex") {
                put(decl);
            }
        }
        for &(name, decl, _) in VARYINGS {
            if has(name.as_bytes()) {
                put(decl);
            }
        }
        for (k, unit) in (0..COORDS).map(|k| (k, format!("gl_MultiTexCoord{k}"))) {
            if has(unit.as_bytes()) {
                put(&format!(
                    "layout(location = {}) in vec4 vmm_MultiTexCoord{k};\n#define {unit} vmm_MultiTexCoord{k}\n",
                    8 + k
                ));
            }
        }
    } else {
        for (name, decl) in FS_INPUTS {
            if has(name.as_bytes()) {
                put(decl);
            }
        }
        for &(name, _, decl) in VARYINGS {
            if has(name.as_bytes()) {
                put(decl);
            }
        }
    }
    for (name, decl) in MATRICES {
        if has(name.as_bytes()) || (ftransform && *name == "gl_ModelViewProjectionMatrix") {
            put(decl);
        }
    }
    if ftransform {
        put("#define ftransform() (vmm_ModelViewProjectionMatrix * vmm_Vertex)\n");
    }
    if has(b"gl_Fog") {
        put(FOG_DECL);
        put("#define gl_Fog vmm_Fog\n");
    }
    if has(b"gl_LightSource") || has(b"gl_FrontMaterial") || has(b"gl_LightModel") {
        put(LIGHT_DECLS);
        put(
            "#define gl_LightSource vmm_LightSource\n#define gl_FrontMaterial vmm_FrontMaterial\n\
             #define gl_BackMaterial vmm_FrontMaterial\n#define gl_LightModel vmm_LightModel\n",
        );
    }
}
