//! Blit encoder: GPU-timeline copies between buffers and textures, and mip generation.
//! They run in command buffer order with the render passes around them (Metal tracks the
//! hazards), which is how CPU data reaches resources the GPU may still be using: stage it
//! in a fresh buffer and copy on the GPU, instead of waiting for the GPU to finish.
//!
//! Every range, box, level and slice is checked here before Metal sees it (Metal raises
//! an exception rather than failing on bad blits).

use crate::{Buffer, CommandBuffer, Id, PixelFormat, Pool, Sel, TexBox, Texture, release, retain};

/// MTLOrigin / MTLSize (3 NSUIntegers each, passed by value: 24 bytes, which both arm64
/// and x86_64 pass in memory / registers as the C ABI says; only struct *returns* need
/// objc_msgSend_stret on x86_64, and nothing here returns one).
#[repr(C)]
#[derive(Clone, Copy)]
struct Size3([usize; 3]);

impl Size3 {
    fn of((a, b, c): (u32, u32, u32)) -> Size3 {
        Size3([a as usize, b as usize, c as usize])
    }
}

/// Records copies. Owned by its [`CommandBuffer`], which ends it.
pub struct BlitEncoder(pub(crate) Id, pub(crate) Option<Box<crate::untracked::Enc>>);

impl Drop for BlitEncoder {
    fn drop(&mut self) {
        if let Some(mut u) = self.1.take() {
            u.finish(self.0);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: every encoder is ended exactly once, then our reference released.
        unsafe { f(self.0, sel!("endEncoding")) };
        release(self.0);
    }
}

fn range(len: usize, offset: usize, n: usize, what: &str) -> Result<(), String> {
    match offset.checked_add(n) {
        Some(end) if end <= len => Ok(()),
        _ => Err(format!("{what} range {offset}+{n} outside {len} bytes")),
    }
}

/// Which part of a depth + stencil texture a buffer copy moves (MTLBlitOption): Metal
/// copies the two aspects of `Depth32Float_Stencil8` separately, depth as 4-byte floats
/// and stencil as bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aspect {
    Depth,
    Stencil,
}

/// MTLBlitOption and bytes per pixel of a buffer copy of `t` (`aspect` only for depth +
/// stencil formats, where it is required).
fn copy_kind(t: &Texture, aspect: Option<Aspect>) -> Result<(usize, usize), String> {
    match (t.format().has_stencil(), aspect) {
        (false, None) => Ok((0, t.format().bytes_per_pixel())),
        // MTLBlitOptionDepthFromDepthStencil = 1, StencilFromDepthStencil = 2
        (true, Some(Aspect::Depth)) => Ok((1, 4)),
        (true, Some(Aspect::Stencil)) => Ok((2, 1)),
        (true, None) => Err("buffer copies of depth/stencil textures need an aspect".into()),
        (false, Some(_)) => Err(format!("aspect copy of {:?}", t.format())),
    }
}

/// Bytes box `b`'s image occupies in a buffer with the given pitches, and the blit
/// options. Depth formats without stencil copy as their depth values; depth + stencil
/// formats one aspect at a time. Multisampled textures cannot be copied to or from
/// buffers.
fn image_bytes(
    t: &Texture,
    aspect: Option<Aspect>,
    b: TexBox,
    bytes_per_row: usize,
    bytes_per_image: usize,
) -> Result<(usize, usize), String> {
    let (options, bpp) = copy_kind(t, aspect)?;
    if t.samples() > 1 {
        return Err("buffer copies of multisampled textures".into());
    }
    let n = crate::texture::image_len_blocks(
        bpp,
        t.format().block_dim(),
        b.1,
        bytes_per_row,
        bytes_per_image,
    )?;
    Ok((n, options))
}

/// `(x, y, w, h)` as a one-deep box.
fn flat((x, y, w, h): (u32, u32, u32, u32)) -> TexBox {
    ((x, y, 0), (w, h, 1))
}

impl CommandBuffer {
    /// The blit encoder, opening one (and ending a render pass) if needed.
    pub fn blit(&mut self) -> &mut BlitEncoder {
        assert!(!self.committed, "encoding into a committed command buffer");
        if self.blit.is_none() {
            self.end_encoding();
            let ut = self.ut_open(crate::untracked::Kind::Blit);
            let sampled = crate::counters::slots(self, crate::counters::Kind::Blit, None);
            let _pool = Pool::new();
            let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
            let with = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
            // SAFETY: -[MTLCommandBuffer blitCommandEncoder] (or ...WithDescriptor: with a blit
            // pass descriptor sampling into free slots) with no encoder open returns an
            // autoreleased encoder, retained before `_pool` drains.
            let e = unsafe {
                match sampled {
                    Some((buf, first, _)) => with(
                        self.raw,
                        sel!("blitCommandEncoderWithDescriptor:"),
                        crate::counters::encoder_pass(crate::counters::Kind::Blit, buf, first),
                    ),
                    None => f(self.raw, sel!("blitCommandEncoder")),
                }
            };
            assert!(!e.is_null(), "blitCommandEncoder returned nil");
            vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
            if crate::labels_on() {
                crate::set_label(e, "B");
            }
            self.blit = Some(BlitEncoder(retain(e), ut));
        }
        self.blit.as_mut().expect("just opened")
    }
}

/// NSRange, passed by value (two NSUIntegers).
#[repr(C)]
#[derive(Clone, Copy)]
struct NsRange {
    location: usize,
    length: usize,
}

impl BlitEncoder {
    /// G1: a command reading `src` and writing `dst`: waits for their producers (and for
    /// an earlier command of this encoder it conflicts with, by splitting the encoder).
    fn order(&mut self, src: &[Id], dst: &[Id]) {
        if self.1.as_ref().is_some_and(|u| u.blit_conflict(src, dst)) {
            self.split();
        }
        if let Some(u) = self.1.as_mut() {
            u.blit_access(src, dst);
            u.flush(self.0);
        }
    }

    /// Ends this blit encoder (its fence update) and continues in a new one of the same
    /// command buffer, whose accesses then wait on it.
    fn split(&mut self) {
        let Some(mut u) = self.1.take() else { return };
        u.finish(self.0);
        let end = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: the live encoder is ended exactly once, then our reference released.
        unsafe { end(self.0, sel!("endEncoding")) };
        release(self.0);
        let (eng, serial, cb) = u.parts();
        drop(u);
        let next = eng.open(serial, cb, crate::untracked::Kind::Blit);
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: the owning command buffer is live and has no encoder open now; the
        // autoreleased encoder is retained before `_pool` drains.
        let e = unsafe { f(cb, sel!("blitCommandEncoder")) };
        assert!(!e.is_null(), "blitCommandEncoder returned nil");
        vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
        self.0 = retain(e);
        self.1 = Some(next);
    }

    /// `VMMATE_GPU_LABELS=1`: appends what was encoded (`what`, bytes) to the encoder's
    /// label, so GPU traces tell fills from copies and show their sizes.
    fn note(&self, what: &str, len: usize) {
        if !crate::labels_on() {
            return;
        }
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: -[MTLCommandEncoder label] on a live encoder (autoreleased or nil).
        let cur = unsafe { crate::ns_str(get(self.0, sel!("label"))) };
        if cur.len() < 200 {
            crate::set_label(self.0, &format!("{cur} {what}{}K", len.div_ceil(1024)));
        }
    }

    /// Sets bytes [offset, offset + len) of `dst` to `value` (`fillBuffer:range:value:`).
    pub fn fill_buffer(
        &mut self,
        dst: &Buffer,
        offset: usize,
        len: usize,
        value: u8,
    ) -> Result<(), String> {
        range(dst.len(), offset, len, "fill")?;
        if len == 0 {
            return Ok(());
        }
        self.note("fill", len);
        self.order(&[], &[dst.raw()]);
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, NsRange, u8));
        // SAFETY: live encoder and buffer; the range is checked above.
        unsafe {
            f(
                self.0,
                sel!("fillBuffer:range:value:"),
                dst.raw(),
                NsRange {
                    location: offset,
                    length: len,
                },
                value,
            )
        };
        Ok(())
    }

    /// Copy `len` bytes from `src` at `src_offset` to `dst` at `dst_offset`.
    pub fn copy_buffer(
        &mut self,
        src: &Buffer,
        src_offset: usize,
        dst: &Buffer,
        dst_offset: usize,
        len: usize,
    ) -> Result<(), String> {
        range(src.len(), src_offset, len, "source")?;
        range(dst.len(), dst_offset, len, "destination")?;
        if len == 0 {
            return Ok(());
        }
        self.note("copy", len);
        self.order(&[src.raw()], &[dst.raw()]);
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, Id, usize, usize));
        // SAFETY: live encoder and buffers; ranges checked above.
        unsafe {
            f(
                self.0,
                sel!("copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:"),
                src.raw(),
                src_offset,
                dst.raw(),
                dst_offset,
                len,
            )
        };
        Ok(())
    }

    /// Copy an image (rows `bytes_per_row` apart) from `src` at `offset` into rectangle
    /// (x, y, w, h) of `dst`'s `level`/`slice`.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's buffer-to-texture copy parameters"
    )]
    pub fn copy_buffer_to_texture(
        &mut self,
        src: &Buffer,
        offset: usize,
        bytes_per_row: usize,
        dst: &Texture,
        level: u32,
        slice: u32,
        rect: (u32, u32, u32, u32),
    ) -> Result<(), String> {
        dst.wake();
        let pitches = (bytes_per_row, 0);
        self.copy_buffer_to_box(src, offset, pitches, dst, level, slice, flat(rect))
    }

    /// Copy an image (rows `bytes_per_row` apart, 3D images `bytes_per_image` apart) from
    /// `src` at `offset` into box `b` of `dst`'s `level`/`slice`.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's buffer-to-texture copy parameters"
    )]
    pub fn copy_buffer_to_box(
        &mut self,
        src: &Buffer,
        offset: usize,
        pitches: (usize, usize),
        dst: &Texture,
        level: u32,
        slice: u32,
        b: TexBox,
    ) -> Result<(), String> {
        dst.wake();
        self.buffer_to_box(src, offset, pitches, dst, None, (level, slice), b)
    }

    /// [`BlitEncoder::copy_buffer_to_box`] into one aspect of a depth + stencil texture:
    /// 4-byte floats for depth, bytes for stencil.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's buffer-to-texture copy parameters"
    )]
    pub fn copy_buffer_to_aspect(
        &mut self,
        src: &Buffer,
        offset: usize,
        pitches: (usize, usize),
        dst: &Texture,
        aspect: Aspect,
        sub: (u32, u32),
        b: TexBox,
    ) -> Result<(), String> {
        dst.wake();
        self.buffer_to_box(src, offset, pitches, dst, Some(aspect), sub, b)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's buffer-to-texture copy parameters"
    )]
    fn buffer_to_box(
        &mut self,
        src: &Buffer,
        offset: usize,
        (bytes_per_row, bytes_per_image): (usize, usize),
        dst: &Texture,
        aspect: Option<Aspect>,
        (level, slice): (u32, u32),
        b: TexBox,
    ) -> Result<(), String> {
        dst.check_box(level, slice, b)?;
        let (need, options) = image_bytes(dst, aspect, b, bytes_per_row, bytes_per_image)?;
        range(src.len(), offset, need, "source")?;
        self.order(&[src.raw()], &[dst.raw()]);
        // Metal wants an image pitch of at least the rows' pitches, also for one slice; a
        // padded row pitch (D3D12 footprints: 256-byte rows) can make that run past the
        // buffer's end, where the last row has no padding: that row is copied on its own
        // with its tight pitch.
        let dim = dst.format().block_dim();
        let rows = b.1.1.div_ceil(dim) as usize;
        if b.1.2 == 1 && offset + bytes_per_row * rows > src.len() {
            let (_, bpp) = copy_kind(dst, aspect)?;
            let tight = b.1.0.div_ceil(dim) as usize * bpp;
            let ((x, y, z), (w, h, _)) = b;
            let head = (rows - 1) as u32 * dim;
            if head > 0 {
                self.buffer_to_box(
                    src,
                    offset,
                    (bytes_per_row, bytes_per_row * (rows - 1)),
                    dst,
                    aspect,
                    (level, slice),
                    ((x, y, z), (w, head, 1)),
                )?;
            }
            return self.buffer_to_box(
                src,
                offset + bytes_per_row * (rows - 1),
                (tight, tight),
                dst,
                aspect,
                (level, slice),
                ((x, y + head, z), (w, h - head, 1)),
            );
        }
        let image = if b.1.2 > 1 {
            bytes_per_image
        } else {
            bytes_per_row * rows
        };
        type F = unsafe extern "C" fn(
            Id,
            Sel,
            Id,
            usize,
            usize,
            usize,
            Size3,
            Id,
            usize,
            usize,
            Size3,
            usize,
        );
        let f = msg!(F);
        // SAFETY: live encoder, buffer and texture; box, level, slice, source size and the
        // aspect option (only for depth + stencil formats) checked above.
        unsafe {
            f(
                self.0,
                sel!(
                    "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:options:"
                ),
                src.raw(),
                offset,
                bytes_per_row,
                image,
                Size3::of(b.1),
                dst.raw(),
                slice as usize,
                level as usize,
                Size3::of(b.0),
                options,
            )
        };
        Ok(())
    }

    /// Copy rectangle (x, y, w, h) of `src`'s `level`/`slice` into `dst` at `offset`
    /// (rows `bytes_per_row` apart).
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's texture-to-buffer copy parameters"
    )]
    pub fn copy_texture_to_buffer(
        &mut self,
        src: &Texture,
        level: u32,
        slice: u32,
        rect: (u32, u32, u32, u32),
        dst: &Buffer,
        offset: usize,
        bytes_per_row: usize,
    ) -> Result<(), String> {
        src.wake();
        let pitches = (bytes_per_row, 0);
        self.copy_box_to_buffer(src, level, slice, flat(rect), dst, offset, pitches)
    }

    /// Copy box `b` of `src`'s `level`/`slice` into `dst` at `offset` (rows
    /// `bytes_per_row` apart, 3D images `bytes_per_image` apart).
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's texture-to-buffer copy parameters"
    )]
    pub fn copy_box_to_buffer(
        &mut self,
        src: &Texture,
        level: u32,
        slice: u32,
        b: TexBox,
        dst: &Buffer,
        offset: usize,
        pitches: (usize, usize),
    ) -> Result<(), String> {
        src.wake();
        self.box_to_buffer(src, None, (level, slice), b, dst, offset, pitches)
    }

    /// [`BlitEncoder::copy_box_to_buffer`] of one aspect of a depth + stencil texture:
    /// 4-byte floats for depth, bytes for stencil.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's texture-to-buffer copy parameters"
    )]
    pub fn copy_aspect_to_buffer(
        &mut self,
        src: &Texture,
        aspect: Aspect,
        sub: (u32, u32),
        b: TexBox,
        dst: &Buffer,
        offset: usize,
        pitches: (usize, usize),
    ) -> Result<(), String> {
        src.wake();
        self.box_to_buffer(src, Some(aspect), sub, b, dst, offset, pitches)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the Metal blit encoder's texture-to-buffer copy parameters"
    )]
    fn box_to_buffer(
        &mut self,
        src: &Texture,
        aspect: Option<Aspect>,
        (level, slice): (u32, u32),
        b: TexBox,
        dst: &Buffer,
        offset: usize,
        (bytes_per_row, bytes_per_image): (usize, usize),
    ) -> Result<(), String> {
        src.check_box(level, slice, b)?;
        let (need, options) = image_bytes(src, aspect, b, bytes_per_row, bytes_per_image)?;
        range(dst.len(), offset, need, "destination")?;
        self.order(&[src.raw()], &[dst.raw()]);
        // as `buffer_to_box`: the image pitch covers the rows; a last row ending the
        // buffer goes on its own with its tight pitch
        let dim = src.format().block_dim();
        let rows = b.1.1.div_ceil(dim) as usize;
        if b.1.2 == 1 && offset + bytes_per_row * rows > dst.len() {
            let (_, bpp) = copy_kind(src, aspect)?;
            let tight = b.1.0.div_ceil(dim) as usize * bpp;
            let ((x, y, z), (w, h, _)) = b;
            let head = (rows - 1) as u32 * dim;
            if head > 0 {
                self.box_to_buffer(
                    src,
                    aspect,
                    (level, slice),
                    ((x, y, z), (w, head, 1)),
                    dst,
                    offset,
                    (bytes_per_row, bytes_per_row * (rows - 1)),
                )?;
            }
            return self.box_to_buffer(
                src,
                aspect,
                (level, slice),
                ((x, y + head, z), (w, h - head, 1)),
                dst,
                offset + bytes_per_row * (rows - 1),
                (tight, tight),
            );
        }
        let image = if b.1.2 > 1 {
            bytes_per_image
        } else {
            bytes_per_row * rows
        };
        type F = unsafe extern "C" fn(
            Id,
            Sel,
            Id,
            usize,
            usize,
            Size3,
            Size3,
            Id,
            usize,
            usize,
            usize,
            usize,
        );
        let f = msg!(F);
        // SAFETY: live encoder, texture and buffer; box, level, slice, destination size
        // and the aspect option (only for depth + stencil formats) checked above.
        unsafe {
            f(
                self.0,
                sel!(
                    "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:options:"
                ),
                src.raw(),
                slice as usize,
                level as usize,
                Size3::of(b.0),
                Size3::of(b.1),
                dst.raw(),
                offset,
                bytes_per_row,
                image,
                options,
            )
        };
        Ok(())
    }

    /// Copy box `b` of `src`'s `src_level`/`src_slice` to `dst_origin` of `dst`'s
    /// `dst_level`/`dst_slice`. Both textures must have the same pixel format and sample
    /// count (callers reinterpret other same-size formats through a buffer).
    pub fn copy_texture(
        &mut self,
        src: &Texture,
        (src_level, src_slice): (u32, u32),
        b: TexBox,
        dst: &Texture,
        (dst_level, dst_slice): (u32, u32),
        dst_origin: (u32, u32, u32),
    ) -> Result<(), String> {
        src.wake();
        dst.wake();
        if src.format() != dst.format() || src.samples() != dst.samples() {
            return Err(format!(
                "texture copy {:?} x{} -> {:?} x{}",
                src.format(),
                src.samples(),
                dst.format(),
                dst.samples()
            ));
        }
        src.check_box(src_level, src_slice, b)?;
        dst.check_box(dst_level, dst_slice, (dst_origin, b.1))?;
        // labels only; widened: a 3D box's texel count can pass u32
        let texels = u64::from(b.1.0) * u64::from(b.1.1) * u64::from(b.1.2);
        let bytes =
            texels * src.format().bytes_per_pixel() as u64 * u64::from(src.samples().max(1));
        self.note("tex", usize::try_from(bytes).unwrap_or(usize::MAX));
        self.order(&[src.raw()], &[dst.raw()]);
        let f = msg!(
            unsafe extern "C" fn(Id, Sel, Id, usize, usize, Size3, Size3, Id, usize, usize, Size3)
        );
        // SAFETY: live encoder and textures; boxes, levels and slices checked above,
        // formats and sample counts equal.
        unsafe {
            f(
                self.0,
                sel!(
                    "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:"
                ),
                src.raw(),
                src_slice as usize,
                src_level as usize,
                Size3::of(b.0),
                Size3::of(b.1),
                dst.raw(),
                dst_slice as usize,
                dst_level as usize,
                Size3::of(dst_origin),
            )
        };
        Ok(())
    }

    /// Fill every level below the first of `t` (a texture or a view of a level range)
    /// from the level above it. Needs a filterable, color-renderable format.
    pub fn generate_mipmaps(&mut self, t: &Texture) -> Result<(), String> {
        t.wake();
        let f = t.format();
        // 32-bit float filtering is optional in Metal: not relied on.
        let float32 = matches!(
            f,
            PixelFormat::R32Float | PixelFormat::Rg32Float | PixelFormat::Rgba32Float
        );
        if f.is_depth() || f.is_integer() || float32 || t.samples() > 1 {
            return Err(format!("mip generation for {f:?} x{}", t.samples()));
        }
        if t.levels() < 2 {
            return Ok(());
        }
        self.order(&[t.raw()], &[t.raw()]);
        let g = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: live encoder and texture with a mip chain in a filterable,
        // renderable format (checked above).
        unsafe { g(self.0, sel!("generateMipmapsForTexture:"), t.raw()) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ColorTarget, Device, Load, PixelFormat, Pool, RenderPass, StorageMode, TextureDesc,
        TextureType, TextureUsage,
    };

    #[test]
    fn blits_round_trip_buffers_and_textures_in_order() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let src: Vec<u8> = (0..64u8).collect();
        let a = dev.new_buffer_with_bytes(&src).unwrap();
        let b = dev.new_buffer(64).unwrap();
        let tex = dev
            .new_texture(&TextureDesc {
                ty: TextureType::D2Array,
                format: PixelFormat::Rgba8Unorm,
                width: 4,
                height: 4,
                depth: 1,
                levels: 2,
                slices: 2,
                samples: 1,
                usage: TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
                storage: StorageMode::Private, // only the GPU can fill it
                cpu_optimized: false,
            })
            .unwrap();
        let back = dev.new_buffer(64).unwrap();
        let mut cb = queue.command_buffer();
        // a render pass clearing level 0 / slice 0 of a view, then blits: the blit
        // encoder ends the pass, everything runs in order
        let view = tex
            .view(PixelFormat::Rgba8Unorm, TextureType::D2, 0..1, 0..1)
            .unwrap();
        cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &view,
            load: Load::Clear([1.0, 0.0, 0.0, 1.0]),
            layers: crate::Layers::SINGLE,
        })]));
        cb.blit();
        assert!(!cb.in_render_pass());
        let e2 = cb.blit();
        e2.copy_buffer(&a, 8, &b, 16, 32).unwrap();
        // 2x2 image (rows 8 bytes apart) into level 1, slice 1
        e2.copy_buffer_to_texture(&a, 0, 8, &tex, 1, 1, (0, 0, 2, 2))
            .unwrap();
        e2.copy_texture_to_buffer(&tex, 1, 1, (0, 0, 2, 2), &back, 0, 8)
            .unwrap();
        e2.copy_texture_to_buffer(&tex, 0, 0, (3, 3, 1, 1), &back, 32, 4)
            .unwrap();
        // refused before reaching Metal
        assert!(e2.copy_buffer(&a, 60, &b, 0, 8).is_err());
        assert!(
            e2.copy_buffer_to_texture(&a, 0, 8, &tex, 2, 0, (0, 0, 1, 1))
                .is_err()
        );
        assert!(
            e2.copy_buffer_to_texture(&a, 0, 8, &tex, 1, 0, (1, 1, 2, 2))
                .is_err()
        );
        assert!(
            e2.copy_buffer_to_texture(&a, 40, 8, &tex, 0, 0, (0, 0, 4, 4))
                .is_err()
        );
        cb.commit();
        cb.wait().unwrap();

        let mut out = [0u8; 64];
        b.read(0, &mut out).unwrap();
        assert_eq!(&out[16..48], &src[8..40]);
        assert_eq!(out[..16], [0; 16]);
        back.read(0, &mut out).unwrap();
        assert_eq!(&out[..16], &src[..16], "level 1 / slice 1 round trip");
        assert_eq!(
            &out[32..36],
            &[255, 0, 0, 255],
            "the clear ran before the copy"
        );
    }

    /// Depth + stencil textures move through buffers one aspect at a time (depth as
    /// floats, stencil as bytes), copy texture-to-texture whole, and refuse plain buffer
    /// copies; the aspects of a render-pass clear read back exactly.
    /// Rows 256 bytes apart (D3D12 footprints) for a 4x4 RGBA box whose last row ends the
    /// buffer: Metal's image pitch would run past it, so the last row goes on its own.
    #[test]
    fn padded_rows_ending_the_buffer_copy_into_a_box() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let mut src = vec![0u8; 256 * 3 + 16];
        for y in 0..4 {
            for i in 0..16 {
                src[y * 256 + i] = (y * 16 + i) as u8 + 1;
            }
        }
        let a = dev.new_buffer_with_bytes(&src).unwrap();
        let tex = dev
            .new_texture(&TextureDesc {
                ty: TextureType::D2,
                format: PixelFormat::Rgba8Unorm,
                width: 8,
                height: 8,
                depth: 1,
                levels: 1,
                slices: 1,
                samples: 1,
                usage: TextureUsage::SHADER_READ,
                storage: StorageMode::Shared,
                cpu_optimized: false,
            })
            .unwrap();
        let back = dev.new_buffer(64).unwrap();
        let pad = dev.new_buffer(256 * 3 + 16).unwrap();
        let mut cb = queue.command_buffer();
        let e = cb.blit();
        e.copy_buffer_to_box(&a, 0, (256, 0), &tex, 0, 0, ((2, 3, 0), (4, 4, 1)))
            .unwrap();
        // and back into padded rows ending that buffer
        e.copy_box_to_buffer(&tex, 0, 0, ((2, 3, 0), (4, 4, 1)), &pad, 0, (256, 0))
            .unwrap();
        e.copy_texture_to_buffer(&tex, 0, 0, (2, 3, 4, 4), &back, 0, 16)
            .unwrap();
        cb.commit();
        cb.wait().unwrap();
        let mut out = [0u8; 64];
        back.read(0, &mut out).unwrap();
        for y in 0..4 {
            assert_eq!(
                &out[y * 16..y * 16 + 16],
                &src[y * 256..y * 256 + 16],
                "row {y}"
            );
        }
        let mut padded = vec![0u8; 256 * 3 + 16];
        pad.read(0, &mut padded).unwrap();
        for y in 0..4 {
            let r = &padded[y * 256..y * 256 + 16];
            assert_eq!(r, &src[y * 256..y * 256 + 16], "padded row {y}");
        }
    }

    #[test]
    fn depth_stencil_aspects_round_trip_through_buffers() {
        vmmate_gpulock::gpu_test_guard!();
        use crate::{Aspect, DepthTarget};
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let ds = |slices| {
            dev.new_texture(&TextureDesc {
                ty: if slices == 1 {
                    TextureType::D2
                } else {
                    TextureType::D2Array
                },
                format: PixelFormat::Depth32FloatStencil8,
                width: 3,
                height: 2,
                depth: 1,
                levels: 1,
                slices,
                samples: 1,
                usage: TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
                storage: StorageMode::Private,
                cpu_optimized: false,
            })
            .unwrap()
        };
        let (a, b, c) = (ds(1), ds(2), ds(1));
        let depths: Vec<u8> = (0..6)
            .flat_map(|i| (i as f32 / 8.0).to_le_bytes())
            .collect();
        let stencils: Vec<u8> = (10..16).collect();
        let (dbuf, sbuf) = (
            dev.new_buffer_with_bytes(&depths).unwrap(),
            dev.new_buffer_with_bytes(&stencils).unwrap(),
        );
        let (dback, sback) = (dev.new_buffer(24).unwrap(), dev.new_buffer(6).unwrap());
        let (cd, cs) = (dev.new_buffer(24).unwrap(), dev.new_buffer(6).unwrap());
        let whole = ((0, 0, 0), (3, 2, 1));
        let mut cb = queue.command_buffer();
        cb.render_pass(&RenderPass {
            colors: &[],
            depth: Some(DepthTarget {
                texture: &c,
                depth: Load::Clear(0.75),
                stencil: Load::Clear(0x5a),
                layers: crate::Layers::SINGLE,
            }),
            empty_size: None,
        });
        let e = cb.blit();
        e.copy_buffer_to_aspect(&dbuf, 0, (12, 0), &a, Aspect::Depth, (0, 0), whole)
            .unwrap();
        e.copy_buffer_to_aspect(&sbuf, 0, (3, 0), &a, Aspect::Stencil, (0, 0), whole)
            .unwrap();
        e.copy_texture(&a, (0, 0), whole, &b, (0, 1), (0, 0, 0))
            .unwrap();
        e.copy_aspect_to_buffer(&b, Aspect::Depth, (0, 1), whole, &dback, 0, (12, 0))
            .unwrap();
        e.copy_aspect_to_buffer(&b, Aspect::Stencil, (0, 1), whole, &sback, 0, (3, 0))
            .unwrap();
        e.copy_aspect_to_buffer(&c, Aspect::Depth, (0, 0), whole, &cd, 0, (12, 0))
            .unwrap();
        e.copy_aspect_to_buffer(&c, Aspect::Stencil, (0, 0), whole, &cs, 0, (3, 0))
            .unwrap();
        assert!(
            e.copy_box_to_buffer(&a, 0, 0, whole, &dback, 0, (12, 0))
                .is_err(),
            "no aspect"
        );
        assert!(
            e.copy_aspect_to_buffer(&a, Aspect::Stencil, (0, 0), whole, &sback, 0, (2, 0))
                .is_err(),
            "stencil rows are 3 bytes"
        );
        cb.commit();
        cb.wait().unwrap();
        let read = |b: &crate::Buffer, n: usize| {
            let mut v = vec![0u8; n];
            b.read(0, &mut v).unwrap();
            v
        };
        assert_eq!(read(&dback, 24), depths);
        assert_eq!(read(&sback, 6), stencils);
        assert_eq!(read(&cd, 24), 0.75f32.to_le_bytes().repeat(6));
        assert_eq!(read(&cs, 6), vec![0x5a; 6]);
    }

    fn desc(ty: TextureType, (w, h, d): (u32, u32, u32), levels: u32) -> TextureDesc {
        TextureDesc {
            ty,
            format: PixelFormat::Rgba8Unorm,
            width: w,
            height: h,
            depth: d,
            levels,
            slices: 1,
            samples: 1,
            usage: TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
            storage: StorageMode::Shared,
            cpu_optimized: false,
        }
    }

    /// 3D textures: padded-pitch uploads, box reads, texture-to-texture and
    /// texture-to-buffer copies of a sub-box, all exact.
    #[test]
    fn three_d_boxes_round_trip_through_uploads_and_blits() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let t = dev
            .new_texture(&desc(TextureType::D3, (4, 2, 3), 1))
            .unwrap();
        assert_eq!((t.depth(), t.level_extent(0)), (3, (4, 2, 3)));
        // rows 20 bytes apart (4 pad), images 48 apart (8 pad); texel (x, y, z) =
        // [x, y, z, 9]
        let mut src = vec![0xeeu8; 48 * 3];
        for z in 0..3 {
            for y in 0..2 {
                for x in 0..4 {
                    let i = z * 48 + y * 20 + x * 4;
                    src[i..i + 4].copy_from_slice(&[x as u8, y as u8, z as u8, 9]);
                }
            }
        }
        t.upload_box(0, 0, ((0, 0, 0), (4, 2, 3)), &src, 20, 48)
            .unwrap();
        assert!(
            t.upload_box(0, 0, ((0, 0, 0), (4, 2, 3)), &src, 20, 32)
                .is_err(),
            "image pitch below 2 rows"
        );
        assert!(
            t.upload_box(0, 0, ((0, 0, 1), (4, 2, 3)), &src, 20, 48)
                .is_err(),
            "z overflow"
        );
        let texel = |x: u8, y: u8, z: u8| [x, y, z, 9];
        let mut out = vec![0u8; 2 * 2 * 4 * 2];
        t.read_box(0, 0, ((1, 0, 1), (2, 2, 2)), &mut out, 8, 16)
            .unwrap();
        let want: Vec<u8> = [(1, 0, 1), (2, 0, 1), (1, 1, 1), (2, 1, 1)]
            .iter()
            .chain(&[(1, 0, 2), (2, 0, 2), (1, 1, 2), (2, 1, 2)])
            .flat_map(|&(x, y, z)| texel(x, y, z))
            .collect();
        assert_eq!(out, want);

        let t2 = dev
            .new_texture(&TextureDesc {
                storage: StorageMode::Private,
                ..desc(TextureType::D3, (4, 2, 3), 1)
            })
            .unwrap();
        let back = dev.new_buffer(64).unwrap();
        let mut cb = queue.command_buffer();
        let e = cb.blit();
        // the 2x2x2 box at (1, 0, 1) lands at (0, 0, 0) of t2, then back to a buffer
        e.copy_texture(&t, (0, 0), ((1, 0, 1), (2, 2, 2)), &t2, (0, 0), (0, 0, 0))
            .unwrap();
        e.copy_box_to_buffer(&t2, 0, 0, ((0, 0, 0), (2, 2, 2)), &back, 0, (8, 16))
            .unwrap();
        assert!(
            e.copy_texture(&t, (0, 0), ((3, 0, 0), (2, 1, 1)), &t2, (0, 0), (0, 0, 0))
                .is_err(),
            "source box overflow"
        );
        cb.commit();
        cb.wait().unwrap();
        let mut got = [0u8; 32];
        back.read(0, &mut got).unwrap();
        assert_eq!(&got[..], &want[..]);
    }

    /// Mip generation fills the chain from level 0; a view of levels 1.. only fills
    /// below level 1. Resolve averages samples into a level/slice of an array.
    #[test]
    fn generated_mips_and_multisample_resolves_are_exact() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let t = dev
            .new_texture(&desc(TextureType::D2, (4, 4, 1), 3))
            .unwrap();
        t.upload_to(0, 0, (0, 0, 4, 4), &[200u8; 64], 16).unwrap();
        t.upload_to(1, 0, (0, 0, 2, 2), &[0u8; 16], 8).unwrap();
        t.upload_to(2, 0, (0, 0, 1, 1), &[0u8; 4], 4).unwrap();
        let mut cb = queue.command_buffer();
        cb.blit().generate_mipmaps(&t).unwrap();
        cb.commit();
        cb.wait().unwrap();
        assert_eq!(t.read_level(1, 0).unwrap(), vec![200u8; 16]);
        assert_eq!(t.read_level(2, 0).unwrap(), vec![200u8; 4]);

        // a view starting at level 1: level 0 untouched, level 2 from level 1
        t.upload_to(1, 0, (0, 0, 2, 2), &[60u8; 16], 8).unwrap();
        let v = t
            .view(PixelFormat::Rgba8Unorm, TextureType::D2, 1..3, 0..1)
            .unwrap();
        let mut cb = queue.command_buffer();
        cb.blit().generate_mipmaps(&v).unwrap();
        cb.commit();
        cb.wait().unwrap();
        assert_eq!(t.read_level(2, 0).unwrap(), vec![60u8; 4]);
        assert_eq!(t.read_level(0, 0).unwrap(), vec![200u8; 64]);

        let ms = dev
            .new_texture(&TextureDesc {
                ty: TextureType::D2Multisample,
                samples: 4,
                storage: StorageMode::Private,
                ..desc(TextureType::D2, (2, 2, 1), 1)
            })
            .unwrap();
        assert!(
            dev.new_texture(&TextureDesc {
                ty: TextureType::D2Multisample,
                samples: 4,
                ..desc(TextureType::D2, (2, 2, 1), 1)
            })
            .is_err(),
            "shared multisampled texture"
        );
        let array = dev
            .new_texture(&TextureDesc {
                ty: TextureType::D2Array,
                slices: 2,
                ..desc(TextureType::D2, (4, 4, 1), 2)
            })
            .unwrap();
        let mut cb = queue.command_buffer();
        cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &ms,
            load: Load::Clear([0.0, 1.0, 0.0, 1.0]),
            layers: crate::Layers::SINGLE,
        })]));
        cb.resolve(&ms, &array, (1, 1)).unwrap();
        assert!(!cb.in_render_pass());
        assert!(cb.resolve(&ms, &array, (0, 1)).is_err(), "size mismatch");
        assert!(cb.resolve(&array, &ms, (0, 0)).is_err(), "not multisampled");
        cb.commit();
        cb.wait().unwrap();
        assert_eq!(
            array.read_level(1, 1).unwrap(),
            [0u8, 255, 0, 255].repeat(4)
        );
    }
}
