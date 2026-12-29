//! Runs the shader's own source on the CPU, compiled as C++ with the few Metal names it uses, and
//! compares every byte with a plain loop.
#![cfg(target_os = "macos")]

use std::ffi::{CString, c_void};
use std::path::Path;
use std::process::Command;

use vmmate_gpuclear::{BufferView, ClearParams, ClearPlan, ClearValue, ViewFormat, plan_clear};

const SHIM: &str = "
typedef unsigned char uchar;
typedef unsigned int uint;
typedef uint uint2 __attribute__((ext_vector_type(2)));
typedef uint uint4 __attribute__((ext_vector_type(4)));
#define device
#define constant const
#define kernel extern \"C\"
namespace metal {}
";

type Kernel = unsafe extern "C" fn(*mut u8, *const ClearParams, u32);

fn compile() -> Kernel {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("shader_on_cpu");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("metal_stdlib"), SHIM).unwrap();
    let lib = dir.join("clear.dylib");
    let out = Command::new("xcrun")
        .args(["clang++", "-std=c++17", "-O1", "-fno-exceptions"])
        .args(["-Wno-unknown-attributes", "-dynamiclib", "-x", "c++"])
        .arg("-I")
        .arg(&dir)
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/clear.metal"))
        .arg("-o")
        .arg(&lib)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let path = CString::new(lib.to_str().unwrap()).unwrap();
    // SAFETY: loads the library just built, which has no initialisers, and never unloads it; the
    // kernel's parameters are a pointer, a reference and a 32-bit number.
    unsafe {
        let handle = libc::dlopen(path.as_ptr(), libc::RTLD_NOW);
        assert!(!handle.is_null());
        let f = libc::dlsym(handle, c"vmmate_clear_buffer".as_ptr());
        assert!(!f.is_null());
        std::mem::transmute::<*mut c_void, Kernel>(f)
    }
}

#[repr(C, align(16))]
struct Buffer([u8; 256]);

#[test]
fn the_shader_writes_exactly_the_view() {
    let kernel = compile();
    let value = ClearValue::Uint([0x0403_0201, 0x0807_0605, 0x0c0b_0a09, 0x100f_0e0d]);
    // elements of 1, 2, 4, 8, 12 and 16 bytes
    for dxgi in [62, 57, 42, 17, 7, 3] {
        let size = vmmate_gpuclear::Pattern::new(ViewFormat::Typed(dxgi), value)
            .unwrap()
            .bytes()
            .to_vec();
        for offset in 0..33u64 {
            for elements in 1..=(200 / size.len() as u64) {
                let len = elements * size.len() as u64;
                let format = ViewFormat::Typed(dxgi);
                let view = BufferView {
                    format,
                    offset,
                    len,
                };
                // a one-byte pattern on an aligned range is a fill, so force the shader here
                let plan = match plan_clear(view, 256, value).unwrap() {
                    ClearPlan::Fill { .. } => ClearPlan::Compute {
                        offset,
                        len,
                        pattern: vmmate_gpuclear::Pattern::new(format, value).unwrap(),
                    },
                    p => p,
                };
                let mut got = Buffer([0xee; 256]);
                for d in plan.dispatches() {
                    // backwards: the threads of a dispatch have no order
                    for i in (0..d.threads as u32).rev() {
                        // SAFETY: the plan lies inside the buffer, and the buffer is aligned to 16.
                        unsafe {
                            let at = got.0.as_mut_ptr().add(d.bind_offset as usize);
                            kernel(at, &d.params, i);
                        }
                    }
                }
                let mut want = [0xee; 256];
                for k in 0..len as usize {
                    want[offset as usize + k] = size[k % size.len()];
                }
                assert_eq!(got.0, want, "format {dxgi} at {offset}, {len} bytes");
            }
        }
    }
}
