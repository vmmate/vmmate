//! The COM faces of the reflection model: ID3D11ShaderReflection / ID3D12ShaderReflection (one
//! object, one vtable: the two interfaces have the same methods and the D3D12 descriptions extend
//! the D3D11 ones), and the constant-buffer, variable and type interfaces (no IUnknown; they live
//! as long as their reflection object). Lookups that miss return shared dummy objects whose
//! GetDesc fails, as Windows does (reflection.c).

use super::{CBuffer, Model, SVF_INTERFACE_POINTER, Type, Variable, stat};
use crate::com::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_POINTER, Guid, IID_ID3D11SHADERREFLECTION,
    IID_ID3D11SHADERREFLECTION_43, IID_ID3D12SHADERREFLECTION, IID_IUNKNOWN, S_FALSE, S_OK, guid,
};
use core::ffi::{CStr, c_char, c_void};
use core::sync::atomic::{AtomicU32, Ordering};

/// D3D11_SHADER_DESC (= D3D12_SHADER_DESC): Version, Creator, Flags, then 35 counts.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaderDesc {
    pub version: u32,
    pub creator: *const c_char,
    pub flags: u32,
    pub counts: [u32; 35],
}

/// D3D11_SIGNATURE_PARAMETER_DESC of d3dcompiler_43 (no MinPrecision).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SigDesc43 {
    pub name: *const c_char,
    pub index: u32,
    pub register: u32,
    pub system_value: u32,
    pub component_type: u32,
    pub mask: u8,
    pub rw_mask: u8,
    pub stream: u32,
}

/// D3D11_SIGNATURE_PARAMETER_DESC of d3dcompiler_46+ (= D3D12_SIGNATURE_PARAMETER_DESC).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SigDesc {
    pub base: SigDesc43,
    pub min_precision: u32,
}

/// D3D11_SHADER_INPUT_BIND_DESC.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BindDesc11 {
    pub name: *const c_char,
    pub ty: u32,
    pub bind_point: u32,
    pub bind_count: u32,
    pub flags: u32,
    pub return_type: u32,
    pub dimension: u32,
    pub samples: u32,
}

/// D3D12_SHADER_INPUT_BIND_DESC: flat, so Space follows NumSamples directly (inside
/// BindDesc11's tail padding on 64-bit).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BindDesc12 {
    pub name: *const c_char,
    pub ty: u32,
    pub bind_point: u32,
    pub bind_count: u32,
    pub flags: u32,
    pub return_type: u32,
    pub dimension: u32,
    pub samples: u32,
    pub space: u32,
    pub id: u32,
}

/// D3D11_SHADER_BUFFER_DESC (= D3D12).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BufferDesc {
    pub name: *const c_char,
    pub ty: u32,
    pub variables: u32,
    pub size: u32,
    pub flags: u32,
}

/// D3D11_SHADER_VARIABLE_DESC (= D3D12).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VariableDesc {
    pub name: *const c_char,
    pub start_offset: u32,
    pub size: u32,
    pub flags: u32,
    pub default_value: *const c_void,
    pub start_texture: u32,
    pub texture_size: u32,
    pub start_sampler: u32,
    pub sampler_size: u32,
}

/// D3D11_SHADER_TYPE_DESC (= D3D12).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TypeDesc {
    pub class: u32,
    pub ty: u32,
    pub rows: u32,
    pub columns: u32,
    pub elements: u32,
    pub members: u32,
    pub offset: u32,
    pub name: *const c_char,
}

type This = *mut c_void;

/// ID3D11ShaderReflection / ID3D12ShaderReflection.
#[repr(C)]
pub struct ReflectionVtbl {
    pub query_interface: unsafe extern "system" fn(This, *const Guid, *mut *mut c_void) -> i32,
    pub add_ref: unsafe extern "system" fn(This) -> u32,
    pub release: unsafe extern "system" fn(This) -> u32,
    pub get_desc: unsafe extern "system" fn(This, *mut ShaderDesc) -> i32,
    pub get_constant_buffer_by_index: unsafe extern "system" fn(This, u32) -> This,
    pub get_constant_buffer_by_name: unsafe extern "system" fn(This, *const c_char) -> This,
    pub get_resource_binding_desc: unsafe extern "system" fn(This, u32, *mut c_void) -> i32,
    pub get_input_parameter_desc: unsafe extern "system" fn(This, u32, *mut c_void) -> i32,
    pub get_output_parameter_desc: unsafe extern "system" fn(This, u32, *mut c_void) -> i32,
    pub get_patch_constant_parameter_desc: unsafe extern "system" fn(This, u32, *mut c_void) -> i32,
    pub get_variable_by_name: unsafe extern "system" fn(This, *const c_char) -> This,
    pub get_resource_binding_desc_by_name:
        unsafe extern "system" fn(This, *const c_char, *mut c_void) -> i32,
    pub get_mov_instruction_count: unsafe extern "system" fn(This) -> u32,
    pub get_movc_instruction_count: unsafe extern "system" fn(This) -> u32,
    pub get_conversion_instruction_count: unsafe extern "system" fn(This) -> u32,
    pub get_bitwise_instruction_count: unsafe extern "system" fn(This) -> u32,
    pub get_gs_input_primitive: unsafe extern "system" fn(This) -> u32,
    pub is_sample_frequency_shader: unsafe extern "system" fn(This) -> i32,
    pub get_num_interface_slots: unsafe extern "system" fn(This) -> u32,
    pub get_min_feature_level: unsafe extern "system" fn(This, *mut u32) -> i32,
    pub get_thread_group_size: unsafe extern "system" fn(This, *mut u32, *mut u32, *mut u32) -> u32,
    pub get_requires_flags: unsafe extern "system" fn(This) -> u64,
}

/// ID3D11ShaderReflectionConstantBuffer.
#[repr(C)]
pub struct CBufferVtbl {
    pub get_desc: unsafe extern "system" fn(This, *mut BufferDesc) -> i32,
    pub get_variable_by_index: unsafe extern "system" fn(This, u32) -> This,
    pub get_variable_by_name: unsafe extern "system" fn(This, *const c_char) -> This,
}

/// ID3D11ShaderReflectionVariable.
#[repr(C)]
pub struct VariableVtbl {
    pub get_desc: unsafe extern "system" fn(This, *mut VariableDesc) -> i32,
    pub get_type: unsafe extern "system" fn(This) -> This,
    pub get_buffer: unsafe extern "system" fn(This) -> This,
    pub get_interface_slot: unsafe extern "system" fn(This, u32) -> u32,
}

/// ID3D11ShaderReflectionType.
#[repr(C)]
pub struct TypeVtbl {
    pub get_desc: unsafe extern "system" fn(This, *mut TypeDesc) -> i32,
    pub get_member_type_by_index: unsafe extern "system" fn(This, u32) -> This,
    pub get_member_type_by_name: unsafe extern "system" fn(This, *const c_char) -> This,
    pub get_member_type_name: unsafe extern "system" fn(This, u32) -> *const c_char,
    pub is_equal: unsafe extern "system" fn(This, This) -> i32,
    pub get_sub_type: unsafe extern "system" fn(This) -> This,
    pub get_base_class: unsafe extern "system" fn(This) -> This,
    pub get_num_interfaces: unsafe extern "system" fn(This) -> u32,
    pub get_interface_by_index: unsafe extern "system" fn(This, u32) -> This,
    pub is_of_type: unsafe extern "system" fn(This, This) -> i32,
    pub implements_interface: unsafe extern "system" fn(This, This) -> i32,
}

/// The reflection object: one per D3DReflect call; ID3D12ShaderReflection from QueryInterface is
/// the same object (Windows returns the same pointer; reflection.c).
#[repr(C)]
pub struct Reflection {
    vtbl: &'static ReflectionVtbl,
    refs: AtomicU32,
    /// D3D_COMPILER_VERSION (signature desc layout, QueryInterface answers).
    ver: u32,
    /// Created for ID3D12ShaderReflection: binding descriptions carry Space and uID.
    d3d12: bool,
    pub model: Model,
}

impl Reflection {
    /// A new reflection object with one reference.
    #[must_use]
    pub fn create(ver: u32, model: Model, d3d12: bool) -> *mut Reflection {
        Box::into_raw(Box::new(Reflection {
            vtbl: &REFLECTION_VTBL,
            refs: AtomicU32::new(1),
            ver,
            d3d12,
            model,
        }))
    }
}

/// A dummy object: only a vtable (shared by every reflection object, never written).
#[repr(C)]
struct Dummy<V: 'static> {
    vtbl: &'static V,
}

static DUMMY_CBUFFER: Dummy<CBufferVtbl> = Dummy {
    vtbl: &DUMMY_CBUFFER_VTBL,
};
static DUMMY_VARIABLE: Dummy<VariableVtbl> = Dummy {
    vtbl: &DUMMY_VARIABLE_VTBL,
};
static DUMMY_TYPE: Dummy<TypeVtbl> = Dummy {
    vtbl: &DUMMY_TYPE_VTBL,
};

fn dummy_cbuffer() -> This {
    (&raw const DUMMY_CBUFFER).cast_mut().cast()
}
fn dummy_variable() -> This {
    (&raw const DUMMY_VARIABLE).cast_mut().cast()
}
fn dummy_type() -> This {
    (&raw const DUMMY_TYPE).cast_mut().cast()
}

fn obj<T>(r: &T) -> This {
    (r as *const T).cast_mut().cast()
}

/// `name` as bytes, or None for a null pointer.
///
/// # Safety
/// `name` is null or a NUL-terminated string.
unsafe fn cstr<'a>(name: *const c_char) -> Option<&'a [u8]> {
    // SAFETY: by contract.
    (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_bytes())
}

// ---- ID3D11ShaderReflection ----

pub static REFLECTION_VTBL: ReflectionVtbl = ReflectionVtbl {
    query_interface: r_query_interface,
    add_ref: r_add_ref,
    release: r_release,
    get_desc: r_get_desc,
    get_constant_buffer_by_index: r_cb_by_index,
    get_constant_buffer_by_name: r_cb_by_name,
    get_resource_binding_desc: r_binding_desc,
    get_input_parameter_desc: r_input_desc,
    get_output_parameter_desc: r_output_desc,
    get_patch_constant_parameter_desc: r_patch_desc,
    get_variable_by_name: r_variable_by_name,
    get_resource_binding_desc_by_name: r_binding_desc_by_name,
    get_mov_instruction_count: r_mov,
    get_movc_instruction_count: r_movc,
    get_conversion_instruction_count: r_conversion,
    get_bitwise_instruction_count: r_bitwise,
    get_gs_input_primitive: r_gs_input_primitive,
    is_sample_frequency_shader: r_sample_frequency,
    get_num_interface_slots: r_interface_slots,
    get_min_feature_level: r_min_feature_level,
    get_thread_group_size: r_thread_group_size,
    get_requires_flags: r_requires_flags,
};

/// # Safety
/// `this` is a live reflection object.
unsafe fn refl<'a>(this: This) -> &'a Reflection {
    // SAFETY: by contract.
    unsafe { &*this.cast::<Reflection>() }
}

unsafe extern "system" fn r_query_interface(
    this: This,
    riid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM contract (this live, riid a GUID, out writable).
    unsafe {
        let r = refl(this);
        let iid = guid(riid);
        let ok = iid == Some(IID_IUNKNOWN)
            || iid == Some(IID_ID3D11SHADERREFLECTION)
            || iid == Some(IID_ID3D11SHADERREFLECTION_43)
            || (r.ver >= 47 && iid == Some(IID_ID3D12SHADERREFLECTION));
        if !ok {
            *out = core::ptr::null_mut();
            return E_NOINTERFACE;
        }
        r_add_ref(this);
        *out = this;
    }
    S_OK
}

unsafe extern "system" fn r_add_ref(this: This) -> u32 {
    // SAFETY: COM contract.
    unsafe { refl(this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn r_release(this: This) -> u32 {
    // SAFETY: COM contract: the caller holds a reference.
    let left = unsafe { refl(this).refs.fetch_sub(1, Ordering::Release) } - 1;
    if left == 0 {
        core::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference; made by Box::into_raw in Reflection::create.
        drop(unsafe { Box::from_raw(this.cast::<Reflection>()) });
    }
    left
}

/// The shader description of `m`.
#[must_use]
pub fn shader_desc(m: &Model) -> ShaderDesc {
    let s = &m.stat;
    ShaderDesc {
        version: m.version,
        creator: m.creator.as_ref().map_or(core::ptr::null(), |c| c.as_ptr()),
        flags: m.flags,
        counts: [
            m.cbuffers.len() as u32,
            m.bindings.len() as u32,
            m.inputs.len() as u32,
            m.outputs.len() as u32,
            s[stat::INSTRUCTIONS],
            s[stat::TEMP_REGISTERS],
            s[stat::TEMP_ARRAYS],
            s[stat::DEFS],
            s[stat::DCLS],
            s[stat::TEXTURE_NORMAL],
            s[stat::TEXTURE_LOAD],
            s[stat::TEXTURE_COMP],
            s[stat::TEXTURE_BIAS],
            s[stat::TEXTURE_GRADIENT],
            s[stat::FLOAT],
            s[stat::INT],
            s[stat::UINT],
            s[stat::STATIC_FLOW],
            s[stat::DYNAMIC_FLOW],
            s[stat::MACRO],
            s[stat::ARRAY],
            s[stat::CUT],
            s[stat::EMIT],
            s[stat::GS_OUTPUT_TOPOLOGY],
            s[stat::GS_MAX_OUTPUT_VERTICES],
            s[stat::GS_INPUT_PRIMITIVE],
            m.patch_constants.len() as u32,
            s[stat::GS_INSTANCES],
            s[stat::CONTROL_POINTS],
            s[stat::HS_OUTPUT_PRIMITIVE],
            s[stat::HS_PARTITIONING],
            s[stat::TESSELLATOR_DOMAIN],
            s[stat::BARRIERS],
            s[stat::INTERLOCKED],
            s[stat::TEXTURE_STORES],
        ],
    }
}

unsafe extern "system" fn r_get_desc(this: This, desc: *mut ShaderDesc) -> i32 {
    if desc.is_null() {
        return E_FAIL;
    }
    // SAFETY: COM contract; desc writable (checked non-null).
    unsafe { desc.write_unaligned(shader_desc(&refl(this).model)) };
    S_OK
}

unsafe extern "system" fn r_cb_by_index(this: This, i: u32) -> This {
    // SAFETY: COM contract.
    let r = unsafe { refl(this) };
    r.model
        .cbuffers
        .get(i as usize)
        .map_or_else(dummy_cbuffer, |c| obj(&**c))
}

unsafe extern "system" fn r_cb_by_name(this: This, name: *const c_char) -> This {
    // SAFETY: COM contract (name a C string or null).
    let (r, name) = unsafe { (refl(this), cstr(name)) };
    let Some(name) = name else {
        return dummy_cbuffer();
    };
    r.model
        .cbuffers
        .iter()
        .find(|c| c.name.as_bytes() == name)
        .map_or_else(dummy_cbuffer, |c| obj(&**c))
}

/// Writes binding `i`: the D3D12 layout for an ID3D12ShaderReflection object; otherwise the
/// D3D12 description cut to the D3D11 size, which on 64-bit includes Space in the D3D11
/// structure's tail padding (Windows writes it there too; reflection.c).
fn write_binding(r: &Reflection, b: &super::Binding, out: *mut c_void) {
    let d = BindDesc12 {
        name: b.name.as_ptr(),
        ty: b.ty,
        bind_point: b.bind_point,
        bind_count: b.bind_count,
        flags: b.flags,
        return_type: b.return_type,
        dimension: b.dimension,
        samples: b.samples,
        space: b.space,
        id: b.id,
    };
    // Native d3dcompiler_47 hands out one pointer for both interfaces and picks the layout
    // by the IID D3DReflect was asked for (reflection.c: QueryInterface returns the same
    // pointer; an object created as D3D12 still writes uID through its D3D11 face, one created
    // as D3D11 never does), so the creation IID decides here as well. The copy ends at uID:
    // never the struct's tail padding.
    let n = if r.d3d12 {
        core::mem::offset_of!(BindDesc12, id) + size_of::<u32>()
    } else {
        size_of::<BindDesc11>()
    };
    // SAFETY: the caller's description, at least n bytes by the interface's contract; d is a
    // local of size_of::<BindDesc12>() >= n bytes.
    unsafe { core::ptr::copy_nonoverlapping((&raw const d).cast::<u8>(), out.cast::<u8>(), n) };
}

unsafe extern "system" fn r_binding_desc(this: This, i: u32, desc: *mut c_void) -> i32 {
    // SAFETY: COM contract.
    let r = unsafe { refl(this) };
    match r.model.bindings.get(i as usize) {
        Some(b) if !desc.is_null() => {
            write_binding(r, b, desc);
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

unsafe extern "system" fn r_binding_desc_by_name(
    this: This,
    name: *const c_char,
    desc: *mut c_void,
) -> i32 {
    // SAFETY: COM contract.
    let (r, name) = unsafe { (refl(this), cstr(name)) };
    let (Some(name), false) = (name, desc.is_null()) else {
        return E_INVALIDARG;
    };
    match r.model.bindings.iter().find(|b| b.name.as_bytes() == name) {
        Some(b) => {
            write_binding(r, b, desc);
            S_OK
        }
        None => E_INVALIDARG,
    }
}

/// Writes signature element `i` of `list` in the layout of version `ver`.
fn write_sig(ver: u32, list: &[super::SigParam], i: u32, out: *mut c_void) -> i32 {
    let Some(p) = list.get(i as usize) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let base = SigDesc43 {
        name: p.name.as_ptr(),
        index: p.index,
        register: p.register,
        system_value: p.system_value,
        component_type: p.component_type,
        mask: p.mask,
        rw_mask: p.rw_mask,
        stream: p.stream,
    };
    // SAFETY: the caller's description of this version's layout (non-null, checked).
    unsafe {
        if ver >= 46 {
            out.cast::<SigDesc>().write_unaligned(SigDesc {
                base,
                min_precision: p.min_precision,
            });
        } else {
            out.cast::<SigDesc43>().write_unaligned(base);
        }
    }
    S_OK
}

unsafe extern "system" fn r_input_desc(this: This, i: u32, desc: *mut c_void) -> i32 {
    // SAFETY: COM contract.
    let r = unsafe { refl(this) };
    write_sig(r.ver, &r.model.inputs, i, desc)
}

unsafe extern "system" fn r_output_desc(this: This, i: u32, desc: *mut c_void) -> i32 {
    // SAFETY: COM contract.
    let r = unsafe { refl(this) };
    write_sig(r.ver, &r.model.outputs, i, desc)
}

unsafe extern "system" fn r_patch_desc(this: This, i: u32, desc: *mut c_void) -> i32 {
    // SAFETY: COM contract.
    let r = unsafe { refl(this) };
    write_sig(r.ver, &r.model.patch_constants, i, desc)
}

unsafe extern "system" fn r_variable_by_name(this: This, name: *const c_char) -> This {
    // SAFETY: COM contract.
    let (r, name) = unsafe { (refl(this), cstr(name)) };
    let Some(name) = name else {
        return dummy_variable();
    };
    r.model
        .cbuffers
        .iter()
        .flat_map(|c| c.vars.iter())
        .find(|v| v.name.as_bytes() == name)
        .map_or_else(dummy_variable, |v| obj(&**v))
}

macro_rules! stat_fn {
    ($f:ident, $i:expr) => {
        unsafe extern "system" fn $f(this: This) -> u32 {
            // SAFETY: COM contract.
            unsafe { refl(this).model.stat[$i] }
        }
    };
}
stat_fn!(r_mov, stat::MOV);
stat_fn!(r_movc, stat::MOVC);
stat_fn!(r_conversion, stat::CONVERSION);
stat_fn!(r_bitwise, stat::BITWISE);
stat_fn!(r_gs_input_primitive, stat::GS_INPUT_PRIMITIVE);

unsafe extern "system" fn r_sample_frequency(this: This) -> i32 {
    // SAFETY: COM contract.
    i32::from(unsafe { refl(this).model.stat[stat::SAMPLE_FREQUENCY] } != 0)
}

unsafe extern "system" fn r_interface_slots(this: This) -> u32 {
    // SAFETY: COM contract.
    unsafe { refl(this).model.interface_slots }
}

unsafe extern "system" fn r_min_feature_level(this: This, level: *mut u32) -> i32 {
    if level.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: COM contract; level writable (checked).
    unsafe { level.write_unaligned(refl(this).model.min_feature_level) };
    S_OK
}

unsafe extern "system" fn r_thread_group_size(
    this: This,
    x: *mut u32,
    y: *mut u32,
    z: *mut u32,
) -> u32 {
    // SAFETY: COM contract.
    let t = unsafe { refl(this).model.thread_group };
    for (p, v) in [x, y, z].into_iter().zip(t) {
        if !p.is_null() {
            // SAFETY: the caller's out pointer (non-null).
            unsafe { p.write_unaligned(v) };
        }
    }
    t[0].wrapping_mul(t[1]).wrapping_mul(t[2])
}

unsafe extern "system" fn r_requires_flags(this: This) -> u64 {
    // SAFETY: COM contract.
    unsafe { refl(this).model.requires }
}

// ---- constant buffers ----

pub static CBUFFER_VTBL: CBufferVtbl = CBufferVtbl {
    get_desc: cb_get_desc,
    get_variable_by_index: cb_var_by_index,
    get_variable_by_name: cb_var_by_name,
};

static DUMMY_CBUFFER_VTBL: CBufferVtbl = CBufferVtbl {
    get_desc: dummy_cb_get_desc,
    get_variable_by_index: dummy_cb_var_by_index,
    get_variable_by_name: dummy_cb_var_by_name,
};

unsafe extern "system" fn cb_get_desc(this: This, desc: *mut BufferDesc) -> i32 {
    if desc.is_null() {
        return E_FAIL;
    }
    // SAFETY: a live constant buffer of a live reflection object; desc writable.
    unsafe {
        let c = &*this.cast::<CBuffer>();
        desc.write_unaligned(BufferDesc {
            name: c.name.as_ptr(),
            ty: c.ty,
            variables: c.vars.len() as u32,
            size: c.size,
            flags: c.flags,
        });
    }
    S_OK
}

unsafe extern "system" fn cb_var_by_index(this: This, i: u32) -> This {
    // SAFETY: a live constant buffer.
    let c = unsafe { &*this.cast::<CBuffer>() };
    c.vars
        .get(i as usize)
        .map_or_else(dummy_variable, |v| obj(&**v))
}

unsafe extern "system" fn cb_var_by_name(this: This, name: *const c_char) -> This {
    // SAFETY: a live constant buffer; name null or a C string.
    let (c, name) = unsafe { (&*this.cast::<CBuffer>(), cstr(name)) };
    let Some(name) = name else {
        return dummy_variable();
    };
    c.vars
        .iter()
        .find(|v| v.name.as_bytes() == name)
        .map_or_else(dummy_variable, |v| obj(&**v))
}

unsafe extern "system" fn dummy_cb_get_desc(_: This, _: *mut BufferDesc) -> i32 {
    E_FAIL
}
unsafe extern "system" fn dummy_cb_var_by_index(_: This, _: u32) -> This {
    dummy_variable()
}
unsafe extern "system" fn dummy_cb_var_by_name(_: This, _: *const c_char) -> This {
    dummy_variable()
}

// ---- variables ----

pub static VARIABLE_VTBL: VariableVtbl = VariableVtbl {
    get_desc: var_get_desc,
    get_type: var_get_type,
    get_buffer: var_get_buffer,
    get_interface_slot: var_interface_slot,
};

static DUMMY_VARIABLE_VTBL: VariableVtbl = VariableVtbl {
    get_desc: dummy_var_get_desc,
    get_type: dummy_var_get_type,
    get_buffer: dummy_var_get_buffer,
    get_interface_slot: dummy_var_interface_slot,
};

unsafe extern "system" fn var_get_desc(this: This, desc: *mut VariableDesc) -> i32 {
    if desc.is_null() {
        return E_FAIL;
    }
    // SAFETY: a live variable; desc writable.
    unsafe {
        let v = &*this.cast::<Variable>();
        desc.write_unaligned(VariableDesc {
            name: v.name.as_ptr(),
            start_offset: v.start_offset,
            size: v.size,
            flags: v.flags,
            default_value: v
                .default
                .as_ref()
                .map_or(core::ptr::null(), |d| d.as_ptr().cast()),
            start_texture: v.start_texture,
            texture_size: v.texture_size,
            start_sampler: v.start_sampler,
            sampler_size: v.sampler_size,
        });
    }
    S_OK
}

unsafe extern "system" fn var_get_type(this: This) -> This {
    // SAFETY: a live variable.
    obj(&*unsafe { &*this.cast::<Variable>() }.ty)
}

unsafe extern "system" fn var_get_buffer(this: This) -> This {
    // SAFETY: a live variable.
    unsafe { &*this.cast::<Variable>() }
        .buffer
        .cast_mut()
        .cast()
}

unsafe extern "system" fn var_interface_slot(this: This, i: u32) -> u32 {
    // SAFETY: a live variable.
    let v = unsafe { &*this.cast::<Variable>() };
    if v.flags & SVF_INTERFACE_POINTER == 0 || i >= v.ty.elements.max(1) {
        return u32::MAX;
    }
    v.start_offset.wrapping_add(i)
}

unsafe extern "system" fn dummy_var_get_desc(_: This, _: *mut VariableDesc) -> i32 {
    E_FAIL
}
unsafe extern "system" fn dummy_var_get_type(_: This) -> This {
    dummy_type()
}
unsafe extern "system" fn dummy_var_get_buffer(_: This) -> This {
    dummy_cbuffer()
}
unsafe extern "system" fn dummy_var_interface_slot(_: This, _: u32) -> u32 {
    u32::MAX
}

// ---- types ----

pub static TYPE_VTBL: TypeVtbl = TypeVtbl {
    get_desc: ty_get_desc,
    get_member_type_by_index: ty_member_by_index,
    get_member_type_by_name: ty_member_by_name,
    get_member_type_name: ty_member_name,
    is_equal: ty_is_equal,
    get_sub_type: ty_sub_type,
    get_base_class: ty_base_class,
    get_num_interfaces: ty_num_interfaces,
    get_interface_by_index: ty_interface_by_index,
    is_of_type: ty_is_of_type,
    implements_interface: ty_implements_interface,
};

static DUMMY_TYPE_VTBL: TypeVtbl = TypeVtbl {
    get_desc: dummy_ty_get_desc,
    get_member_type_by_index: dummy_ty_this,
    get_member_type_by_name: dummy_ty_by_name,
    get_member_type_name: dummy_ty_member_name,
    is_equal: dummy_ty_fail,
    get_sub_type: dummy_ty_self,
    get_base_class: dummy_ty_self,
    get_num_interfaces: dummy_ty_zero,
    get_interface_by_index: dummy_ty_this,
    is_of_type: dummy_ty_fail,
    implements_interface: dummy_ty_fail,
};

/// # Safety
/// `this` is a live type of a live reflection object.
unsafe fn ty<'a>(this: This) -> &'a Type {
    // SAFETY: by contract.
    unsafe { &*this.cast::<Type>() }
}

/// One of our real types behind an interface pointer (None for a dummy, null or foreign one).
///
/// # Safety
/// `p` is null or an ID3D11ShaderReflectionType.
unsafe fn real_type<'a>(p: This) -> Option<&'a Type> {
    if p.is_null() {
        return None;
    }
    // SAFETY: every interface pointer starts with its vtable pointer; ours is TYPE_VTBL.
    let vtbl = unsafe { *p.cast::<*const TypeVtbl>() };
    // SAFETY: a type object with our vtable is a Type.
    core::ptr::eq(vtbl, &TYPE_VTBL).then(|| unsafe { ty(p) })
}

/// Structural equality: the description (but its Offset), the name and the members.
fn same_type(a: &Type, b: &Type) -> bool {
    a.class == b.class
        && a.ty == b.ty
        && a.rows == b.rows
        && a.columns == b.columns
        && a.elements == b.elements
        && a.members == b.members
        && a.name == b.name
        && a.member_list.len() == b.member_list.len()
        && a.member_list
            .iter()
            .zip(&b.member_list)
            .all(|((na, ta), (nb, tb))| na == nb && same_type(ta, tb))
}

unsafe extern "system" fn ty_get_desc(this: This, desc: *mut TypeDesc) -> i32 {
    if desc.is_null() {
        return E_FAIL;
    }
    // SAFETY: a live type; desc writable.
    unsafe {
        let t = ty(this);
        desc.write_unaligned(TypeDesc {
            class: t.class,
            ty: t.ty,
            rows: t.rows,
            columns: t.columns,
            elements: t.elements,
            members: t.members,
            offset: t.offset,
            name: t.name.as_ref().map_or(core::ptr::null(), |n| n.as_ptr()),
        });
    }
    S_OK
}

unsafe extern "system" fn ty_member_by_index(this: This, i: u32) -> This {
    // SAFETY: a live type.
    let t = unsafe { ty(this) };
    t.member_list
        .get(i as usize)
        .map_or_else(dummy_type, |(_, m)| obj(&**m))
}

unsafe extern "system" fn ty_member_by_name(this: This, name: *const c_char) -> This {
    // SAFETY: a live type; name null or a C string.
    let (t, name) = unsafe { (ty(this), cstr(name)) };
    let Some(name) = name else {
        return dummy_type();
    };
    t.member_list
        .iter()
        .find(|(n, _)| n.as_bytes() == name)
        .map_or_else(dummy_type, |(_, m)| obj(&**m))
}

unsafe extern "system" fn ty_member_name(this: This, i: u32) -> *const c_char {
    // SAFETY: a live type.
    let t = unsafe { ty(this) };
    t.member_list
        .get(i as usize)
        .map_or(core::ptr::null(), |(n, _)| n.as_ptr())
}

unsafe extern "system" fn ty_is_equal(this: This, other: This) -> i32 {
    // SAFETY: a live type; other null or a type interface.
    let (t, o) = unsafe { (ty(this), real_type(other)) };
    match o {
        Some(o) if same_type(t, o) => S_OK,
        _ => S_FALSE,
    }
}

unsafe extern "system" fn ty_sub_type(this: This) -> This {
    // SAFETY: a live type.
    unsafe { ty(this) }
        .subtype
        .as_deref()
        .map_or_else(dummy_type, obj)
}

unsafe extern "system" fn ty_base_class(this: This) -> This {
    // SAFETY: a live type.
    unsafe { ty(this) }
        .base
        .as_deref()
        .map_or_else(dummy_type, obj)
}

unsafe extern "system" fn ty_num_interfaces(this: This) -> u32 {
    // SAFETY: a live type.
    unsafe { ty(this) }.interfaces.len() as u32
}

unsafe extern "system" fn ty_interface_by_index(this: This, i: u32) -> This {
    // SAFETY: a live type.
    unsafe { ty(this) }
        .interfaces
        .get(i as usize)
        .map_or_else(dummy_type, |t| obj(&**t))
}

unsafe extern "system" fn ty_is_of_type(this: This, other: This) -> i32 {
    // SAFETY: a live type; other null or a type interface.
    let (t, o) = unsafe { (ty(this), real_type(other)) };
    let Some(o) = o else { return E_FAIL };
    let mut cur = Some(t);
    while let Some(c) = cur {
        if same_type(c, o) {
            return S_OK;
        }
        cur = c.base.as_deref();
    }
    S_FALSE
}

unsafe extern "system" fn ty_implements_interface(this: This, other: This) -> i32 {
    // SAFETY: a live type; other null or a type interface.
    let (t, o) = unsafe { (ty(this), real_type(other)) };
    let Some(o) = o else { return E_FAIL };
    let mut cur = Some(t);
    while let Some(c) = cur {
        if c.interfaces.iter().any(|i| same_type(i, o)) {
            return S_OK;
        }
        cur = c.base.as_deref();
    }
    S_FALSE
}

unsafe extern "system" fn dummy_ty_get_desc(_: This, _: *mut TypeDesc) -> i32 {
    E_FAIL
}
unsafe extern "system" fn dummy_ty_this(_: This, _: u32) -> This {
    dummy_type()
}
unsafe extern "system" fn dummy_ty_by_name(_: This, _: *const c_char) -> This {
    dummy_type()
}
unsafe extern "system" fn dummy_ty_member_name(_: This, _: u32) -> *const c_char {
    c"$Invalid".as_ptr()
}
unsafe extern "system" fn dummy_ty_fail(_: This, _: This) -> i32 {
    E_FAIL
}
unsafe extern "system" fn dummy_ty_self(_: This) -> This {
    dummy_type()
}
unsafe extern "system" fn dummy_ty_zero(_: This) -> u32 {
    0
}
