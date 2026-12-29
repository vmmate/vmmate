//! `msl_corpus <dir> [n]`: translate every (or every k-th, for `n` of them) `*.dxbc` in a
//! `VMMATE_D3D_DUMP` directory and compile the MSL with this Mac's Metal (no offline
//! toolchain needed): one line per distinct translate/compile failure with its count and
//! an example, plus the per-shader translate and compile times (Metal's shader cache may
//! serve repeats). Opens a Metal device: run it alone, under `scripts/with-lock.sh gpu-tests`.
#[cfg(target_os = "macos")]
fn main() {
    use std::collections::BTreeMap;
    use std::time::Instant;
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect("usage: msl_corpus <dir> [n]");
    let n: usize = args
        .next()
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX);
    let dev = vmmate_metal::Device::system_default().expect("Metal device");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "dxbc"))
        .filter(|p| {
            !p.file_name()
                .is_some_and(|f| f.to_string_lossy().starts_with("layout"))
        })
        .collect();
    files.sort();
    let step = (files.len() / n.max(1)).max(1);
    let sample: Vec<_> = files.into_iter().step_by(step).take(n).collect();
    let mut fails: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let (mut ok, mut t_tr, mut t_cc) = (0usize, 0f64, 0f64);
    for p in &sample {
        let bytes = std::fs::read(p).expect("read");
        let t = Instant::now();
        let r = vmmate_dxbc::msl::translate(&bytes);
        t_tr += t.elapsed().as_secs_f64();
        let msg = match r {
            Err(e) => Some(format!("translate: {e}")),
            Ok(tr) => {
                let t = Instant::now();
                let c = dev
                    .compile(&tr.source)
                    .and_then(|l| l.function(tr.entry).map(|_| ()));
                t_cc += t.elapsed().as_secs_f64();
                c.err().map(|e| {
                    let first = e
                        .lines()
                        .find(|l| l.contains("error:"))
                        .unwrap_or(&e)
                        .to_string();
                    let first = first
                        .split("error:")
                        .nth(1)
                        .unwrap_or(&first)
                        .trim()
                        .to_string();
                    format!("compile: {first}")
                })
            }
        };
        match msg {
            None => ok += 1,
            Some(m) => {
                let m: String = m.chars().take(220).collect();
                let e = fails.entry(m).or_insert((0, p.display().to_string()));
                e.0 += 1;
            }
        }
    }
    let k = sample.len().max(1) as f64;
    println!(
        "{} shaders, {ok} ok; translate {:.0} us, compile {:.0} us per shader",
        sample.len(),
        t_tr * 1e6 / k,
        t_cc * 1e6 / k
    );
    let mut v: Vec<_> = fails.into_iter().collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.1.0));
    for (m, (c, ex)) in v {
        println!("{c:6}  {m}  ({ex})");
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
