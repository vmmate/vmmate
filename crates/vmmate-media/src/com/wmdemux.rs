//! Demultiplexing for the Windows Media sync reader (`super::wmreader`) through Wine's
//! `winedmo.dll`: its exported demuxer functions are looked up at run time (no link), and on
//! vmmate engines they reach the engine's FFmpeg-subset ASF demuxer (winedmo.so, LGPL glue). This
//! code only supplies the byte source, moves packets and copies stream descriptions.
//!
//! Every winedmo call (and so every read of the application's IStream or file) happens on one
//! worker thread per open file, as Windows' reader reads on its own thread; the reader's calls
//! wait for the worker's answer.
//!
//! Untrusted input: packet sizes, stream counts and format blocks coming back are bounded before
//! anything is copied; a source read never goes past the source's size.

use std::ffi::c_void;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, E_NOINTERFACE, E_POINTER, HANDLE, S_OK};
use windows::Win32::Media::DxMediaObjects::{
    DMO_OUTPUT_DATA_BUFFER, IMediaBuffer, IMediaBuffer_Vtbl,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
};
use windows::Win32::System::Com::{ISequentialStream, IStream, STREAM_SEEK_SET};
use windows::Win32::System::IO::OVERLAPPED;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, s, w};

/// Largest packet taken from the demuxer.
const MAX_PACKET: usize = 32 << 20;
/// First packet buffer size (grown on STATUS_BUFFER_TOO_SMALL up to MAX_PACKET).
const FIRST_PACKET: usize = 1 << 20;
/// Largest number of streams described.
pub const MAX_STREAMS: u32 = 63;
/// Largest stream format block copied.
const MAX_FORMAT: usize = 1 << 20;

const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001_u32 as i32;

const FLAG_SYNCPOINT: u32 = 1;
const FLAG_TIME: u32 = 2;
const FLAG_TIMELENGTH: u32 = 4;

/// `struct winedmo_stream` (include/wine/winedmo.h): the source callbacks winedmo calls.
#[repr(C)]
struct WinedmoStream {
    seek: unsafe extern "C" fn(*mut WinedmoStream, *mut u64) -> i32,
    read: unsafe extern "C" fn(*mut WinedmoStream, *mut u8, *mut u32) -> i32,
}

type CreateFn = unsafe extern "C" fn(
    *const u16,
    *mut WinedmoStream,
    u64,
    *mut i64,
    *mut u32,
    *mut u16,
    *mut u64,
) -> i32;
type DestroyFn = unsafe extern "C" fn(*mut u64) -> i32;
type ReadFn = unsafe extern "C" fn(u64, *mut u32, *mut DMO_OUTPUT_DATA_BUFFER, *mut u32) -> i32;
type SeekFn = unsafe extern "C" fn(u64, i64) -> i32;
type TypeFn = unsafe extern "C" fn(u64, u32, *mut GUID, *mut *mut u8) -> i32;
type FreeFn = unsafe extern "C" fn(*mut c_void);
type MsizeFn = unsafe extern "C" fn(*mut c_void) -> usize;

struct Api {
    create: CreateFn,
    destroy: DestroyFn,
    read: ReadFn,
    seek: SeekFn,
    stream_type: TypeFn,
    /// The CRT free and _msize of winedmo's own allocations (stream format blocks).
    free: Option<FreeFn>,
    msize: Option<MsizeFn>,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: plain module/proc lookups; the signatures are winedmo.spec's.
        unsafe {
            let m = LoadLibraryW(w!("winedmo.dll")).ok()?;
            let f = |n| GetProcAddress(m, n);
            let crt = GetModuleHandleW(w!("ucrtbase.dll")).ok();
            let free = crt
                .and_then(|u| GetProcAddress(u, s!("free")))
                .map(|p| std::mem::transmute::<unsafe extern "system" fn() -> isize, FreeFn>(p));
            let msize = crt
                .and_then(|u| GetProcAddress(u, s!("_msize")))
                .map(|p| std::mem::transmute::<unsafe extern "system" fn() -> isize, MsizeFn>(p));
            Some(Api {
                create: std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateFn>(f(
                    s!("winedmo_demuxer_create"),
                )?),
                destroy: std::mem::transmute::<unsafe extern "system" fn() -> isize, DestroyFn>(f(
                    s!("winedmo_demuxer_destroy"),
                )?),
                read: std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadFn>(f(s!(
                    "winedmo_demuxer_read"
                ))?),
                seek: std::mem::transmute::<unsafe extern "system" fn() -> isize, SeekFn>(f(s!(
                    "winedmo_demuxer_seek"
                ))?),
                stream_type: std::mem::transmute::<unsafe extern "system" fn() -> isize, TypeFn>(
                    f(s!("winedmo_demuxer_stream_type"))?,
                ),
                free,
                msize,
            })
        }
    })
    .as_ref()
}

/// Where the bytes come from: the application's IStream or a file this reader opened.
pub enum Source {
    Stream(IStream),
    File(HANDLE),
}

// SAFETY: the source is used by one thread at a time (the worker); IStream is called from
// another thread than the one that passed it, as Windows' reader does.
unsafe impl Send for Source {}

impl Drop for Source {
    fn drop(&mut self) {
        if let Source::File(h) = self {
            // SAFETY: a handle this reader opened.
            let _ = unsafe { CloseHandle(*h) };
        }
    }
}

impl Source {
    /// Opens a file for reading: the handle and its size.
    pub fn open_file(path: PCWSTR) -> Result<(Source, u64), HRESULT> {
        use windows::Win32::Storage::FileSystem::{CreateFileW, GetFileSizeEx};
        // SAFETY: path is the caller's NUL-terminated string; plain file calls.
        unsafe {
            let h = CreateFileW(
                path,
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
            .map_err(|e| e.code())?;
            let src = Source::File(h);
            let mut size = 0i64;
            GetFileSizeEx(h, &mut size).map_err(|e| e.code())?;
            Ok((src, size.max(0) as u64))
        }
    }
}

/// The worker's view of the source: its own position, and the stream's (an IStream is only
/// seeked when a read needs it, and never to or past its end).
#[repr(C)]
struct Ctx {
    cb: WinedmoStream,
    src: Source,
    size: u64,
    pos: u64,
    src_pos: Option<u64>,
}

impl Ctx {
    fn read_at(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        let left = self.size.saturating_sub(self.pos);
        let want = (buf.len() as u64).min(left) as usize;
        if want == 0 {
            return Ok(0);
        }
        let mut done = 0usize;
        while done < want {
            let chunk = (want - done).min(u32::MAX as usize >> 1) as u32;
            let at = self.pos + done as u64;
            let mut got = 0u32;
            match &self.src {
                Source::Stream(st) => {
                    if self.src_pos != Some(at) {
                        // SAFETY: COM call on the live stream (offset < size, checked above).
                        unsafe { st.Seek(at as i64, STREAM_SEEK_SET, None) }.map_err(|_| ())?;
                    }
                    let seq: &ISequentialStream = st;
                    // SAFETY: the buffer has room for `chunk` bytes from `done`.
                    let hr = unsafe {
                        seq.Read(
                            buf[done..].as_mut_ptr() as *mut c_void,
                            chunk,
                            Some(&mut got as *mut u32),
                        )
                    };
                    if hr.is_err() {
                        self.src_pos = None;
                        return Err(());
                    }
                }
                Source::File(h) => {
                    let mut ov = OVERLAPPED::default();
                    ov.Anonymous.Anonymous.Offset = at as u32;
                    ov.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
                    // SAFETY: a synchronous read into the caller's buffer at an explicit offset.
                    let r = unsafe {
                        ReadFile(
                            *h,
                            Some(&mut buf[done..done + chunk as usize]),
                            Some(&mut got as *mut u32),
                            Some(&mut ov as *mut OVERLAPPED),
                        )
                    };
                    if r.is_err() {
                        return Err(());
                    }
                }
            }
            let got = (got as usize).min(chunk as usize);
            done += got;
            self.src_pos = Some(self.pos + done as u64);
            if got == 0 {
                break;
            }
        }
        self.pos += done as u64;
        Ok(done)
    }
}

unsafe extern "C" fn cb_seek(s: *mut WinedmoStream, pos: *mut u64) -> i32 {
    if s.is_null() || pos.is_null() {
        return STATUS_UNSUCCESSFUL;
    }
    // SAFETY: `s` is the first field of the worker's Ctx, alive for the demuxer's life.
    unsafe {
        let ctx = &mut *(s as *mut Ctx);
        ctx.pos = (*pos).min(ctx.size);
        *pos = ctx.pos;
    }
    0
}

unsafe extern "C" fn cb_read(s: *mut WinedmoStream, buf: *mut u8, size: *mut u32) -> i32 {
    if s.is_null() || size.is_null() || (buf.is_null() && unsafe { *size } != 0) {
        return STATUS_UNSUCCESSFUL;
    }
    // SAFETY: as cb_seek; winedmo passes its buffer of `*size` bytes.
    unsafe {
        let ctx = &mut *(s as *mut Ctx);
        let b = std::slice::from_raw_parts_mut(buf, *size as usize);
        match ctx.read_at(b) {
            Ok(n) => {
                *size = n as u32;
                0
            }
            Err(()) => {
                *size = 0;
                STATUS_UNSUCCESSFUL
            }
        }
    }
}

// ---- the IMediaBuffer winedmo writes packets into ----

#[repr(C)]
struct MediaBuf {
    vtbl: &'static IMediaBuffer_Vtbl,
    data: Vec<u8>,
    len: u32,
}

unsafe extern "system" fn mb_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers.
    unsafe {
        if *iid == IUnknown::IID || *iid == IMediaBuffer::IID {
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

/// The buffer lives on the worker's stack for the call; references are not counted.
unsafe extern "system" fn mb_add(_: *mut c_void) -> u32 {
    2
}

unsafe extern "system" fn mb_rel(_: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn mb_set_len(this: *mut c_void, len: u32) -> HRESULT {
    // SAFETY: `this` is a live MediaBuf.
    let b = unsafe { &mut *(this as *mut MediaBuf) };
    if len as usize > b.data.len() {
        return windows::Win32::Foundation::E_INVALIDARG;
    }
    b.len = len;
    S_OK
}

unsafe extern "system" fn mb_max(this: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: as above; checked out-pointer.
    unsafe { *out = (*(this as *mut MediaBuf)).data.len() as u32 };
    S_OK
}

unsafe extern "system" fn mb_get(this: *mut c_void, data: *mut *mut u8, len: *mut u32) -> HRESULT {
    // SAFETY: as above; optional out-pointers.
    unsafe {
        let b = &mut *(this as *mut MediaBuf);
        if !data.is_null() {
            *data = b.data.as_mut_ptr();
        }
        if !len.is_null() {
            *len = b.len;
        }
    }
    S_OK
}

static MB_VTBL: IMediaBuffer_Vtbl = IMediaBuffer_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: mb_qi,
        AddRef: mb_add,
        Release: mb_rel,
    },
    SetLength: mb_set_len,
    GetMaxLength: mb_max,
    GetBufferAndLength: mb_get,
};

// ---- the worker ----

/// A demultiplexed packet (times in 100 ns).
#[derive(Debug, Clone)]
pub struct Packet {
    /// Index of the stream (0-based).
    pub stream: u32,
    pub data: Vec<u8>,
    pub pts: Option<i64>,
    pub duration: Option<i64>,
    pub sync: bool,
}

/// A stream as winedmo describes it: its major type and format block (a WAVEFORMATEX with its
/// extra bytes, or an MFVIDEOFORMAT with the codec data after it).
#[derive(Debug, Clone)]
pub struct StreamDesc {
    pub major: GUID,
    pub format: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Info {
    /// 100 ns.
    pub duration: i64,
    pub streams: Vec<StreamDesc>,
}

enum Cmd {
    Read,
    Seek(i64),
}

enum Reply {
    Packet(Option<Packet>),
    Done,
}

/// The worker's channels, and the generation of the position the next read starts from.
struct Io {
    tx: Option<Sender<Cmd>>,
    rx: Receiver<Reply>,
    thread: Option<JoinHandle<()>>,
    generation: u64,
}

/// An open demuxer on its worker thread (closed on drop). Its own lock serialises the worker's
/// requests, so callers read it without holding the reader's lock (the application's IStream
/// runs during a read). A seek is recorded with a generation and applied before the next read;
/// each packet comes back tagged with the generation of the position it was read from.
pub struct Demux {
    io: Mutex<Io>,
    pending: Mutex<Option<(i64, u64)>>,
}

/// MEDIATYPE_Audio / MEDIATYPE_Video (= MFMediaType_*).
pub const MAJOR_AUDIO: GUID = GUID::from_u128(0x73647561_0000_0010_8000_00aa00389b71);
pub const MAJOR_VIDEO: GUID = GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);

const WFX_LEN: usize = 18;

/// The bytes of a winedmo format block to copy: what its own header says, never more than the
/// allocation holds (`alloc`, from the CRT's _msize); None when it is not a block we read.
///
/// # Safety
/// `p` points to an allocation of `alloc` bytes.
unsafe fn format_len(major: &GUID, p: *const u8, alloc: usize) -> Option<usize> {
    // SAFETY: per the contract; the header fields read lie within `alloc` (checked first).
    unsafe {
        if *major == MAJOR_AUDIO {
            if alloc < WFX_LEN {
                return None;
            }
            let cb = u16::from_le_bytes([*p.add(16), *p.add(17)]) as usize;
            Some((WFX_LEN + cb).min(alloc))
        } else if *major == MAJOR_VIDEO {
            let min = size_of::<windows::Win32::Media::MediaFoundation::MFVIDEOFORMAT>();
            if alloc < min {
                return None;
            }
            let size = u32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)]) as usize;
            (size >= min).then_some(size.min(alloc))
        } else {
            None
        }
    }
}

fn describe(api: &Api, h: u64, count: u32) -> Vec<StreamDesc> {
    let mut v = vec![];
    for i in 0..count.min(MAX_STREAMS) {
        let mut major = GUID::zeroed();
        let mut fmt: *mut u8 = std::ptr::null_mut();
        // SAFETY: winedmo call with valid out-pointers; the block it returns is freed below.
        let st = unsafe { (api.stream_type)(h, i, &mut major, &mut fmt) };
        let mut format = vec![];
        if st == 0
            && !fmt.is_null()
            && let Some(msize) = api.msize
        {
            // SAFETY: a live CRT allocation of winedmo's.
            let alloc = unsafe { msize(fmt as *mut c_void) };
            // _msize's failure value ((size_t)-1) or an empty block: the size is unknown, the
            // format is not read
            let alloc = if alloc == usize::MAX { 0 } else { alloc };
            // SAFETY: the block is `alloc` bytes.
            if let Some(n) = unsafe { format_len(&major, fmt, alloc) }.filter(|&n| n <= MAX_FORMAT)
            {
                // SAFETY: n <= alloc.
                format = unsafe { std::slice::from_raw_parts(fmt, n) }.to_vec();
                // a block cut to its allocation says so in its own size field, so whoever
                // trusts that field (an app, a DMO) never reads past the copy
                if major == MAJOR_AUDIO {
                    format[16..18].copy_from_slice(&((n - WFX_LEN) as u16).to_le_bytes());
                } else if major == MAJOR_VIDEO {
                    format[..4].copy_from_slice(&(n as u32).to_le_bytes());
                }
            }
        }
        if !fmt.is_null()
            && let Some(free) = api.free
        {
            // SAFETY: winedmo allocated it with this CRT.
            unsafe { free(fmt as *mut c_void) };
        }
        v.push(StreamDesc { major, format });
    }
    v
}

fn read_packet(api: &Api, h: u64, buf: &mut MediaBuf) -> Option<Packet> {
    loop {
        let mut out = DMO_OUTPUT_DATA_BUFFER {
            // SAFETY: a borrowed pointer to `buf`, never released through this field.
            pBuffer: std::mem::ManuallyDrop::new(Some(unsafe {
                IMediaBuffer::from_raw(buf as *mut MediaBuf as *mut c_void)
            })),
            dwStatus: 0,
            rtTimestamp: 0,
            rtTimelength: 0,
        };
        let mut stream = 0u32;
        let mut size = 0u32;
        buf.len = 0;
        // SAFETY: winedmo call; `out` and `buf` live across it.
        let st = unsafe { (api.read)(h, &mut stream, &mut out, &mut size) };
        match st {
            0 => {
                let len = (buf.len as usize).min(buf.data.len());
                return Some(Packet {
                    stream,
                    data: buf.data[..len].to_vec(),
                    pts: (out.dwStatus & FLAG_TIME != 0).then_some(out.rtTimestamp),
                    duration: (out.dwStatus & FLAG_TIMELENGTH != 0).then_some(out.rtTimelength),
                    sync: out.dwStatus & FLAG_SYNCPOINT != 0,
                });
            }
            STATUS_BUFFER_TOO_SMALL
                if (size as usize) > buf.data.len() && (size as usize) <= MAX_PACKET =>
            {
                buf.data.resize(size as usize, 0);
            }
            _ => return None,
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Demux {
    /// Opens `src` (`size` bytes; `url` names it for format detection) on a new worker thread.
    pub fn open(src: Source, size: u64, url: Option<Vec<u16>>) -> Result<(Demux, Info), HRESULT> {
        let api = api().ok_or(E_FAIL)?;
        let (tx, wrx) = channel::<Cmd>();
        let (wtx, rx) = channel::<Reply>();
        let (itx, irx) = channel::<Result<Info, HRESULT>>();
        let thread = std::thread::Builder::new()
            .name("vmmate wm reader".into())
            .spawn(move || {
                // The callbacks' state, at a fixed address for the demuxer's life; winedmo gets
                // a pointer to its first field.
                let ctx = Box::into_raw(Box::new(Ctx {
                    cb: WinedmoStream {
                        seek: cb_seek,
                        read: cb_read,
                    },
                    src,
                    size,
                    pos: 0,
                    src_pos: None,
                }));
                let mut duration = 0i64;
                let mut count = 0u32;
                let mut mime = [0u16; 256];
                let mut h = 0u64;
                let url_ptr = url.as_ref().map_or(std::ptr::null(), |u| u.as_ptr());
                // SAFETY: winedmo call; ctx (its callbacks' state) outlives the demuxer.
                let st = unsafe {
                    (api.create)(
                        url_ptr,
                        std::ptr::addr_of_mut!((*ctx).cb),
                        size,
                        &mut duration,
                        &mut count,
                        mime.as_mut_ptr(),
                        &mut h,
                    )
                };
                if st != 0 || h == 0 {
                    let _ = itx.send(Err(windows::Win32::Foundation::E_FAIL));
                    // SAFETY: the box made above; no demuxer refers to it.
                    drop(unsafe { Box::from_raw(ctx) });
                    return;
                }
                let streams = describe(api, h, count);
                let _ = itx.send(Ok(Info { duration, streams }));
                let mut buf = MediaBuf {
                    vtbl: &MB_VTBL,
                    data: vec![0; FIRST_PACKET],
                    len: 0,
                };
                while let Ok(cmd) = wrx.recv() {
                    let r = match cmd {
                        Cmd::Read => Reply::Packet(read_packet(api, h, &mut buf)),
                        Cmd::Seek(t) => {
                            // SAFETY: winedmo call on our demuxer.
                            unsafe { (api.seek)(h, t) };
                            Reply::Done
                        }
                    };
                    if wtx.send(r).is_err() {
                        break;
                    }
                }
                // SAFETY: our demuxer, destroyed once; then the callbacks' state and the source.
                unsafe {
                    (api.destroy)(&mut h);
                    drop(Box::from_raw(ctx));
                }
            })
            .map_err(|_| E_FAIL)?;
        let info = match irx.recv() {
            Ok(Ok(i)) => i,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(E_FAIL);
            }
        };
        Ok((
            Demux {
                io: Mutex::new(Io {
                    tx: Some(tx),
                    rx,
                    thread: Some(thread),
                    generation: 0,
                }),
                pending: Mutex::new(None),
            },
            info,
        ))
    }

    /// The next packet in file order (None at the end or on an error), and the generation of
    /// the position it was read from.
    pub fn read(&self) -> (Option<Packet>, u64) {
        let mut io = lock(&self.io);
        let pending = lock(&self.pending).take();
        if let Some((t, g)) = pending {
            if let Some(tx) = io.tx.as_ref()
                && tx.send(Cmd::Seek(t)).is_ok()
            {
                let _ = io.rx.recv();
            }
            io.generation = g;
        }
        let g = io.generation;
        let Some(tx) = io.tx.as_ref() else {
            return (None, g);
        };
        if tx.send(Cmd::Read).is_err() {
            return (None, g);
        }
        match io.rx.recv() {
            Ok(Reply::Packet(p)) => (p, g),
            _ => (None, g),
        }
    }

    /// Positions every stream at `time` (100 ns) before the next read, which then reports
    /// `generation`. Never waits for a read in progress.
    pub fn seek_later(&self, time: i64, generation: u64) {
        *lock(&self.pending) = Some((time, generation));
    }
}

impl Drop for Demux {
    fn drop(&mut self) {
        // closing the channel ends the worker, which destroys the demuxer and the source
        let io = self.io.get_mut().unwrap_or_else(|e| e.into_inner());
        io.tx = None;
        if let Some(t) = io.thread.take() {
            let _ = t.join();
        }
    }
}
