//! OPENFILENAME without any platform call: what a call asks for, whether Rust serves it, and how
//! an answer goes back into the app's buffers. Every length is the app's word, so reads stop at
//! the stated size and a cap, and every offset is checked.

use vmmate_filewire::{Filter, Kind, MAX_FILTERS, MAX_PATTERNS, Request};

pub const OFN_READONLY: u32 = 0x1;
pub const OFN_NOCHANGEDIR: u32 = 0x8;
pub const OFN_ENABLEHOOK: u32 = 0x20;
pub const OFN_ENABLETEMPLATE: u32 = 0x40;
pub const OFN_ENABLETEMPLATEHANDLE: u32 = 0x80;
pub const OFN_ALLOWMULTISELECT: u32 = 0x200;
pub const OFN_EXTENSIONDIFFERENT: u32 = 0x400;
pub const OFN_EXPLORER: u32 = 0x8_0000;
pub const OFN_ENABLEINCLUDENOTIFY: u32 = 0x40_0000;

pub const CDERR_DIALOGFAILURE: u32 = 0xFFFF;
pub const FNERR_BUFFERTOOSMALL: u32 = 0x3003;

/// Most units read from one app string; a longer one is cut (its end cannot be a real title).
pub const MAX_READ: usize = 32 * 1024;

/// OPENFILENAME's layout for both character widths: `C` is `u16` or `u8`. The SDK's packing and
/// `repr(C)` agree on every face (checked below for 64 bits, by the size test on i386 builds).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OpenFileName<C> {
    pub struct_size: u32,
    pub owner: *mut core::ffi::c_void,
    pub instance: *mut core::ffi::c_void,
    pub filter: *const C,
    pub custom_filter: *mut C,
    pub max_cust_filter: u32,
    pub filter_index: u32,
    pub file: *mut C,
    pub max_file: u32,
    pub file_title: *mut C,
    pub max_file_title: u32,
    pub initial_dir: *const C,
    pub title: *const C,
    pub flags: u32,
    pub file_offset: u16,
    pub file_extension: u16,
    pub def_ext: *const C,
    pub cust_data: isize,
    pub hook: *mut core::ffi::c_void,
    pub template_name: *const C,
    pub reserved_ptr: *mut core::ffi::c_void,
    pub reserved: u32,
    pub flags_ex: u32,
}

/// OPENFILENAME_SIZE_VERSION_400: the structure before its last three fields.
pub const SIZE_400: usize = core::mem::offset_of!(OpenFileName<u16>, reserved_ptr);
/// The full structure.
pub const SIZE_FULL: usize = core::mem::size_of::<OpenFileName<u16>>();

/// Whether Rust serves a call with this structure size, these flags and this buffer. Everything
/// that needs Wine's dialog itself (an app's hook or template runs inside the dialog) declines, and
/// so does what only Wine's error paths should answer (a size we do not know, no buffer).
#[must_use]
pub fn serves(struct_size: u32, flags: u32, has_file: bool, max_file: u32) -> bool {
    let size = struct_size as usize;
    if size != SIZE_400 && size != SIZE_FULL {
        return false;
    }
    if flags
        & (OFN_ENABLEHOOK | OFN_ENABLETEMPLATE | OFN_ENABLETEMPLATEHANDLE | OFN_ENABLEINCLUDENOTIFY)
        != 0
    {
        return false;
    }
    // the old-style multi-select format (space-separated, 8.3 names) is Wine's
    if flags & OFN_ALLOWMULTISELECT != 0 && flags & OFN_EXPLORER == 0 {
        return false;
    }
    has_file && max_file != 0
}

/// The strings of an app's call, already converted to text.
#[derive(Debug, Default, Clone)]
pub struct Texts {
    /// The filter list's parts in order: name, patterns, name, patterns...
    pub filter_parts: Vec<String>,
    pub title: String,
    pub initial_dir: String,
    pub def_ext: String,
    /// `lpstrFile` on entry: a suggested name, maybe with a folder or wildcards.
    pub file: String,
}

/// The file name a suggested `lpstrFile` holds: the last path part, nothing with wildcards, no
/// control characters. The broker checks it again; this keeps Windows spelling out of the request.
#[must_use]
pub fn default_name_of(file: &str) -> String {
    let name = file.rsplit(['\\', '/']).next().unwrap_or("");
    if name.contains(['*', '?']) || name.chars().any(char::is_control) {
        return String::new();
    }
    name.to_string()
}

/// The folder a suggested `lpstrFile` names (`C:\docs\a.txt` gives `C:\docs`), empty for a bare
/// name. Windows starts the dialog there, before `lpstrInitialDir`.
#[must_use]
pub fn folder_of(file: &str) -> String {
    let Some(i) = file.rfind(['\\', '/']) else {
        return String::new();
    };
    let mut dir = file[..i].replace('/', "\\");
    if dir.ends_with(':') {
        dir.push('\\');
    }
    if dir.chars().any(char::is_control) {
        return String::new();
    }
    dir
}

/// The patterns of one filter entry: `*.txt;*.log`.
#[must_use]
pub fn split_patterns(s: &str) -> Vec<String> {
    s.split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .take(MAX_PATTERNS)
        .map(str::to_string)
        .collect()
}

/// Pair up the filter list's parts. A name without patterns (an odd list) is dropped.
#[must_use]
pub fn filters_of(parts: &[String]) -> Vec<Filter> {
    let (pairs, _) = parts.as_chunks::<2>();
    pairs
        .iter()
        .take(MAX_FILTERS)
        .map(|[name, spec]| Filter {
            name: name.clone(),
            patterns: split_patterns(spec),
        })
        .collect()
}

/// The request of one call.
#[must_use]
pub fn request_of(
    kind: Kind,
    flags: u32,
    filter_index: u32,
    t: &Texts,
    app: String,
    ascii_names: bool,
) -> Request {
    Request {
        kind,
        multi: kind == Kind::Open && flags & OFN_ALLOWMULTISELECT != 0,
        title: t.title.clone(),
        app,
        filters: filters_of(&t.filter_parts),
        filter_index,
        def_ext: t.def_ext.clone(),
        default_name: if kind == Kind::Save {
            default_name_of(&t.file)
        } else {
            String::new()
        },
        initial_dir: match folder_of(&t.file) {
            d if d.is_empty() => t.initial_dir.clone(),
            d => d,
        },
        ascii_names,
        folders: false,
    }
}

/// A list of NUL-terminated parts ending in an empty part, read from `units`. Stops at the end of
/// the slice if the app never terminated it.
pub fn split_double_nul<C: Copy + PartialEq + Default>(units: &[C]) -> Vec<&[C]> {
    let mut out = Vec::new();
    let zero = C::default();
    let mut rest = units;
    while !rest.is_empty() {
        let end = rest.iter().position(|c| *c == zero).unwrap_or(rest.len());
        if end == 0 {
            break;
        }
        out.push(&rest[..end]);
        rest = rest.get(end + 1..).unwrap_or(&[]);
    }
    out
}

/// What goes into the app's structure on success.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Answer<C> {
    /// `lpstrFile`, with its terminators.
    pub file: Vec<C>,
    pub file_offset: u16,
    pub file_extension: u16,
    /// The first file's name, for `lpstrFileTitle`.
    pub title: Vec<C>,
}

/// Why an answer cannot go back.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum AnswerError {
    /// `lpstrFile` is too small: this many units are needed.
    TooSmall(usize),
    /// Offsets do not fit a WORD, or a name does not fit the character set.
    Failure,
}

/// One character width's text.
pub trait Unit: Copy + PartialEq + Default {
    /// `s` in this width, or `None` if it cannot be written exactly.
    fn encode(s: &str) -> Option<Vec<Self>>;
    const BACKSLASH: Self;
    const DOT: Self;
}

impl Unit for u16 {
    fn encode(s: &str) -> Option<Vec<u16>> {
        Some(s.encode_utf16().collect())
    }
    const BACKSLASH: u16 = b'\\' as u16;
    const DOT: u16 = b'.' as u16;
}

impl Unit for u8 {
    /// The ANSI exports get ASCII names from the broker (`ascii_names`), whatever the code page.
    fn encode(s: &str) -> Option<Vec<u8>> {
        s.is_ascii().then(|| s.as_bytes().to_vec())
    }
    const BACKSLASH: u8 = b'\\';
    const DOT: u8 = b'.';
}

/// Build the answer for a pick: one file, or (`multi` with several) the folder then each name.
pub fn answer<C: Unit>(
    dir: &str,
    names: &[String],
    multi: bool,
    max_file: u32,
) -> Result<Answer<C>, AnswerError> {
    let first = names.first().ok_or(AnswerError::Failure)?;
    let dir_units = C::encode(dir.trim_end_matches('\\')).ok_or(AnswerError::Failure)?;
    let first_units = C::encode(first).ok_or(AnswerError::Failure)?;
    let offset = dir_units.len() + 1;
    let zero = C::default();
    let mut file: Vec<C> = dir_units;
    let extension = if multi && names.len() > 1 {
        file.push(zero);
        for n in names {
            file.extend(C::encode(n).ok_or(AnswerError::Failure)?);
            file.push(zero);
        }
        file.push(zero);
        0
    } else {
        file.push(C::BACKSLASH);
        file.extend_from_slice(&first_units);
        file.push(zero);
        if multi {
            file.push(zero);
        }
        extension_offset(offset, &first_units)
    };
    if file.len() > max_file as usize {
        return Err(AnswerError::TooSmall(file.len()));
    }
    Ok(Answer {
        file,
        file_offset: u16::try_from(offset).map_err(|_| AnswerError::Failure)?,
        file_extension: u16::try_from(extension).map_err(|_| AnswerError::Failure)?,
        title: first_units,
    })
}

/// `nFileExtension` as documented: the offset after the last dot of the name; the terminating NUL
/// if the name has no dot; zero if the name ends in a dot.
fn extension_offset<C: Unit>(name_offset: usize, name: &[C]) -> usize {
    match name.iter().rposition(|c| *c == C::DOT) {
        Some(i) if i + 1 == name.len() => 0,
        Some(i) => name_offset + i + 1,
        None => name_offset + name.len(),
    }
}

/// Copy `src` plus a NUL into `dst` of `max` units, cut to fit (`lpstrFileTitle` is a convenience
/// buffer: Wine and Windows both truncate it). The number of units written, with the NUL.
pub fn copy_truncated<C: Unit>(src: &[C], dst: &mut [C]) -> usize {
    let Some(room) = dst.len().checked_sub(1) else {
        return 0;
    };
    let n = src.len().min(room);
    dst[..n].copy_from_slice(&src[..n]);
    dst[n] = C::default();
    n + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn layout_is_the_sdks() {
        assert_eq!(SIZE_FULL, 152);
        assert_eq!(SIZE_400, 136);
        assert_eq!(core::mem::offset_of!(OpenFileName<u16>, flags), 96);
        assert_eq!(core::mem::offset_of!(OpenFileName<u16>, file_offset), 100);
        assert_eq!(core::mem::size_of::<OpenFileName<u8>>(), SIZE_FULL);
    }

    #[cfg(target_pointer_width = "32")]
    #[test]
    fn layout_is_the_sdks() {
        assert_eq!(SIZE_FULL, 88);
        assert_eq!(SIZE_400, 76);
    }

    #[test]
    fn declines_what_needs_wines_dialog() {
        let s = SIZE_FULL as u32;
        assert!(serves(s, 0, true, 260));
        assert!(serves(SIZE_400 as u32, OFN_EXPLORER, true, 260));
        assert!(serves(s, OFN_EXPLORER | OFN_ALLOWMULTISELECT, true, 260));
        for f in [
            OFN_ENABLEHOOK,
            OFN_ENABLETEMPLATE,
            OFN_ENABLETEMPLATEHANDLE,
            OFN_ENABLEINCLUDENOTIFY,
            OFN_ALLOWMULTISELECT,
        ] {
            assert!(!serves(s, f, true, 260), "{f:x}");
        }
        assert!(!serves(0, 0, true, 260));
        assert!(!serves(s + 1, 0, true, 260));
        assert!(!serves(s, 0, false, 260));
        assert!(!serves(s, 0, true, 0));
    }

    #[test]
    fn default_names_lose_folders_and_wildcards() {
        assert_eq!(default_name_of("C:\\a\\b.txt"), "b.txt");
        assert_eq!(default_name_of("../../.ssh/id_rsa"), "id_rsa");
        assert_eq!(default_name_of("*.txt"), "");
        assert_eq!(default_name_of("a?.txt"), "");
        assert_eq!(default_name_of("a\u{7}b"), "");
        assert_eq!(default_name_of(""), "");
    }

    #[test]
    fn filter_lists_parse_and_stop_at_the_end() {
        let u: Vec<u16> = "Text\0*.txt;*.log\0All\0*.*\0\0garbage"
            .encode_utf16()
            .collect();
        let parts: Vec<String> = split_double_nul(&u)
            .iter()
            .map(|p| String::from_utf16_lossy(p))
            .collect();
        assert_eq!(parts, names(&["Text", "*.txt;*.log", "All", "*.*"]));
        let f = filters_of(&parts);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].patterns, names(&["*.txt", "*.log"]));
        // never terminated: stops at the slice's end
        let u: Vec<u16> = "Text\0*.txt".encode_utf16().collect();
        assert_eq!(split_double_nul(&u).len(), 2);
        assert!(split_double_nul::<u16>(&[]).is_empty());
        // an odd list drops the unpaired name
        assert_eq!(filters_of(&names(&["a", "*.a", "b"])).len(), 1);
    }

    #[test]
    fn a_folder_in_lpstrfile_comes_before_the_initial_dir() {
        let req = |file: &str| {
            let t = Texts {
                file: file.into(),
                initial_dir: "C:\\other".into(),
                ..Default::default()
            };
            request_of(Kind::Open, OFN_EXPLORER, 1, &t, String::new(), false).initial_dir
        };
        assert_eq!(
            req("C:\\users\\vmmate\\Mac Files\\x\\a.txt"),
            "C:\\users\\vmmate\\Mac Files\\x"
        );
        assert_eq!(req("D:/docs/*.txt"), "D:\\docs");
        assert_eq!(req("C:\\a.txt"), "C:\\");
        assert_eq!(req("a.txt"), "C:\\other");
        assert_eq!(req("*.txt"), "C:\\other");
        assert_eq!(req(""), "C:\\other");
    }

    #[test]
    fn only_save_carries_a_default_name_and_only_open_multi() {
        let t = Texts {
            file: "x.txt".into(),
            ..Default::default()
        };
        let open = request_of(
            Kind::Open,
            OFN_ALLOWMULTISELECT | OFN_EXPLORER,
            1,
            &t,
            "a".into(),
            false,
        );
        assert!(open.multi);
        assert_eq!(open.default_name, "");
        let save = request_of(
            Kind::Save,
            OFN_ALLOWMULTISELECT | OFN_EXPLORER,
            1,
            &t,
            "a".into(),
            true,
        );
        assert!(!save.multi);
        assert!(save.ascii_names);
        assert_eq!(save.default_name, "x.txt");
    }

    #[test]
    fn single_answer_offsets() {
        let a: Answer<u16> = answer("C:\\d\\", &names(&["a.txt"]), false, 260).unwrap();
        assert_eq!(String::from_utf16_lossy(&a.file), "C:\\d\\a.txt\0");
        assert_eq!(a.file_offset, 5);
        assert_eq!(a.file_extension, 7);
        let a: Answer<u16> = answer("C:\\d", &names(&["noext"]), false, 260).unwrap();
        assert_eq!(a.file_extension, 10);
        let a: Answer<u16> = answer("C:\\d", &names(&["dot."]), false, 260).unwrap();
        assert_eq!(a.file_extension, 0);
    }

    #[test]
    fn multi_answer_format() {
        let a: Answer<u8> = answer("C:\\d", &names(&["a", "b"]), true, 260).unwrap();
        assert_eq!(a.file, b"C:\\d\0a\0b\0\0");
        assert_eq!(a.file_offset, 5);
        assert_eq!(a.file_extension, 0);
        // one pick in a multi dialog: the full path, double-terminated
        let a: Answer<u8> = answer("C:\\d", &names(&["a"]), true, 260).unwrap();
        assert_eq!(a.file, b"C:\\d\\a\0\0");
    }

    #[test]
    fn buffer_too_small_says_how_much() {
        assert_eq!(
            answer::<u16>("C:\\d", &names(&["a.txt"]), false, 10),
            Err(AnswerError::TooSmall(11))
        );
        assert!(answer::<u16>("C:\\d", &names(&["a.txt"]), false, 11).is_ok());
        assert_eq!(
            answer::<u8>("C:\\d", &names(&["a", "b"]), true, 9),
            Err(AnswerError::TooSmall(10))
        );
    }

    #[test]
    fn ansi_refuses_what_it_cannot_write_exactly() {
        assert_eq!(
            answer::<u8>("C:\\d", &names(&["é.txt"]), false, 260),
            Err(AnswerError::Failure)
        );
        assert_eq!(
            answer::<u8>("C:\\d", &[], false, 260),
            Err(AnswerError::Failure)
        );
    }

    #[test]
    fn huge_offsets_fail_instead_of_wrapping() {
        let dir = format!("C:\\{}", "d".repeat(70_000));
        assert_eq!(
            answer::<u16>(&dir, &names(&["a"]), false, u32::MAX),
            Err(AnswerError::Failure)
        );
    }

    #[test]
    fn truncated_copy_fits_any_buffer() {
        let mut b = [7u16; 3];
        let src: Vec<u16> = "abcdef".encode_utf16().collect();
        assert_eq!(copy_truncated(&src, &mut b), 3);
        assert_eq!(b, [b'a' as u16, b'b' as u16, 0]);
        let mut none: [u16; 0] = [];
        assert_eq!(copy_truncated(&src, &mut none), 0);
        let mut one = [7u16; 1];
        assert_eq!(copy_truncated(&src, &mut one), 1);
        assert_eq!(one, [0]);
    }
}
