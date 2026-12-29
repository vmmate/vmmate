//! `VMMATE_METAL_MAX_COMPILE=1` (default off; docs/designs/metal-max-compile.md): every Metal
//! device this process creates gets `shouldMaximizeConcurrentCompilation` (macOS 13.3), so Metal
//! may run more than two compilation tasks at once. The default of two is not on Apple's
//! property pages: WWDC25 session 254 gives it ("Set the default thread count to 2 as this is the
//! maximum concurrency in OSs that don't support this property") and MoltenVK PR 1944 measured it
//! (M1 Pro: 2, 8 with the property set).
//!
//! Applied in [`Device::system_default`], the one place a device is created, once per device
//! object, with a `metal-compile: v1` line that both arms of an A/B carry. Both properties are
//! probed with `respondsToSelector:`, never assumed from an OS version.

use crate::{Device, Id, Sel};
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

/// The device the switch was last applied to. Holds one reference to it, so no other device can
/// get its address while it is compared against.
static APPLIED: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Whether `VMMATE_METAL_MAX_COMPILE=1` is set (read once).
fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        parse_switch(
            vmmate_brand::var("VMMATE_METAL_MAX_COMPILE")
                .ok()
                .as_deref(),
        )
    })
}

/// `VMMATE_METAL_MAX_COMPILE`: "1" on; unset or "0" off; anything else off, with a warning.
fn parse_switch(v: Option<&str>) -> bool {
    match v {
        Some("1") => true,
        None | Some("0") => false,
        Some(o) => {
            eprintln!("vmmate-gpu: VMMATE_METAL_MAX_COMPILE={o:?} is not 0 or 1: off");
            false
        }
    }
}

/// The `metal-compile:` line of one device: the compilation tasks Metal may run at once on it
/// (0: this macOS does not say) and whether the switch asked for more.
fn line(max_tasks: u32, switch: bool) -> String {
    format!(
        "vmmate-gpu: metal-compile: v1 max_tasks={max_tasks} switch={}",
        u8::from(switch)
    )
}

/// Applies the switch to a device [`Device::system_default`] returns and prints its line; a
/// device object seen before costs one retain and one release.
///
/// Devices are created inside Wine unix calls (vmmate-display `vmm_gpu_attach` and the layer
/// calls), where a fault in native code is swallowed: the `probing` line before the first
/// message is what a log then ends with. The device is marked before the probe, so one that
/// faulted is not probed again.
pub(crate) fn apply(dev: &Device) {
    let old = APPLIED.swap(crate::retain(dev.0), Ordering::AcqRel);
    crate::release(old);
    if old == dev.0 {
        return;
    }
    let on = enabled();
    eprintln!("vmmate-gpu: metal-compile: probing switch={}", u8::from(on));
    let tasks = if on {
        dev.maximize_concurrent_compilation()
    } else {
        dev.concurrent_compilation_tasks()
    };
    eprintln!("{}", line(tasks.unwrap_or(0), on));
}

impl Device {
    /// Sets `shouldMaximizeConcurrentCompilation` (macOS 13.3: Metal may use more CPU threads
    /// for compilation tasks) and returns the task count read back. None: the device has no such
    /// property and nothing was set, or it does not report its task count.
    pub(crate) fn maximize_concurrent_compilation(&self) -> Option<u32> {
        let setter = sel!("setShouldMaximizeConcurrentCompilation:");
        if !crate::sampler::responds(self.0, setter) {
            return None;
        }
        let set = msg!(unsafe extern "C" fn(Id, Sel, bool));
        // SAFETY: a live MTLDevice that answers the BOOL property's setter.
        unsafe { set(self.0, setter, true) };
        self.concurrent_compilation_tasks()
    }

    /// `maximumConcurrentCompilationTaskCount` (macOS 13.3): the compilation tasks Metal may run
    /// at once on this device. Without `shouldMaximizeConcurrentCompilation` that is 2 according
    /// to WWDC25 session 254 and MoltenVK PR 1944's measurement (see the module docs); Apple's
    /// property pages give no number. None: the device has no such property.
    pub(crate) fn concurrent_compilation_tasks(&self) -> Option<u32> {
        let getter = sel!("maximumConcurrentCompilationTaskCount");
        if !crate::sampler::responds(self.0, getter) {
            return None;
        }
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: a live MTLDevice that answers the NSUInteger property's getter.
        let n = unsafe { get(self.0, getter) };
        Some(u32::try_from(n).unwrap_or(u32::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_on_only_for_1() {
        assert!(parse_switch(Some("1")));
        assert!(!parse_switch(None));
        assert!(!parse_switch(Some("0")));
        for other in ["", "2", "on", "true", " 1", "1 "] {
            assert!(!parse_switch(Some(other)), "{other:?}");
        }
    }

    #[test]
    fn the_line_names_the_task_count_and_the_switch() {
        assert_eq!(
            line(2, false),
            "vmmate-gpu: metal-compile: v1 max_tasks=2 switch=0"
        );
        assert_eq!(
            line(8, true),
            "vmmate-gpu: metal-compile: v1 max_tasks=8 switch=1"
        );
        assert_eq!(
            line(0, true),
            "vmmate-gpu: metal-compile: v1 max_tasks=0 switch=1"
        );
    }

    /// On a device with the property (macOS 13.3 and later) the task count never drops when it
    /// is set, and is at least two (WWDC25 254's default). The property goes back to what it was,
    /// so the other tests in this binary compile as before; what the count does then, and whether
    /// a second `system_default` is the same object, are printed for metal-max-compile.md, not
    /// asserted.
    #[test]
    fn maximizing_never_lowers_the_task_count() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let Some(before) = dev.concurrent_compilation_tasks() else {
            assert_eq!(dev.maximize_concurrent_compilation(), None);
            eprintln!("no maximumConcurrentCompilationTaskCount on this macOS: skipped");
            return;
        };
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
        // SAFETY: the BOOL property's getter, on a device that has the property.
        let was = unsafe { get(dev.0, sel!("shouldMaximizeConcurrentCompilation")) };
        let after = dev
            .maximize_concurrent_compilation()
            .expect("the setter exists where the count does");
        assert!(after >= before && after >= 2, "{before} -> {after}");
        assert_eq!(dev.concurrent_compilation_tasks(), Some(after));
        let set = msg!(unsafe extern "C" fn(Id, Sel, bool));
        // SAFETY: the BOOL property's setter, as in maximize_concurrent_compilation.
        unsafe { set(dev.0, sel!("setShouldMaximizeConcurrentCompilation:"), was) };
        let same = Device::system_default().is_some_and(|d| d.0 == dev.0);
        eprintln!(
            "compilation tasks: {before} before (property {was}), {after} set, {:?} restored; \
             system_default is one object: {same}",
            dev.concurrent_compilation_tasks()
        );
    }
}
