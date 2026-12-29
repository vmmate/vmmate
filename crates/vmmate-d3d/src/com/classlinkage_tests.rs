//! Cross-architecture COM tests of [`ClassLinkage`] (`ID3D11Device::CreateClassLinkage`):
//! creation succeeds, `GetDevice` returns the same device, private data round-trips,
//! `GetClassInstance` / `CreateClassInstance` keep the `E_NOTIMPL` default (and null out
//! pointers answer `E_INVALIDARG`), and the device reference count returns after release.

use super::release_tests::device;
use super::*;

fn refcount(u: &IUnknown) -> u32 {
    // SAFETY: balanced AddRef/Release pair on a live COM object.
    unsafe {
        (Interface::vtable(u).AddRef)(u.as_raw());
        (Interface::vtable(u).Release)(u.as_raw())
    }
}

#[test]
fn create_class_linkage_device_private_data_and_refs() {
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let dev_unk: IUnknown = dev.cast().expect("IUnknown");
    let before = refcount(&dev_unk);

    // SAFETY: vtable call with null out pointer guarded by retval_guards.
    let null_hr =
        unsafe { (Interface::vtable(&dev).CreateClassLinkage)(dev.as_raw(), std::ptr::null_mut()) };
    assert_eq!(null_hr, E_INVALIDARG);
    assert_eq!(refcount(&dev_unk), before);

    // SAFETY: plain COM call on live device.
    let linkage = unsafe { dev.CreateClassLinkage() }.expect("CreateClassLinkage");
    assert_eq!(refcount(&dev_unk), before + 1);

    // SAFETY: plain COM call on live class linkage.
    let got = unsafe { linkage.GetDevice() }.expect("GetDevice");
    assert_eq!(got.cast::<IUnknown>().unwrap().as_raw(), dev_unk.as_raw());
    assert_eq!(refcount(&dev_unk), before + 2);
    drop(got);
    assert_eq!(refcount(&dev_unk), before + 1);

    let guid = GUID::from_u128(0x2233_4455_6677_8899_aabb_ccdd_eeff_0011);
    let payload = [0x12u8, 0x34, 0x56, 0x78];
    // SAFETY: valid guid and 4-byte payload.
    unsafe { linkage.SetPrivateData(&guid, payload.len() as u32, Some(payload.as_ptr().cast())) }
        .expect("SetPrivateData");
    let mut out = [0u8; 4];
    let mut size = out.len() as u32;
    // SAFETY: valid guid and 4-byte output buffer.
    unsafe { linkage.GetPrivateData(&guid, &mut size, Some(out.as_mut_ptr().cast())) }
        .expect("GetPrivateData");
    assert_eq!(size, 4);
    assert_eq!(out, payload);

    // SAFETY: valid C string name; shader interfaces stay unsupported.
    let err = unsafe { linkage.GetClassInstance(s!("c"), 0) }.unwrap_err();
    assert_eq!(err.code(), E_NOTIMPL);
    // SAFETY: valid C string name; shader interfaces stay unsupported.
    let err = unsafe { linkage.CreateClassInstance(s!("c"), 0, 0, 0, 0) }.unwrap_err();
    assert_eq!(err.code(), E_NOTIMPL);
    // SAFETY: vtable call with null out pointer guarded by retval_guards.
    let null_gci = unsafe {
        (Interface::vtable(&linkage).GetClassInstance)(
            linkage.as_raw(),
            s!("c"),
            0,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(null_gci, E_INVALIDARG);

    drop(linkage);
    assert_eq!(refcount(&dev_unk), before);

    // Linkage keeps the device alive after the app releases its own device and context.
    // SAFETY: plain COM call on live device.
    let linkage2 = unsafe { dev.CreateClassLinkage() }.expect("CreateClassLinkage");
    drop(dev_unk);
    drop(_ctx);
    drop(dev);
    // SAFETY: linkage still holds a real reference on the device.
    let revived = unsafe { linkage2.GetDevice() }.expect("GetDevice after device drop");
    drop(revived);
    drop(linkage2);
}
