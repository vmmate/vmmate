//! vmmate's comdlg32.dll: Windows Open and Save dialogs through the Mac panel (see
//! docs/designs/file-dialogs.md). Served: `GetOpenFileName{W,A}`, `GetSaveFileName{W,A}`,
//! `CommDlgExtendedError` after a served dialog, and (`com`) the file dialog classes. Declined to
//! Wine's comdlg32 (`comdlg32_wine.dll`): everything when `VMMATE_FILE_DIALOGS` is not `1`, hooks and
//! templates (app code that runs inside the dialog), old-style multi-select, unknown structure
//! sizes, no buffer, no broker running, and "Show Windows Files…" in the panel.
//!
//! Behaviour reference: Microsoft's OPENFILENAME documentation; Wine's comdlg32 tests are the later
//! oracle. This code only talks to the broker through the environment's mailbox folder; it holds no
//! right to any Mac file, and a compromised app that forges all of it gains nothing.

pub mod flow;
pub mod ofn;

#[cfg(windows)]
mod com;
#[cfg(windows)]
mod sys;

#[cfg(windows)]
vmmate_modrt::exports! {
    module COMDLG32 = "comdlg32";
    fn GetOpenFileNameW(o: *mut ofn::OpenFileName<u16>) -> i32 => imp::open_w;
    fn GetOpenFileNameA(o: *mut ofn::OpenFileName<u8>) -> i32 => imp::open_a;
    fn GetSaveFileNameW(o: *mut ofn::OpenFileName<u16>) -> i32 => imp::save_w;
    fn GetSaveFileNameA(o: *mut ofn::OpenFileName<u8>) -> i32 => imp::save_a;
    fn CommDlgExtendedError() -> u32 => imp::ext_error;
    fn DllGetClassObject(
        clsid: *const com::Guid,
        iid: *const com::Guid,
        out: *mut *mut core::ffi::c_void
    ) -> i32 => com::class_object;
    fn DllRegisterServer() -> i32 => imp::register_server;
}

#[cfg(windows)]
mod imp {
    use super::flow::{self, Outcome};
    use super::ofn::{self, AnswerError, OpenFileName, Texts, Unit};
    use super::sys;
    use std::cell::Cell;
    use vmmate_filewire::Kind;

    thread_local! {
        /// The error of this thread's last served dialog; `None` after a declined one, so that
        /// `CommDlgExtendedError` asks Wine's copy, which ran it.
        static LAST: Cell<Option<u32>> = const { Cell::new(None) };
    }

    fn set_last(e: Option<u32>) {
        LAST.with(|l| l.set(e));
    }

    /// Wine's registration, its classes back on the front DLL (vmmate_modrt::comreg).
    pub unsafe fn register_server() -> Option<i32> {
        Some(crate::COMDLG32.register_server())
    }

    pub unsafe fn ext_error() -> Option<u32> {
        LAST.with(Cell::get)
    }

    pub unsafe fn open_w(o: *mut OpenFileName<u16>) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { dialog::<u16>(o, Kind::Open) }
    }
    pub unsafe fn save_w(o: *mut OpenFileName<u16>) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { dialog::<u16>(o, Kind::Save) }
    }
    pub unsafe fn open_a(o: *mut OpenFileName<u8>) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { dialog::<u8>(o, Kind::Open) }
    }
    pub unsafe fn save_a(o: *mut OpenFileName<u8>) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { dialog::<u8>(o, Kind::Save) }
    }

    /// One character width's reads from the app.
    trait AppText: Unit {
        const ANSI: bool;
        fn text(units: &[Self]) -> String;
    }
    impl AppText for u16 {
        const ANSI: bool = false;
        fn text(units: &[u16]) -> String {
            String::from_utf16_lossy(units)
        }
    }
    impl AppText for u8 {
        const ANSI: bool = true;
        fn text(units: &[u8]) -> String {
            sys::ansi_to_string(units)
        }
    }

    /// The units of a NUL-terminated app string, at most `max`, without the NUL. Reads one unit at
    /// a time, so nothing past the terminator or `max` is touched.
    ///
    /// # Safety
    /// `p` is null, or readable up to its terminator or `max` units (as on Windows, a bad pointer
    /// faults in the app's own call).
    unsafe fn read_str<'a, C: Unit>(p: *const C, max: usize) -> &'a [C] {
        if p.is_null() {
            return &[];
        }
        let zero = C::default();
        let mut n = 0;
        // SAFETY: the function's contract; n stays within max.
        while n < max && unsafe { p.add(n).read_unaligned() } != zero {
            n += 1;
        }
        // SAFETY: those n units were just read.
        unsafe { core::slice::from_raw_parts(p, n) }
    }

    /// The filter list's parts: stops at the empty part or the read cap.
    ///
    /// # Safety
    /// As [`read_str`].
    unsafe fn read_filter<C: AppText>(p: *const C) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = p;
        let mut left = ofn::MAX_READ;
        while !at.is_null() && left > 0 {
            // SAFETY: the function's contract.
            let part = unsafe { read_str(at, left) };
            if part.is_empty() {
                break;
            }
            out.push(C::text(part));
            left = left.saturating_sub(part.len() + 1);
            // SAFETY: part ended at a terminator (or the cap, and then left is 0 and we stop).
            at = unsafe { at.add(part.len() + 1) };
        }
        out
    }

    /// The fields of the app's OPENFILENAME this module reads, copied out one by one (never a
    /// reference to the structure: the app may own only its SIZE_400 prefix, and on i386 the SDK
    /// packs it to 1 byte).
    struct Fields<C> {
        owner: *mut core::ffi::c_void,
        filter: *const C,
        filter_index: u32,
        file: *mut C,
        max_file: u32,
        file_title: *mut C,
        max_file_title: u32,
        initial_dir: *const C,
        title: *const C,
        flags: u32,
        def_ext: *const C,
    }

    /// Read one field of the app's structure.
    macro_rules! rd {
        ($o:expr, $f:ident) => {
            core::ptr::addr_of!((*$o).$f).read_unaligned()
        };
    }

    /// Write one field of the app's structure.
    macro_rules! wr {
        ($o:expr, $f:ident, $v:expr) => {
            core::ptr::addr_of_mut!((*$o).$f).write_unaligned($v)
        };
    }

    /// # Safety
    /// `o` is the app's structure, at least SIZE_400 bytes (checked by the caller).
    unsafe fn fields<C>(o: *mut OpenFileName<C>) -> Fields<C> {
        // SAFETY: every field read lies below SIZE_400; each read is unaligned.
        unsafe {
            Fields {
                owner: rd!(o, owner),
                filter: rd!(o, filter),
                filter_index: rd!(o, filter_index),
                file: rd!(o, file),
                max_file: rd!(o, max_file),
                file_title: rd!(o, file_title),
                max_file_title: rd!(o, max_file_title),
                initial_dir: rd!(o, initial_dir),
                title: rd!(o, title),
                flags: rd!(o, flags),
                def_ext: rd!(o, def_ext),
            }
        }
    }

    /// # Safety
    /// `o` is the app's OPENFILENAME or null.
    unsafe fn dialog<C: AppText>(o: *mut OpenFileName<C>, kind: Kind) -> Option<i32> {
        set_last(None);
        if !sys::switched_on() || o.is_null() {
            return None;
        }
        // Only the fields of the size the app stated are read, and SIZE_400 covers all we use.
        // SAFETY: an app's structure holds at least its first field.
        let size = unsafe { core::ptr::addr_of!((*o).struct_size).read_unaligned() };
        if size as usize != ofn::SIZE_400 && size as usize != ofn::SIZE_FULL {
            return None;
        }
        // SAFETY: the stated size covers every field up to SIZE_400.
        let s = unsafe { fields(o) };
        if !ofn::serves(size, s.flags, !s.file.is_null(), s.max_file) {
            return None;
        }
        // lpstrFile on entry is only read within nMaxFile.
        let file_cap = (s.max_file as usize).min(ofn::MAX_READ);
        // SAFETY: the app's strings, per OPENFILENAME; each read is bounded.
        let texts = unsafe {
            Texts {
                filter_parts: read_filter(s.filter),
                title: C::text(read_str(s.title, ofn::MAX_READ)),
                initial_dir: C::text(read_str(s.initial_dir, ofn::MAX_READ)),
                def_ext: C::text(read_str(s.def_ext, ofn::MAX_READ)),
                file: C::text(read_str(s.file.cast_const(), file_cap)),
            }
        };
        let req = ofn::request_of(
            kind,
            s.flags,
            s.filter_index,
            &texts,
            sys::app_name(),
            C::ANSI,
        );
        let id = sys::new_id();
        let mut m = sys::WinMailbox::new(s.owner);
        let out = flow::run(&mut m, &id, &req);
        drop(m);
        match out {
            Outcome::Wine => None,
            Outcome::Cancelled => {
                set_last(Some(0));
                Some(0)
            }
            Outcome::Picked { dir, names, filter } => {
                // SAFETY: o is the app's structure, with the buffers it stated in s.
                Some(unsafe { fill(o, &s, &dir, &names, filter, &texts.def_ext) })
            }
        }
    }

    /// # Safety
    /// `o` is the app's structure (SIZE_400 at least) and `s` its fields: `s.file` holds
    /// `s.max_file` units; `s.file_title` is null or holds `s.max_file_title`.
    unsafe fn fill<C: AppText>(
        o: *mut OpenFileName<C>,
        s: &Fields<C>,
        dir: &str,
        names: &[String],
        filter: u32,
        def_ext: &str,
    ) -> i32 {
        let multi = s.flags & ofn::OFN_ALLOWMULTISELECT != 0;
        let a = match ofn::answer::<C>(dir, names, multi, s.max_file) {
            Ok(a) => a,
            Err(AnswerError::TooSmall(need)) => {
                set_last(Some(ofn::FNERR_BUFFERTOOSMALL));
                // the documented report: the required size in the buffer's first two bytes, when
                // the buffer has two bytes
                if s.max_file as usize * size_of::<C>() >= 2 {
                    // SAFETY: at least two bytes, unaligned write.
                    unsafe {
                        s.file
                            .cast::<u16>()
                            .write_unaligned(u16::try_from(need).unwrap_or(u16::MAX));
                    }
                }
                return 0;
            }
            Err(AnswerError::Failure) => {
                set_last(Some(ofn::CDERR_DIALOGFAILURE));
                return 0;
            }
        };
        // SAFETY: answer() checked a.file.len() <= max_file.
        unsafe { core::ptr::copy_nonoverlapping(a.file.as_ptr(), s.file, a.file.len()) };
        if !s.file_title.is_null() && s.max_file_title != 0 {
            // SAFETY: the app's stated title buffer.
            let t =
                unsafe { core::slice::from_raw_parts_mut(s.file_title, s.max_file_title as usize) };
            ofn::copy_truncated(&a.title, t);
        }
        let mut flags = s.flags & !(ofn::OFN_READONLY | ofn::OFN_EXTENSIONDIFFERENT);
        let name = names.first().map_or("", String::as_str);
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
        if !def_ext.is_empty() && !ext.eq_ignore_ascii_case(def_ext) {
            flags |= ofn::OFN_EXTENSIONDIFFERENT;
        }
        // SAFETY: the fields lie below SIZE_400; unaligned writes.
        unsafe {
            wr!(o, file_offset, a.file_offset);
            wr!(o, file_extension, a.file_extension);
            wr!(o, flags, flags);
            if filter != 0 {
                wr!(o, filter_index, filter);
            }
        }
        if s.flags & ofn::OFN_NOCHANGEDIR == 0 {
            sys::set_current_dir(dir);
        }
        set_last(Some(0));
        1
    }
}
