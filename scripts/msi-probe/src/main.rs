//! msi-probe: structure and decode cost of an MSI package (measurement only, docs/designs/msi-rust.md).
//! usage: msi-probe <file.msi> [--threads N] [--write DIR]
//! Prints JSON: table row counts, custom action kinds, media/cabinets (folders, compression, bytes),
//! and timings: open + read every table; decompress every cabinet folder 1 thread vs N threads
//! (folders are independent solid streams); with --write, the files written flat into DIR (APFS).
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::sync::Arc;
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let path = &a[1];
    let mut threads = 4usize;
    let mut write: Option<String> = None;
    let mut i = 2;
    while i < a.len() {
        match a[i].as_str() {
            "--threads" => { threads = a[i + 1].parse().unwrap(); i += 1; }
            "--write" => { write = Some(a[i + 1].clone()); i += 1; }
            x => panic!("unknown {x}"),
        }
        i += 1;
    }
    let t0 = Instant::now();
    let mut pkg = msi::open(path).expect("open");
    let t_open = t0.elapsed().as_secs_f64();
    // every table, every row (the whole database decoded once)
    let t1 = Instant::now();
    let names: Vec<String> = pkg.tables().map(|t| t.name().to_string()).collect();
    let mut rows: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_rows = 0usize;
    for n in &names {
        let c = pkg.select_rows(msi::Select::table(n.as_str())).map(|r| r.count()).unwrap_or(0);
        total_rows += c;
        rows.insert(n.clone(), c);
    }
    let t_tables = t1.elapsed().as_secs_f64();
    // custom actions by kind (type & 0x3f base, deferred 0x400)
    let mut ca: BTreeMap<String, usize> = BTreeMap::new();
    if names.iter().any(|n| n == "CustomAction") {
        for r in pkg.select_rows(msi::Select::table("CustomAction")).unwrap() {
            let ty = r["Type"].as_int().unwrap_or(0);
            let base = match ty & 0x7 { 1 => "dll", 2 => "exe", 3 => "text", 5 => "jscript", 6 => "vbscript", 7 => "install", _ => "other" };
            let src = match (ty >> 4) & 0x3 { 0 => "binary", 1 => "file", 2 => "directory", _ => "property" };
            let k = format!("{base}/{src}{}", if ty & 0x400 != 0 { "/deferred" } else { "" });
            *ca.entry(k).or_insert(0) += 1;
        }
    }
    // embedded cabinets (Media.Cabinet "#name")
    let mut cabs = vec![];
    if names.iter().any(|n| n == "Media") {
        for r in pkg.select_rows(msi::Select::table("Media")).unwrap() {
            if let Some(c) = r["Cabinet"].as_str() {
                cabs.push(c.to_string());
            }
        }
    }
    let mut cab_json = vec![];
    let mut jobs: Vec<(Arc<Vec<u8>>, usize, Vec<(String, u32)>)> = vec![];
    let mut total_un = 0u64;
    let mut total_files = 0usize;
    let t2 = Instant::now();
    for c in &cabs {
        let Some(name) = c.strip_prefix('#') else {
            cab_json.push(format!("{{\"cabinet\":\"{c}\",\"external\":true}}"));
            continue;
        };
        let mut data = vec![];
        pkg.read_stream(name).expect("stream").read_to_end(&mut data).unwrap();
        let data = Arc::new(data);
        let cab = cab::Cabinet::new(Cursor::new(&data[..])).expect("cab");
        let mut folders = vec![];
        for (fi, f) in cab.folder_entries().enumerate() {
            let mut fe: Vec<(u32, String, u32)> = f.file_entries().map(|e| (e.offset_in_folder(), e.name().to_string(), e.uncompressed_size())).collect();
            fe.sort();
            let mut files: Vec<(String, u32)> = vec![];
            let mut at = 0u32;
            for (off, n, sz) in fe { if off > at { files.push((String::new(), off - at)); } else if off < at { continue; } files.push((n, sz)); at = off + sz; }
            let un: u64 = files.iter().map(|x| x.1 as u64).sum();
            total_un += un;
            total_files += files.len();
            folders.push(format!("{{\"ctype\":\"{:?}\",\"blocks\":{},\"files\":{},\"mb\":{:.1}}}", f.compression_type(), f.num_data_blocks(), files.len(), un as f64 / 1e6));
            jobs.push((data.clone(), fi, files));
        }
        cab_json.push(format!("{{\"cabinet\":\"{name}\",\"mb\":{:.1},\"folders\":[{}]}}", data.len() as f64 / 1e6, folders.join(",")));
    }
    let t_read_cabs = t2.elapsed().as_secs_f64();
    let decode = |job: &(Arc<Vec<u8>>, usize, Vec<(String, u32)>), out: Option<&str>| -> u64 {
        let mut cab = cab::Cabinet::new(Cursor::new(&job.0[..])).unwrap();
        let mut rd = cab.read_folder(job.1).unwrap();
        let mut n = 0u64;
        let mut buf = vec![];
        for (name, size) in &job.2 {
            buf.resize(*size as usize, 0);
            rd.read_exact(&mut buf).unwrap();
            n += *size as u64;
            if let (Some(d), false) = (out, name.is_empty()) {
                let p = std::path::Path::new(d).join(name.replace(['\\', '/'], "_"));
                std::fs::File::create(p).unwrap().write_all(&buf).unwrap();
            }
        }
        n
    };
    // 1 thread
    let t3 = Instant::now();
    let mut b1 = 0u64;
    for j in &jobs { b1 += decode(j, None); }
    let t_dec1 = t3.elapsed().as_secs_f64();
    // N threads, folders handed out largest first
    let mut order: Vec<usize> = (0..jobs.len()).collect();
    order.sort_by_key(|&k| std::cmp::Reverse(jobs[k].2.iter().map(|x| x.1 as u64).sum::<u64>()));
    let jobs = Arc::new(jobs);
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let order = Arc::new(order);
    let run_par = |out: Option<String>| -> f64 {
        next.store(0, std::sync::atomic::Ordering::SeqCst);
        let t = Instant::now();
        let hs: Vec<_> = (0..threads).map(|_| {
            let (jobs, next, order, out) = (jobs.clone(), next.clone(), order.clone(), out.clone());
            std::thread::spawn(move || loop {
                let k = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if k >= order.len() { break; }
                let job = &jobs[order[k]];
                let mut cab = cab::Cabinet::new(Cursor::new(&job.0[..])).unwrap();
                let mut rd = cab.read_folder(job.1).unwrap();
                let mut buf = vec![];
                for (name, size) in &job.2 {
                    buf.resize(*size as usize, 0);
                    rd.read_exact(&mut buf).unwrap();
                    if let (Some(d), false) = (&out, name.is_empty()) {
                        let p = std::path::Path::new(d).join(name.replace(['\\', '/'], "_"));
                        std::fs::File::create(p).unwrap().write_all(&buf).unwrap();
                    }
                }
            })
        }).collect();
        for h in hs { h.join().unwrap(); }
        t.elapsed().as_secs_f64()
    };
    let t_decn = run_par(None);
    let (t_w1, t_wn) = if let Some(d) = &write {
        std::fs::create_dir_all(d).unwrap();
        let t = Instant::now();
        for j in jobs.iter() { decode(j, Some(d)); }
        let w1 = t.elapsed().as_secs_f64();
        std::fs::remove_dir_all(d).unwrap();
        std::fs::create_dir_all(d).unwrap();
        let wn = run_par(Some(d.clone()));
        std::fs::remove_dir_all(d).unwrap();
        (w1, wn)
    } else { (0.0, 0.0) };
    let si = pkg.summary_info();
    let rows_json: Vec<String> = rows.iter().filter(|(_, &v)| v > 0).map(|(k, v)| format!("\"{k}\":{v}")).collect();
    let ca_json: Vec<String> = ca.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
    println!("{{\"msi\":\"{}\",\"arch\":\"{:?}\",\"tables\":{},\"rows_total\":{},\"rows\":{{{}}},\"custom_actions\":{{{}}},\"cabinets\":[{}],\
\"files_in_cabs\":{},\"uncompressed_mb\":{:.1},\"decoded_mb\":{:.1},\"threads\":{},\
\"t_open_s\":{:.4},\"t_all_tables_s\":{:.4},\"t_read_cab_streams_s\":{:.4},\"t_decode_1t_s\":{:.3},\"t_decode_nt_s\":{:.3},\"t_write_1t_s\":{:.3},\"t_write_nt_s\":{:.3}}}",
        std::path::Path::new(path).file_name().unwrap().to_string_lossy(), si.arch(), names.len(), total_rows, rows_json.join(","), ca_json.join(","), cab_json.join(","),
        total_files, total_un as f64 / 1e6, b1 as f64 / 1e6, threads, t_open, t_tables, t_read_cabs, t_dec1, t_decn, t_w1, t_wn);
}
