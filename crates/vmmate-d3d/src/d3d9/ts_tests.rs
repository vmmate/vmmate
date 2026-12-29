//! D3D9 timestamp queries (TIMESTAMP, TIMESTAMPDISJOINT, TIMESTAMPFREQ): absent with the switch off; with
//! it on and no clock answer (CPU times): sizes, Issue rules, values. Windows target; runs under Wine with winemagic.drv (skipped without it).

use super::*;
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
};

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn device() -> IDirect3DDevice9 {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_d3d9_ts"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    let h = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_d3d9_ts"),
            w!("d3d9"),
            WINDOW_STYLE(0x00CF_0000),
            0,
            0,
            320,
            240,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window");
    let d3d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    let mut pp = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 64,
        BackBufferHeight: 64,
        BackBufferFormat: D3DFORMAT(22),
        BackBufferCount: 1,
        SwapEffect: D3DSWAPEFFECT(1),
        hDeviceWindow: h,
        Windowed: true.into(),
        ..Default::default()
    };
    let mut dev = None;
    // SAFETY: plain COM call; D3DCREATE_SOFTWARE_VERTEXPROCESSING.
    unsafe { d3d.CreateDevice(0, D3DDEVTYPE(1), h, 0x20, &mut pp, &mut dev) }.unwrap();
    dev.unwrap()
}

/// GetData until it wrote a non-zero result (S_FALSE is a success code in windows-rs too).
fn read(q: &IDirect3DQuery9, out: &mut [u8]) {
    let t = Instant::now();
    loop {
        out.fill(0);
        // SAFETY: `out` holds the bytes passed; D3DGETDATA_FLUSH.
        unsafe { q.GetData(out.as_mut_ptr().cast(), out.len() as u32, 1) }.expect("GetData");
        if out.iter().any(|&b| b != 0) {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "query never completed"
        );
    }
}

#[test]
fn d3d9_timestamp_queries() {
    // a D3D9 device needs a window, which needs winemagic.drv (the display) as the other device tests
    if !crate::com::executor_or_skip("d3d9_timestamp_queries") {
        return;
    }
    let dev = device();
    use crate::recorder::ts::tests::force_on;
    force_on(false);
    // SAFETY: plain COM calls.
    unsafe {
        for ty in [10, 11, 12] {
            let hr =
                (Interface::vtable(&dev).CreateQuery)(dev.as_raw(), D3DQUERYTYPE(ty), null_mut());
            assert_eq!(
                hr, D3DERR_NOTAVAILABLE,
                "type {ty}: absent with the switch off"
            );
        }
        force_on(true);
        for ty in [10, 11, 12] {
            let hr =
                (Interface::vtable(&dev).CreateQuery)(dev.as_raw(), D3DQUERYTYPE(ty), null_mut());
            assert_eq!(hr, S_OK, "type {ty} supported");
        }
        let ts = dev.CreateQuery(D3DQUERYTYPE(10)).unwrap();
        let dj = dev.CreateQuery(D3DQUERYTYPE(11)).unwrap();
        let fq = dev.CreateQuery(D3DQUERYTYPE(12)).unwrap();
        assert_eq!(
            (ts.GetDataSize(), dj.GetDataSize(), fq.GetDataSize()),
            (8, 4, 8)
        );
        assert_eq!(
            ts.Issue(2),
            Err(D3DERR_INVALIDCALL.into()),
            "TIMESTAMP: no BEGIN"
        );
        assert_eq!(
            fq.Issue(2),
            Err(D3DERR_INVALIDCALL.into()),
            "TIMESTAMPFREQ: no BEGIN"
        );
        // a TIMESTAMPDISJOINT bracket around two timestamps 2 ms apart: (first, second, disjoint)
        let bracket = || {
            dj.Issue(2).unwrap();
            ts.Issue(1).unwrap();
            let mut a = [0u8; 8];
            read(&ts, &mut a);
            std::thread::sleep(Duration::from_millis(2));
            ts.Issue(1).unwrap();
            let mut b = [0u8; 8];
            read(&ts, &mut b);
            dj.Issue(1).unwrap();
            let mut d = [0u8; 4];
            assert!(dj.GetData(d.as_mut_ptr().cast(), 4, 1).is_ok());
            (
                u64::from_le_bytes(a),
                u64::from_le_bytes(b),
                u32::from_le_bytes(d) != 0,
            )
        };
        // a timestamp taken before the device took the executor's clock answer (the mode still
        // undecided) makes its bracket disjoint, as Direct3D allows: brackets are retried for as long
        // as D3D12's GetTimestampFrequency waits for that decision (com/tsq.rs DECIDE, 500 ms; the
        // executor measures its rate in about 100 ms)
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut n = 0;
        let first = loop {
            n += 1;
            let (a, b, disjoint) = bracket();
            if !disjoint {
                break (a, b);
            }
            eprintln!("d3d9_timestamp_queries: bracket {n} disjoint");
            assert!(
                Instant::now() < deadline,
                "not disjoint: no clean bracket in 500 ms ({n} brackets)"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        // once the mode is decided no bracket is disjoint: a bracket that is only sometimes
        // disjoint (a GPU slot left unwritten) fails here
        let mut clean = vec![first];
        for k in 1..=2 {
            let (a, b, disjoint) = bracket();
            assert!(
                !disjoint,
                "bracket {k} after the first clean one (bracket {n}) disjoint"
            );
            clean.push((a, b));
        }
        for (a, b) in clean {
            assert!(b >= a + 1_000_000, "{a} -> {b}: 2 ms apart in nanoseconds");
        }
        fq.Issue(1).unwrap();
        let mut f = [0u8; 8];
        read(&fq, &mut f);
        let mut small = [0u8; 4];
        assert!(
            ts.GetData(small.as_mut_ptr().cast(), 4, 1).is_err(),
            "8 bytes needed"
        );
        assert_eq!(u64::from_le_bytes(f), 1_000_000_000);
    }
    force_on(false);
}
