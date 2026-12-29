//! vmmate's Media Foundation codec classes in environments (crates/vmmate-media,
//! docs/designs/mfplat-rust.md §5.1): `vmmate_media.dll` (x86-64 into system32, i686 into
//! syswow64), the engine's `vmmmedia.dll` call gate beside each, and the classes' COM
//! registration pointed at them in the stopped clone's `system.reg`. Default on; switches read
//! when an environment is created or reset:
//!   VMMATE_MEDIA=0              Wine's own classes (A/B only: they have no decoders without GStreamer)
//!   VMMATE_MEDIA_OFF=h264,aac,colorconv,vproc,h264enc,wma,wmv,resampler,mp4sink,avisplit,
//!                    waveparser,mpegsplit,mpegvideo,yuvcodec,wmreader,hevc,vp9,av1,opus,
//!                    vorbis,dsdecode
//!                               single classes back to Wine's (`all`: every class)
//! (each also as VMMATE_*, like the controller's other variables; VMMATE_ wins).
//! The transform registrations (MediaFoundation\Transforms, what MFTEnum reads) are Wine's own
//! and carry the same class IDs, so only InprocServer32 changes, except for the decoders Wine
//! has none of (HEVC, VP9, AV1, Opus: [`NEW_MFTS`]), whose Transforms and category keys are written
//! here, and Matroska/WebM, which Wine has no byte-stream handler for ([`MKV_HANDLERS`]).

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// One class: switch name, CLSID (registry spelling), Wine's DLL for it.
struct Class {
    name: &'static str,
    clsid: &'static str,
    wine_dll: &'static str,
}

const CLASSES: &[Class] = &[
    Class {
        name: "h264",
        clsid: "{62CE7E72-4C71-4D20-B15D-452831A87D9D}",
        wine_dll: "msmpeg2vdec.dll",
    },
    Class {
        name: "aac",
        clsid: "{32D186A7-218F-4C75-8876-DD77273A8999}",
        wine_dll: "msauddecmft.dll",
    },
    Class {
        name: "colorconv",
        clsid: "{98230571-0087-4204-B020-3282538E57D3}",
        wine_dll: "colorcnv.dll",
    },
    Class {
        name: "vproc",
        clsid: "{88753B26-5B24-49BD-B2E7-0C445C78C982}",
        wine_dll: "msvproc.dll",
    },
    Class {
        name: "h264enc",
        clsid: "{6CA50344-051A-4DED-9779-A43305165E35}",
        wine_dll: "mfh264enc.dll",
    },
    // The Windows Media decoders (WMA v1/v2/Pro, WMV1/WMV2) on the engine's LGPL FFmpeg
    // subset; Wine registers them to winegstreamer, which has no decoder without GStreamer.
    Class {
        name: "wma",
        clsid: "{2EEB4ADF-4578-4D10-BCA7-BB955F56320A}",
        wine_dll: "winegstreamer.dll",
    },
    Class {
        name: "wmv",
        clsid: "{82D353DF-90BD-4382-8BC2-3F6192B76E34}",
        wine_dll: "winegstreamer.dll",
    },
    // The audio resampler (MFT and DMO faces); Wine's resampledmo forwards to winegstreamer.
    Class {
        name: "resampler",
        clsid: "{F447B69E-1884-4A7E-8055-346F74D6EDB3}",
        wine_dll: "resampledmo.dll",
    },
    // The MPEG-4 sink's class factory (MFCreateMPEG4MediaSink, the sink writer's MPEG-4
    // container); Wine's mfmp4srcsnk forwards to winegstreamer.
    Class {
        name: "mp4sink",
        clsid: "{A22C4FC7-6E91-4E1D-89E9-53B2667B72BA}",
        wine_dll: "mfmp4srcsnk.dll",
    },
    // DirectShow's AVI splitter and WAVE parser: quartz's public classes aggregate winegstreamer's
    // wg_avi_splitter / wg_wave_parser (quartz/parser.c), which only a GStreamer build has. Wine
    // registers neither key here, so a switched-off class points at the code-free forwarder.
    Class {
        name: "avisplit",
        clsid: "{272BFBFB-50D0-4078-B600-1E959C301337}",
        wine_dll: "winegstreamer.dll",
    },
    Class {
        name: "waveparser",
        clsid: "{3F839EC7-5EA6-49E1-80C2-1EA300F8B0E0}",
        wine_dll: "winegstreamer.dll",
    },
    // DirectShow's MPEG-1 stream splitter and MPEG video decoder (quartz aggregates
    // winegstreamer's wg_mpeg1_splitter / wg_mpeg_video_decoder): the splitter only with the
    // decoder, so an MPEG file never renders as audio alone.
    Class {
        name: "mpegsplit",
        clsid: "{A8EDBF98-2442-42C5-85A1-AB05A580DF53}",
        wine_dll: "winegstreamer.dll",
    },
    Class {
        name: "mpegvideo",
        clsid: "{5ED2E5F6-BF3E-4180-83A4-4847CC5B4EA3}",
        wine_dll: "winegstreamer.dll",
    },
    // HEVC, VP9 and AV1 decoders (VideoToolbox; codecs lane): Wine has no such classes, so a
    // switched-off one points at a DLL vmmate engines do not have (not creatable).
    Class {
        name: "hevc",
        clsid: "{420A51A3-D605-430C-B4FC-45274FA6C562}",
        wine_dll: "winegstreamer.dll",
    },
    Class {
        name: "vp9",
        clsid: "{E3AAF548-C9A4-4C6E-234D-5ADA374B0000}",
        wine_dll: "winegstreamer.dll",
    },
    Class {
        name: "av1",
        clsid: "{5C4E2B47-3A1F-4F8E-9D6B-2A7C1E0F4B93}",
        wine_dll: "winegstreamer.dll",
    },
    // Opus decoder (AudioToolbox; codecs2 lane): no Wine class either
    Class {
        name: "opus",
        clsid: "{63E17C10-2D43-4C42-8FE3-8D8B63E46A6A}",
        wine_dll: "winegstreamer.dll",
    },
    // Vorbis decoder (lewton on the native side; codecs4 lane): no Wine class, no Windows one
    Class {
        name: "vorbis",
        clsid: "{77B940AF-D172-4747-9376-1ABB2BA4287D}",
        wine_dll: "winegstreamer.dll",
    },
    // DirectShow's decoding parser (winegstreamer's decodebin_parser: MP4 and Matroska/WebM
    // demultiplexed and decoded in one filter; codecs3 lane). Wine registers it only in a
    // GStreamer build, so the filter mapper entry is written here too ([`DECODEBIN_FILTER`]).
    Class {
        name: "dsdecode",
        clsid: DECODEBIN_CLSID,
        wine_dll: "winegstreamer.dll",
    },
];

const DECODEBIN_CLSID: &str = "{F9D8D64E-A144-47DC-8EE0-F53498372C29}";
/// The filter mapper's category (CLSID_LegacyAmFilterCategory): its Instance subkeys are the
/// filters IFilterMapper2 enumerates for the graph builder.
const FILTER_CATEGORY: &str = "{083863F1-70DE-11D0-BD40-00A0C911CE86}";
const MERIT_NORMAL: u32 = 0x0060_0000;
const MEDIATYPE_STREAM: &str = "e436eb83-524f-11ce-9f53-0020af0ba770";
const MEDIATYPE_AUDIO: &str = "73647561-0000-0010-8000-00aa00389b71";
const MEDIATYPE_VIDEO: &str = "73646976-0000-0010-8000-00aa00389b71";
const GUID_NULL: &str = "00000000-0000-0000-0000-000000000000";
const REG_PINFLAG_B_OUTPUT: u32 = 0x8;

/// One registered pin: flags and (major, minor) media types, GUIDs as "xxxxxxxx-xxxx-...".
type FilterPin = (u32, &'static [(&'static str, &'static str)]);

/// The decoding parser as winegstreamer's DllRegisterServer registers it (main.c
/// reg_decodebin_parser): merit MERIT_NORMAL - 1, a Stream input and Audio and Video outputs.
const DECODEBIN_FILTER: (u32, &[FilterPin]) = (
    MERIT_NORMAL - 1,
    &[
        (0, &[(MEDIATYPE_STREAM, GUID_NULL)]),
        (REG_PINFLAG_B_OUTPUT, &[(MEDIATYPE_AUDIO, GUID_NULL)]),
        (REG_PINFLAG_B_OUTPUT, &[(MEDIATYPE_VIDEO, GUID_NULL)]),
    ],
);

/// A GUID string's bytes in memory order (Data1-3 little-endian).
fn guid_bytes(g: &str) -> [u8; 16] {
    let h: Vec<u8> = g
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .as_bytes()
        .chunks(2)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap_or("00"), 16).unwrap_or(0))
        .collect();
    let mut b = [0u8; 16];
    if h.len() == 16 {
        b[..4].copy_from_slice(&[h[3], h[2], h[1], h[0]]);
        b[4..6].copy_from_slice(&[h[5], h[4]]);
        b[6..8].copy_from_slice(&[h[7], h[6]]);
        b[8..].copy_from_slice(&h[8..]);
    }
    b
}

/// The FilterData value quartz's IFilterMapper2::RegisterFilter writes for a REGFILTER2 version 2
/// (Wine's filtermapper.c FM2_WriteFilterData: REG_RF, then per pin REG_RFP and its REG_TYPEs,
/// then the distinct GUIDs; offsets from the start of the blob). No categories, no mediums.
fn filter_data(merit: u32, pins: &[FilterPin]) -> Vec<u8> {
    let head = 16 + pins.iter().map(|p| 24 + 16 * p.1.len()).sum::<usize>();
    let mut guids: Vec<[u8; 16]> = vec![];
    let mut at = |g: &str| -> u32 {
        let b = guid_bytes(g);
        let i = guids.iter().position(|x| *x == b).unwrap_or_else(|| {
            guids.push(b);
            guids.len() - 1
        });
        (head + 16 * i) as u32
    };
    let mut out = vec![];
    for v in [2u32, merit, pins.len() as u32, 0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for (i, (flags, types)) in pins.iter().enumerate() {
        out.extend_from_slice(&[b'0' + i as u8, b'p', b'i', b'3']);
        for v in [*flags, 0, types.len() as u32, 0, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for (j, (major, minor)) in types.iter().enumerate() {
            out.extend_from_slice(&[b'0' + j as u8, b't', b'y', b'3']);
            let (a, b) = (at(major), at(minor));
            for v in [0, a, b] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    for g in &guids {
        out.extend_from_slice(g);
    }
    out
}

/// Bytes as a .reg hex value body (24 per line, as the other values here are written).
fn hex_lines(bytes: &[u8]) -> String {
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    hex.chunks(24)
        .map(|c| c.join(","))
        .collect::<Vec<_>>()
        .join(",\\\n  ")
}

/// The decoding parser's filter mapper entry in one view (`clsid_root`: that view's
/// Software\Classes\CLSID): written when the class is ours there, removed again only when it
/// is the entry vmmate wrote (a GStreamer build's own registration stays).
fn filter_registry(new: String, clsid_root: &str, ours: bool) -> String {
    let key = format!("{clsid_root}\\\\{FILTER_CATEGORY}\\\\Instance\\\\{DECODEBIN_CLSID}");
    let (merit, pins) = DECODEBIN_FILTER;
    let mine = vec![
        format!("\"CLSID\"=\"{DECODEBIN_CLSID}\""),
        format!(
            "\"FilterData\"=hex:{}",
            hex_lines(&filter_data(merit, pins))
        ),
        "\"FriendlyName\"=\"GStreamer splitter filter\"".to_string(),
    ];
    if ours {
        set_key(&new, &key, Some(&mine), unix_now())
    } else if key_body(&new, &key).is_some_and(|b| norm_body(&b) == norm_body(&mine.join("\n"))) {
        set_key(&new, &key, None, unix_now())
    } else {
        new
    }
}

/// Decoder transforms Wine does not register: (switch, CLSID in the Transforms key's spelling,
/// name, input subtype FOURCCs, kind). Video outputs are the H.264 decoder's (NV12, YV12, IYUV,
/// I420, YUY2), audio outputs float and PCM.
type NewMft = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static [u8; 4]],
    MftKind,
);
const NEW_MFTS: &[NewMft] = &[
    (
        "hevc",
        "420a51a3-d605-430c-b4fc-45274fa6c562",
        "Microsoft H265 Video Decoder MFT",
        &[b"HEVC", b"HEVS"],
        MftKind::Video,
    ),
    (
        "vp9",
        "e3aaf548-c9a4-4c6e-234d-5ada374b0000",
        "Microsoft VP9 Video Decoder MFT",
        &[b"VP90"],
        MftKind::Video,
    ),
    (
        "av1",
        "5c4e2b47-3a1f-4f8e-9d6b-2a7c1e0f4b93",
        "vmmate AV1 Video Decoder MFT",
        &[b"AV01"],
        MftKind::Video,
    ),
    (
        "opus",
        "63e17c10-2d43-4c42-8fe3-8d8b63e46a6a",
        "Microsoft Opus Audio Decoder MFT",
        // MFAudioFormat_Opus: WAVE_FORMAT_OPUS 0x704F as Data1
        &[&[0x4f, 0x70, 0, 0]],
        MftKind::Audio,
    ),
    (
        "vorbis",
        "77b940af-d172-4747-9376-1abb2ba4287d",
        "vmmate Vorbis Audio Decoder MFT",
        // WAVE_FORMAT_OGG_VORBIS_MODE_3_PLUS 0x6771 as Data1 (what the demultiplexer's
        // WAVEFORMATEX becomes)
        &[&[0x71, 0x67, 0, 0]],
        MftKind::Audio,
    ),
];

/// A new transform's media kind: its major type, outputs and decoder category.
#[derive(Clone, Copy)]
enum MftKind {
    Video,
    Audio,
}

impl MftKind {
    fn major(self) -> &'static [u8; 4] {
        match self {
            MftKind::Video => b"vids",
            MftKind::Audio => b"auds",
        }
    }
    fn outputs(self) -> &'static [&'static [u8; 4]] {
        match self {
            MftKind::Video => &MFT_OUTPUTS,
            // MFAudioFormat_Float (3), MFAudioFormat_PCM (1)
            MftKind::Audio => &[&[3, 0, 0, 0], &[1, 0, 0, 0]],
        }
    }
    fn category(self) -> &'static str {
        match self {
            MftKind::Video => VIDEO_DECODER_CATEGORY,
            MftKind::Audio => AUDIO_DECODER_CATEGORY,
        }
    }
}
const MFT_OUTPUTS: [&[u8; 4]; 5] = [b"NV12", b"YV12", b"IYUV", b"I420", b"YUY2"];
/// MFT_CATEGORY_VIDEO_DECODER in the registry's spelling.
const VIDEO_DECODER_CATEGORY: &str = "d6c02d4b-6833-45b4-971a-05a4b04bab91";
/// MFT_CATEGORY_AUDIO_DECODER in the registry's spelling.
const AUDIO_DECODER_CATEGORY: &str = "9ea73fb4-ef7a-4559-8d5d-719d8f0426c7";
/// Matroska/WebM extensions and MIME types, given to Wine's media source (mfsrcsnk's MPEG-4
/// byte-stream plugin, which opens any file winedmo's demultiplexer recognises by content):
/// vmmate's winedmo demultiplexes Matroska.
const MKV_HANDLERS: [&str; 6] = [
    ".mkv",
    ".webm",
    "video/webm",
    "audio/webm",
    "video/x-matroska",
    "audio/x-matroska",
];
const MKV_HANDLER_VALUE: &str =
    "\"{271c3902-6095-4c45-a22f-20091816ee9e}\"=\"MPEG4 Byte Stream Handler\"";

/// An MFT_REGISTER_TYPE_INFO array (major type, subtype GUIDs in memory order) as .reg hex.
fn type_info_hex(major: &[u8; 4], subtypes: &[&[u8; 4]]) -> String {
    let mut bytes = vec![];
    let guid = |fourcc: &[u8; 4], out: &mut Vec<u8>| {
        out.extend_from_slice(fourcc); // Data1 (little-endian FOURCC)
        out.extend_from_slice(&[0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
    };
    for s in subtypes {
        guid(major, &mut bytes);
        guid(s, &mut bytes);
    }
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    hex.chunks(24)
        .map(|c| c.join(","))
        .collect::<Vec<_>>()
        .join(",\\\n  ")
}

/// The lines of one new transform's Transforms key.
fn mft_lines(name: &str, inputs: &[&[u8; 4]], kind: MftKind) -> Vec<String> {
    vec![
        format!("@=\"{name}\""),
        format!("\"InputTypes\"=hex:{}", type_info_hex(kind.major(), inputs)),
        "\"MFTFlags\"=dword:00000001".to_string(),
        format!(
            "\"OutputTypes\"=hex:{}",
            type_info_hex(kind.major(), kind.outputs())
        ),
    ]
}

/// The values of `key` (without the #time line and blank lines), joined; None without the key.
fn key_body(text: &str, key: &str) -> Option<String> {
    let all: Vec<&str> = text.lines().collect();
    let head = format!("[{}]", key.to_ascii_lowercase());
    let s = all.iter().position(|l| is_head(l, &head))?;
    let end = all[s + 1..]
        .iter()
        .position(|l| l.starts_with('['))
        .map_or(all.len(), |p| s + 1 + p);
    let body: Vec<&str> = all[s + 1..end]
        .iter()
        .copied()
        .filter(|l| !l.starts_with("#time=") && !l.is_empty())
        .collect();
    Some(body.join("\n"))
}

/// A key body as the registry means it, not as it is spelt: wineserver rewrites system.reg with
/// its own hex line wrapping (server/registry.c dump_value: `\\` + newline + two spaces after
/// about 76 columns) and lower-case hex, so continuations and whitespace are dropped and the
/// text compared case-insensitively.
fn norm_body(body: &str) -> String {
    body.replace("\\\r\n", "")
        .replace("\\\n", "")
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// `text` with the key `key` holding exactly `lines` (created when missing), or removed when
/// `lines` is None. Only for keys vmmate owns (it replaces the whole key).
pub(crate) fn set_key(text: &str, key: &str, lines: Option<&[String]>, now: u64) -> String {
    let mut all: Vec<String> = text.lines().map(str::to_string).collect();
    let head = format!("[{}]", key.to_ascii_lowercase());
    let start = all.iter().position(|l| is_head(l, &head));
    let mut append = String::new();
    let filetime = (now + 11_644_473_600) * 10_000_000;
    match (start, lines) {
        (Some(s), want) => {
            let end = all[s + 1..]
                .iter()
                .position(|l| l.starts_with('['))
                .map_or(all.len(), |p| s + 1 + p);
            let body: Vec<String> = all[s + 1..end]
                .iter()
                .filter(|l| !l.starts_with("#time=") && !l.is_empty())
                .cloned()
                .collect();
            // continuation lines belong to their value: compare the joined body
            let same =
                want.is_some_and(|w| norm_body(&body.join("\n")) == norm_body(&w.join("\n")));
            if !same {
                let mut repl = vec![];
                if let Some(w) = want {
                    repl.push(format!("[{key}] {now}"));
                    repl.push(format!("#time={filetime:x}"));
                    repl.extend(w.iter().flat_map(|l| l.split('\n').map(str::to_string)));
                    repl.push(String::new());
                }
                all.splice(s..end, repl);
            }
        }
        (None, Some(w)) => {
            append = format!("\n[{key}] {now}\n#time={filetime:x}\n{}\n", w.join("\n"));
        }
        (None, None) => {}
    }
    let mut out = all.join("\n");
    if text.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&append);
    out
}

/// Classes that need the engine's Windows Media backend (`Sources::ffmpeg`).
const NEEDS_FFMPEG: &[&str] = &["wma", "wmv", "wmreader"];

const DLL: &str = "vmmate_media.dll";
const GLUE: &str = "vmmmedia.dll";
/// The WM sync reader is not a COM class: Wine's wmvcore imports it from winegstreamer.dll, which
/// vmmate engines do not build (no GStreamer). This forwarder (engine/media/build-forwarders.sh),
/// copied beside vmmate_media.dll, sends that import to vmmate_media.dll; switch "wmreader".
const FORWARDER: &str = "winegstreamer.dll";

/// Where the files come from.
#[derive(Clone)]
pub struct Sources {
    /// vmmate_media.dll built for x86_64-pc-windows-gnu / i686-pc-windows-gnu.
    pub x64: Option<PathBuf>,
    pub x86: Option<PathBuf>,
    /// The engine's vmmmedia.dll for its 64-bit (ARM64X) and i386 PE sides.
    pub glue64: Option<PathBuf>,
    pub glue32: Option<PathBuf>,
    /// The engine has the Windows Media backend (`vmmate-ffmpeg/winedmo_ffmpeg.so`): without it
    /// the wma and wmv classes stay Wine's, so an app never gets a decoder that cannot decode.
    pub ffmpeg: bool,
    /// The winegstreamer.dll forwarders (x86-64, i686), from beside vmmate_media.dll.
    pub fw64: Option<PathBuf>,
    pub fw32: Option<PathBuf>,
    /// The engine has a builtin winegstreamer (built with GStreamer): the forwarder must not
    /// shadow it, so the WM sync reader stays Wine's.
    pub gstreamer: bool,
}

/// Switch names: the classes, then the WM sync reader (the forwarder, not a class).
fn switches() -> impl Iterator<Item = &'static str> {
    CLASSES
        .iter()
        .map(|c| c.name)
        .chain(["yuvcodec", "wmreader"])
}

/// The codecs whose tracks the engine's demultiplexer offers only when this environment
/// registers vmmate's decoder transform for them: (class switch, variable the demultiplexer
/// reads, crates/vmmate-media dmo.rs).
const TRACK_SWITCHES: [(&str, &str); 2] = [
    ("opus", "VMMATE_MEDIA_OPUS"),
    ("vorbis", "VMMATE_MEDIA_VORBIS"),
];

/// VMMATE_MEDIA_OPUS and VMMATE_MEDIA_VORBIS for the processes of the environment at `env_dir`
/// (the engine's demultiplexer reads them): per codec, the controller's own value, else "0" when
/// the decoder class is switched off or the environment's registry does not register that
/// decoder transform in both views, else none (the demultiplexer's default: offer the tracks the
/// decoder takes).
///
/// The registry check covers environments made before a decoder MFT existed (`install` runs only
/// when an environment is built) and a 32-bit view without vmmate's DLLs: one variable serves
/// every process of the environment and a WoW64 process's demultiplexer cannot tell which view
/// its app reads, so a codec is offered only when both views have a decoder. Without one, its
/// track would fail the whole topology instead of the video playing silently. system.reg is read
/// only when a codec needs it, through [`cached_reg`].
pub fn track_switches(env_dir: &Path) -> Vec<(&'static str, String)> {
    let on = enabled(var("MEDIA").as_deref(), var("MEDIA_OFF").as_deref());
    let mut reg: Option<Option<std::sync::Arc<str>>> = None;
    TRACK_SWITCHES
        .iter()
        .filter_map(|&(class, name)| {
            let explicit = var(name.trim_start_matches("VMMATE_"));
            let v = track_switch(explicit, on.contains(&class), || {
                reg.get_or_insert_with(|| cached_reg(&env_dir.join("system.reg")))
                    .as_deref()
                    .is_some_and(|t| mft_registered(t, class))
            })?;
            Some((name, v))
        })
        .collect()
}

/// system.reg's text (a capped, link-safe read), kept for the next spawner while the file's
/// length and modification time stay the same: every program start makes a spawner, and an
/// environment's system.reg runs to megabytes. The last `KEEP` environments asked are kept.
fn cached_reg(path: &Path) -> Option<std::sync::Arc<str>> {
    const KEEP: usize = 4;
    type Entry = (
        std::path::PathBuf,
        u64,
        std::time::SystemTime,
        Option<std::sync::Arc<str>>,
    );
    static LAST: std::sync::Mutex<Vec<Entry>> = std::sync::Mutex::new(Vec::new());
    let stamp = std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .and_then(|m| Some((m.len(), m.modified().ok()?)));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let at = last.iter().position(|e| e.0 == path);
    if let (Some((len, time)), Some(i)) = (stamp, at)
        && last[i].1 == len
        && last[i].2 == time
    {
        return last[i].3.clone();
    }
    if let Some(i) = at {
        last.remove(i);
    }
    let text: Option<std::sync::Arc<str>> = crate::services::read_reg(path)
        .ok()
        .flatten()
        .map(Into::into);
    if let Some((len, time)) = stamp {
        if last.len() == KEEP {
            last.remove(0);
        }
        last.push((path.to_path_buf(), len, time, text.clone()));
    }
    text
}

fn track_switch(
    explicit: Option<String>,
    class_on: bool,
    registered: impl FnOnce() -> bool,
) -> Option<String> {
    explicit.or_else(|| (!class_on || !registered()).then(|| "0".to_string()))
}

/// Both registry views of `text` (system.reg) have the decoder transform key of `class` (one
/// of [`NEW_MFTS`]): vmmate's, or one an installed codec extension wrote under the same class ID.
fn mft_registered(text: &str, class: &str) -> bool {
    let Some(clsid) = NEW_MFTS.iter().find(|m| m.0 == class).map(|m| m.1) else {
        return false;
    };
    ["Software\\\\Classes", "Software\\\\Classes\\\\Wow6432Node"]
        .iter()
        .all(|c| {
            let head =
                format!("[{c}\\\\MediaFoundation\\\\Transforms\\\\{clsid}]").to_ascii_lowercase();
            text.lines().any(|l| is_head(l, &head))
        })
}

/// Which classes are ours, from the environment variables (`media`, `off`).
fn enabled(media: Option<&str>, off: Option<&str>) -> Vec<&'static str> {
    if media.is_some_and(|v| v.trim() == "0") {
        return vec![];
    }
    let off: Vec<String> = off
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut on: Vec<&'static str> = switches()
        .filter(|n| !off.iter().any(|o| o == n || o == "all"))
        .collect();
    // the MPEG-1 splitter only with the MPEG video decoder: an MPEG file must never render its
    // audio alone (a partial render) because the video has no decoder
    if !on.contains(&"mpegvideo") {
        on.retain(|n| *n != "mpegsplit");
    }
    on
}

/// Largest forwarder read: vmmate's build is a few KiB.
const FORWARDER_CAP: u64 = 64 * 1024;

/// A file vmmate's forwarder build wrote (small, and naming vmmate_media.dll as its target), as
/// opposed to anything else under that name. `path` lies in the environment `dir` (guest-writable):
/// read through `guestfs` (no link followed on the way or at the end, a FIFO refused without
/// blocking, at most FORWARDER_CAP bytes), so a link or a FIFO is never ours (fix-ctl, review P2).
fn is_our_forwarder(dir: &Path, path: &Path) -> bool {
    const MARK: &[u8] = b"vmmate_media";
    crate::guestfs::read_capped(dir, path, FORWARDER_CAP)
        .is_ok_and(|b| b.windows(MARK.len()).any(|w| w == MARK))
}

/// Something (anything: a file, a link, a FIFO) is at `path`, seen without following it.
fn occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// One registry view's MFT registrations (Transforms + video decoder category) and Matroska
/// byte-stream handlers: written for each switched-on decoder when the view's DLL and glue are
/// installed, removed again only when they are the ones vmmate wrote.
fn mft_registry(
    mut new: String,
    classes: &str,
    msft: &str,
    installed: bool,
    on: &[&str],
) -> String {
    // H.264 in Matroska plays through the H.264 decoder alone: the handlers follow it too
    let mut any = installed && on.contains(&"h264");
    for &(switch, clsid, name, inputs, kind) in NEW_MFTS {
        let ours = installed && on.contains(&switch);
        any |= ours;
        let mine = mft_lines(name, inputs, kind);
        let key = format!("{classes}\\\\MediaFoundation\\\\Transforms\\\\{clsid}");
        let cat = format!(
            "{classes}\\\\MediaFoundation\\\\Transforms\\\\Categories\\\\{}\\\\{clsid}",
            kind.category()
        );
        if ours {
            new = set_key(&new, &key, Some(&mine), unix_now());
            new = set_key(&new, &cat, Some(&[]), unix_now());
        } else if key_body(&new, &key).is_some_and(|b| norm_body(&b) == norm_body(&mine.join("\n")))
        {
            // removed only when it is the registration vmmate wrote: one an installed
            // codec extension made stays, with its category entry
            new = set_key(&new, &key, None, unix_now());
            new = set_key(&new, &cat, None, unix_now());
        }
    }
    for h in MKV_HANDLERS {
        let key = format!("{msft}\\\\Windows Media Foundation\\\\ByteStreamHandlers\\\\{h}");
        let have = has_line(&new, &key, MKV_HANDLER_VALUE);
        if any && !have {
            new = set_value(
                &new,
                &key,
                "{271c3902-6095-4c45-a22f-20091816ee9e}",
                Some(MKV_HANDLER_VALUE),
                unix_now(),
            );
        } else if !any && have {
            new = set_value(
                &new,
                &key,
                "{271c3902-6095-4c45-a22f-20091816ee9e}",
                None,
                unix_now(),
            );
        }
    }
    new
}

/// Install into the stopped environment `dir` (a win64 prefix). `copy(from, to)` copies a file
/// into the environment. Returns what was done.
pub fn install(
    dir: &Path,
    arch: &str,
    src: &Sources,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    if arch != "win64" {
        return Ok(json!({"enabled": false, "reason": "not a win64 environment"}));
    }
    let mut on = enabled(var("MEDIA").as_deref(), var("MEDIA_OFF").as_deref());
    if !src.ffmpeg {
        on.retain(|n| !NEEDS_FFMPEG.contains(n));
    }
    if src.gstreamer {
        // a GStreamer build registers its own WM reader and decoding parser (filter mapper
        // entry included): ours would replace them
        on.retain(|n| *n != "wmreader" && *n != "dsdecode");
    }
    let have64 = src.x64.as_ref().is_some_and(|p| p.is_file())
        && src.glue64.as_ref().is_some_and(|p| p.is_file());
    let have32 = src.x86.as_ref().is_some_and(|p| p.is_file())
        && src.glue32.as_ref().is_some_and(|p| p.is_file());
    let reason = if !have64 {
        on.clear();
        Some("no vmmate_media.dll (engine/media/build.sh) or no vmmmedia.dll in the engine")
    } else {
        None
    };
    let win = dir.join("drive_c/windows");
    let mut copied = vec![];
    let mut views = vec![];
    if !on.is_empty() {
        for (from, sub, name, wanted) in [
            (&src.x64, "system32", DLL, true),
            (&src.glue64, "system32", GLUE, true),
            (&src.x86, "syswow64", DLL, have32),
            (&src.glue32, "syswow64", GLUE, have32),
        ] {
            let (Some(from), true) = (from, wanted) else {
                continue;
            };
            let d = win.join(sub);
            if !d.is_dir() {
                continue;
            }
            let t = d.join(name);
            copy(from, &t).map_err(|e| Error::io_path("copy media dll to", &t, e))?;
            copied.push(format!("{sub}\\{name}"));
        }
        // A view is registered only when both of its files are in place.
        let both = |sub: &str| {
            copied.contains(&format!("{sub}\\{DLL}")) && copied.contains(&format!("{sub}\\{GLUE}"))
        };
        if both("system32") {
            views.push((
                "Software\\\\Classes\\\\CLSID",
                "C:\\\\windows\\\\system32\\\\",
            ));
        }
        if have32 && both("syswow64") {
            views.push((
                "Software\\\\Classes\\\\Wow6432Node\\\\CLSID",
                "C:\\\\windows\\\\syswow64\\\\",
            ));
        }
    }
    // The WM sync reader's forwarder, in each view whose vmmate_media.dll is in place; removed
    // again (only a file of ours) when the reader is switched off.
    for (from, sub) in [(&src.fw64, "system32"), (&src.fw32, "syswow64")] {
        let d = win.join(sub);
        if !d.is_dir() {
            continue;
        }
        let t = d.join(FORWARDER);
        let want = on.contains(&"wmreader")
            && copied.contains(&format!("{sub}\\{DLL}"))
            && copied.contains(&format!("{sub}\\{GLUE}"));
        match from {
            Some(from) if want && from.is_file() => {
                if occupied(&t) && !is_our_forwarder(dir, &t) {
                    continue; // somebody else's winegstreamer.dll: never replaced
                }
                copy(from, &t).map_err(|e| Error::io_path("copy media dll to", &t, e))?;
                copied.push(format!("{sub}\\{FORWARDER}"));
            }
            _ => {
                if is_our_forwarder(dir, &t) {
                    // by descriptor: the folder is opened without following links
                    let fd = crate::guestfs::open_dir(dir, &d)?;
                    crate::guestfs::unlink_in(&fd, FORWARDER, &t)?;
                }
            }
        }
    }
    let path = dir.join("system.reg");
    let Some(text) = crate::services::read_reg(&path)? else {
        return Ok(json!({"enabled": false, "reason": "no system.reg"}));
    };
    let mut entries = vec![];
    for c in CLASSES {
        for (view, sysdir) in [
            (
                "Software\\\\Classes\\\\CLSID",
                "C:\\\\windows\\\\system32\\\\",
            ),
            (
                "Software\\\\Classes\\\\Wow6432Node\\\\CLSID",
                "C:\\\\windows\\\\syswow64\\\\",
            ),
        ] {
            let ours = on.contains(&c.name) && views.iter().any(|v| v.0 == view);
            // Wine registers its own DLLs under the system32 path in both views.
            let value = if ours {
                format!("{sysdir}{DLL}")
            } else {
                format!("C:\\\\windows\\\\system32\\\\{}", c.wine_dll)
            };
            entries.push((
                format!("{view}\\\\{}\\\\InprocServer32", c.clsid),
                value,
                ours,
            ));
        }
    }
    let mut new = set_inproc(&text, &entries, unix_now());
    // The I420/IYUV Video for Windows decompressor (DriverProc in vmmate_media.dll), what
    // Windows' iyuv_32.dll is: DirectShow's AVI Decompressor finds it through ICLocate. Values
    // of ours only are replaced or removed.
    for (key, sub) in [
        (
            "Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Drivers32",
            "system32",
        ),
        (
            "Software\\\\Wow6432Node\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Drivers32",
            "syswow64",
        ),
    ] {
        let ours = on.contains(&"yuvcodec") && copied.contains(&format!("{sub}\\{DLL}"));
        for name in VFW_CODECS {
            let line = format!("\"{name}\"=\"{DLL}\"");
            let have = has_line(&new, key, &line);
            let other = has_value(&new, key, name) && !have;
            if ours && !have && !other {
                new = set_value(&new, key, name, Some(&line), unix_now());
            } else if !ours && have {
                new = set_value(&new, key, name, None, unix_now());
            }
        }
    }
    // HEVC/VP9/AV1 transforms (MFTEnum finds a decoder by these keys) and the Matroska/WebM
    // byte-stream handlers, per view whose vmmate_media.dll is installed; removed again when
    // switched off.
    for (classes, msft, sub) in [
        ("Software\\\\Classes", "Software\\\\Microsoft", "system32"),
        (
            "Software\\\\Classes\\\\Wow6432Node",
            "Software\\\\Wow6432Node\\\\Microsoft",
            "syswow64",
        ),
    ] {
        let installed =
            copied.contains(&format!("{sub}\\{DLL}")) && copied.contains(&format!("{sub}\\{GLUE}"));
        new = mft_registry(new, classes, msft, installed, &on);
        // a GStreamer engine registers the decoding parser's filter mapper entry itself, byte for
        // byte as ours: "not ours" there must not remove Wine's
        if !src.gstreamer {
            new = filter_registry(
                new,
                &format!("{classes}\\\\CLSID"),
                installed && on.contains(&"dsdecode"),
            );
        }
    }
    if new != text {
        crate::services::write_reg(&path, &new)?;
    }
    // Wine's media sources take GStreamer's byte-stream handler unless told not to; vmmate's
    // winedmo.so (the engine's MP4 demultiplexer) serves them instead.
    let user = dir.join("user.reg");
    if let Some(text) = crate::services::read_reg(&user)? {
        let line = (!on.is_empty()).then_some("\"DisableGstByteStreamHandler\"=dword:00000001");
        let new = set_value(
            &text,
            "Software\\\\Wine\\\\MediaFoundation",
            "DisableGstByteStreamHandler",
            line,
            unix_now(),
        );
        if new != text {
            crate::services::write_reg(&user, &new)?;
        }
    }
    Ok(
        json!({"enabled": !on.is_empty(), "classes": on, "copied": copied, "wow64": have32, "reason": reason}),
    )
}

/// The Video for Windows codecs vmmate_media.dll serves (switch "yuvcodec").
const VFW_CODECS: [&str; 2] = ["vidc.I420", "vidc.IYUV"];

/// Whether `line` is the header of the key whose lower-cased header is `head` (`[key]`, then
/// the end of the line or a space): the comparison ignores ASCII case without lower-casing
/// every line of the file (a 3.5 MB system.reg has ~80,000 lines, and env_create looked keys
/// up ~40 times: 45 ms of env_create).
fn is_head(line: &str, head: &str) -> bool {
    let (l, h) = (line.as_bytes(), head.as_bytes());
    l.first() == Some(&b'[')
        && l.len() >= h.len()
        && l[..h.len()].eq_ignore_ascii_case(h)
        && l.get(h.len()).is_none_or(|&c| c == b' ')
}

/// The lines of `key`'s section in a .reg text (lower-cased), if the key is there.
pub(crate) fn section(text: &str, key: &str) -> Option<Vec<String>> {
    let head = format!("[{}]", key.to_ascii_lowercase());
    let mut it = text.lines().skip_while(|l| !is_head(l, &head));
    it.next()?;
    Some(
        it.take_while(|l| !l.starts_with('['))
            .map(|l| l.to_ascii_lowercase())
            .collect(),
    )
}

/// `key` has exactly this value line (case-insensitively).
pub(crate) fn has_line(text: &str, key: &str, line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    section(text, key).is_some_and(|s| s.contains(&line))
}

/// `key` has a value named `name`.
pub(crate) fn has_value(text: &str, key: &str, name: &str) -> bool {
    let prefix = format!("\"{}\"=", name.to_ascii_lowercase());
    section(text, key).is_some_and(|s| s.iter().any(|l| l.starts_with(&prefix)))
}

/// The line of `key`'s value `name` as written (`@`: the default value), if there is one.
pub(crate) fn value_line(text: &str, key: &str, name: &str) -> Option<String> {
    let head = format!("[{}]", key.to_ascii_lowercase());
    let prefix = if name == "@" {
        "@=".to_string()
    } else {
        format!("\"{}\"=", name.to_ascii_lowercase())
    };
    text.lines()
        .skip_while(|l| !is_head(l, &head))
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .find(|l| l.to_ascii_lowercase().starts_with(&prefix))
        .map(str::to_string)
}

/// `VMMATE_<name>`.
fn var(name: &str) -> Option<String> {
    std::env::var(format!("VMMATE_{name}")).ok()
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `text` (a .reg file) with the value `name` of `key` set to `line` (a whole `"name"=...` line),
/// or removed when `line` is None. A missing key is added when there is something to set.
pub(crate) fn set_value(text: &str, key: &str, name: &str, line: Option<&str>, now: u64) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let head = format!("[{}]", key.to_ascii_lowercase());
    let prefix = format!("\"{}\"=", name.to_ascii_lowercase());
    let start = lines.iter().position(|l| is_head(l, &head));
    let mut append = String::new();
    match start {
        Some(s) => {
            let end = lines[s + 1..]
                .iter()
                .position(|l| l.starts_with('['))
                .map_or(lines.len(), |p| s + 1 + p);
            let at = (s + 1..end).find(|&i| lines[i].to_ascii_lowercase().starts_with(&prefix));
            match (at, line) {
                (Some(i), Some(v)) => lines[i] = v.to_string(),
                (Some(i), None) => {
                    lines.remove(i);
                }
                (None, Some(v)) => {
                    let at = if lines.get(s + 1).is_some_and(|l| l.starts_with("#time=")) {
                        s + 2
                    } else {
                        s + 1
                    };
                    lines.insert(at, v.to_string());
                }
                (None, None) => {}
            }
        }
        None => {
            if let Some(v) = line {
                let filetime = (now + 11_644_473_600) * 10_000_000;
                append = format!("\n[{key}] {now}\n#time={filetime:x}\n{v}\n");
            }
        }
    }
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&append);
    out
}

/// `text` (system.reg) with each key's default value set; keys that do not exist are added
/// (only for `add` entries: Wine's own registration is never invented). Key names compare
/// case-insensitively, as the registry does.
fn set_inproc(text: &str, entries: &[(String, String, bool)], now: u64) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut append = String::new();
    for (key, value, add) in entries {
        let head = format!("[{}]", key.to_ascii_lowercase());
        let start = lines.iter().position(|l| is_head(l, &head));
        let new_line = format!("@=\"{value}\"");
        match start {
            Some(s) => {
                let end = lines[s + 1..]
                    .iter()
                    .position(|l| l.starts_with('['))
                    .map_or(lines.len(), |p| s + 1 + p);
                match (s + 1..end).find(|&i| lines[i].starts_with("@=")) {
                    Some(i) => lines[i] = new_line,
                    None => {
                        let at = if lines.get(s + 1).is_some_and(|l| l.starts_with("#time=")) {
                            s + 2
                        } else {
                            s + 1
                        };
                        lines.insert(at, new_line);
                    }
                }
            }
            None if *add => {
                let filetime = (now + 11_644_473_600) * 10_000_000;
                append.push_str(&format!(
                    "\n[{key}] {now}\n#time={filetime:x}\n{new_line}\n\"ThreadingModel\"=\"Both\"\n"
                ));
            }
            None => {}
        }
    }
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&append);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const REG: &str = "WINE REGISTRY Version 2\n#arch=win64\n\n\
[Software\\\\Classes\\\\CLSID\\\\{62CE7E72-4C71-4D20-B15D-452831A87D9D}\\\\InprocServer32] 1792155953\n\
#time=1dd5d6f1326a0f2\n@=\"C:\\\\windows\\\\system32\\\\msmpeg2vdec.dll\"\n\"ThreadingModel\"=\"Both\"\n\n\
[Software\\\\Classes\\\\CLSID\\\\{62CE7E72-4C71-4D20-B15D-452831A87D9D}\\\\InprocServer32x] 1\n@=\"other\"\n";

    /// `is_head` is the old match (lower-case the line, then compare) without the allocation.
    #[test]
    fn is_head_matches_the_lowercase_comparison() {
        let old = |l: &str, head: &str| {
            let l = l.to_ascii_lowercase();
            l.starts_with(head) && l[head.len()..].chars().next().is_none_or(|c| c == ' ')
        };
        let head = "[software\\classes\\clsid\\{62ce}\\inprocserver32]";
        for l in [
            "[Software\\Classes\\CLSID\\{62CE}\\InprocServer32] 1792155953",
            "[Software\\Classes\\CLSID\\{62CE}\\InprocServer32]",
            "[Software\\Classes\\CLSID\\{62CE}\\InprocServer32x] 1",
            "[Software\\Classes\\CLSID\\{62CE}\\InprocServer32]\t1",
            "[Software\\Classes\\CLSID\\{62CE}",
            " [Software\\Classes\\CLSID\\{62CE}\\InprocServer32]",
            "@=\"x\"",
            "",
            "[\u{e4}\u{c4}]",
        ] {
            assert_eq!(is_head(l, head), old(l, head), "{l}");
        }
        assert!(is_head("[\u{c4}x] 1", "[\u{c4}x]"));
        assert!(!is_head("[\u{e4}x] 1", "[\u{c4}x]"));
    }

    #[test]
    fn switches() {
        let all = [
            "h264",
            "aac",
            "colorconv",
            "vproc",
            "h264enc",
            "wma",
            "wmv",
            "resampler",
            "mp4sink",
            "avisplit",
            "waveparser",
            "mpegsplit",
            "mpegvideo",
            "hevc",
            "vp9",
            "av1",
            "opus",
            "vorbis",
            "dsdecode",
            "yuvcodec",
            "wmreader",
        ];
        assert_eq!(enabled(None, None), all);
        assert!(enabled(Some("0"), None).is_empty());
        assert_eq!(enabled(None, Some("H264")), all[1..]);
        assert!(enabled(None, Some("all")).is_empty());
        assert_eq!(
            enabled(Some("1"), Some("aac,vproc,wmv,wmreader")),
            vec![
                "h264",
                "colorconv",
                "h264enc",
                "wma",
                "resampler",
                "mp4sink",
                "avisplit",
                "waveparser",
                "mpegsplit",
                "mpegvideo",
                "hevc",
                "vp9",
                "av1",
                "opus",
                "vorbis",
                "dsdecode",
                "yuvcodec"
            ]
        );
    }

    #[test]
    fn drivers32_values() {
        let key = "Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Drivers32";
        let text = "WINE REGISTRY Version 2\n\n\
[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Drivers32] 1\n#time=1\n\
\"vidc.I420\"=\"other.dll\"\n\n[Software\\\\Other] 1\n\"vidc.IYUV\"=\"vmmate_media.dll\"\n";
        assert!(has_value(text, key, "vidc.i420"));
        assert!(!has_line(text, key, "\"vidc.I420\"=\"vmmate_media.dll\""));
        // a value under another key does not count
        assert!(!has_value(text, key, "vidc.IYUV"));
        let line = "\"vidc.IYUV\"=\"vmmate_media.dll\"";
        let t = set_value(text, key, "vidc.IYUV", Some(line), 5);
        assert!(has_line(&t, key, line));
        let t = set_value(&t, key, "vidc.IYUV", None, 5);
        assert!(!has_value(&t, key, "vidc.IYUV"));
        assert!(has_value(&t, key, "vidc.I420"));
    }

    #[test]
    fn mpeg_splitter_needs_the_decoder() {
        assert!(!enabled(None, Some("mpegvideo")).contains(&"mpegsplit"));
        assert!(enabled(None, Some("mpegsplit")).contains(&"mpegvideo"));
        assert!(enabled(None, None).contains(&"mpegsplit"));
    }

    #[test]
    fn rewrites_existing_and_adds_missing_keys() {
        let entries = vec![
            (
                "Software\\\\Classes\\\\CLSID\\\\{62ce7e72-4c71-4d20-b15d-452831a87d9d}\\\\InprocServer32".to_string(),
                "C:\\\\windows\\\\system32\\\\vmmate_media.dll".to_string(),
                true,
            ),
            (
                "Software\\\\Classes\\\\Wow6432Node\\\\CLSID\\\\{62CE7E72-4C71-4D20-B15D-452831A87D9D}\\\\InprocServer32"
                    .to_string(),
                "C:\\\\windows\\\\syswow64\\\\vmmate_media.dll".to_string(),
                true,
            ),
        ];
        let t = set_inproc(REG, &entries, 1_800_000_000);
        assert!(t.contains(
            "#time=1dd5d6f1326a0f2\n@=\"C:\\\\windows\\\\system32\\\\vmmate_media.dll\"\n"
        ));
        assert!(
            t.contains("@=\"other\""),
            "a key that only starts the same is untouched"
        );
        assert!(t.contains("[Software\\\\Classes\\\\Wow6432Node\\\\CLSID\\\\{62CE7E72-4C71-4D20-B15D-452831A87D9D}\\\\InprocServer32] 1800000000\n"));
        assert!(t.ends_with(
            "@=\"C:\\\\windows\\\\syswow64\\\\vmmate_media.dll\"\n\"ThreadingModel\"=\"Both\"\n"
        ));
        // idempotent
        assert_eq!(set_inproc(&t, &entries, 1_800_000_001), t);
        // back to Wine's, and a missing Wine key is not invented
        let back = vec![(
            entries[0].0.clone(),
            "C:\\\\windows\\\\system32\\\\msmpeg2vdec.dll".to_string(),
            false,
        )];
        assert!(set_inproc(&t, &back, 0).contains("system32\\\\msmpeg2vdec.dll\""));
        let missing = vec![(
            "Software\\\\Classes\\\\CLSID\\\\{X}\\\\InprocServer32".to_string(),
            "x".to_string(),
            false,
        )];
        assert_eq!(set_inproc(REG, &missing, 0), REG);
    }

    #[test]
    fn user_values() {
        let reg = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\Fonts] 1\n#time=1\n";
        let k = "Software\\\\Wine\\\\MediaFoundation";
        let line = "\"DisableGstByteStreamHandler\"=dword:00000001";
        let t = set_value(reg, k, "DisableGstByteStreamHandler", Some(line), 5);
        assert!(t.contains("[Software\\\\Wine\\\\MediaFoundation] 5\n"));
        assert!(t.ends_with(&format!("{line}\n")));
        assert_eq!(
            set_value(&t, k, "DisableGstByteStreamHandler", Some(line), 6),
            t
        );
        let off = set_value(&t, k, "DisableGstByteStreamHandler", None, 7);
        assert!(!off.contains("DisableGst"));
        assert_eq!(
            set_value(reg, k, "DisableGstByteStreamHandler", None, 8),
            reg
        );
    }

    #[test]
    fn install_copies_and_registers() {
        let d = std::env::temp_dir().join(format!("vmm-media-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for s in [
            "drive_c/windows/system32",
            "drive_c/windows/syswow64",
            "src",
        ] {
            std::fs::create_dir_all(d.join(s)).unwrap();
        }
        std::fs::write(d.join("system.reg"), REG).unwrap();
        for f in ["a.dll", "b.dll", "c.dll", "e.dll"] {
            std::fs::write(d.join("src").join(f), b"MZ").unwrap();
        }
        for f in ["f.dll", "g.dll"] {
            std::fs::write(d.join("src").join(f), b"MZ..vmmate_media.winegstreamer_x").unwrap();
        }
        let mut src = Sources {
            x64: Some(d.join("src/a.dll")),
            x86: Some(d.join("src/b.dll")),
            glue64: Some(d.join("src/c.dll")),
            glue32: Some(d.join("src/e.dll")),
            ffmpeg: true,
            fw64: Some(d.join("src/f.dll")),
            fw32: Some(d.join("src/g.dll")),
            gstreamer: false,
        };
        let r = install(&d, "win64", &src, |f, t| std::fs::copy(f, t)).unwrap();
        let fw = d.join("drive_c/windows/syswow64/winegstreamer.dll");
        if var("MEDIA").is_none() && var("MEDIA_OFF").is_none() {
            assert_eq!(r["enabled"], true, "{r}");
            assert!(d.join("drive_c/windows/syswow64/vmmmedia.dll").is_file());
            assert!(fw.is_file(), "{r}");
            let reg = std::fs::read_to_string(d.join("system.reg")).unwrap();
            assert!(reg.contains(
                "Wow6432Node\\\\CLSID\\\\{62CE7E72-4C71-4D20-B15D-452831A87D9D}\\\\InprocServer32]"
            ));
            // the HEVC/VP9/AV1 transforms and the Matroska handlers, in both views
            for v in ["Software\\\\Classes", "Software\\\\Classes\\\\Wow6432Node"] {
                assert!(reg.contains(&format!(
                    "[{v}\\\\MediaFoundation\\\\Transforms\\\\e3aaf548-c9a4-4c6e-234d-5ada374b0000]"
                )));
                assert!(reg.contains(&format!(
                    "[{v}\\\\MediaFoundation\\\\Transforms\\\\Categories\\\\{VIDEO_DECODER_CATEGORY}\\\\420a51a3-d605-430c-b4fc-45274fa6c562]"
                )));
            }
            assert!(has_line(
                &reg,
                "Software\\\\Wow6432Node\\\\Microsoft\\\\Windows Media Foundation\\\\ByteStreamHandlers\\\\.webm",
                MKV_HANDLER_VALUE
            ));
            // the decoding parser: its class and its filter mapper entry, in both views
            for v in ["Software\\\\Classes", "Software\\\\Classes\\\\Wow6432Node"] {
                assert!(
                    reg.contains(&format!(
                        "[{v}\\\\CLSID\\\\{FILTER_CATEGORY}\\\\Instance\\\\{DECODEBIN_CLSID}]"
                    )),
                    "{v}"
                );
                assert!(
                    reg.contains(&format!(
                        "[{v}\\\\CLSID\\\\{DECODEBIN_CLSID}\\\\InprocServer32]"
                    )),
                    "{v}"
                );
            }
            // idempotent: a second install leaves the file as it is
            install(&d, "win64", &src, |f, t| std::fs::copy(f, t)).unwrap();
            assert_eq!(std::fs::read_to_string(d.join("system.reg")).unwrap(), reg);
            // an engine with its own winegstreamer: our forwarder goes again, but the decoding
            // parser's filter mapper entry (Wine's GStreamer build writes the same one) stays
            src.gstreamer = true;
            install(&d, "win64", &src, |f, t| std::fs::copy(f, t)).unwrap();
            assert!(!fw.exists());
            let after = std::fs::read_to_string(d.join("system.reg")).unwrap();
            for v in ["Software\\\\Classes", "Software\\\\Classes\\\\Wow6432Node"] {
                assert!(
                    after.contains(&format!(
                        "[{v}\\\\CLSID\\\\{FILTER_CATEGORY}\\\\Instance\\\\{DECODEBIN_CLSID}]"
                    )),
                    "{v}"
                );
            }
            // and a winegstreamer.dll that is not ours is never touched
            std::fs::write(&fw, b"MZ wine placeholder").unwrap();
            src.gstreamer = false;
            install(&d, "win64", &src, |f, t| std::fs::copy(f, t)).unwrap();
            assert_eq!(std::fs::read(&fw).unwrap(), b"MZ wine placeholder");
        }
        assert_eq!(
            install(&d, "win32", &src, |f, t| std::fs::copy(f, t)).unwrap()["enabled"],
            false
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn transform_keys() {
        // MFT_REGISTER_TYPE_INFO {MFMediaType_Video, MFVideoFormat_VP90}
        let h = type_info_hex(b"vids", &[b"VP90"]);
        assert!(h.starts_with("76,69,64,73,00,00,10,00,80,00,00,aa,00,38,9b,71,56,50,39,30,"));
        assert_eq!(h.matches(',').count(), 31);
        let k = "Software\\\\Classes\\\\MediaFoundation\\\\Transforms\\\\x";
        // {MFMediaType_Audio, MFAudioFormat_Opus}; audio outputs Float then PCM
        let a = type_info_hex(b"auds", &[&[0x4f, 0x70, 0, 0]]);
        assert!(a.starts_with("61,75,64,73,00,00,10,00,80,00,00,aa,00,38,9b,71,4f,70,00,00,"));
        let o = mft_lines("o", &[&[0x4f, 0x70, 0, 0]], MftKind::Audio);
        assert!(o[3].contains("61,75,64,73,") && o[3].contains("03,00,00,00,00,00,10,00"));
        let lines = mft_lines("n", &[b"HEVC", b"HEVS"], MftKind::Video);
        let t = set_key(REG, k, Some(&lines), 3);
        assert!(t.contains("[Software\\\\Classes\\\\MediaFoundation\\\\Transforms\\\\x] 3\n"));
        assert!(t.contains("\"MFTFlags\"=dword:00000001"));
        // the same lines again change nothing; None removes the key and only it
        assert_eq!(set_key(&t, k, Some(&lines), 4), t);
        let gone = set_key(&t, k, None, 5);
        assert!(!gone.contains("Transforms"));
        assert!(gone.contains("msmpeg2vdec.dll"));
        assert_eq!(set_key(REG, k, None, 6), REG);
    }

    /// Switched off, vmmate removes only the transform keys it wrote (an installed codec
    /// extension's stays); the Matroska handlers follow H.264 alone.
    #[test]
    fn mft_registry_removes_only_ours() {
        let c = "Software\\\\Classes";
        let m = "Software\\\\Microsoft";
        let hevc =
            format!("{c}\\\\MediaFoundation\\\\Transforms\\\\420a51a3-d605-430c-b4fc-45274fa6c562");
        let vp9 =
            format!("{c}\\\\MediaFoundation\\\\Transforms\\\\e3aaf548-c9a4-4c6e-234d-5ada374b0000");
        let webm = format!("{m}\\\\Windows Media Foundation\\\\ByteStreamHandlers\\\\.webm");
        let all = ["h264", "hevc", "vp9", "av1"];
        let on = mft_registry(REG.to_string(), c, m, true, &all);
        assert!(key_body(&on, &hevc).is_some() && key_body(&on, &vp9).is_some());
        // an extension's own HEVC registration replaces ours
        let foreign = set_key(&on, &hevc, Some(&["@=\"HEVC extension\"".to_string()]), 9);
        let off = mft_registry(foreign, c, m, true, &["h264"]);
        assert_eq!(
            key_body(&off, &hevc).as_deref(),
            Some("@=\"HEVC extension\"")
        );
        assert!(key_body(&off, &vp9).is_none(), "ours goes");
        assert!(
            has_line(&off, &webm, MKV_HANDLER_VALUE),
            "H.264 in Matroska still plays"
        );
        let none = mft_registry(off, c, m, true, &[]);
        assert!(!has_line(&none, &webm, MKV_HANDLER_VALUE));
        // Opus goes into the audio decoder category, and an audio-only WebM gets the handler
        let opus = mft_registry(none, c, m, true, &["opus"]);
        let cat = format!(
            "{c}\\\\MediaFoundation\\\\Transforms\\\\Categories\\\\{AUDIO_DECODER_CATEGORY}\\\\63e17c10-2d43-4c42-8fe3-8d8b63e46a6a"
        );
        assert_eq!(key_body(&opus, &cat).as_deref(), Some(""));
        assert!(has_line(&opus, &webm, MKV_HANDLER_VALUE));
        let gone = mft_registry(opus, c, m, true, &[]);
        assert!(key_body(&gone, &cat).is_none());
    }

    /// After a Wine session the wineserver has rewritten our hex values with
    /// its own wrapping (server/registry.c dump_value: break after 76 columns, two-space indent)
    /// and maybe upper case from another writer; switching the decoder off still removes ours.
    #[test]
    fn mft_registry_removes_ours_after_wineserver_rewraps() {
        let c = "Software\\\\Classes";
        let m = "Software\\\\Microsoft";
        let hevc =
            format!("{c}\\\\MediaFoundation\\\\Transforms\\\\420a51a3-d605-430c-b4fc-45274fa6c562");
        let on = mft_registry(REG.to_string(), c, m, true, &["hevc"]);
        let body = key_body(&on, &hevc).unwrap();
        // rewrap like dump_value: join each value, then break after column 76
        let flat = body.replace("\\\n  ", "");
        let joined: Vec<&str> = flat.lines().collect();
        let rewrapped: Vec<String> = joined
            .iter()
            .map(|v| {
                let Some((name, hex)) = v.split_once("=hex:") else {
                    return v.to_string();
                };
                let mut out = format!("{name}=hex:");
                let mut count = out.len();
                let bytes: Vec<&str> = hex.split(',').collect();
                for (i, b) in bytes.iter().enumerate() {
                    out.push_str(&b.to_ascii_uppercase());
                    count += 2;
                    if i + 1 < bytes.len() {
                        out.push(',');
                        count += 1;
                        if count > 76 {
                            out.push_str("\\\n  ");
                            count = 2;
                        }
                    }
                }
                out
            })
            .collect();
        assert_ne!(
            rewrapped.join("\n"),
            body,
            "the test must change the spelling"
        );
        // what the wineserver writes back (set_key would keep ours: the same values)
        let wine = on.replace(&body, &rewrapped.join("\n"));
        assert_ne!(key_body(&wine, &hevc).unwrap(), body);
        assert_eq!(
            set_key(
                &wine,
                &hevc,
                Some(&mft_lines(
                    "Microsoft H265 Video Decoder MFT",
                    &[b"HEVC", b"HEVS"],
                    MftKind::Video
                )),
                8
            ),
            wine,
            "no rewrite"
        );
        let off = mft_registry(wine, c, m, true, &[]);
        assert!(key_body(&off, &hevc).is_none(), "ours goes after a rewrap");
        // and a rewrapped body counts as unchanged when switched on (no rewrite each start)
        let wine2 = on.replace(&body, &rewrapped.join("\n"));
        let again = mft_registry(wine2.clone(), c, m, true, &["hevc"]);
        assert_eq!(key_body(&again, &hevc), key_body(&wine2, &hevc));
    }

    /// The FilterData writer reproduces what Wine's filter mapper wrote for quartz's AVI Splitter
    /// in a ref1 environment (system.reg), byte for byte; the decoding parser's has its three pins.
    #[test]
    fn filter_data_matches_wines_writer() {
        let avi = filter_data(
            MERIT_NORMAL,
            &[
                (
                    0,
                    &[(MEDIATYPE_STREAM, "e436eb88-524f-11ce-9f53-0020af0ba770")],
                ),
                (REG_PINFLAG_B_OUTPUT, &[(MEDIATYPE_VIDEO, GUID_NULL)]),
            ],
        );
        let wine = "02,00,00,00,00,00,60,00,02,00,00,00,00,00,00,00,30,70,69,33,\
  00,00,00,00,00,00,00,00,01,00,00,00,00,00,00,00,00,00,00,00,30,74,79,33,00,\
  00,00,00,60,00,00,00,70,00,00,00,31,70,69,33,08,00,00,00,00,00,00,00,01,00,\
  00,00,00,00,00,00,00,00,00,00,30,74,79,33,00,00,00,00,80,00,00,00,90,00,00,\
  00,83,eb,36,e4,4f,52,ce,11,9f,53,00,20,af,0b,a7,70,88,eb,36,e4,4f,52,ce,11,\
  9f,53,00,20,af,0b,a7,70,76,69,64,73,00,00,10,00,80,00,00,aa,00,38,9b,71,00,\
  00,00,00,00,00,00,00,00,00,00,00,00,00,00,00";
        let want: Vec<u8> = wine
            .split(',')
            .map(|h| {
                u8::from_str_radix(h.trim_matches(|c: char| !c.is_ascii_hexdigit()), 16).unwrap()
            })
            .collect();
        assert_eq!(avi, want);
        let (merit, pins) = DECODEBIN_FILTER;
        let d = filter_data(merit, pins);
        // header + 3 pins of one type each, then Stream, NULL, Audio, Video
        assert_eq!(d.len(), 16 + 3 * 40 + 4 * 16);
        assert_eq!(&d[4..8], &0x005f_ffffu32.to_le_bytes());
        assert_eq!(&d[136..140], &[0x83, 0xeb, 0x36, 0xe4]);
        assert_eq!(&d[168..172], b"auds");
        assert_eq!(&d[184..188], b"vids");
    }

    /// The filter mapper entry is written when the class is ours and removed only when it is
    /// the one vmmate wrote.
    #[test]
    fn decodebin_filter_entry_is_ours_only() {
        let root = "Software\\\\Classes\\\\CLSID";
        let key = format!("{root}\\\\{FILTER_CATEGORY}\\\\Instance\\\\{DECODEBIN_CLSID}");
        let on = filter_registry(REG.to_string(), root, true);
        let body = key_body(&on, &key).unwrap();
        assert!(body.contains("\"FriendlyName\"=\"GStreamer splitter filter\""));
        assert_eq!(filter_registry(on.clone(), root, true), on, "idempotent");
        assert!(key_body(&filter_registry(on.clone(), root, false), &key).is_none());
        // a GStreamer build's own entry (different merit) stays
        let theirs = on.replace("ff,ff,5f,00", "00,00,60,00");
        assert_ne!(theirs, on);
        assert!(key_body(&filter_registry(theirs, root, false), &key).is_some());
    }

    #[test]
    fn opus_tracks_follow_the_class() {
        let yes = || true;
        assert_eq!(track_switch(None, true, yes), None);
        assert_eq!(track_switch(None, false, yes).as_deref(), Some("0"));
        assert_eq!(
            track_switch(Some("1".into()), false, yes).as_deref(),
            Some("1")
        );
        // not registered (an environment made before the Opus MFT, or no 32-bit view)
        assert_eq!(track_switch(None, true, || false).as_deref(), Some("0"));
        assert_eq!(
            track_switch(Some("1".into()), true, || false).as_deref(),
            Some("1")
        );
        assert!(!enabled(None, Some("opus")).contains(&"opus"));
    }

    /// Old environments (no Opus Transforms key) and a 64-bit-only registration withhold Opus;
    /// both views registered (as `install` writes them) offer it, whatever case or time stamp
    /// wineserver left on the key line.
    #[test]
    fn opus_offered_only_when_both_views_register_a_decoder() {
        let d = std::env::temp_dir().join(format!("vmm-media-opusreg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // no system.reg at all
        assert_eq!(
            track_switch(None, true, || false),
            opus_tracks_switch_class_on(&d)
        );
        // an environment from before the Opus decoder
        std::fs::write(d.join("system.reg"), REG).unwrap();
        assert!(!mft_registered(REG, "opus"));
        assert_eq!(opus_tracks_switch_class_on(&d).as_deref(), Some("0"));
        let (c, m) = ("Software\\\\Classes", "Software\\\\Microsoft");
        let w = "Software\\\\Classes\\\\Wow6432Node";
        let only64 = mft_registry(REG.to_string(), c, m, true, &["opus"]);
        assert!(!mft_registered(&only64, "opus"));
        let both = mft_registry(
            only64.clone(),
            w,
            "Software\\\\Wow6432Node\\\\Microsoft",
            true,
            &["opus"],
        );
        assert!(mft_registered(&both, "opus"));
        std::fs::write(d.join("system.reg"), &both).unwrap();
        assert_eq!(opus_tracks_switch_class_on(&d), None);
        // wineserver's spelling: upper-case class ID, time stamp after the key
        let upper = both.replace(
            "63e17c10-2d43-4c42-8fe3-8d8b63e46a6a]",
            "63E17C10-2D43-4C42-8FE3-8D8B63E46A6A] 1800000000",
        );
        assert!(mft_registered(&upper, "opus"));
        // the 32-bit view's key removed again: withheld
        let k32 =
            format!("{w}\\\\MediaFoundation\\\\Transforms\\\\63e17c10-2d43-4c42-8fe3-8d8b63e46a6a");
        assert!(!mft_registered(&set_key(&both, &k32, None, 1), "opus"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The Vorbis decoder's registration is checked under its own class ID, and a 64-bit-only
    /// one withholds Vorbis tracks as it does Opus ones.
    #[test]
    fn vorbis_offered_only_when_both_views_register_it() {
        let (c, m) = ("Software\\\\Classes", "Software\\\\Microsoft");
        let w = "Software\\\\Classes\\\\Wow6432Node";
        let only64 = mft_registry(REG.to_string(), c, m, true, &["vorbis"]);
        assert!(!mft_registered(&only64, "vorbis"));
        let both = mft_registry(
            only64,
            w,
            "Software\\\\Wow6432Node\\\\Microsoft",
            true,
            &["vorbis"],
        );
        assert!(mft_registered(&both, "vorbis"));
        assert!(!mft_registered(&both, "opus"));
        assert!(!mft_registered(&both, "nonesuch"));
        assert_eq!(TRACK_SWITCHES.len(), 2);
        assert!(
            TRACK_SWITCHES
                .iter()
                .all(|(c, _)| NEW_MFTS.iter().any(|m| m.0 == *c))
        );
    }

    /// `track_switches`' Opus decision with the class on and no explicit value (independent of the test
    /// process's own environment variables).
    fn opus_tracks_switch_class_on(d: &Path) -> Option<String> {
        track_switch(None, true, || {
            crate::services::read_reg(&d.join("system.reg"))
                .ok()
                .flatten()
                .is_some_and(|t| mft_registered(&t, "opus"))
        })
    }

    #[test]
    fn system_reg_read_is_cached_until_it_changes() {
        let d = std::env::temp_dir().join(format!("vmm-media-regcache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("system.reg");
        std::fs::write(&p, REG).unwrap();
        let a = cached_reg(&p).unwrap();
        let b = cached_reg(&p).unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&a, &b),
            "the second spawner reads no file"
        );
        // a rewrite (another length) is read again
        std::fs::write(&p, format!("{REG}\n[Software\\\\X] 1\n")).unwrap();
        let c = cached_reg(&p).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a, &c) && c.len() > a.len());
        std::fs::remove_file(&p).unwrap();
        assert!(cached_reg(&p).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Without the engine's Windows Media backend the wma and wmv classes stay Wine's.
    #[test]
    fn windows_media_classes_need_the_backend() {
        let d = std::env::temp_dir().join(format!("vmm-media-noff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for s in [
            "drive_c/windows/system32",
            "drive_c/windows/syswow64",
            "src",
        ] {
            std::fs::create_dir_all(d.join(s)).unwrap();
        }
        std::fs::write(d.join("system.reg"), REG).unwrap();
        for f in ["a.dll", "c.dll"] {
            std::fs::write(d.join("src").join(f), b"MZ").unwrap();
        }
        let src = Sources {
            x64: Some(d.join("src/a.dll")),
            x86: None,
            glue64: Some(d.join("src/c.dll")),
            glue32: None,
            ffmpeg: false,
            fw64: None,
            fw32: None,
            gstreamer: false,
        };
        let r = install(&d, "win64", &src, |f, t| std::fs::copy(f, t)).unwrap();
        if var("MEDIA").is_none() && var("MEDIA_OFF").is_none() {
            let classes: Vec<&str> = r["classes"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            assert!(classes.contains(&"h264"), "{r}");
            assert!(
                !classes.contains(&"wma")
                    && !classes.contains(&"wmv")
                    && !classes.contains(&"wmreader"),
                "{r}"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// fix-ctl (review P2): a FIFO or a link planted at the forwarder's name (hygiene keeps both,
    /// base_snapshot carries them into bases) never blocks or redirects the install: read
    /// O_NOFOLLOW | O_NONBLOCK, capped, and treated as somebody else's file.
    #[test]
    fn planted_fifos_and_links_at_the_forwarder_are_left_alone() {
        use std::os::unix::fs::FileTypeExt;
        if var("MEDIA").is_some() || var("MEDIA_OFF").is_some() {
            return;
        }
        let d = std::env::temp_dir().join(format!("vmm-media-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for s in [
            "drive_c/windows/system32",
            "drive_c/windows/syswow64",
            "src",
        ] {
            std::fs::create_dir_all(d.join(s)).unwrap();
        }
        std::fs::write(d.join("system.reg"), REG).unwrap();
        for f in ["a.dll", "b.dll", "c.dll", "e.dll"] {
            std::fs::write(d.join("src").join(f), b"MZ").unwrap();
        }
        for f in ["f.dll", "g.dll"] {
            std::fs::write(d.join("src").join(f), b"MZ..vmmate_media.winegstreamer_x").unwrap();
        }
        let src = Sources {
            x64: Some(d.join("src/a.dll")),
            x86: Some(d.join("src/b.dll")),
            glue64: Some(d.join("src/c.dll")),
            glue32: Some(d.join("src/e.dll")),
            ffmpeg: true,
            fw64: Some(d.join("src/f.dll")),
            fw32: Some(d.join("src/g.dll")),
            gstreamer: false,
        };
        let fw = d.join("drive_c/windows/syswow64/winegstreamer.dll");
        let c = std::ffi::CString::new(fw.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: c is a valid path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let (d2, src2) = (d.clone(), src.clone());
        std::thread::spawn(move || {
            let _ = tx.send(install(&d2, "win64", &src2, |f, t| std::fs::copy(f, t)).is_ok());
        });
        // (before the fix the read of the FIFO blocked here forever)
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(20)),
            Ok(true),
            "a FIFO at the forwarder blocked the install"
        );
        assert!(
            std::fs::symlink_metadata(&fw)
                .unwrap()
                .file_type()
                .is_fifo(),
            "somebody else's file: left in place"
        );
        std::fs::remove_file(&fw).unwrap();
        // a link to a host file that names vmmate_media is not ours: never removed through,
        // never read
        let host = d.join("host.dll");
        std::fs::write(&host, b"MZ vmmate_media host").unwrap();
        std::os::unix::fs::symlink(&host, &fw).unwrap();
        let mut off = src.clone();
        off.gstreamer = true;
        install(&d, "win64", &off, |f, t| std::fs::copy(f, t)).unwrap();
        assert!(
            std::fs::symlink_metadata(&fw)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(host.is_file());
        // a large file is not read whole
        std::fs::remove_file(&fw).unwrap();
        std::fs::write(&fw, vec![b'x'; 8 << 20]).unwrap();
        assert!(!is_our_forwarder(&d, &fw));
        let _ = std::fs::remove_dir_all(&d);
    }
}
