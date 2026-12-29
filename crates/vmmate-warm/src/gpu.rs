//! What the engine's MoltenVK reports for the GPU (`--gpu`): the facts win32u's
//! `get_vulkan_gpus` reads (VkPhysicalDeviceProperties vendor/device id and name,
//! VkPhysicalDeviceIDProperties deviceUUID, the device-local heaps), printed as the
//! controller's `VMMATE_GPU` line so it can compare its native computation.

use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

type GetProc = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type CreateInstance =
    unsafe extern "C" fn(*const InstanceInfo, *const c_void, *mut *mut c_void) -> i32;
type EnumDevices = unsafe extern "C" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32;
type Props2 = unsafe extern "C" fn(*mut c_void, *mut Properties2);
type MemProps = unsafe extern "C" fn(*mut c_void, *mut MemoryProperties);

#[repr(C)]
struct AppInfo {
    s_type: u32,
    next: *const c_void,
    app: *const c_char,
    app_version: u32,
    engine: *const c_char,
    engine_version: u32,
    api: u32,
}

#[repr(C)]
struct InstanceInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    app: *const AppInfo,
    layers: u32,
    layer_names: *const *const c_char,
    extensions: u32,
    extension_names: *const *const c_char,
}

#[repr(C)]
struct IdProperties {
    s_type: u32,
    next: *mut c_void,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
    luid: [u8; 8],
    node_mask: u32,
    luid_valid: u32,
}

/// VkPhysicalDeviceProperties2 with the head of VkPhysicalDeviceProperties spelled out and
/// room for the rest (limits, sparse properties: < 1 KB).
#[repr(C)]
struct Properties2 {
    s_type: u32,
    next: *mut c_void,
    api: u32,
    driver: u32,
    vendor: u32,
    device: u32,
    device_type: u32,
    name: [u8; 256],
    rest: [u64; 512],
}

/// VkPhysicalDeviceMemoryProperties: 32 types (8 bytes each), then 16 heaps (size, flags).
#[repr(C)]
struct MemoryProperties {
    type_count: u32,
    types: [[u32; 2]; 32],
    heap_count: u32,
    heaps: [(u64, u32, u32); 16],
}

const STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
const STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: u32 = 1_000_059_001;
const STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES: u32 = 1_000_071_004;
const MEMORY_HEAP_DEVICE_LOCAL: u32 = 1;

pub fn moltenvk_identity(lib: &Path) -> Option<String> {
    let path = CString::new(lib.as_os_str().as_bytes()).ok()?;
    // SAFETY: Vulkan through MoltenVK's entry point, every struct laid out as the Vulkan
    // headers define it for x86_64; output arrays sized by the counts passed.
    unsafe {
        let h = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if h.is_null() {
            return None;
        }
        let gipa = libc::dlsym(h, c"vkGetInstanceProcAddr".as_ptr());
        if gipa.is_null() {
            return None;
        }
        let gipa: GetProc = std::mem::transmute(gipa);
        let create = gipa(std::ptr::null_mut(), c"vkCreateInstance".as_ptr());
        if create.is_null() {
            return None;
        }
        let create: CreateInstance = std::mem::transmute(create);
        let ext = [c"VK_KHR_get_physical_device_properties2".as_ptr()];
        let app = AppInfo {
            s_type: 0,
            next: std::ptr::null(),
            app: c"vmmate-warm".as_ptr(),
            app_version: 1,
            engine: c"vmmate".as_ptr(),
            engine_version: 1,
            api: (1 << 22) | (1 << 12),
        };
        let info = InstanceInfo {
            s_type: STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            next: std::ptr::null(),
            flags: 0,
            app: &app,
            layers: 0,
            layer_names: std::ptr::null(),
            extensions: 1,
            extension_names: ext.as_ptr(),
        };
        let mut inst = std::ptr::null_mut();
        if create(&info, std::ptr::null(), &mut inst) != 0 || inst.is_null() {
            return None;
        }
        let get = |name: &CStr| {
            let f = gipa(inst, name.as_ptr());
            (!f.is_null()).then_some(f)
        };
        let enumerate: EnumDevices = std::mem::transmute(get(c"vkEnumeratePhysicalDevices")?);
        let props2: Props2 = std::mem::transmute(get(c"vkGetPhysicalDeviceProperties2KHR")?);
        let mem: MemProps = std::mem::transmute(get(c"vkGetPhysicalDeviceMemoryProperties")?);
        let mut devs = [std::ptr::null_mut(); 4];
        let mut n = devs.len() as u32;
        if enumerate(inst, &mut n, devs.as_mut_ptr()) != 0 || n != 1 {
            return None;
        }
        let mut id: IdProperties = std::mem::zeroed();
        id.s_type = STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
        let mut p: Box<Properties2> = Box::new(std::mem::zeroed());
        p.s_type = STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        p.next = (&mut id as *mut IdProperties).cast();
        props2(devs[0], &mut *p);
        let mut m: MemoryProperties = std::mem::zeroed();
        mem(devs[0], &mut m);
        let memory: u64 = m.heaps[..(m.heap_count as usize).min(16)]
            .iter()
            .filter(|h| h.1 & MEMORY_HEAP_DEVICE_LOCAL != 0)
            .map(|h| h.0)
            .sum();
        let name_len = p.name.iter().position(|&b| b == 0).unwrap_or(p.name.len());
        let name = std::str::from_utf8(&p.name[..name_len]).ok()?;
        let uuid: String = id.device_uuid.iter().map(|b| format!("{b:02x}")).collect();
        Some(format!(
            "{:x}:{:x}:{uuid}:{memory}:{name}",
            p.vendor, p.device
        ))
    }
}
