//! vmmate-iconsheet: the Dock icon pipeline over a corpus of Windows programs, for the art mode
//! switch (VMMATE_DOCK_ART, docs/designs/dock-art.md). For every program under the given roots it
//! reads the icon as the controller does (vmmate-pe's bounded resource read, the first icon group,
//! the controller's own .ico decoder, included as is), falls back to the program's monogram when
//! there is none, renders the classic and the art tile in light and dark (and every .icns size of
//! both, as the controller would), and writes a contact sheet and a CSV of what happened.
//!
//!   vmmate-iconsheet [--out DIR] [--jobs N] [--max-secs S] [--max-mb M] [--max-files N]
//!                    [--glyph-cmd PRESENTER] ROOT...
//!
//! A ROOT is a folder (walked for *.exe, links never followed), an .exe, or a text file of paths,
//! one a line. Each program runs in a child process of its own (this binary, `--one`), killed
//! after `--max-secs` (default 60), its address space capped at `--max-mb` (default 2048; Linux:
//! macOS does not enforce RLIMIT_AS, and the reads and decodes are bounded anyway), so one bad file
//! is one row with its reason and never stops the run. `--glyph-cmd` names a vmmate-present built
//! with test-hooks: monograms then use its system-font glyph (`--monogram-glyph`) as the Dock does;
//! without it this crate's stroke font stands in.
//!
//! Out (DIR, default ./iconsheet): sheet-NNN.png (40 rows a page: classic light, art light,
//! classic dark, art dark), icons.csv, summary.txt (the pass bar: every row renders, art fill at
//! least 75 % of the body, every fallback has a reason).

use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use vmmate_dockicon::{Image, Text};
use vmmate_pe::Pe;
use vmmate_pe::resource::{self, ReadLimits};

#[allow(
    dead_code,
    reason = "the controller's decoder, included as is; its encoder and other entry points serve the controller"
)]
#[path = "../../vmmate/src/apps/icon.rs"]
mod icon;

/// What icon.rs needs of the controller's util module (its PNG encoder and its tests).
mod util {
    #[link(name = "z")]
    unsafe extern "C" {
        fn compressBound(len: libc::c_ulong) -> libc::c_ulong;
        fn compress2(
            dest: *mut u8,
            dest_len: *mut libc::c_ulong,
            source: *const u8,
            source_len: libc::c_ulong,
            level: libc::c_int,
        ) -> libc::c_int;
        fn crc32(crc: libc::c_ulong, buf: *const u8, len: libc::c_uint) -> libc::c_ulong;
    }

    pub fn zlib(data: &[u8]) -> Result<Vec<u8>, i32> {
        // SAFETY: compressBound is a pure function.
        let bound = unsafe { compressBound(data.len() as libc::c_ulong) };
        let mut out = vec![0u8; bound as usize];
        let mut len = bound;
        // SAFETY: out has `bound` writable bytes; data is valid for its length.
        let rc = unsafe {
            compress2(
                out.as_mut_ptr(),
                &mut len,
                data.as_ptr(),
                data.len() as libc::c_ulong,
                6,
            )
        };
        if rc != 0 {
            return Err(rc);
        }
        out.truncate(len as usize);
        Ok(out)
    }

    pub fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        // SAFETY: the slice is valid; PNG chunks are far below u32::MAX.
        let c = unsafe {
            crc32(
                0,
                out[start..].as_ptr(),
                (out.len() - start) as libc::c_uint,
            )
        };
        out.extend_from_slice(&(c as u32).to_be_bytes());
    }
}

/// The controller's read limits (crates/vmmate `apps::read_pe_resources`).
const LIMITS: ReadLimits = ReadLimits {
    head: 64 << 10,
    rsrc: 32 << 20,
    tables: 1 << 20,
};
/// Side of a sheet tile, and of the render the fill is measured on (the Dock's largest).
const TILE: u32 = 128;
const MEASURE: u32 = 512;
/// The pass bar's least art fill (the drawn art's long side over the body's).
const PASS_FILL: f32 = 0.75;
const ROWS_PER_PAGE: usize = 40;
/// Seconds the presenter gets to draw a monogram glyph (`--glyph-cmd`).
const GLYPH_SECS: u64 = 10;
/// Folder depth walked at most.
const MAX_DEPTH: usize = 24;

const USAGE: &str = "usage: vmmate-iconsheet [--out DIR] [--jobs N] [--max-secs S] [--max-mb M] \
[--max-files N] [--glyph-cmd PRESENTER] ROOT...";

struct Opts {
    out: PathBuf,
    jobs: usize,
    max_secs: u64,
    max_mb: u64,
    max_files: usize,
    glyph_cmd: Option<PathBuf>,
    roots: Vec<PathBuf>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        out: PathBuf::from("iconsheet"),
        jobs: 2,
        max_secs: 60,
        max_mb: 2048,
        max_files: 5000,
        glyph_cmd: None,
        roots: Vec::new(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{a} needs a value"));
        let num = |v: &String| {
            v.parse::<u64>()
                .map_err(|_| format!("{a}: not a number: {v}"))
        };
        match a.as_str() {
            "--out" => o.out = PathBuf::from(val()?),
            "--jobs" => o.jobs = (num(val()?)? as usize).clamp(1, 16),
            "--max-secs" => o.max_secs = num(val()?)?.clamp(1, 3600),
            "--max-mb" => o.max_mb = num(val()?)?.clamp(64, 65536),
            "--max-files" => o.max_files = (num(val()?)? as usize).max(1),
            "--glyph-cmd" => o.glyph_cmd = Some(PathBuf::from(val()?)),
            "-h" | "--help" => return Err(USAGE.into()),
            s if s.starts_with("--") => return Err(format!("unknown option {s}\n{USAGE}")),
            _ => o.roots.push(PathBuf::from(a)),
        }
    }
    if o.roots.is_empty() {
        return Err(USAGE.into());
    }
    Ok(o)
}

fn is_exe(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

/// The programs the roots name, in order, without duplicates, at most `max` (and whether more
/// were left out). Links are never followed; unreadable folders are skipped.
fn programs(roots: &[PathBuf], max: usize) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut more = false;
    let mut push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if out.len() >= max {
            more = true;
        } else if seen.insert(p.clone()) {
            out.push(p);
        }
    };
    for r in roots {
        let Ok(m) = std::fs::symlink_metadata(r) else {
            push(r.clone(), &mut out);
            continue;
        };
        if m.is_file() && !is_exe(r) {
            let list = std::fs::read(r).unwrap_or_default();
            for l in String::from_utf8_lossy(&list).lines().map(str::trim) {
                if !l.is_empty() && !l.starts_with('#') {
                    push(PathBuf::from(l), &mut out);
                }
            }
            continue;
        }
        if !m.is_dir() {
            push(r.clone(), &mut out);
            continue;
        }
        let mut stack = vec![(r.clone(), 0usize)];
        while let Some((d, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            let mut ents: Vec<_> = rd.filter_map(Result::ok).collect();
            ents.sort_by_key(|e| e.file_name());
            let mut dirs = Vec::new();
            for e in ents {
                let Ok(t) = e.file_type() else {
                    continue;
                };
                let p = e.path();
                if t.is_dir() && depth < MAX_DEPTH {
                    dirs.push(p);
                } else if t.is_file() && is_exe(&p) {
                    push(p, &mut out);
                }
            }
            stack.extend(dirs.into_iter().rev().map(|p| (p, depth + 1)));
        }
    }
    (out, more)
}

/// One program's result: what the child printed (tab-separated, see [`one`]) or what happened
/// to it.
#[derive(Default, Clone)]
struct Row {
    path: String,
    name: String,
    status: String,
    source: String,
    sizes: String,
    class: String,
    full_bleed: bool,
    fill: Option<f32>,
    reason: String,
    ms: u128,
    rss_mb: f64,
    tiles: Option<Vec<u8>>,
}

impl Row {
    fn rendered(&self) -> bool {
        self.tiles.is_some() && (self.status == "icon" || self.status == "monogram")
    }
    fn pass(&self) -> bool {
        self.rendered()
            && self.fill.is_some_and(|f| f >= PASS_FILL)
            && (self.status == "icon" || !self.reason.is_empty())
    }
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() || c == '\t' { ' ' } else { c })
        .take(200)
        .collect()
}

/// The child (`--one <exe> <tiles file> <max-mb> [glyph-cmd]`): one program through the pipeline.
/// Prints one line `ROW\tname\tstatus\tsource\tsizes\tclass\tfull\tfill\treason\trss` and writes
/// the four sheet tiles (TILE px RGBA each) to the tiles file.
fn one(args: &[String]) -> ExitCode {
    let (Some(exe), Some(tiles)) = (args.first(), args.get(1)) else {
        return ExitCode::from(2);
    };
    let max_mb: u64 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(2048);
    limit_memory(max_mb);
    let glyph_cmd = args.get(3).map(PathBuf::from);
    let path = Path::new(exe);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (sources, name, status, source, reason) = match read_icon(path) {
        Ok((imgs, product)) => {
            let name = product.unwrap_or(stem);
            (imgs, name, "icon", "exe icon".to_string(), String::new())
        }
        Err((why, product)) => {
            let name = product.unwrap_or(stem);
            let (glyph, how) = monogram(
                &name,
                glyph_cmd.as_deref(),
                &Path::new(tiles).with_extension("glyph.png"),
            );
            match glyph {
                Some(g) => (vec![g], name, "monogram", how, why),
                None => (Vec::new(), name, "error", how, why),
            }
        }
    };
    let sizes: Vec<String> = sources
        .iter()
        .map(|s| format!("{}x{}", s.w(), s.h()))
        .collect();
    let mut reason = reason;
    let mut status = status.to_string();
    let mut class = String::new();
    let mut fill = String::new();
    let full = vmmate_dockicon::full_bleed(&sources);
    if !sources.is_empty() {
        if let Some(big) = sources.iter().max_by_key(|s| s.w() as u64 * s.h() as u64) {
            class = format!("{:?}", vmmate_dockicon::classify(big));
        }
        if let Some(f) = vmmate_dockicon::art_fill(&sources, MEASURE) {
            fill = format!("{f:.3}");
        }
        let light = vmmate_dockicon::auto_tile(&sources);
        let dark = vmmate_dockicon::auto_dark_tile(&sources);
        let renders = [
            vmmate_dockicon::render_tile(&sources, TILE, light),
            vmmate_dockicon::render_art(&sources, TILE, false),
            vmmate_dockicon::render_tile(&sources, TILE, dark),
            vmmate_dockicon::render_art(&sources, TILE, true),
        ];
        let icns = [
            (
                "classic light",
                vmmate_dockicon::icns(&sources, light).is_some(),
            ),
            (
                "classic dark",
                vmmate_dockicon::icns(&sources, dark).is_some(),
            ),
            (
                "art light",
                vmmate_dockicon::icns_art(&sources, false).is_some(),
            ),
            (
                "art dark",
                vmmate_dockicon::icns_art(&sources, true).is_some(),
            ),
        ];
        let failed: Vec<&str> = icns.iter().filter(|(_, ok)| !ok).map(|(n, _)| *n).collect();
        if renders.iter().any(Option::is_none) || !failed.is_empty() {
            status = "error".into();
            reason = format!("render failed: {}; {reason}", failed.join(", "));
        } else {
            let mut buf = Vec::with_capacity((TILE * TILE * 16) as usize);
            for r in renders.iter().flatten() {
                buf.extend_from_slice(r.rgba());
            }
            if let Err(e) = std::fs::write(tiles, &buf) {
                status = "error".into();
                reason = format!("tiles not written: {e}");
            }
        }
    }
    println!(
        "ROW\t{}\t{status}\t{}\t{}\t{class}\t{}\t{fill}\t{}\t{:.1}",
        clean(&name),
        clean(&source),
        sizes.join(" "),
        u8::from(full),
        clean(&reason),
        max_rss_mb()
    );
    ExitCode::SUCCESS
}

/// The program's icon images and its ProductName, as the controller reads them; else why not
/// (and the ProductName when there is one).
#[allow(
    clippy::type_complexity,
    reason = "a result and a reason, each with the name"
)]
fn read_icon(path: &Path) -> Result<(Vec<Image>, Option<String>), (String, Option<String>)> {
    let f = std::fs::File::open(path).map_err(|e| (format!("unreadable: {e}"), None))?;
    let len = f
        .metadata()
        .map_err(|e| (format!("unreadable: {e}"), None))?
        .len();
    let read = |o: u64, n: u64| -> Option<Vec<u8>> {
        if o.checked_add(n)? > len {
            return None;
        }
        let mut v = vec![0u8; usize::try_from(n).ok()?];
        f.read_exact_at(&mut v, o).ok()?;
        Some(v)
    };
    let head = read(0, len.min(LIMITS.head))
        .ok_or_else(|| ("unreadable: short read".to_string(), None))?;
    if let Err(e) = Pe::parse(&head) {
        return Err((format!("not a PE: {e}"), None));
    }
    let bytes = resource::compact_resources(len, LIMITS, read)
        .ok_or_else(|| ("no resource section".to_string(), None))?;
    let pe = Pe::parse(&bytes).map_err(|e| (format!("resource copy unreadable: {e}"), None))?;
    let product = resource::version_string(&pe, "ProductName").filter(|s| !s.trim().is_empty());
    let Some(ico) = resource::icon_ico(&pe) else {
        return Err(("no icon group".into(), product));
    };
    let imgs: Vec<Image> = icon::decode_ico_all_within(&ico, &mut icon::Budget::default())
        .into_iter()
        .filter_map(|r| Image::from_rgba(r.w, r.h, r.px))
        .collect();
    if imgs.is_empty() {
        return Err(("icon group decodes to no image".into(), product));
    }
    Ok((imgs, product))
}

/// The monogram's glyph for `name` and how it was made: the presenter's (`glyph_cmd`), else
/// this crate's stroke font, else (a letter outside the font) the font's "W" in the name's colour.
/// The presenter's glyph goes to `png` (beside the tiles, in the run's own folder); it gets
/// [`GLYPH_SECS`] and is killed after them.
fn monogram(name: &str, glyph_cmd: Option<&Path>, png: &Path) -> (Option<Image>, String) {
    let letter = vmmate_dockicon::monogram_letter(name);
    let colour = vmmate_dockicon::monogram_colour(name);
    if let Some(cmd) = glyph_cmd {
        let _ = std::fs::remove_file(png);
        let ok = Command::new(cmd)
            .arg("--monogram-glyph")
            .arg(name)
            .arg(png)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok_and(|mut c| {
                let start = Instant::now();
                loop {
                    match c.try_wait() {
                        Ok(Some(s)) => return s.success(),
                        Ok(None) if start.elapsed() < Duration::from_secs(GLYPH_SECS) => {
                            std::thread::sleep(Duration::from_millis(10))
                        }
                        _ => {
                            let _ = c.kill();
                            let _ = c.wait();
                            return false;
                        }
                    }
                }
            });
        let img = ok
            .then(|| std::fs::read(png).ok())
            .flatten()
            .and_then(|b| icon::decode_png(&b))
            .and_then(|r| Image::from_rgba(r.w, r.h, r.px));
        let _ = std::fs::remove_file(png);
        if let Some(i) = img {
            return (Some(i), format!("monogram {letter} (presenter glyph)"));
        }
    }
    match vmmate_dockicon::monogram_glyph(&letter, colour, 512) {
        Some(g) => (Some(g), format!("monogram {letter} (stroke font)")),
        None => (
            vmmate_dockicon::monogram_glyph("W", colour, 512),
            format!("monogram W for {letter} (letter outside the sheet font; the Dock draws it)"),
        ),
    }
}

#[cfg(target_os = "linux")]
fn limit_memory(mb: u64) {
    let lim = libc::rlimit {
        rlim_cur: mb << 20,
        rlim_max: mb << 20,
    };
    // SAFETY: setrlimit with a valid rlimit; it only lowers this process's own limit.
    unsafe {
        libc::setrlimit(libc::RLIMIT_AS, &lim);
    }
}

#[cfg(not(target_os = "linux"))]
fn limit_memory(_: u64) {}

fn max_rss_mb() -> f64 {
    // SAFETY: getrusage fills the zeroed struct it is given.
    let ru = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru
    };
    let kb = if cfg!(target_os = "macos") {
        ru.ru_maxrss as f64 / 1024.0
    } else {
        ru.ru_maxrss as f64
    };
    kb / 1024.0
}

fn parse_row(path: &Path, out: &str) -> Option<Row> {
    let line = out.lines().find(|l| l.starts_with("ROW\t"))?;
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() < 10 {
        return None;
    }
    Some(Row {
        path: path.display().to_string(),
        name: f[1].into(),
        status: f[2].into(),
        source: f[3].into(),
        sizes: f[4].into(),
        class: f[5].into(),
        full_bleed: f[6] == "1",
        fill: f[7].parse().ok(),
        reason: f[8].into(),
        rss_mb: f[9].parse().unwrap_or(0.0),
        ..Row::default()
    })
}

struct Running {
    index: usize,
    path: PathBuf,
    child: Child,
    start: Instant,
    tiles: PathBuf,
}

fn finish(mut r: Running, timed_out: bool) -> Row {
    let mut out = String::new();
    if timed_out {
        let _ = r.child.kill();
    }
    let status = r.child.wait();
    if let Some(mut so) = r.child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    let mut row = parse_row(&r.path, &out).unwrap_or_else(|| Row {
        path: r.path.display().to_string(),
        name: r
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        status: if timed_out { "timeout" } else { "crashed" }.into(),
        reason: match (&status, timed_out) {
            (_, true) => "killed at the time limit".into(),
            (Ok(s), false) => format!("child ended without a row: {s}"),
            (Err(e), false) => format!("child lost: {e}"),
        },
        ..Row::default()
    });
    row.ms = r.start.elapsed().as_millis();
    let want = (TILE * TILE * 16) as usize;
    row.tiles = std::fs::read(&r.tiles).ok().filter(|t| t.len() == want);
    let _ = std::fs::remove_file(&r.tiles);
    if row.tiles.is_none() && row.rendered() {
        row.status = "error".into();
        row.reason = format!("no tiles; {}", row.reason);
    }
    row
}

fn run(o: &Opts) -> Result<Vec<Row>, String> {
    let me = std::env::current_exe().map_err(|e| format!("own path: {e}"))?;
    let (list, more) = programs(&o.roots, o.max_files);
    if more {
        eprintln!(
            "vmmate-iconsheet: more than {} programs; the rest left out",
            o.max_files
        );
    }
    let tmp = o.out.join("tiles.tmp");
    std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut rows: Vec<Option<Row>> = vec![None; list.len()];
    let mut running: Vec<Running> = Vec::new();
    let mut next = 0;
    let limit = Duration::from_secs(o.max_secs);
    while next < list.len() || !running.is_empty() {
        while running.len() < o.jobs && next < list.len() {
            let path = list[next].clone();
            let tiles = tmp.join(format!("{next}.rgba"));
            // a file left by an interrupted run is never taken for this program's
            let _ = std::fs::remove_file(&tiles);
            let mut cmd = Command::new(&me);
            cmd.arg("--one")
                .arg(&path)
                .arg(&tiles)
                .arg(o.max_mb.to_string());
            if let Some(g) = &o.glyph_cmd {
                cmd.arg(g);
            }
            match cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
                Ok(child) => running.push(Running {
                    index: next,
                    path,
                    child,
                    start: Instant::now(),
                    tiles,
                }),
                Err(e) => {
                    rows[next] = Some(Row {
                        path: path.display().to_string(),
                        status: "error".into(),
                        reason: format!("child not started: {e}"),
                        ..Row::default()
                    })
                }
            }
            next += 1;
        }
        let mut i = 0;
        while i < running.len() {
            let done = matches!(running[i].child.try_wait(), Ok(Some(_)) | Err(_));
            let late = running[i].start.elapsed() > limit;
            if done || late {
                let r = running.swap_remove(i);
                let index = r.index;
                let row = finish(r, late && !done);
                eprintln!(
                    "[{}/{}] {} {} {}",
                    index + 1,
                    list.len(),
                    row.status,
                    row.name,
                    row.reason
                );
                rows[index] = Some(row);
            } else {
                i += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_dir(&tmp);
    Ok(rows.into_iter().flatten().collect())
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn write_csv(rows: &[Row], p: &Path) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(p)?);
    writeln!(
        f,
        "index,path,name,status,source,sizes,class,full_bleed,fill_pct,pass,reason,ms,max_rss_mb"
    )?;
    for (i, r) in rows.iter().enumerate() {
        writeln!(
            f,
            "{},{},{},{},{},{},{},{},{},{},{},{},{:.1}",
            i + 1,
            csv_field(&r.path),
            csv_field(&r.name),
            r.status,
            csv_field(&r.source),
            r.sizes,
            r.class,
            u8::from(r.full_bleed),
            r.fill
                .map(|f| format!("{:.1}", f * 100.0))
                .unwrap_or_default(),
            u8::from(r.pass()),
            csv_field(&r.reason),
            r.ms,
            r.rss_mb
        )?;
    }
    f.flush()
}

const LABEL_W: u32 = 380;
const PAD: u32 = 12;
const ROW_H: u32 = TILE + 2 * PAD;
const HEAD_H: u32 = 40;
const LIGHT_BG: [u8; 3] = [242, 242, 245];
const DARK_BG: [u8; 3] = [36, 36, 40];

fn fill_rect(buf: &mut [u8], w: u32, x0: u32, y0: u32, x1: u32, y1: u32, c: [u8; 3]) {
    for y in y0..y1 {
        for x in x0..x1 {
            let o = ((y * w + x) * 4) as usize;
            buf[o..o + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
}

fn blit(buf: &mut [u8], w: u32, x0: u32, y0: u32, tile: &[u8]) {
    for y in 0..TILE {
        for x in 0..TILE {
            let s = ((y * TILE + x) * 4) as usize;
            let o = (((y0 + y) * w + x0 + x) * 4) as usize;
            let a = tile[s + 3] as u32;
            for k in 0..3 {
                buf[o + k] = ((tile[s + k] as u32 * a + buf[o + k] as u32 * (255 - a)) / 255) as u8;
            }
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "a drawing call: the page, the string, its place, size, colour and width"
)]
fn text(
    buf: &mut [u8],
    w: u32,
    h: u32,
    s: &str,
    x: u32,
    y: u32,
    cap: f32,
    colour: [u8; 3],
    max_w: u32,
) {
    let t = Text {
        x: x as f32,
        y: y as f32,
        cap,
        weight: 0.15,
        colour,
        max_w: max_w as f32,
    };
    vmmate_dockicon::draw_text(buf, w, h, s, &t);
}

fn write_sheets(rows: &[Row], dir: &Path) -> std::io::Result<usize> {
    let w = LABEL_W + 4 * (TILE + 2 * PAD);
    let mut pages = 0;
    for (p, chunk) in rows.chunks(ROWS_PER_PAGE).enumerate() {
        let h = HEAD_H + chunk.len() as u32 * ROW_H;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let dark_x = LABEL_W + 2 * (TILE + 2 * PAD);
        fill_rect(&mut buf, w, 0, 0, dark_x, h, LIGHT_BG);
        fill_rect(&mut buf, w, dark_x, 0, w, h, DARK_BG);
        let heads = ["CLASSIC", "ART", "CLASSIC DARK", "ART DARK"];
        for (k, s) in heads.iter().enumerate() {
            let x = LABEL_W + k as u32 * (TILE + 2 * PAD) + PAD;
            let c = if k < 2 { [60, 60, 66] } else { [200, 200, 206] };
            text(&mut buf, w, h, s, x, 14, 11.0, c, TILE + PAD);
        }
        text(
            &mut buf,
            w,
            h,
            "VMMATE_DOCK_ART CORPUS",
            PAD,
            14,
            11.0,
            [60, 60, 66],
            LABEL_W - PAD,
        );
        for (r, row) in chunk.iter().enumerate() {
            let y = HEAD_H + r as u32 * ROW_H;
            let n = p * ROWS_PER_PAGE + r + 1;
            let ink = if row.pass() {
                [30, 30, 34]
            } else {
                [200, 30, 30]
            };
            let label = if row.name.chars().all(vmmate_dockicon::in_font) {
                row.name.clone()
            } else {
                Path::new(&row.path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            text(
                &mut buf,
                w,
                h,
                &format!("{n} {label}"),
                PAD,
                y + PAD + 4,
                13.0,
                ink,
                LABEL_W - 2 * PAD,
            );
            let fill = row
                .fill
                .map(|f| format!("FILL {:.0}%", f * 100.0))
                .unwrap_or_default();
            let line2 = format!(
                "{} {} {}{}",
                row.status,
                row.class,
                fill,
                if row.full_bleed { " FULL" } else { "" }
            );
            text(
                &mut buf,
                w,
                h,
                &line2,
                PAD,
                y + PAD + 32,
                10.0,
                [90, 90, 96],
                LABEL_W - 2 * PAD,
            );
            text(
                &mut buf,
                w,
                h,
                &row.sizes,
                PAD,
                y + PAD + 54,
                10.0,
                [90, 90, 96],
                LABEL_W - 2 * PAD,
            );
            let why = if row.reason.is_empty() {
                row.source.clone()
            } else {
                row.reason.clone()
            };
            text(
                &mut buf,
                w,
                h,
                &why,
                PAD,
                y + PAD + 76,
                9.0,
                [120, 120, 126],
                LABEL_W - 2 * PAD,
            );
            if let Some(t) = &row.tiles {
                let n = (TILE * TILE * 4) as usize;
                for k in 0..4u32 {
                    let x = LABEL_W + k * (TILE + 2 * PAD) + PAD;
                    blit(
                        &mut buf,
                        w,
                        x,
                        y + PAD,
                        &t[k as usize * n..(k as usize + 1) * n],
                    );
                }
            }
        }
        let png = vmmate_dockicon::png_rgba(w, h, &buf)
            .ok_or_else(|| std::io::Error::other("PNG encoding failed"))?;
        std::fs::write(dir.join(format!("sheet-{:03}.png", p + 1)), png)?;
        pages += 1;
    }
    Ok(pages)
}

fn summary(rows: &[Row], pages: usize) -> String {
    let count = |f: &dyn Fn(&Row) -> bool| rows.iter().filter(|r| f(r)).count();
    let rendered = count(&|r| r.rendered());
    let fill_ok = count(&|r| r.fill.is_some_and(|f| f >= PASS_FILL));
    let small = count(&|r| {
        r.sizes
            .split(' ')
            .filter_map(|s| s.split_once('x'))
            .filter_map(|(a, b)| Some(a.parse::<u32>().ok()?.max(b.parse().ok()?)))
            .max()
            .is_some_and(|m| m <= 32)
    });
    let mono = count(&|r| r.status == "monogram");
    let mono_why = count(&|r| r.status == "monogram" && !r.reason.is_empty());
    let pass = count(&Row::pass);
    let mut s = format!(
        "programs {}\nrendered {rendered}\nexe icon {}\nmonogram {mono} (with a reason: {mono_why})\n\
         error {}\ntimeout {}\ncrashed {}\nart fill >= {:.0}%: {fill_ok}\n16/32 px-only sources: {small}\n\
         pass {pass} of {}\nsheet pages {pages}\n",
        rows.len(),
        count(&|r| r.status == "icon"),
        count(&|r| r.status == "error"),
        count(&|r| r.status == "timeout"),
        count(&|r| r.status == "crashed"),
        PASS_FILL * 100.0,
        rows.len(),
    );
    for (i, r) in rows.iter().enumerate().filter(|(_, r)| !r.pass()) {
        s += &format!(
            "FAIL {} {} [{}] fill {} {}\n",
            i + 1,
            r.path,
            r.status,
            r.fill
                .map(|f| format!("{:.1}%", f * 100.0))
                .unwrap_or_else(|| "-".into()),
            r.reason
        );
    }
    s
}

/// `--icns <exe> <dir>`: the four .icns the controller would hand the presenter for `exe`
/// (classic.icns, classic-dark.icns, art.icns, art-dark.icns), for a Dock check by hand.
fn icns_files(args: &[String]) -> ExitCode {
    let [exe, dir] = args else {
        eprintln!("usage: vmmate-iconsheet --icns <exe> <dir>");
        return ExitCode::from(2);
    };
    let sources = match read_icon(Path::new(exe)) {
        Ok((s, _)) => s,
        Err((why, _)) => {
            eprintln!("vmmate-iconsheet: {exe}: {why}");
            return ExitCode::from(1);
        }
    };
    let files = [
        (
            "classic.icns",
            vmmate_dockicon::icns(&sources, vmmate_dockicon::auto_tile(&sources)),
        ),
        (
            "classic-dark.icns",
            vmmate_dockicon::icns(&sources, vmmate_dockicon::auto_dark_tile(&sources)),
        ),
        ("art.icns", vmmate_dockicon::icns_art(&sources, false)),
        ("art-dark.icns", vmmate_dockicon::icns_art(&sources, true)),
    ];
    for (name, bytes) in files {
        let Some(b) = bytes else {
            eprintln!("vmmate-iconsheet: {exe}: {name} did not render");
            return ExitCode::from(1);
        };
        if let Err(e) = std::fs::write(Path::new(dir).join(name), b) {
            eprintln!("vmmate-iconsheet: {name}: {e}");
            return ExitCode::from(1);
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--one") {
        return one(&args[1..]);
    }
    if args.first().is_some_and(|a| a == "--icns") {
        return icns_files(&args[1..]);
    }
    let o = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let rows = match run(&o) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("vmmate-iconsheet: {e}");
            return ExitCode::from(1);
        }
    };
    let pages = write_sheets(&rows, &o.out).unwrap_or_else(|e| {
        eprintln!("vmmate-iconsheet: sheet: {e}");
        0
    });
    if let Err(e) = write_csv(&rows, &o.out.join("icons.csv")) {
        eprintln!("vmmate-iconsheet: csv: {e}");
        return ExitCode::from(1);
    }
    let s = summary(&rows, pages);
    let _ = std::fs::write(o.out.join("summary.txt"), &s);
    print!("{s}");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_and_roots() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = parse(&a(&["--jobs", "99", "--max-secs", "5", "x", "y"])).unwrap();
        assert_eq!((o.jobs, o.max_secs, o.roots.len()), (16, 5, 2));
        assert!(parse(&a(&[])).is_err());
        assert!(parse(&a(&["--jobs"])).is_err());
        assert!(parse(&a(&["--bogus", "x"])).is_err());
    }

    #[test]
    fn the_walk_finds_exes_follows_no_link_and_is_capped() {
        let d = std::env::temp_dir().join(format!("iconsheet-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        for f in ["a/one.exe", "a/b/Two.EXE", "a/readme.txt", "three.exe"] {
            std::fs::write(d.join(f), b"MZ").unwrap();
        }
        std::os::unix::fs::symlink(d.join("a"), d.join("link")).unwrap();
        let (all, more) = programs(std::slice::from_ref(&d), 100);
        assert_eq!(all.len(), 3, "{all:?}");
        assert!(!more);
        let (two, more) = programs(std::slice::from_ref(&d), 2);
        assert_eq!((two.len(), more), (2, true));
        let list = d.join("list.txt");
        std::fs::write(
            &list,
            format!("# programs\n{}\n\n", d.join("three.exe").display()),
        )
        .unwrap();
        assert_eq!(programs(&[list], 100).0.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rows_parse_and_pass() {
        let r = parse_row(
            Path::new("/x/a.exe"),
            "noise\nROW\tApp\ticon\texe icon\t256x256 32x32\tFlatLogo\t0\t0.812\t\t12.5\n",
        )
        .unwrap();
        assert_eq!((r.name.as_str(), r.fill), ("App", Some(0.812)));
        let mut ok = Row {
            tiles: Some(Vec::new()),
            ..r
        };
        assert!(ok.pass());
        ok.fill = Some(0.7);
        assert!(!ok.pass());
        ok.fill = Some(0.8);
        ok.status = "monogram".into();
        assert!(!ok.pass(), "a fallback needs its reason");
        ok.reason = "no icon group".into();
        assert!(ok.pass());
        assert!(parse_row(Path::new("x"), "ROW\tshort").is_none());
        assert_eq!(csv_field("a,b"), "\"a,b\"");
    }

    /// A file that is no PE, an empty one and a missing one: a reason each, never a panic.
    #[test]
    fn bad_files_have_reasons() {
        let d = std::env::temp_dir().join(format!("iconsheet-bad-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("junk.exe"), b"not a program at all").unwrap();
        std::fs::write(d.join("empty.exe"), b"").unwrap();
        for f in ["junk.exe", "empty.exe", "missing.exe"] {
            let e = read_icon(&d.join(f)).unwrap_err();
            assert!(!e.0.is_empty(), "{f}");
        }
        let png = d.join("glyph.png");
        let (g, how) = monogram("Notepad", None, &png);
        assert!(g.is_some() && how.contains("stroke font"), "{how}");
        let (g, how) = monogram("\u{5fae}\u{4fe1}", None, &png);
        // a glyph command that fails or never ends: the stroke font stands in
        let (g2, how2) = monogram("Notepad", Some(Path::new("/bin/false")), &png);
        assert!(g2.is_some() && how2.contains("stroke font"), "{how2}");
        assert!(g.is_some() && how.contains("outside"), "{how}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
