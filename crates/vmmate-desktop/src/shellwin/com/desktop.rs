// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/explorer/desktop.c
//   Copyright 2006 Alexandre Julliard
//   Copyright 2013 Hans Leidekker for CodeWeavers
//! The desktop's entry in ShellWindows (`VMMATE_SHELLWIN_DESKTOP=1`, default off;
//! docs/designs/shellwin-desktop.md).
//!
//! `FindWindowSW(SWC_DESKTOP, SWFO_NEEDDISPATCH)` answers S_OK, the desktop window and the
//! desktop's browser object, as Windows' explorer does: an `IWebBrowser2` (its IDispatch through
//! SHDocVw's type information) and `IServiceProvider`, whose `SID_STopLevelBrowser` (and
//! `SID_SShellBrowser`) service is the desktop's shell browser, a COM object of its own
//! (`IShellBrowser`, `IOleWindow`; no IDispatch, no IWebBrowser2). Its `QueryActiveShellView`
//! gives the desktop folder's view (shell32's, made on first use without a window), whose
//! `GetItemObject(SVGIO_BACKGROUND)` is the folder view's automation object: the path apps take
//! to reach the shell (`IShellFolderViewDual::Application` -> `IShellDispatch2::ShellExecute`
//! in the desktop process).
//!
//! Each object holds the server (`Hold`): an on-demand server stays while an app holds one; once
//! it hands out the view it stays until the environment's last app exits (`pin_for_environment`:
//! shell32's objects reached through the view hold nothing of ours). A
//! browser is made per `FindWindowSW` call; one browser always hands out the same shell browser,
//! and that the same view.
//!
//! Left out: navigation, window geometry and bars (`E_NOTIMPL`), `Refresh` and `Document` (also
//! `E_NOTIMPL`, as Wine 11.0's explorer answers; Windows answers both).

use super::{
    CO_E_SERVER_STOPPING, Hold, TypeInfo, dispatch_ids, dispatch_invoke, patch_slots,
    pin_for_environment, proc, saved_slot, shdocvw_info,
};
use std::ffi::c_void;
use std::sync::atomic::AtomicUsize;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, HWND, LPARAM, LRESULT, SHANDLE_PTR,
    VARIANT_BOOL, WPARAM,
};
use windows::Win32::System::Com::{
    DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO, IDispatch, IDispatch_Impl, IServiceProvider,
    IServiceProvider_Impl, IStream, ITypeInfo,
};
use windows::Win32::System::Ole::{
    IOleWindow_Impl, IOleWindow_Vtbl, OLECMDEXECOPT, OLECMDF, OLECMDID, OLEMENUGROUPWIDTHS,
    READYSTATE,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Controls::TBBUTTON;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    IShellBrowser, IShellBrowser_Impl, IShellBrowser_Vtbl, IShellFolder, IShellView,
    IWebBrowser_Impl, IWebBrowser2, IWebBrowser2_Impl, IWebBrowser2_Vtbl, IWebBrowserApp_Impl,
};
use windows::Win32::UI::WindowsAndMessaging::{GetDesktopWindow, HMENU, MSG};
use windows::core::{BOOL, BSTR, GUID, HRESULT, Interface, PCWSTR, Ref, Result, implement};
use windows_core::IUnknownImpl;

/// The switch, read once per process (the desktop and an on-demand server inherit it).
pub(super) fn entry_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        crate::shellwin::desktop_entry_switch(
            std::env::var("VMMATE_SHELLWIN_DESKTOP").ok().as_deref(),
        )
    })
}

static BROWSER_INFO: OnceLock<Option<TypeInfo>> = OnceLock::new();

fn browser_info() -> Option<&'static ITypeInfo> {
    shdocvw_info(&BROWSER_INFO, &IWebBrowser2::IID, "IWebBrowser2")
}

fn desktop_window() -> HWND {
    // SAFETY: GetDesktopWindow takes no arguments.
    unsafe { GetDesktopWindow() }
}

fn not_impl<T>() -> Result<T> {
    Err(E_NOTIMPL.into())
}

// Null out-pointer guards for the slots that write on success (see `out_guard!`): one set per
// vtable, since each guard saves its own original.
out_guard!(g_wb_type_info_count, O_WB_TYPE_INFO_COUNT, E_INVALIDARG, (), out: *mut c_void);
out_guard!(g_wb_type_info, O_WB_TYPE_INFO, E_INVALIDARG, (a: u32, b: u32), out: *mut c_void);
out_guard!(g_wb_application, O_WB_APPLICATION, E_POINTER, (), out: *mut c_void);
out_guard!(g_wb_hwnd, O_WB_HWND, E_POINTER, (), out: *mut c_void);
out_guard!(g_sb_window, O_SB_WINDOW, E_POINTER, (), out: *mut c_void);
out_guard!(g_sb_view, O_SB_VIEW, E_POINTER, (), out: *mut c_void);

/// The desktop's browser object (`IWebBrowser2`, `IServiceProvider`).
#[implement(IWebBrowser2, IServiceProvider)]
pub(super) struct DesktopBrowser {
    _hold: Hold,
    shell: Mutex<Option<IShellBrowser>>,
}

impl DesktopBrowser {
    /// A new browser object as the IDispatch `FindWindowSW` hands out (its IWebBrowser2).
    pub(super) fn com() -> Result<IDispatch> {
        use std::mem::offset_of;
        let hold = Hold::new().ok_or(windows::core::Error::from(CO_E_SERVER_STOPPING))?;
        let wb: IWebBrowser2 = Self {
            _hold: hold,
            shell: Mutex::new(None),
        }
        .into();
        patch_slots(
            wb.as_raw(),
            &[
                (
                    offset_of!(IWebBrowser2_Vtbl, base__.base__.base__.GetTypeInfoCount),
                    g_wb_type_info_count as *const () as usize,
                    &O_WB_TYPE_INFO_COUNT,
                ),
                (
                    offset_of!(IWebBrowser2_Vtbl, base__.base__.base__.GetTypeInfo),
                    g_wb_type_info as *const () as usize,
                    &O_WB_TYPE_INFO,
                ),
                (
                    offset_of!(IWebBrowser2_Vtbl, base__.base__.Application),
                    g_wb_application as *const () as usize,
                    &O_WB_APPLICATION,
                ),
                (
                    offset_of!(IWebBrowser2_Vtbl, base__.HWND),
                    g_wb_hwnd as *const () as usize,
                    &O_WB_HWND,
                ),
            ],
        );
        wb.cast()
    }

    /// The browser's shell browser, made on first use.
    fn shell_browser(&self) -> Result<IShellBrowser> {
        let mut s = self.shell.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sb) = s.as_ref() {
            return Ok(sb.clone());
        }
        let sb = DesktopShellBrowser::com()?;
        *s = Some(sb.clone());
        Ok(sb)
    }
}

impl IDispatch_Impl for DesktopBrowser_Impl {
    fn GetTypeInfoCount(&self) -> Result<u32> {
        Ok(browser_info().is_some() as u32)
    }

    fn GetTypeInfo(&self, itinfo: u32, _lcid: u32) -> Result<ITypeInfo> {
        match browser_info() {
            Some(t) if itinfo == 0 => Ok(t.clone()),
            _ => Err(windows::Win32::Foundation::DISP_E_BADINDEX.into()),
        }
    }

    fn GetIDsOfNames(
        &self,
        _riid: *const GUID,
        names: *const PCWSTR,
        n: u32,
        _lcid: u32,
        ids: *mut i32,
    ) -> Result<()> {
        dispatch_ids(browser_info(), names, n, ids)
    }

    fn Invoke(
        &self,
        id: i32,
        _riid: *const GUID,
        _lcid: u32,
        flags: DISPATCH_FLAGS,
        params: *const DISPPARAMS,
        result: *mut VARIANT,
        excep: *mut EXCEPINFO,
        argerr: *mut u32,
    ) -> Result<()> {
        let me = self.as_interface::<IWebBrowser2>();
        dispatch_invoke(
            browser_info(),
            me.as_raw(),
            id,
            flags,
            params,
            result,
            excep,
            argerr,
        )
    }
}

impl IServiceProvider_Impl for DesktopBrowser_Impl {
    fn QueryService(
        &self,
        service: *const GUID,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if out.is_null() || riid.is_null() || service.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: out is the caller's non-null out pointer.
        unsafe { *out = std::ptr::null_mut() };
        // SAFETY: service is the caller's non-null GUID.
        if !crate::shellwin::browser_service(unsafe { *service }.to_u128()) {
            return Err(E_NOINTERFACE.into());
        }
        let sb = self.shell_browser()?;
        // SAFETY: riid and out are the caller's (non-null, checked); QueryInterface fills out.
        unsafe { sb.query(riid, out) }.ok()
    }
}

impl IWebBrowser_Impl for DesktopBrowser_Impl {
    fn GoBack(&self) -> Result<()> {
        not_impl()
    }
    fn GoForward(&self) -> Result<()> {
        not_impl()
    }
    fn GoHome(&self) -> Result<()> {
        not_impl()
    }
    fn GoSearch(&self) -> Result<()> {
        not_impl()
    }
    fn Navigate(
        &self,
        _url: &BSTR,
        _flags: *const VARIANT,
        _frame: *const VARIANT,
        _post: *const VARIANT,
        _headers: *const VARIANT,
    ) -> Result<()> {
        not_impl()
    }
    fn Refresh(&self) -> Result<()> {
        not_impl()
    }
    fn Refresh2(&self, _level: *const VARIANT) -> Result<()> {
        not_impl()
    }
    fn Stop(&self) -> Result<()> {
        not_impl()
    }
    fn Application(&self) -> Result<IDispatch> {
        // the IDispatch FindWindowSW handed out (this IWebBrowser2), so the caller's proxies
        // compare equal
        self.as_interface::<IWebBrowser2>().cast()
    }
    fn Parent(&self) -> Result<IDispatch> {
        not_impl()
    }
    fn Container(&self) -> Result<IDispatch> {
        not_impl()
    }
    fn Document(&self) -> Result<IDispatch> {
        not_impl()
    }
    fn TopLevelContainer(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn Type(&self) -> Result<BSTR> {
        not_impl()
    }
    fn Left(&self) -> Result<i32> {
        not_impl()
    }
    fn SetLeft(&self, _v: i32) -> Result<()> {
        not_impl()
    }
    fn Top(&self) -> Result<i32> {
        not_impl()
    }
    fn SetTop(&self, _v: i32) -> Result<()> {
        not_impl()
    }
    fn Width(&self) -> Result<i32> {
        not_impl()
    }
    fn SetWidth(&self, _v: i32) -> Result<()> {
        not_impl()
    }
    fn Height(&self) -> Result<i32> {
        not_impl()
    }
    fn SetHeight(&self, _v: i32) -> Result<()> {
        not_impl()
    }
    fn LocationName(&self) -> Result<BSTR> {
        not_impl()
    }
    fn LocationURL(&self) -> Result<BSTR> {
        not_impl()
    }
    fn Busy(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
}

impl IWebBrowserApp_Impl for DesktopBrowser_Impl {
    fn Quit(&self) -> Result<()> {
        not_impl()
    }
    fn ClientToWindow(&self, _cx: *mut i32, _cy: *mut i32) -> Result<()> {
        not_impl()
    }
    fn PutProperty(&self, _p: &BSTR, _v: &VARIANT) -> Result<()> {
        not_impl()
    }
    fn GetProperty(&self, _p: &BSTR) -> Result<VARIANT> {
        not_impl()
    }
    fn Name(&self) -> Result<BSTR> {
        not_impl()
    }
    fn HWND(&self) -> Result<SHANDLE_PTR> {
        Ok(SHANDLE_PTR(desktop_window().0 as isize))
    }
    fn FullName(&self) -> Result<BSTR> {
        not_impl()
    }
    fn Path(&self) -> Result<BSTR> {
        not_impl()
    }
    fn Visible(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetVisible(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn StatusBar(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetStatusBar(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn StatusText(&self) -> Result<BSTR> {
        not_impl()
    }
    fn SetStatusText(&self, _t: &BSTR) -> Result<()> {
        not_impl()
    }
    fn ToolBar(&self) -> Result<i32> {
        not_impl()
    }
    fn SetToolBar(&self, _v: i32) -> Result<()> {
        not_impl()
    }
    fn MenuBar(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetMenuBar(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn FullScreen(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetFullScreen(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
}

impl IWebBrowser2_Impl for DesktopBrowser_Impl {
    fn Navigate2(
        &self,
        _url: *const VARIANT,
        _flags: *const VARIANT,
        _frame: *const VARIANT,
        _post: *const VARIANT,
        _headers: *const VARIANT,
    ) -> Result<()> {
        not_impl()
    }
    fn QueryStatusWB(&self, _cmd: OLECMDID) -> Result<OLECMDF> {
        not_impl()
    }
    fn ExecWB(
        &self,
        _cmd: OLECMDID,
        _opt: OLECMDEXECOPT,
        _in: *const VARIANT,
        _out: *mut VARIANT,
    ) -> Result<()> {
        not_impl()
    }
    fn ShowBrowserBar(
        &self,
        _clsid: *const VARIANT,
        _show: *const VARIANT,
        _size: *const VARIANT,
    ) -> Result<()> {
        not_impl()
    }
    fn ReadyState(&self) -> Result<READYSTATE> {
        not_impl()
    }
    fn Offline(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetOffline(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn Silent(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetSilent(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn RegisterAsBrowser(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetRegisterAsBrowser(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn RegisterAsDropTarget(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetRegisterAsDropTarget(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn TheaterMode(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetTheaterMode(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn AddressBar(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetAddressBar(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
    fn Resizable(&self) -> Result<VARIANT_BOOL> {
        not_impl()
    }
    fn SetResizable(&self, _v: VARIANT_BOOL) -> Result<()> {
        not_impl()
    }
}

/// The desktop's shell browser (`IShellBrowser`, `IOleWindow`), a COM object of its own.
#[implement(IShellBrowser)]
struct DesktopShellBrowser {
    _hold: Hold,
    view: Mutex<Option<IShellView>>,
}

type SHGetDesktopFolder = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;

impl DesktopShellBrowser {
    fn com() -> Result<IShellBrowser> {
        use std::mem::offset_of;
        let hold = Hold::new().ok_or(windows::core::Error::from(CO_E_SERVER_STOPPING))?;
        let sb: IShellBrowser = Self {
            _hold: hold,
            view: Mutex::new(None),
        }
        .into();
        patch_slots(
            sb.as_raw(),
            &[
                (
                    offset_of!(IShellBrowser_Vtbl, base__) + offset_of!(IOleWindow_Vtbl, GetWindow),
                    g_sb_window as *const () as usize,
                    &O_SB_WINDOW,
                ),
                (
                    offset_of!(IShellBrowser_Vtbl, QueryActiveShellView),
                    g_sb_view as *const () as usize,
                    &O_SB_VIEW,
                ),
            ],
        );
        Ok(sb)
    }
}

/// The desktop folder's view (shell32's; no window is made for it).
fn desktop_view() -> Result<IShellView> {
    let f: SHGetDesktopFolder = proc("shell32.dll", c"SHGetDesktopFolder").ok_or(
        windows::core::Error::from(windows::Win32::Foundation::E_FAIL),
    )?;
    let mut p: *mut c_void = std::ptr::null_mut();
    // SAFETY: f is shell32's SHGetDesktopFolder (signature above); p is a valid out pointer.
    unsafe { f(&mut p) }.ok()?;
    if p.is_null() {
        return Err(windows::Win32::Foundation::E_FAIL.into());
    }
    // SAFETY: SHGetDesktopFolder succeeded: p is an owned IShellFolder reference.
    let folder = unsafe { IShellFolder::from_raw(p) };
    // SAFETY: a plain COM call on a live folder; no owner window.
    unsafe { folder.CreateViewObject(HWND::default()) }
}

impl IOleWindow_Impl for DesktopShellBrowser_Impl {
    fn GetWindow(&self) -> Result<HWND> {
        Ok(desktop_window())
    }
    fn ContextSensitiveHelp(&self, _enter: BOOL) -> Result<()> {
        not_impl()
    }
}

impl IShellBrowser_Impl for DesktopShellBrowser_Impl {
    fn InsertMenusSB(&self, _menu: HMENU, _widths: *mut OLEMENUGROUPWIDTHS) -> Result<()> {
        not_impl()
    }
    fn SetMenuSB(&self, _menu: HMENU, _res: isize, _active: HWND) -> Result<()> {
        not_impl()
    }
    fn RemoveMenusSB(&self, _menu: HMENU) -> Result<()> {
        not_impl()
    }
    fn SetStatusTextSB(&self, _text: &PCWSTR) -> Result<()> {
        not_impl()
    }
    fn EnableModelessSB(&self, _enable: BOOL) -> Result<()> {
        not_impl()
    }
    fn TranslateAcceleratorSB(&self, _msg: *const MSG, _id: u16) -> Result<()> {
        not_impl()
    }
    fn BrowseObject(&self, _pidl: *const ITEMIDLIST, _flags: u32) -> Result<()> {
        not_impl()
    }
    fn GetViewStateStream(&self, _mode: u32) -> Result<IStream> {
        not_impl()
    }
    fn GetControlWindow(&self, _id: u32) -> Result<HWND> {
        not_impl()
    }
    fn SendControlMsg(
        &self,
        _id: u32,
        _msg: u32,
        _w: WPARAM,
        _l: LPARAM,
        _ret: *mut LRESULT,
    ) -> Result<()> {
        not_impl()
    }
    fn QueryActiveShellView(&self) -> Result<IShellView> {
        let mut v = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(view) = v.as_ref() {
            pin_for_environment();
            return Ok(view.clone());
        }
        let view = desktop_view().inspect_err(|e| {
            crate::err!("shellwindows", "no desktop view: {:#x}", e.code().0);
        })?;
        *v = Some(view.clone());
        pin_for_environment();
        Ok(view)
    }
    fn OnViewWindowActive(&self, _view: Ref<IShellView>) -> Result<()> {
        not_impl()
    }
    fn SetToolbarItems(&self, _buttons: *const TBBUTTON, _n: u32, _flags: u32) -> Result<()> {
        not_impl()
    }
}
