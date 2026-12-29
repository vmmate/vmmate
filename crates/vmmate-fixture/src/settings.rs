//! Sample Settings: a small Win32 app that opens and edits `.vmset` files.
//!
//! Launched automatically when the executable's file stem is `sample-settings`
//! (ASCII case-insensitive), or when `--settings` is passed on the command line.
//! The `.vmset` parser and writer are platform-independent so their unit tests
//! run on the host as well as on Windows targets.

#![cfg_attr(
    not(windows),
    allow(dead_code, reason = "Windows UI; host runs unit tests")
)]

use std::collections::HashSet;

pub const MAGIC: &[u8; 8] = b"VMMSET\0\x01";
pub const MAX_FILE_BYTES: usize = 1 << 20; // 1 MiB
pub const VALUES_PAYLOAD_LEN: usize = 64;
#[cfg(test)]
pub const SCHEMA_TEXT: &[u8] = b"brightness:u16;schedule:u16,u16;contrast:u16";

const FNV_OFFSET: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;

/// FNV-1a 32-bit hash used for `.vmset` section checksums.
pub fn fnv1a32(data: &[u8]) -> u32 {
    let mut h = FNV_OFFSET;
    for &b in data {
        h ^= u32::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Parsed `.vmset` file preserving original bytes for minimal in-place updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmSet {
    pub raw: Vec<u8>,
    pub format_version: String,
    pub model: u32,
    pub owner: String,
    pub save_time: u64,
    pub brightness: u16,
    pub schedule_start: u16,
    pub schedule_end: u16,
    pub contrast: u16,
    /// Byte offset of the `VALUES` section header (its 8-byte name) in `raw`.
    pub values_section_offset: usize,
    /// Payload length of the `VALUES` section.
    pub values_payload_len: usize,
}

fn parse_section_name(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() != 8 {
        return Err("invalid section name length".into());
    }
    let nul_pos = bytes.iter().position(|&b| b == 0).unwrap_or(8);
    if nul_pos == 0 {
        return Err("empty section name".into());
    }
    if bytes[nul_pos..].iter().any(|&b| b != 0) {
        return Err("non-zero padding in section name".into());
    }
    let name_bytes = &bytes[..nul_pos];
    if !name_bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return Err("non-alphanumeric section name".into());
    }
    Ok(String::from_utf8_lossy(name_bytes).into_owned())
}

fn read_u16_le(data: &[u8], off: usize) -> Result<u16, String> {
    let end = off.checked_add(2).ok_or("offset overflow")?;
    let slice = data.get(off..end).ok_or("unexpected end of data")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(data: &[u8], off: usize) -> Result<u32, String> {
    let end = off.checked_add(4).ok_or("offset overflow")?;
    let slice = data.get(off..end).ok_or("unexpected end of data")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(data: &[u8], off: usize) -> Result<u64, String> {
    let end = off.checked_add(8).ok_or("offset overflow")?;
    let slice = data.get(off..end).ok_or("unexpected end of data")?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_u16_len_ascii(data: &[u8], off: usize) -> Result<(String, usize), String> {
    let len = usize::from(read_u16_le(data, off)?);
    let start = off.checked_add(2).ok_or("offset overflow")?;
    let end = start.checked_add(len).ok_or("length overflow")?;
    let slice = data.get(start..end).ok_or("string truncated")?;
    if !slice.is_ascii() {
        return Err("non-ASCII string".into());
    }
    Ok((String::from_utf8_lossy(slice).into_owned(), end))
}

impl VmSet {
    /// Parse and validate a `.vmset` file (magic, unique sections, checksums, layout).
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        if data.len() > MAX_FILE_BYTES {
            return Err("file exceeds 1 MiB limit".into());
        }
        if data.len() < MAGIC.len() || &data[..8] != MAGIC {
            return Err("invalid magic header".into());
        }
        let mut off = 8usize;
        if off == data.len() {
            return Err("file contains no sections".into());
        }

        let mut seen = HashSet::new();
        let mut header: Option<(String, u32, String)> = None;
        let mut has_schema = false;
        let mut values: Option<(usize, usize, u64, u16, u16, u16, u16)> = None;

        while off < data.len() {
            let name_end = off.checked_add(8).ok_or("offset overflow")?;
            let name_bytes = data.get(off..name_end).ok_or("truncated section name")?;
            let name = parse_section_name(name_bytes)?;
            if !seen.insert(name.clone()) {
                return Err(format!("duplicate section {name}"));
            }

            let payload_len = usize::try_from(read_u32_le(data, name_end)?)
                .map_err(|_| "payload length overflow")?;
            let payload_start = name_end.checked_add(4).ok_or("offset overflow")?;
            let payload_end = payload_start
                .checked_add(payload_len)
                .ok_or("payload length overflow")?;
            let checksum_end = payload_end
                .checked_add(4)
                .ok_or("checksum offset overflow")?;
            if checksum_end > data.len() {
                return Err(format!("section {name} truncated"));
            }

            let expected = fnv1a32(&data[off..payload_end]);
            let stored = read_u32_le(data, payload_end)?;
            if expected != stored {
                return Err(format!("checksum mismatch in section {name}"));
            }

            let payload = &data[payload_start..payload_end];
            match name.as_str() {
                "HEADER" => {
                    let (ver, next) = read_u16_len_ascii(payload, 0)?;
                    let model = read_u32_le(payload, next)?;
                    let model_end = next.checked_add(4).ok_or("offset overflow")?;
                    let (owner, end) = read_u16_len_ascii(payload, model_end)?;
                    if end != payload.len() {
                        return Err("trailing bytes in HEADER".into());
                    }
                    header = Some((ver, model, owner));
                }
                "SCHEMA" => {
                    has_schema = true;
                }
                "VALUES" => {
                    if payload.len() != VALUES_PAYLOAD_LEN {
                        return Err(format!(
                            "VALUES payload length {} != {}",
                            payload.len(),
                            VALUES_PAYLOAD_LEN
                        ));
                    }
                    let save_time = read_u64_le(payload, 0)?;
                    let brightness = read_u16_le(payload, 8)?;
                    let schedule_start = read_u16_le(payload, 10)?;
                    let schedule_end = read_u16_le(payload, 12)?;
                    let contrast = read_u16_le(payload, 14)?;
                    values = Some((
                        off,
                        payload.len(),
                        save_time,
                        brightness,
                        schedule_start,
                        schedule_end,
                        contrast,
                    ));
                }
                _ => {}
            }

            off = checksum_end;
        }

        let (format_version, model, owner) = header.ok_or("missing HEADER section")?;
        if !has_schema {
            return Err("missing SCHEMA section".into());
        }
        let (
            values_section_offset,
            values_payload_len,
            save_time,
            brightness,
            schedule_start,
            schedule_end,
            contrast,
        ) = values.ok_or("missing VALUES section")?;

        Ok(VmSet {
            raw: data.to_vec(),
            format_version,
            model,
            owner,
            save_time,
            brightness,
            schedule_start,
            schedule_end,
            contrast,
            values_section_offset,
            values_payload_len,
        })
    }

    /// Return file bytes with `brightness` updated (and schedule zeroed when `brightness == 0`),
    /// leaving save time and all other sections untouched.
    pub fn with_brightness(&self, new_brightness: u16) -> Vec<u8> {
        let mut out = self.raw.clone();
        let sec = self.values_section_offset;
        let payload = sec + 12;
        out[payload + 8..payload + 10].copy_from_slice(&new_brightness.to_le_bytes());
        if new_brightness == 0 {
            out[payload + 10..payload + 12].copy_from_slice(&0u16.to_le_bytes());
            out[payload + 12..payload + 14].copy_from_slice(&0u16.to_le_bytes());
        }
        let payload_end = payload + self.values_payload_len;
        let csum = fnv1a32(&out[sec..payload_end]);
        out[payload_end..payload_end + 4].copy_from_slice(&csum.to_le_bytes());
        out
    }
}

/// Parse a user-entered brightness string: clamp signed integers into `0..=65535`,
/// or reset to `current` when the text is not a number.
pub fn parse_brightness_text(text: &str, current: u16) -> u16 {
    match text.trim().parse::<i64>() {
        Ok(n) => n.clamp(0, i64::from(u16::MAX)) as u16,
        Err(_) => current,
    }
}

#[cfg(windows)]
pub fn run() -> i32 {
    ui::run()
}

#[cfg(windows)]
mod ui {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::{
        BST_CHECKED, BST_UNCHECKED,
        Dialogs::{
            GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        },
    };
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{PCWSTR, PWSTR, w};

    use super::{VmSet, parse_brightness_text};

    const VK_TAB: usize = 0x09;

    const IDM_FILE_OPEN: usize = 1001;
    const IDM_FILE_EXIT: usize = 1002;

    const ID_MSG_OK: i32 = 1;
    const ID_MSG_CANCEL: i32 = 2;
    const ID_MSG_NO: i32 = 3;
    const ID_MSG_YES: i32 = 4;

    const ID_CONTRAST: i32 = 201;
    const ID_BRIGHTNESS: i32 = 202;
    const ID_USE_SCHEDULE: i32 = 203;
    const ID_LOCKED_1: i32 = 204;
    const ID_LOCKED_2: i32 = 205;
    const ID_LARGE_TEXT: i32 = 206;
    const ID_UNLABELLED: i32 = 207;
    const ID_REFRESH: i32 = 208;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MsgKind {
        Welcome,
        Notice,
        Error,
        Confirm,
    }

    #[derive(Default)]
    struct UiState {
        inst: HINSTANCE,
        main_hwnd: Option<HWND>,
        active_msg: Option<HWND>,
        active_msg_kind: Option<MsgKind>,
        page_controls: Vec<HWND>,
        brightness_edit: Option<HWND>,
        use_schedule_cb: Option<HWND>,
        file_path: Option<PathBuf>,
        doc: Option<VmSet>,
        initial_brightness: u16,
        brightness: u16,
        initial_schedule_start: u16,
    }

    thread_local! {
        static STATE: RefCell<UiState> = RefCell::new(UiState::default());
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn id_menu(id: i32) -> Option<HMENU> {
        Some(HMENU(id as isize as *mut core::ffi::c_void))
    }

    fn get_text(h: HWND) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: `h` is a live child window of this thread and `buf` is valid writable memory.
        let n = unsafe { GetWindowTextW(h, &mut buf) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())])
    }

    fn set_text(h: HWND, s: &str) {
        let w = wide(s);
        // SAFETY: `h` is a live window of this thread and `w` is NUL-terminated UTF-16.
        let _ = unsafe { SetWindowTextW(h, PCWSTR(w.as_ptr())) };
    }

    fn set_checked(h: HWND, checked: bool) {
        let val = if checked {
            BST_CHECKED.0 as usize
        } else {
            BST_UNCHECKED.0 as usize
        };
        // SAFETY: `h` is a live BUTTON control of this thread.
        unsafe {
            SendMessageW(h, BM_SETCHECK, Some(WPARAM(val)), Some(LPARAM(0)));
        }
    }

    fn clear_settings_page() {
        let ctrls = STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.brightness_edit = None;
            st.use_schedule_cb = None;
            std::mem::take(&mut st.page_controls)
        });
        for h in ctrls {
            // SAFETY: each handle was created as a child of `main_hwnd` on this thread.
            let _ = unsafe { DestroyWindow(h) };
        }
    }

    fn create_child(
        parent: HWND,
        class: PCWSTR,
        title: &str,
        style: WINDOW_STYLE,
        rect: (i32, i32, i32, i32),
        id: Option<i32>,
    ) -> Option<HWND> {
        let inst = STATE.with(|s| s.borrow().inst);
        let wt = wide(title);
        // SAFETY: `parent` and `inst` are valid handles for this process/thread.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(wt.as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
                rect.0,
                rect.1,
                rect.2,
                rect.3,
                Some(parent),
                id.and_then(id_menu),
                Some(inst),
                None,
            )
            .ok()
        }
    }

    fn populate_settings_page() {
        clear_settings_page();
        let params = STATE.with(|s| {
            let st = s.borrow();
            let doc = st.doc.as_ref()?;
            let main = st.main_hwnd?;
            Some((
                main,
                doc.contrast,
                st.brightness,
                st.brightness != 0 && st.initial_schedule_start != 0,
            ))
        });
        let Some((main, contrast, brightness, schedule_on)) = params else {
            return;
        };

        let edit_style = WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        let check_style = WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);
        let radio_style = WS_TABSTOP | WINDOW_STYLE(BS_AUTORADIOBUTTON as u32);
        let push_style = WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32);

        let mut ctrls = Vec::new();
        let mut add = |h: Option<HWND>| {
            if let Some(h) = h {
                ctrls.push(h);
            }
            h
        };

        add(create_child(
            main,
            w!("STATIC"),
            "Contrast",
            WINDOW_STYLE(0),
            (16, 18, 100, 20),
            None,
        ));
        add(create_child(
            main,
            w!("EDIT"),
            &contrast.to_string(),
            edit_style,
            (124, 16, 80, 24),
            Some(ID_CONTRAST),
        ));
        add(create_child(
            main,
            w!("STATIC"),
            "%",
            WINDOW_STYLE(0),
            (212, 50, 24, 20),
            None,
        ));
        add(create_child(
            main,
            w!("STATIC"),
            "Brightness",
            WINDOW_STYLE(0),
            (16, 50, 100, 20),
            None,
        ));
        let brightness_edit = add(create_child(
            main,
            w!("EDIT"),
            &brightness.to_string(),
            edit_style,
            (124, 48, 80, 24),
            Some(ID_BRIGHTNESS),
        ));
        let use_schedule = add(create_child(
            main,
            w!("BUTTON"),
            "Use schedule",
            check_style,
            (16, 82, 200, 24),
            Some(ID_USE_SCHEDULE),
        ));
        if let Some(cb) = use_schedule {
            set_checked(cb, schedule_on);
        }
        let locked_off = add(create_child(
            main,
            w!("BUTTON"),
            "Locked",
            check_style,
            (16, 112, 200, 24),
            Some(ID_LOCKED_1),
        ));
        if let Some(cb) = locked_off {
            set_checked(cb, false);
        }
        let locked_on = add(create_child(
            main,
            w!("BUTTON"),
            "Locked",
            check_style,
            (16, 142, 200, 24),
            Some(ID_LOCKED_2),
        ));
        if let Some(cb) = locked_on {
            set_checked(cb, true);
        }
        let large_text = add(create_child(
            main,
            w!("BUTTON"),
            "&Large text",
            radio_style,
            (16, 172, 200, 24),
            Some(ID_LARGE_TEXT),
        ));
        if let Some(rb) = large_text {
            set_checked(rb, true);
        }
        add(create_child(
            main,
            w!("EDIT"),
            "",
            edit_style,
            (124, 204, 80, 24),
            Some(ID_UNLABELLED),
        ));
        add(create_child(
            main,
            w!("BUTTON"),
            "Refresh",
            push_style,
            (16, 240, 100, 28),
            Some(ID_REFRESH),
        ));

        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.page_controls = ctrls;
            st.brightness_edit = brightness_edit;
            st.use_schedule_cb = use_schedule;
        });
    }

    fn commit_brightness() {
        let info = STATE.with(|s| {
            let st = s.borrow();
            Some((
                st.brightness_edit?,
                st.use_schedule_cb,
                st.brightness,
                st.initial_schedule_start,
            ))
        });
        let Some((edit, cb, current, init_sched)) = info else {
            return;
        };
        let raw = get_text(edit);
        let next = parse_brightness_text(&raw, current);
        let canonical = next.to_string();
        if raw.trim() != canonical {
            set_text(edit, &canonical);
        }
        STATE.with(|s| {
            s.borrow_mut().brightness = next;
        });
        if let Some(cb) = cb {
            set_checked(cb, next != 0 && init_sched != 0);
        }
    }

    fn open_message(kind: MsgKind, title: &str, body: &str) {
        let (prev, owner, inst) = STATE.with(|s| {
            let mut st = s.borrow_mut();
            let prev = st.active_msg.take();
            st.active_msg_kind = None;
            (prev, st.main_hwnd, st.inst)
        });
        if let Some(h) = prev {
            // SAFETY: `h` was a live message window of this thread.
            let _ = unsafe { DestroyWindow(h) };
        }

        let wt = wide(title);
        // SAFETY: `VMMateSampleMessage` was registered by `run` on this thread.
        let Ok(dlg) = (unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("VMMateSampleMessage"),
                PCWSTR(wt.as_ptr()),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                140,
                140,
                360,
                160,
                owner,
                None,
                Some(inst),
                None,
            )
        }) else {
            return;
        };

        let _ = create_child(
            dlg,
            w!("STATIC"),
            body,
            WINDOW_STYLE(0),
            (16, 16, 320, 48),
            None,
        );
        let push = WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32);
        match kind {
            MsgKind::Welcome | MsgKind::Notice | MsgKind::Error => {
                let _ = create_child(
                    dlg,
                    w!("BUTTON"),
                    "OK",
                    push,
                    (130, 76, 90, 28),
                    Some(ID_MSG_OK),
                );
            }
            MsgKind::Confirm => {
                let _ = create_child(
                    dlg,
                    w!("BUTTON"),
                    "Cancel",
                    push,
                    (24, 76, 90, 28),
                    Some(ID_MSG_CANCEL),
                );
                let _ = create_child(
                    dlg,
                    w!("BUTTON"),
                    "&No",
                    push,
                    (130, 76, 90, 28),
                    Some(ID_MSG_NO),
                );
                let _ = create_child(
                    dlg,
                    w!("BUTTON"),
                    "&Yes",
                    push,
                    (236, 76, 90, 28),
                    Some(ID_MSG_YES),
                );
            }
        }

        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.active_msg = Some(dlg);
            st.active_msg_kind = Some(kind);
        });
    }

    fn open_file_dialog(main: HWND) {
        let filter: Vec<u16> = "Sample Settings (*.vmset)\0*.vmset\0All Files (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
        let mut file_buf = [0u16; 1024];
        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: main,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            nFilterIndex: 1,
            lpstrFile: PWSTR(file_buf.as_mut_ptr()),
            nMaxFile: file_buf.len() as u32,
            Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST,
            ..Default::default()
        };
        // SAFETY: `ofn` fields point to stack buffers valid for the duration of the call.
        let ok = unsafe { GetOpenFileNameW(&mut ofn) }.as_bool();
        if !ok {
            return;
        }
        let len = file_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(file_buf.len());
        let path = PathBuf::from(OsString::from_wide(&file_buf[..len]));

        let parsed = std::fs::read(&path)
            .map_err(|e| format!("could not read file: {e}"))
            .and_then(|bytes| VmSet::parse(&bytes));

        match parsed {
            Ok(doc) => {
                clear_settings_page();
                let title = format!(
                    "Sample Settings ( Model {} Owner: {} )",
                    doc.model, doc.owner
                );
                set_text(main, &title);
                STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.file_path = Some(path);
                    st.initial_brightness = doc.brightness;
                    st.brightness = doc.brightness;
                    st.initial_schedule_start = doc.schedule_start;
                    st.doc = Some(doc);
                });
                open_message(MsgKind::Notice, "Notice", "File loaded.");
            }
            Err(err) => {
                clear_settings_page();
                set_text(main, "Sample Settings");
                STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.file_path = None;
                    st.doc = None;
                    st.initial_brightness = 0;
                    st.brightness = 0;
                    st.initial_schedule_start = 0;
                });
                open_message(
                    MsgKind::Error,
                    "Error",
                    &format!("Invalid settings file: {err}"),
                );
            }
        }
    }

    fn save_and_close(main: HWND) {
        let to_save = STATE.with(|s| {
            let st = s.borrow();
            Some((st.file_path.clone()?, st.doc.clone()?, st.brightness))
        });
        if let Some((path, doc, brightness)) = to_save {
            let out = doc.with_brightness(brightness);
            let res = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .and_then(|mut f| {
                    f.write_all(&out)?;
                    f.flush()
                });
            if let Err(err) = res {
                open_message(
                    MsgKind::Error,
                    "Error",
                    &format!("Could not save file: {err}"),
                );
                return;
            }
        }
        // SAFETY: `main` is the main window of this thread.
        let _ = unsafe { DestroyWindow(main) };
    }

    extern "system" fn msg_wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match m {
            WM_COMMAND => {
                let code = ((wp.0 >> 16) & 0xFFFF) as u32;
                let id = (wp.0 & 0xFFFF) as i32;
                if code == 0 {
                    let action = STATE.with(|s| {
                        let st = s.borrow();
                        if st.active_msg != Some(h) {
                            return None;
                        }
                        Some((st.active_msg_kind?, st.main_hwnd))
                    });
                    if let Some((kind, main)) = action {
                        // SAFETY: `h` and `main` are live windows owned by this thread.
                        unsafe {
                            match (kind, id) {
                                (MsgKind::Welcome, ID_MSG_OK) | (MsgKind::Error, ID_MSG_OK) => {
                                    let _ = DestroyWindow(h);
                                }
                                (MsgKind::Notice, ID_MSG_OK) => {
                                    let _ = DestroyWindow(h);
                                    populate_settings_page();
                                }
                                (MsgKind::Confirm, ID_MSG_CANCEL) => {
                                    let _ = DestroyWindow(h);
                                }
                                (MsgKind::Confirm, ID_MSG_NO) => {
                                    let _ = DestroyWindow(h);
                                    if let Some(m) = main {
                                        let _ = DestroyWindow(m);
                                    }
                                }
                                (MsgKind::Confirm, ID_MSG_YES) => {
                                    let _ = DestroyWindow(h);
                                    if let Some(m) = main {
                                        save_and_close(m);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    return LRESULT(0);
                }
            }
            WM_CLOSE => {
                let is_notice = STATE.with(|s| {
                    let st = s.borrow();
                    st.active_msg == Some(h) && st.active_msg_kind == Some(MsgKind::Notice)
                });
                // SAFETY: `h` is a live message window of this thread.
                let _ = unsafe { DestroyWindow(h) };
                if is_notice {
                    populate_settings_page();
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.active_msg == Some(h) {
                        st.active_msg = None;
                        st.active_msg_kind = None;
                    }
                });
                return LRESULT(0);
            }
            _ => {}
        }
        // SAFETY: default window procedure for unhandled messages.
        unsafe { DefWindowProcW(h, m, wp, lp) }
    }

    extern "system" fn main_wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match m {
            WM_COMMAND => {
                let code = ((wp.0 >> 16) & 0xFFFF) as u32;
                let id = wp.0 & 0xFFFF;
                if code == EN_KILLFOCUS && id as i32 == ID_BRIGHTNESS {
                    commit_brightness();
                    return LRESULT(0);
                }
                if code == 0 {
                    match id {
                        IDM_FILE_OPEN => {
                            open_file_dialog(h);
                            return LRESULT(0);
                        }
                        IDM_FILE_EXIT => {
                            // SAFETY: posting WM_CLOSE to our own main window.
                            let _ =
                                unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                            return LRESULT(0);
                        }
                        _ => {}
                    }
                }
            }
            WM_CLOSE => {
                commit_brightness();
                let (dirty, confirm_open) = STATE.with(|s| {
                    let st = s.borrow();
                    let dirty = st.doc.is_some() && st.brightness != st.initial_brightness;
                    let confirm_open =
                        st.active_msg.is_some() && st.active_msg_kind == Some(MsgKind::Confirm);
                    (dirty, confirm_open)
                });
                if dirty {
                    if !confirm_open {
                        open_message(MsgKind::Confirm, "Confirm", "Save changes before closing?");
                    }
                    return LRESULT(0);
                }
                // SAFETY: `h` is the main window of this thread.
                let _ = unsafe { DestroyWindow(h) };
                return LRESULT(0);
            }
            WM_DESTROY => {
                let active_msg = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.main_hwnd = None;
                    st.active_msg.take()
                });
                if let Some(mh) = active_msg {
                    // SAFETY: destroy any lingering message window owned by main.
                    let _ = unsafe { DestroyWindow(mh) };
                }
                // SAFETY: end this thread's message loop.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            _ => {}
        }
        // SAFETY: default window procedure for unhandled messages.
        unsafe { DefWindowProcW(h, m, wp, lp) }
    }

    pub fn run() -> i32 {
        // SAFETY: standard Win32 window registration, creation, and message loop on this thread.
        unsafe {
            let Ok(module) = GetModuleHandleW(None) else {
                return 3;
            };
            let inst: HINSTANCE = module.into();
            let bg = HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut core::ffi::c_void);
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();

            let main_cls = WNDCLASSW {
                lpfnWndProc: Some(main_wndproc),
                hInstance: inst,
                hCursor: cursor,
                hbrBackground: bg,
                lpszClassName: w!("VMMateSampleSettings"),
                ..Default::default()
            };
            if RegisterClassW(&main_cls) == 0 {
                return 3;
            }

            let msg_cls = WNDCLASSW {
                lpfnWndProc: Some(msg_wndproc),
                hInstance: inst,
                hCursor: cursor,
                hbrBackground: bg,
                lpszClassName: w!("VMMateSampleMessage"),
                ..Default::default()
            };
            if RegisterClassW(&msg_cls) == 0 {
                return 3;
            }

            let Ok(menubar) = CreateMenu() else {
                return 3;
            };
            let Ok(file_menu) = CreatePopupMenu() else {
                return 3;
            };
            let _ = AppendMenuW(file_menu, MF_STRING, IDM_FILE_OPEN, w!("Open"));
            let _ = AppendMenuW(file_menu, MF_STRING, IDM_FILE_EXIT, w!("Exit"));
            let _ = AppendMenuW(menubar, MF_POPUP, file_menu.0 as usize, w!("File"));

            let Ok(main) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("VMMateSampleSettings"),
                w!("Sample Settings"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                420,
                360,
                None,
                Some(menubar),
                Some(inst),
                None,
            ) else {
                return 3;
            };

            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.inst = inst;
                st.main_hwnd = Some(main);
            });

            open_message(MsgKind::Welcome, "Welcome", "Welcome to Sample Settings.");

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_TAB {
                    let is_brightness =
                        STATE.with(|s| s.borrow().brightness_edit == Some(msg.hwnd));
                    if is_brightness {
                        commit_brightness();
                    }
                }
                let (active_msg, main_hwnd) = STATE.with(|s| {
                    let st = s.borrow();
                    (st.active_msg, st.main_hwnd)
                });
                let dlg = active_msg
                    .filter(|&m| m == msg.hwnd || IsChild(m, msg.hwnd).as_bool())
                    .or_else(|| {
                        main_hwnd.filter(|&m| m == msg.hwnd || IsChild(m, msg.hwnd).as_bool())
                    });
                if let Some(d) = dlg
                    && IsDialogMessageW(d, &msg).as_bool()
                {
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_section(out: &mut Vec<u8>, name: &str, payload: &[u8]) {
        let start = out.len();
        let mut name_buf = [0u8; 8];
        name_buf[..name.len()].copy_from_slice(name.as_bytes());
        out.extend_from_slice(&name_buf);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        let csum = fnv1a32(&out[start..]);
        out.extend_from_slice(&csum.to_le_bytes());
    }

    fn build_sample(brightness: u16, schedule: (u16, u16), contrast: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);

        let mut hdr = Vec::new();
        let ver = b"1.0";
        hdr.extend_from_slice(&(ver.len() as u16).to_le_bytes());
        hdr.extend_from_slice(ver);
        hdr.extend_from_slice(&7u32.to_le_bytes());
        let owner = b"XX0000TEST0";
        hdr.extend_from_slice(&(owner.len() as u16).to_le_bytes());
        hdr.extend_from_slice(owner);
        push_section(&mut out, "HEADER", &hdr);

        push_section(&mut out, "SCHEMA", SCHEMA_TEXT);

        let mut vals = Vec::with_capacity(VALUES_PAYLOAD_LEN);
        vals.extend_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        vals.extend_from_slice(&brightness.to_le_bytes());
        vals.extend_from_slice(&schedule.0.to_le_bytes());
        vals.extend_from_slice(&schedule.1.to_le_bytes());
        vals.extend_from_slice(&contrast.to_le_bytes());
        for i in 0u8..48 {
            vals.push(i + 1);
        }
        push_section(&mut out, "VALUES", &vals);
        out
    }

    #[test]
    fn round_trip_byte_identical() {
        let raw = build_sample(213, (600, 1800), 50);
        let parsed = VmSet::parse(&raw).expect("valid sample should parse");
        assert_eq!(parsed.format_version, "1.0");
        assert_eq!(parsed.model, 7);
        assert_eq!(parsed.owner, "XX0000TEST0");
        assert_eq!(parsed.save_time, 0x1122_3344_5566_7788);
        assert_eq!(parsed.brightness, 213);
        assert_eq!(parsed.schedule_start, 600);
        assert_eq!(parsed.schedule_end, 1800);
        assert_eq!(parsed.contrast, 50);

        let same = parsed.with_brightness(213);
        assert_eq!(same, raw);
    }

    #[test]
    fn edit_brightness_to_214_only_changes_brightness_and_checksum() {
        let raw = build_sample(213, (600, 1800), 50);
        let parsed = VmSet::parse(&raw).expect("valid sample");
        let edited = parsed.with_brightness(214);
        assert_eq!(edited.len(), raw.len());

        let reparsed = VmSet::parse(&edited).expect("edited file must parse");
        assert_eq!(reparsed.brightness, 214);
        assert_eq!(reparsed.schedule_start, 600);
        assert_eq!(reparsed.schedule_end, 1800);
        assert_eq!(reparsed.contrast, 50);
        assert_eq!(reparsed.save_time, parsed.save_time);

        let p = parsed.values_section_offset + 12;
        let csum_off = p + VALUES_PAYLOAD_LEN;
        let diffs: Vec<usize> = raw
            .iter()
            .zip(edited.iter())
            .enumerate()
            .filter_map(|(i, (a, b))| (a != b).then_some(i))
            .collect();
        assert!(
            diffs
                .iter()
                .all(|&i| (p + 8..p + 10).contains(&i) || (csum_off..csum_off + 4).contains(&i))
        );
        assert!(diffs.iter().any(|&i| (p + 8..p + 10).contains(&i)));
    }

    #[test]
    fn edit_brightness_to_0_zeroes_schedule_and_keeps_save_time() {
        let raw = build_sample(213, (600, 1800), 50);
        let parsed = VmSet::parse(&raw).expect("valid sample");
        let edited = parsed.with_brightness(0);

        let reparsed = VmSet::parse(&edited).expect("edited-to-0 file must parse");
        assert_eq!(reparsed.brightness, 0);
        assert_eq!(reparsed.schedule_start, 0);
        assert_eq!(reparsed.schedule_end, 0);
        assert_eq!(reparsed.contrast, 50);
        assert_eq!(reparsed.save_time, parsed.save_time);

        let p = parsed.values_section_offset + 12;
        let reserved: Vec<u8> = (1u8..=48).collect();
        assert_eq!(&edited[p + 16..p + 64], reserved.as_slice());
    }

    #[test]
    fn checksum_fnv1a32_and_corruption_detected() {
        assert_eq!(fnv1a32(b""), 0x811c_9dc5);
        assert_eq!(fnv1a32(b"foobar"), 0xbf9c_f968);

        let raw = build_sample(213, (600, 1800), 50);
        let parsed = VmSet::parse(&raw).expect("valid sample");
        let p = parsed.values_section_offset + 12;

        // Flip a payload byte without updating checksum.
        let mut bad_payload = raw.clone();
        bad_payload[p + 20] ^= 0x55;
        assert!(VmSet::parse(&bad_payload).is_err());

        // Flip a checksum byte.
        let mut bad_csum = raw.clone();
        let last = bad_csum.len() - 1;
        bad_csum[last] ^= 0x01;
        assert!(VmSet::parse(&bad_csum).is_err());
    }

    #[test]
    fn truncated_and_malformed_refused() {
        let raw = build_sample(213, (600, 1800), 50);
        assert!(VmSet::parse(b"").is_err());
        assert!(VmSet::parse(MAGIC).is_err());
        assert!(VmSet::parse(&raw[..raw.len() / 2]).is_err());
        assert!(VmSet::parse(&raw[..raw.len() - 1]).is_err());

        let mut bad_magic = raw.clone();
        bad_magic[7] = 2;
        assert!(VmSet::parse(&bad_magic).is_err());

        let mut trailing = raw.clone();
        trailing.push(0);
        assert!(VmSet::parse(&trailing).is_err());

        // Duplicate section name.
        let mut dup = raw.clone();
        push_section(&mut dup, "SCHEMA", b"x");
        assert!(VmSet::parse(&dup).is_err());
    }

    #[test]
    fn hostile_length_refused_without_overflow() {
        for hostile_len in [u32::MAX, u32::MAX - 1, u32::MAX - 12, 1 << 21] {
            let mut buf = Vec::new();
            buf.extend_from_slice(MAGIC);
            buf.extend_from_slice(b"HEADER\0\0");
            buf.extend_from_slice(&hostile_len.to_le_bytes());
            buf.extend_from_slice(&[0u8; 16]);
            assert!(VmSet::parse(&buf).is_err());
        }

        // File exceeding the 1 MiB cap.
        let mut huge = vec![0u8; MAX_FILE_BYTES + 1];
        huge[..8].copy_from_slice(MAGIC);
        assert!(VmSet::parse(&huge).is_err());
    }

    #[test]
    fn brightness_text_clamps_and_resets() {
        assert_eq!(parse_brightness_text("214", 213), 214);
        assert_eq!(parse_brightness_text(" 0 ", 213), 0);
        assert_eq!(parse_brightness_text("65535", 213), 65535);
        assert_eq!(parse_brightness_text("70000", 213), 65535);
        assert_eq!(parse_brightness_text("-5", 213), 0);
        assert_eq!(parse_brightness_text("abc", 213), 213);
        assert_eq!(parse_brightness_text("", 213), 213);
    }
}
