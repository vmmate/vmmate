//! Legacy texture formats on 4.1 core (docs/designs/gl-compat.md, step 5).
//!
//! - `GL_LUMINANCE`, `GL_LUMINANCE_ALPHA`, `GL_ALPHA`, `GL_INTENSITY` (and their sized and
//!   float forms, and the numeric internal formats 1-4) become R/RG storage with a texture
//!   swizzle that reads back as the legacy format does ((L, L, L, 1), (L, L, L, A),
//!   (0, 0, 0, A), (I, I, I, I)); `GL_LUMINANCE`/`GL_ALPHA` pixel data is uploaded as
//!   `GL_RED`, `GL_LUMINANCE_ALPHA` as `GL_RG`.
//! - The fixed-function texture environment depends on the texture's base format (a
//!   GL_ALPHA font atlas under MODULATE keeps the fragment colour): each texture's class is
//!   recorded here and is part of the fixed-function program key.
//! - `GL_CLAMP` wraps become `GL_CLAMP_TO_EDGE` (core has no border-blending clamp);
//!   `GL_GENERATE_MIPMAP` (automatic mipmaps) is recorded per texture and runs
//!   glGenerateMipmap after level-0 uploads; texture priority and depth-texture mode are
//!   accepted without effect.

use super::*;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn glTexParameteriv(target: GLenum, pname: GLenum, v: *const GLint);
    fn glGenerateMipmap(target: GLenum);
}

const GL_RED: GLenum = 0x1903;
const GL_RG: GLenum = 0x8227;
const GL_ALPHA: GLenum = 0x1906;
const GL_LUMINANCE: GLenum = 0x1909;
const GL_LUMINANCE_ALPHA: GLenum = 0x190A;
const GL_TEXTURE_SWIZZLE_RGBA: GLenum = 0x8E46;
const GL_ZERO: GLint = 0;
const GL_ONE: GLint = 1;
const SW_R: GLint = 0x1903;
const SW_G: GLint = 0x1904;
const SW_B: GLint = 0x1905;
const SW_A: GLint = 0x1906;
const IDENTITY_SWIZZLE: [GLint; 4] = [SW_R, SW_G, SW_B, SW_A];
const GL_GENERATE_MIPMAP: GLenum = 0x8191;
const GL_CLAMP: GLint = 0x2900;
const GL_CLAMP_TO_EDGE: GLint = 0x812F;

/// Fixed-function base-format classes (texture environment rules).
pub(super) const CLASS_RGBA: u8 = 0; // RGBA, LUMINANCE_ALPHA and anything else
pub(super) const CLASS_NO_ALPHA: u8 = 1; // RGB, LUMINANCE, RED/RG, depth
pub(super) const CLASS_ALPHA: u8 = 2; // ALPHA
pub(super) const CLASS_INTENSITY: u8 = 3; // INTENSITY

/// A legacy internal format's core storage and swizzle.
struct Legacy {
    internal: GLint,
    swizzle: [GLint; 4],
}

fn legacy_internal(internal: GLint) -> Option<Legacy> {
    let lum = [SW_R, SW_R, SW_R, GL_ONE];
    let lum_alpha = [SW_R, SW_R, SW_R, SW_G];
    let alpha = [GL_ZERO, GL_ZERO, GL_ZERO, SW_R];
    let intensity = [SW_R; 4];
    let (internal, swizzle) = match internal {
        1 | 0x1909 | 0x8040 | 0x803F => (0x8229, lum), // LUMINANCE, 8, 4 -> R8
        0x8041 | 0x8042 => (0x822A, lum),              // LUMINANCE12/16 -> R16
        0x881E => (0x822D, lum),                       // LUMINANCE16F -> R16F
        0x8818 => (0x822E, lum),                       // LUMINANCE32F -> R32F
        2 | 0x190A | 0x8045 | 0x8043 | 0x8044 => (0x822B, lum_alpha), // LA, 8_8, 4_4, 6_2 -> RG8
        0x8046..=0x8048 => (0x822C, lum_alpha),        // LA12_4/12_12/16_16 -> RG16
        0x881F => (0x822F, lum_alpha),                 // LA16F -> RG16F
        0x8819 => (0x8230, lum_alpha),                 // LA32F -> RG32F
        0x1906 | 0x803C | 0x803B => (0x8229, alpha),   // ALPHA, 8, 4 -> R8
        0x803D | 0x803E => (0x822A, alpha),            // ALPHA12/16 -> R16
        0x881C => (0x822D, alpha),                     // ALPHA16F
        0x8816 => (0x822E, alpha),                     // ALPHA32F
        0x8049..=0x804B => (0x8229, intensity),        // INTENSITY, 4, 8 -> R8
        0x804C | 0x804D => (0x822A, intensity),        // INTENSITY12/16 -> R16
        0x881D => (0x822D, intensity),                 // INTENSITY16F
        0x8817 => (0x822E, intensity),                 // INTENSITY32F
        _ => return None,
    };
    Some(Legacy { internal, swizzle })
}

/// The base-format class of an internal format (as the app asked for it).
fn class_of(internal: GLint) -> u8 {
    match internal {
        0x1906 | 0x803B..=0x803E | 0x881C | 0x8816 => CLASS_ALPHA,
        0x8049..=0x804D | 0x881D | 0x8817 => CLASS_INTENSITY,
        1 | 0x1909 | 0x803F..=0x8042 | 0x881E | 0x8818 => CLASS_NO_ALPHA,
        // RGB, R3_G3_B2, RGB4..RGB16, RGB16F/32F, SRGB, SRGB8, 3, S3TC DXT1 RGB,
        // RED/RG and their sized forms, depth formats
        3
        | 0x1907
        | 0x2A10
        | 0x804F..=0x8054
        | 0x881B
        | 0x8815
        | 0x8C40
        | 0x8C41
        | 0x83F0
        | 0x1903
        | 0x8227
        | 0x8229..=0x823C
        | 0x1902
        | 0x81A5..=0x81A7 => CLASS_NO_ALPHA,
        _ => CLASS_RGBA,
    }
}

/// Core spelling of a pixel-data format.
pub(super) fn tex_data_format(format: GLenum) -> GLenum {
    match format {
        GL_LUMINANCE | GL_ALPHA => GL_RED,
        GL_LUMINANCE_ALPHA => GL_RG,
        f => f,
    }
}

/// The texture-parameter target of an image target (None for proxies).
fn param_target(target: GLenum) -> Option<GLenum> {
    match target {
        0x8515..=0x851A => Some(0x8513), // cube faces
        0x8063 | 0x8064 | 0x8070 | 0x851B | 0x8C19 | 0x8C1B | 0x84F7 => None, // proxies
        t => Some(t),
    }
}

fn binding_query(target: GLenum) -> Option<GLenum> {
    Some(match target {
        0x0DE0 => 0x8068, // 1D
        0x0DE1 => 0x8069, // 2D
        0x806F => 0x806A, // 3D
        0x8513 => 0x8514, // cube
        0x8C1A => 0x8C1D, // 2D array
        0x84F5 => 0x84F6, // rectangle
        _ => return None,
    })
}

impl Compat {
    /// A TexImage call's (internal format, data format) for core, remembering what the
    /// texture needs afterwards (`after_image`).
    pub(super) fn tex_image_formats(&mut self, internal: GLint, format: GLenum) -> (GLint, GLenum) {
        // Pixel data in a legacy format with a non-legacy internal format (e.g. RGBA
        // storage from LUMINANCE data) stores it the legacy way: same texels read back.
        let asked = match (legacy_internal(internal), format) {
            (Some(_), _) => internal,
            (None, GL_LUMINANCE) if matches!(internal, 3 | 4 | 0x1907 | 0x1908) => 0x1909,
            (None, GL_LUMINANCE_ALPHA) if matches!(internal, 3 | 4 | 0x1907 | 0x1908) => 0x190A,
            (None, GL_ALPHA) if matches!(internal, 4 | 0x1908) => 0x1906,
            _ => internal,
        };
        self.tex.pending_class = class_of(asked);
        match legacy_internal(asked) {
            Some(l) => {
                self.tex.pending_swizzle = Some(l.swizzle);
                (l.internal, tex_data_format(format))
            }
            None => {
                self.tex.pending_swizzle = None;
                let internal = match internal {
                    3 => 0x8051, // RGB8
                    4 => 0x8058, // RGBA8
                    i => i,
                };
                (internal, tex_data_format(format))
            }
        }
    }

    /// After a TexImage call: swizzle, base-format class, automatic mipmaps.
    pub(super) fn after_image(&mut self, target: GLenum, level: GLint) {
        let Some(pt) = param_target(target) else {
            return;
        };
        // SAFETY: a context is current (called from a GL entry point of the compatibility context);
        // swizzles are 4 integers.
        unsafe {
            if let Some(sw) = self.tex.pending_swizzle.take() {
                glTexParameteriv(pt, GL_TEXTURE_SWIZZLE_RGBA, sw.as_ptr());
                self.tex.swizzled = true;
            } else if level == 0 && self.tex.swizzled {
                // A texture name may be reused with a non-legacy format.
                glTexParameteriv(pt, GL_TEXTURE_SWIZZLE_RGBA, IDENTITY_SWIZZLE.as_ptr());
            }
        }
        if level == 0 {
            if pt == 0x0DE1 {
                self.ff_texture_class(self.tex.pending_class);
            }
            self.auto_mipmap(pt);
        }
    }

    /// After TexSubImage: automatic mipmaps for level 0.
    pub(super) fn after_sub_image(&mut self, target: GLenum, level: GLint) {
        if level == 0
            && let Some(pt) = param_target(target)
        {
            self.auto_mipmap(pt);
        }
    }

    fn bound(&self, pt: GLenum) -> GLuint {
        let mut id = 0;
        if let Some(q) = binding_query(pt) {
            // SAFETY: a context is current.
            unsafe { glGetIntegerv(q, &mut id) };
        }
        id as GLuint
    }

    fn auto_mipmap(&mut self, pt: GLenum) {
        if self.tex.automip.is_empty() {
            return;
        }
        if self.tex.automip.contains(&self.bound(pt)) {
            // SAFETY: a context is current; the texture has level 0.
            unsafe { glGenerateMipmap(pt) };
        }
    }

    /// glTexParameter in a compatibility context: (handled, the value to pass on).
    pub(super) fn tex_parameter(
        &mut self,
        target: GLenum,
        pname: GLenum,
        v: GLint,
    ) -> Option<GLint> {
        match pname {
            0x2802 | 0x2803 | 0x8072 if v == GL_CLAMP => Some(GL_CLAMP_TO_EDGE), // WRAP_S/T/R
            GL_GENERATE_MIPMAP => {
                let id = self.bound(target);
                if v != 0 {
                    self.tex.automip.insert(id);
                } else {
                    self.tex.automip.remove(&id);
                }
                None
            }
            0x8066 | 0x884B => None, // TEXTURE_PRIORITY, DEPTH_TEXTURE_MODE
            _ => Some(v),
        }
    }

    pub(super) fn deleted_textures(&mut self, n: GLsizei, ids: *const GLuint) {
        if ids.is_null() || n <= 0 {
            return;
        }
        // SAFETY: the app passes n names.
        let ids = unsafe { std::slice::from_raw_parts(ids, n as usize) };
        for id in ids {
            self.tex.automip.remove(id);
        }
        self.ff_forget_textures(ids);
    }
}

/// Per-context texture bookkeeping.
#[derive(Default)]
pub(super) struct Tex {
    pending_swizzle: Option<[GLint; 4]>,
    pending_class: u8,
    swizzled: bool,
    automip: std::collections::HashSet<GLuint>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_formats_map_to_core_storage() {
        assert_eq!(legacy_internal(0x1909).unwrap().internal, 0x8229);
        assert_eq!(legacy_internal(2).unwrap().internal, 0x822B);
        assert_eq!(legacy_internal(0x803C).unwrap().swizzle, [0, 0, 0, SW_R]);
        assert!(legacy_internal(0x8058).is_none());
        assert_eq!(class_of(0x1906), CLASS_ALPHA);
        assert_eq!(class_of(0x1907), CLASS_NO_ALPHA);
        assert_eq!(class_of(0x8058), CLASS_RGBA);
        assert_eq!(class_of(0x804B), CLASS_INTENSITY);
        assert_eq!(tex_data_format(GL_LUMINANCE_ALPHA), GL_RG);
    }
}
