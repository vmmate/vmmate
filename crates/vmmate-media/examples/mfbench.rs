//! mfbench.exe: Media Foundation playback cost (docs/designs/mfplat-rust.md §8, M0 and the M3
//! gate). Reads the first video stream of a file through the source reader as NV12 system-memory
//! frames, paced to real time by the sample times (like a player), and prints frames, late
//! frames, wall time and this process's CPU time (all threads, so the decoder's and GStreamer's
//! too). Test tool only, never shipped.
//!
//!   mfbench.exe <file> [seconds] [--unpaced] [--audio] [--rgb32]
//!
//! Output: one line `mfbench frames=N late=N wall_s=W cpu_s=C cores=C/W first_frame_ms=F`.
//! `--audio` reads the first audio stream as 32-bit float PCM instead (the cutscene panel's
//! sound check): `frames` are then PCM frames (bytes / block alignment) and the line ends with
//! `stream=audio`. `--rgb32` asks for RGB32 frames instead of NV12, so the reader inserts the
//! video processor after the decoder (the colour conversion's cost, run it
//! with VMMATE_MEDIA_VPROC2=1 and without); the line then ends with `stream=rgb32`.

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "mfbench is a Windows program (cargo build --example mfbench --target x86_64-pc-windows-gnu)"
    );
}

#[cfg(windows)]
fn main() {
    if let Err(e) = win::run() {
        println!("mfbench error {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    use windows_core::{HSTRING, Result};

    fn cpu_seconds() -> f64 {
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: out-pointers to locals.
        let _ = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        let t =
            |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
        t(k) + t(u)
    }

    pub fn run() -> Result<()> {
        let args: Vec<String> = std::env::args().collect();
        let file = args.get(1).cloned().unwrap_or_else(|| "bench.mp4".into());
        let limit = args
            .get(2)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(30.0);
        let paced = !args.iter().any(|a| a == "--unpaced");
        let audio = args.iter().any(|a| a == "--audio");
        let rgb32 = !audio && args.iter().any(|a| a == "--rgb32");
        // SAFETY: plain Media Foundation / COM calls in order; every interface is released by Drop.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.unwrap();
            // Let the reader insert a converter if the decoder's output is not NV12.
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            let cpu0 = cpu_seconds();
            let t0 = Instant::now();
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(file.as_str()), &attrs)?;
            let video = if audio {
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32
            } else {
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32
            };
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(video, true)?;
            let t = MFCreateMediaType()?;
            if audio {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
            } else {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                let subtype = if rgb32 {
                    MFVideoFormat_RGB32
                } else {
                    MFVideoFormat_NV12
                };
                t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            }
            reader.SetCurrentMediaType(video, None, &t)?;
            // PCM frames per byte for --audio (the type the reader settled on)
            let align = if audio {
                reader
                    .GetCurrentMediaType(video)?
                    .GetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT)
                    .unwrap_or(8)
                    .max(1) as u64
            } else {
                1
            };
            let mut pcm = 0u64;
            let (mut frames, mut late, mut first_ms) = (0u64, 0u64, -1.0f64);
            let mut start: Option<(Instant, i64)> = None;
            loop {
                let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
                reader.ReadSample(
                    video,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )?;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
                let Some(sample) = sample else { continue };
                // Touch the frame like a renderer would (one read of the buffer).
                if let Ok(buf) = sample.ConvertToContiguousBuffer() {
                    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                    if buf.Lock(&mut p, None, Some(&mut len)).is_ok() {
                        if !p.is_null() && len > 0 {
                            std::hint::black_box(*p.add(len as usize / 2));
                        }
                        pcm += len as u64 / align;
                        let _ = buf.Unlock();
                    }
                }
                frames += 1;
                if first_ms < 0.0 {
                    first_ms = t0.elapsed().as_secs_f64() * 1e3;
                }
                let (s0, ts0) = *start.get_or_insert((Instant::now(), ts));
                let due = Duration::from_nanos(((ts - ts0).max(0) as u64) * 100);
                let now = s0.elapsed();
                if paced {
                    if due > now {
                        std::thread::sleep(due - now);
                    } else if now - due > Duration::from_millis(17) {
                        late += 1;
                    }
                }
                if (ts - ts0) as f64 / 1e7 >= limit {
                    break;
                }
            }
            let wall = t0.elapsed().as_secs_f64();
            let cpu = cpu_seconds() - cpu0;
            if audio {
                frames = pcm;
            }
            println!(
                "mfbench frames={frames} late={late} wall_s={wall:.2} cpu_s={cpu:.2} cores={:.3} first_frame_ms={first_ms:.0}{}",
                cpu / wall,
                if audio {
                    " stream=audio"
                } else if rgb32 {
                    " stream=rgb32"
                } else {
                    ""
                }
            );
            let _ = MFShutdown();
        }
        Ok(())
    }
}
