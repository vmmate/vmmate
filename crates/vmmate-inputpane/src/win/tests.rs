//! Under Wine (x86_64, i686; scripts/wine-tests.py): the factory, the object, the QI ladder and
//! the reference counts, called as an app's CoCreateInstance reaches them.

use super::*;

#[repr(C)]
struct Fake {
    vt: &'static UnkVtbl,
    refs: AtomicU32,
}

static FAKE_VT: UnkVtbl = UnkVtbl {
    qi: fake_qi,
    add_ref: fake_add_ref,
    release: fake_release,
};

unsafe extern "system" fn fake_qi(
    _: *mut c_void,
    _: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the test passes a writable pointer.
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}

unsafe extern "system" fn fake_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: a live Fake of the test.
    unsafe { &*(this as *const Fake) }
        .refs
        .fetch_add(1, Ordering::SeqCst)
        + 1
}

unsafe extern "system" fn fake_release(this: *mut c_void) -> u32 {
    // SAFETY: a live Fake of the test.
    unsafe { &*(this as *const Fake) }
        .refs
        .fetch_sub(1, Ordering::SeqCst)
        - 1
}

fn fake() -> Box<Fake> {
    Box::new(Fake {
        vt: &FAKE_VT,
        refs: AtomicU32::new(1),
    })
}

fn refs(f: &Fake) -> u32 {
    f.refs.load(Ordering::SeqCst)
}

/// CoCreateInstance's path: DllGetClassObject(IClassFactory), CreateInstance(iid).
fn create(iid: &Guid) -> (Hresult, *mut c_void) {
    let mut cf = null_mut();
    // SAFETY: valid GUIDs and out pointer.
    let hr =
        unsafe { DllGetClassObject(&CLSID_FRAMEWORK_INPUT_PANE, &IID_ICLASS_FACTORY, &mut cf) };
    assert_eq!(hr, S_OK);
    // SAFETY: cf is the factory just returned.
    let vt = unsafe { &**(cf as *mut *const FactoryVtbl) };
    let mut out = null_mut();
    // SAFETY: the factory's own method, valid arguments.
    let hr = unsafe { (vt.create_instance)(cf, null_mut(), iid, &mut out) };
    // SAFETY: the factory's own method.
    unsafe { (vt.unk.release)(cf) };
    (hr, out)
}

fn vt(p: *mut c_void) -> &'static PaneVtbl {
    // SAFETY: p is a live pane of the test.
    unsafe { &**(p as *mut *const PaneVtbl) }
}

#[test]
fn class_object_only_for_the_input_pane() {
    let mut out = std::ptr::dangling_mut::<c_void>();
    let other = Guid::from_u128(0x12345678_0000_0000_0000_000000000000);
    // SAFETY: valid pointers.
    let hr = unsafe { DllGetClassObject(&other, &IID_ICLASS_FACTORY, &mut out) };
    assert_eq!(hr, CLASS_E_CLASSNOTAVAILABLE);
    assert!(out.is_null());
    // SAFETY: valid pointers.
    let hr = unsafe {
        DllGetClassObject(
            &CLSID_FRAMEWORK_INPUT_PANE,
            &IID_IFRAMEWORK_INPUT_PANE,
            &mut out,
        )
    };
    assert_eq!(hr, E_NOINTERFACE, "the class object is a factory");
    // SAFETY: a null out pointer is refused before it is written.
    let hr = unsafe { DllGetClassObject(&CLSID_FRAMEWORK_INPUT_PANE, &IID_IUNKNOWN, null_mut()) };
    assert_eq!(hr, E_POINTER);
    // SAFETY: no arguments.
    assert_eq!(unsafe { DllCanUnloadNow() }, S_FALSE);
}

#[test]
fn no_aggregation() {
    let mut cf = null_mut();
    assert_eq!(
        // SAFETY: valid pointers.
        unsafe { DllGetClassObject(&CLSID_FRAMEWORK_INPUT_PANE, &IID_IUNKNOWN, &mut cf) },
        S_OK
    );
    // SAFETY: cf is the factory.
    let vt = unsafe { &**(cf as *mut *const FactoryVtbl) };
    let mut out = std::ptr::dangling_mut::<c_void>();
    let outer = fake();
    let o = &*outer as *const Fake as *mut c_void;
    // SAFETY: the factory's method, valid arguments.
    let hr = unsafe { (vt.create_instance)(cf, o, &IID_IUNKNOWN, &mut out) };
    assert_eq!(hr, CLASS_E_NOAGGREGATION);
    assert!(out.is_null());
    // SAFETY: the factory's method.
    assert_eq!(unsafe { (vt.lock_server)(cf, 1) }, S_OK);
    assert_eq!(refs(&outer), 1, "the outer object is not touched");
}

#[test]
fn qi_ladder_and_release_counts() {
    let (hr, p) = create(&IID_IFRAMEWORK_INPUT_PANE);
    assert_eq!(hr, S_OK);
    let v = vt(p);
    let mut unk = null_mut();
    // SAFETY: p is live; valid arguments.
    assert_eq!(unsafe { (v.unk.qi)(p, &IID_IUNKNOWN, &mut unk) }, S_OK);
    assert_eq!(unk, p, "one identity");
    let mut none = std::ptr::dangling_mut::<c_void>();
    assert_eq!(
        // SAFETY: as above.
        unsafe { (v.unk.qi)(p, &IID_ICLASS_FACTORY, &mut none) },
        E_NOINTERFACE
    );
    assert!(none.is_null());
    // SAFETY: as above; two references held (create, QI).
    unsafe {
        assert_eq!((v.unk.add_ref)(p), 3);
        assert_eq!((v.unk.release)(p), 2);
        assert_eq!((v.unk.release)(unk), 1);
        assert_eq!((v.unk.release)(p), 0);
    }
    let (hr, p) = create(&IID_IUNKNOWN);
    assert_eq!(hr, S_OK);
    // SAFETY: the one reference.
    assert_eq!(unsafe { (vt(p).unk.release)(p) }, 0);
    let (hr, p) = create(&IID_ICLASS_FACTORY);
    assert_eq!((hr, p), (E_NOINTERFACE, null_mut()));
}

#[test]
fn advise_keeps_the_handler_until_unadvise() {
    let (_, p) = create(&IID_IFRAMEWORK_INPUT_PANE);
    let v = vt(p);
    let h1 = fake();
    let h2 = fake();
    let (a, b) = (
        &*h1 as *const Fake as *mut c_void,
        &*h2 as *const Fake as *mut c_void,
    );
    let (mut c1, mut c2) = (0u32, 0u32);
    // SAFETY: p live; the handlers are live fakes; the cookies writable.
    unsafe {
        assert_eq!((v.advise)(p, null_mut(), a, &mut c1), S_OK);
        assert_eq!(
            (v.advise_with_hwnd)(p, 0x1234 as *mut c_void, b, &mut c2),
            S_OK
        );
    }
    assert!(c1 != 0 && c2 != 0 && c1 != c2);
    assert_eq!((refs(&h1), refs(&h2)), (2, 2), "each handler is kept");
    // SAFETY: as above.
    unsafe {
        assert_eq!((v.unadvise)(p, c1), S_OK);
        assert_eq!((v.unadvise)(p, c1), E_INVALIDARG, "a cookie is valid once");
        assert_eq!((v.unadvise)(p, 0), E_INVALIDARG);
    }
    assert_eq!(refs(&h1), 1, "released on Unadvise");
    // SAFETY: the last reference: the pane releases the handler it still holds.
    assert_eq!(unsafe { (v.unk.release)(p) }, 0);
    assert_eq!(refs(&h2), 1, "released with the pane");
}

#[test]
fn null_arguments_and_location() {
    let (_, p) = create(&IID_IFRAMEWORK_INPUT_PANE);
    let v = vt(p);
    let h = fake();
    let hp = &*h as *const Fake as *mut c_void;
    let mut c = 7u32;
    let mut r = Rect {
        left: 1,
        top: 2,
        right: 3,
        bottom: 4,
    };
    // SAFETY: p live; each null pointer is refused before use.
    unsafe {
        assert_eq!((v.advise)(p, null_mut(), hp, null_mut()), E_POINTER);
        assert_eq!((v.advise)(p, null_mut(), null_mut(), &mut c), E_POINTER);
        assert_eq!(c, 0, "the cookie is cleared on failure");
        assert_eq!((v.location)(p, null_mut()), E_POINTER);
        assert_eq!((v.location)(p, &mut r), S_OK);
        assert_eq!((v.unk.qi)(p, &IID_IUNKNOWN, null_mut()), E_POINTER);
    }
    assert_eq!(r, Rect::default(), "an empty rectangle");
    assert_eq!(refs(&h), 1, "a refused Advise keeps nothing");
    // SAFETY: the one reference.
    assert_eq!(unsafe { (v.unk.release)(p) }, 0);
}
