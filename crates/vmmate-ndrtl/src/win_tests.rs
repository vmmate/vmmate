//! Under Wine (scripts/wine-tests.py): what rpcrt4's typelib marshaller builds with `VMMATE_NDRTL` off
//! and on. The glue asks this crate only for a parameter itself, so an interface whose strings sit
//! inside a struct, an array, or an array of string pointers gets the same format strings both ways
//! (Wine's own, byte for byte). The switch is read once per process, so each side is a child process
//! (`dump`) that builds proxies from a typelib made in memory and prints their format strings.
//!
//! On a Wine whose rpcrt4 has no vmmate glue (stock Wine) the two sides are equal trivially; the
//! control interface (`IStrings`, top-level string parameters) then fails both ways and the test says
//! so. With the glue and vmmate_ndrtl.dll in system32 the control builds with the switch on only.

use std::collections::BTreeMap;
use std::ffi::c_void;

type Ptr = *mut c_void;
type Hr = i32;

const VT_I4: u16 = 3;
const VT_HRESULT: u16 = 25;
const VT_PTR: u16 = 26;
const VT_CARRAY: u16 = 28;
const VT_USERDEFINED: u16 = 29;
const VT_LPWSTR: u16 = 31;
const TKIND_RECORD: u32 = 1;
const TKIND_INTERFACE: u32 = 3;
const SYS_WIN32: u32 = 1;
const SYS_WIN64: u32 = 3;
const PARAMFLAG_FIN: u16 = 1;
const PARAMFLAG_FOUT: u16 = 2;
const FUNC_PUREVIRTUAL: u32 = 1;
const INVOKE_FUNC: u32 = 1;
const CC_STDCALL: u32 = 4;
const VAR_PERINSTANCE: u32 = 0;
const PTR: u32 = size_of::<usize>() as u32;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid(u32, u16, u16, [u8; 8]);

const IID_ITYPEINFO: Guid = Guid(0x0002_0401, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_IUNKNOWN: Guid = Guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

/// TYPEDESC: the union (lptdesc, lpadesc, hreftype) and the VARTYPE.
#[repr(C)]
#[derive(Clone, Copy)]
struct TypeDesc {
    u: usize,
    vt: u16,
}

/// ARRAYDESC with one dimension.
#[repr(C)]
struct ArrayDesc {
    elem: TypeDesc,
    dims: u16,
    count: u32,
    lbound: i32,
}

/// ELEMDESC: the TYPEDESC and PARAMDESC (pparamdescex, wParamFlags).
#[repr(C)]
#[derive(Clone, Copy)]
struct ElemDesc {
    tdesc: TypeDesc,
    ex: usize,
    flags: u16,
}

#[repr(C)]
struct VarDesc {
    memid: i32,
    schema: Ptr,
    o_inst: usize,
    elem: ElemDesc,
    var_flags: u16,
    varkind: u32,
}

#[repr(C)]
struct FuncDesc {
    memid: i32,
    scodes: Ptr,
    params: *mut ElemDesc,
    funckind: u32,
    invkind: u32,
    callconv: u32,
    c_params: i16,
    c_params_opt: i16,
    o_vft: i16,
    c_scodes: i16,
    ret: ElemDesc,
    func_flags: u16,
}

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn CreateTypeLib2(syskind: u32, file: *const u16, out: *mut Ptr) -> Hr;
    fn LoadTypeLib(file: *const u16, out: *mut Ptr) -> Hr;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> Ptr;
    fn GetProcAddress(module: Ptr, name: *const u8) -> Ptr;
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Method `i` of a COM object's vtable.
///
/// # Safety
/// `obj` is a live COM object with at least `i + 1` methods, and `F` is that method's type.
unsafe fn method<F: Copy>(obj: Ptr, i: usize) -> F {
    // SAFETY: the caller's contract: obj's first word is its vtable, which has slot i of type F
    unsafe {
        let vtbl = *obj.cast::<*const usize>();
        std::mem::transmute_copy(&*vtbl.add(i))
    }
}

/// IUnknown::Release.
fn release(obj: Ptr) {
    // SAFETY: obj is a live COM object (slot 2 is Release)
    unsafe { method::<unsafe extern "system" fn(Ptr) -> u32>(obj, 2)(obj) };
}

fn check(hr: Hr, what: &str) {
    assert!(hr >= 0, "{what}: {hr:#x}");
}

fn query(obj: Ptr, iid: &Guid) -> Ptr {
    let mut out = std::ptr::null_mut();
    // SAFETY: QueryInterface (slot 0) with a GUID and an out pointer
    let hr = unsafe {
        method::<unsafe extern "system" fn(Ptr, *const Guid, *mut Ptr) -> Hr>(obj, 0)(
            obj,
            iid,
            &raw mut out,
        )
    };
    check(hr, "QueryInterface");
    out
}

fn ptr_to(t: &TypeDesc) -> TypeDesc {
    TypeDesc {
        u: std::ptr::from_ref(t) as usize,
        vt: VT_PTR,
    }
}

fn array_of(a: &ArrayDesc) -> TypeDesc {
    TypeDesc {
        u: std::ptr::from_ref(a) as usize,
        vt: VT_CARRAY,
    }
}

fn param(tdesc: TypeDesc, flags: u16) -> ElemDesc {
    ElemDesc {
        tdesc,
        ex: 0,
        flags,
    }
}

struct Lib {
    lib: Ptr,
    unknown: Ptr,
}

impl Lib {
    fn new() -> Lib {
        let mut lib = std::ptr::null_mut();
        let sys = if PTR == 8 { SYS_WIN64 } else { SYS_WIN32 };
        // SAFETY: a file name (never saved) and an out pointer
        let hr = unsafe { CreateTypeLib2(sys, w("vmmate-ndrtl-test.tlb").as_ptr(), &raw mut lib) };
        check(hr, "CreateTypeLib2");
        let mut stdole = std::ptr::null_mut();
        // SAFETY: a file name and an out pointer
        let hr = unsafe { LoadTypeLib(w("stdole2.tlb").as_ptr(), &raw mut stdole) };
        check(hr, "LoadTypeLib stdole2");
        let mut unknown = std::ptr::null_mut();
        // SAFETY: ITypeLib::GetTypeInfoOfGuid (slot 6)
        let hr = unsafe {
            method::<unsafe extern "system" fn(Ptr, *const Guid, *mut Ptr) -> Hr>(stdole, 6)(
                stdole,
                &IID_IUNKNOWN,
                &raw mut unknown,
            )
        };
        check(hr, "GetTypeInfoOfGuid IUnknown");
        release(stdole);
        Lib { lib, unknown }
    }

    /// ICreateTypeLib::CreateTypeInfo (slot 3).
    fn create(&self, name: &str, kind: u32) -> Ptr {
        let mut info = std::ptr::null_mut();
        // SAFETY: a name, a TYPEKIND and an out pointer
        let hr =
            unsafe {
                method::<unsafe extern "system" fn(Ptr, *const u16, u32, *mut Ptr) -> Hr>(
                    self.lib, 3,
                )(self.lib, w(name).as_ptr(), kind, &raw mut info)
            };
        check(hr, name);
        info
    }

    /// A record { LPWSTR a; LPWSTR b[2]; INT c; } (string members).
    fn record(&self) -> Ptr {
        let info = self.create("S", TKIND_RECORD);
        let wstr = TypeDesc {
            u: 0,
            vt: VT_LPWSTR,
        };
        let pair = ArrayDesc {
            elem: wstr,
            dims: 1,
            count: 2,
            lbound: 0,
        };
        let members = [
            (wstr, 0),
            (array_of(&pair), PTR),
            (TypeDesc { u: 0, vt: VT_I4 }, 3 * PTR),
        ];
        for (i, (tdesc, off)) in members.into_iter().enumerate() {
            let mut v = VarDesc {
                memid: 0x4000_0000 + i as i32,
                schema: std::ptr::null_mut(),
                o_inst: off as usize,
                elem: param(tdesc, 0),
                var_flags: 0,
                varkind: VAR_PERINSTANCE,
            };
            // SAFETY: ICreateTypeInfo::AddVarDesc (slot 14) with a VARDESC
            let hr = unsafe {
                method::<unsafe extern "system" fn(Ptr, u32, *mut VarDesc) -> Hr>(info, 14)(
                    info, i as u32, &raw mut v,
                )
            };
            check(hr, "AddVarDesc");
        }
        lay_out(info);
        info
    }

    /// An interface deriving from IUnknown with one HRESULT method per parameter list (a
    /// VT_USERDEFINED parameter, or a pointer to one, names `record`); returns its ITypeInfo.
    fn interface(
        &self,
        name: &str,
        iid: &Guid,
        record: Option<Ptr>,
        methods: &mut [Vec<ElemDesc>],
    ) -> Ptr {
        let info = self.create(name, TKIND_INTERFACE);
        let add_ref = |ti: Ptr| {
            let mut href = 0u32;
            // SAFETY: ICreateTypeInfo::AddRefTypeInfo (slot 8)
            let hr = unsafe {
                method::<unsafe extern "system" fn(Ptr, Ptr, *mut u32) -> Hr>(info, 8)(
                    info,
                    ti,
                    &raw mut href,
                )
            };
            check(hr, "AddRefTypeInfo");
            href
        };
        // SAFETY: ICreateTypeInfo::SetGuid (slot 3)
        let hr = unsafe {
            method::<unsafe extern "system" fn(Ptr, *const Guid) -> Hr>(info, 3)(info, iid)
        };
        check(hr, "SetGuid");
        let base = add_ref(self.unknown);
        // SAFETY: ICreateTypeInfo::AddImplType (slot 10)
        let hr = unsafe {
            method::<unsafe extern "system" fn(Ptr, u32, u32) -> Hr>(info, 10)(info, 0, base)
        };
        check(hr, "AddImplType");
        if let Some(rec) = record {
            let rec_info = query(rec, &IID_ITYPEINFO);
            let href = add_ref(rec_info) as usize;
            release(rec_info);
            for p in methods.iter_mut().flatten() {
                if p.tdesc.vt == VT_USERDEFINED {
                    p.tdesc.u = href;
                } else if p.tdesc.vt == VT_PTR {
                    // SAFETY: every VT_PTR desc of this test points at a live TYPEDESC (ptr_to)
                    let target = unsafe { &mut *(p.tdesc.u as *mut TypeDesc) };
                    if target.vt == VT_USERDEFINED {
                        target.u = href;
                    }
                }
            }
        }
        for (i, params) in methods.iter_mut().enumerate() {
            let mut f = FuncDesc {
                memid: 0x6000_0000 + i as i32,
                scodes: std::ptr::null_mut(),
                params: params.as_mut_ptr(),
                funckind: FUNC_PUREVIRTUAL,
                invkind: INVOKE_FUNC,
                callconv: CC_STDCALL,
                c_params: params.len() as i16,
                c_params_opt: 0,
                o_vft: 0,
                c_scodes: 0,
                ret: param(
                    TypeDesc {
                        u: 0,
                        vt: VT_HRESULT,
                    },
                    0,
                ),
                func_flags: 0,
            };
            // SAFETY: ICreateTypeInfo::AddFuncDesc (slot 9) with a FUNCDESC whose params live
            let hr = unsafe {
                method::<unsafe extern "system" fn(Ptr, u32, *mut FuncDesc) -> Hr>(info, 9)(
                    info, i as u32, &raw mut f,
                )
            };
            check(hr, "AddFuncDesc");
        }
        lay_out(info);
        let ti = query(info, &IID_ITYPEINFO);
        release(info);
        ti
    }
}

impl Drop for Lib {
    fn drop(&mut self) {
        release(self.unknown);
        release(self.lib);
    }
}

/// ICreateTypeInfo::LayOut (slot 25).
fn lay_out(info: Ptr) {
    // SAFETY: LayOut takes only the object
    let hr = unsafe { method::<unsafe extern "system" fn(Ptr) -> Hr>(info, 25)(info) };
    check(hr, "LayOut");
}

/// The size of a block from the CRT malloc that rpcrt4 uses (Wine 9 builds it against ucrtbase, older
/// trees against msvcrt; each CRT has its own heap, and `_msize` of another heap's block is -1).
fn crt_block_size(p: *const u8) -> usize {
    for dll in ["ucrtbase.dll", "msvcrt.dll"] {
        let name = w(dll);
        // SAFETY: a system DLL name and a NUL-terminated export name
        let msize =
            unsafe { GetProcAddress(LoadLibraryW(name.as_ptr()), c"_msize".as_ptr().cast()) };
        if msize.is_null() {
            continue;
        }
        // SAFETY: _msize's type
        let msize: unsafe extern "C" fn(*const c_void) -> usize =
            unsafe { std::mem::transmute(msize) };
        // SAFETY: p is a live heap block; a CRT that does not own it reports -1 (HeapSize's check)
        let n = unsafe { msize(p.cast()) };
        if n != usize::MAX {
            return n;
        }
    }
    panic!("no CRT owns the format string {p:p}");
}

/// The format strings rpcrt4 builds for a proxy of `ti` (`types <hex> procs <hex>`), or `FAIL <hr>`.
fn proxy_format(ti: Ptr, iid: &Guid) -> String {
    let rpcrt4 = w("rpcrt4.dll");
    // SAFETY: a system DLL name and a NUL-terminated export name
    let create = unsafe {
        GetProcAddress(
            LoadLibraryW(rpcrt4.as_ptr()),
            c"CreateProxyFromTypeInfo".as_ptr().cast(),
        )
    };
    assert!(!create.is_null());
    // SAFETY: CreateProxyFromTypeInfo's documented type
    let create: unsafe extern "system" fn(Ptr, Ptr, *const Guid, *mut Ptr, *mut Ptr) -> Hr =
        unsafe { std::mem::transmute(create) };
    let (mut buffer, mut obj) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: a type info, no outer, an IID and two out pointers
    let hr = unsafe { create(ti, std::ptr::null_mut(), iid, &raw mut buffer, &raw mut obj) };
    if hr < 0 {
        return format!("FAIL {hr:#x}");
    }
    // SAFETY: a typelib proxy's interface is the address of its vtable pointer, and the vtable follows
    // its CInterfaceProxyHeader (pStublessProxyInfo, piid) as for a MIDL proxy (rpcproxy.h); the
    // MIDL_STUBLESS_PROXY_INFO starts with pStubDesc and ProcFormatString, and pFormatTypes is the
    // ninth pointer of the MIDL_STUB_DESC (rpcndr.h). ndr_typelib.c mallocs both format strings.
    let out = unsafe {
        let vtbl = *obj.cast::<*const Ptr>();
        let info = *vtbl.sub(2).cast::<*const Ptr>();
        let stub_desc = *info.cast::<*const Ptr>();
        let procs = *info.add(1).cast::<*const u8>();
        let types = *stub_desc.add(8).cast::<*const u8>();
        let hex = |p: *const u8| {
            std::slice::from_raw_parts(p, crt_block_size(p))
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        format!("types {} procs {}", hex(types), hex(procs))
    };
    release(obj);
    release(buffer);
    out
}

const IID_MEMBERS: Guid = Guid(0x6d6d_0001, 0x766d, 0x6d61, [0x74, 0x65, 0, 0, 0, 0, 0, 1]);
const IID_STRINGS: Guid = Guid(0x6d6d_0001, 0x766d, 0x6d61, [0x74, 0x65, 0, 0, 0, 0, 0, 2]);
const IID_OUT_BY_VALUE: Guid = Guid(0x6d6d_0001, 0x766d, 0x6d61, [0x74, 0x65, 0, 0, 0, 0, 0, 3]);

/// The child side: one line per interface, `NDRTL <name> <format strings or FAIL hr>`.
#[test]
#[ignore = "the child process of strings_inside_structs_and_arrays_keep_wines_format"]
fn dump() {
    let lib = Lib::new();
    let rec = lib.record();
    let wstr = TypeDesc {
        u: 0,
        vt: VT_LPWSTR,
    };
    let wstr_ptr = ptr_to(&wstr);
    let s = TypeDesc {
        u: 0,
        vt: VT_USERDEFINED,
    };
    let pair = ArrayDesc {
        elem: wstr,
        dims: 1,
        count: 2,
        lbound: 0,
    };
    let ptr_pair = ArrayDesc {
        elem: wstr_ptr,
        dims: 1,
        count: 2,
        lbound: 0,
    };
    // [in] S*, [out] S*, [in] LPWSTR a[2], [in] LPWSTR* a[2]: strings only inside a struct or array
    let mut members = vec![
        vec![param(ptr_to(&s), PARAMFLAG_FIN)],
        vec![param(ptr_to(&s), PARAMFLAG_FOUT)],
        vec![param(array_of(&pair), PARAMFLAG_FIN)],
        vec![param(array_of(&ptr_pair), PARAMFLAG_FIN)],
    ];
    // the control: [in] LPWSTR, [out] LPWSTR*, [in, out] LPWSTR*
    let mut strings = vec![
        vec![param(wstr, PARAMFLAG_FIN)],
        vec![param(wstr_ptr, PARAMFLAG_FOUT)],
        vec![param(wstr_ptr, PARAMFLAG_FIN | PARAMFLAG_FOUT)],
    ];
    // [out] LPWSTR by value: declined by the module, so never built
    let mut out_by_value = vec![vec![param(wstr, PARAMFLAG_FOUT)]];
    for (name, iid, record, methods) in [
        ("IMembers", &IID_MEMBERS, Some(rec), &mut members),
        ("IStrings", &IID_STRINGS, None, &mut strings),
        ("IOutByValue", &IID_OUT_BY_VALUE, None, &mut out_by_value),
    ] {
        let ti = lib.interface(name, iid, record, methods);
        println!("NDRTL {name} {}", proxy_format(ti, iid));
        release(ti);
    }
    release(rec);
}

fn run(on: bool) -> BTreeMap<String, String> {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "win_tests::dump",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]);
    if on {
        cmd.env("VMMATE_NDRTL", "1");
    } else {
        cmd.env_remove("VMMATE_NDRTL");
    }
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child (switch {on}) failed:\n{text}\n{err}"
    );
    text.lines()
        .filter_map(|l| l.split_once("NDRTL ").map(|(_, rest)| rest))
        .filter_map(|l| l.split_once(' '))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn strings_inside_structs_and_arrays_keep_wines_format() {
    let off = run(false);
    let on = run(true);
    assert!(
        off["IMembers"].starts_with("types "),
        "IMembers did not build: {}",
        off["IMembers"]
    );
    assert_eq!(
        off["IMembers"], on["IMembers"],
        "the switch changed a member's format"
    );
    assert!(
        off["IOutByValue"].starts_with("FAIL"),
        "{}",
        off["IOutByValue"]
    );
    assert!(
        on["IOutByValue"].starts_with("FAIL"),
        "[out] LPWSTR by value claimed: {}",
        on["IOutByValue"]
    );
    assert!(
        off["IStrings"].starts_with("FAIL"),
        "string parameters built with the switch off"
    );
    if on["IStrings"].starts_with("types ") {
        println!("vmmate glue active: IStrings built with VMMATE_NDRTL=1");
    } else {
        println!(
            "rpcrt4 without the vmmate glue or module: both sides compared, the glue not exercised"
        );
    }
}
