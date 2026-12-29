//! Bounded mutation fuzzing of the parsers that read untrusted files on the host: the MP4
//! demultiplexer (box sizes and their overflow, truncation, huge entry counts and sample tables,
//! edit lists, sample offsets and sizes), the H.264 Annex B/parameter-set path, and AAC
//! configuration and ADTS headers. Every input must parse or fail cleanly: no panic (panics abort
//! in this workspace), no allocation beyond the caps, and demultiplexing terminates.
//!
//! The seed corpus is built here (no files needed); `VMMATE_FUZZ_ITERS` raises the iteration count.

use vmmate_media::aac::{self, AudioConfig};
use vmmate_media::decoder::{Backend, DecodeError, H264Decoder};
use vmmate_media::h264::AccessUnit;
use vmmate_media::mp4::{self, Demuxer};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
}

fn iters(default: u64) -> u64 {
    std::env::var("VMMATE_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn bx(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(ty);
    v.extend_from_slice(body);
    v
}

fn full(ty: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version, 0, 0, 0];
    b.extend_from_slice(body);
    bx(ty, &b)
}

fn be32(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

/// A small valid MP4: one H.264 track (4 samples, B-frame ctts, edit list, sync table) and one AAC
/// track (3 samples), samples in one mdat.
fn seed() -> Vec<u8> {
    let sps = [0x67, 0x42, 0x00, 0x0a, 0xf8, 0x41, 0xa2];
    let pps = [0x68, 0xce, 0x38, 0x80];
    let mut avcc = vec![1, 0x42, 0, 0x0a, 0xff, 0xe1];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);
    let mut avc1 = vec![0u8; 24];
    avc1.extend_from_slice(&16u16.to_be_bytes());
    avc1.extend_from_slice(&16u16.to_be_bytes());
    avc1.extend_from_slice(&[0u8; 50]);
    avc1.extend(bx(b"avcC", &avcc));
    let esds_body = [
        3, 25, 0, 1, 0, 4, 17, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 2, 0x12, 0x08, 6, 1,
        2,
    ];
    let mut mp4a = vec![0u8; 8];
    mp4a.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // version, revision, vendor
    mp4a.extend_from_slice(&1u16.to_be_bytes());
    mp4a.extend_from_slice(&[0, 16, 0, 0, 0, 0]);
    mp4a.extend_from_slice(&(44100u32 << 16).to_be_bytes());
    mp4a.extend(full(b"esds", 0, &esds_body));
    // mdat payload: video samples (length-prefixed NAL units), then audio
    let vsample = |t: u8| -> Vec<u8> { [vec![0, 0, 0, 3], vec![t, 0x88, 0x84]].concat() };
    let vs: Vec<Vec<u8>> = vec![vsample(0x65), vsample(0x41), vsample(0x01), vsample(0x01)];
    let asamples: Vec<Vec<u8>> = vec![vec![0x21; 6], vec![0x21; 7], vec![0x21; 5]];
    let header_len = 8 + 16; // ftyp(16) + mdat header(8)
    let mut mdat = vec![];
    for s in vs.iter().chain(&asamples) {
        mdat.extend_from_slice(s);
    }
    let v_off = header_len as u32;
    let a_off = v_off + vs.iter().map(|s| s.len() as u32).sum::<u32>();
    let trak =
        |hdlr: &[u8; 4], entry: Vec<u8>, sizes: Vec<u32>, off: u32, video: bool| -> Vec<u8> {
            let n = sizes.len() as u32;
            let mut stbl = full(b"stsd", 0, &[be32(&[1]), entry].concat());
            stbl.extend(full(b"stts", 0, &be32(&[1, n, 512])));
            if video {
                stbl.extend(full(b"ctts", 0, &be32(&[1, 512, 1, 1536, 2, 0])));
                stbl.extend(full(b"stss", 0, &be32(&[1, 1])));
            }
            stbl.extend(full(b"stsc", 0, &be32(&[1, 1, n, 1])));
            stbl.extend(full(b"stsz", 0, &[be32(&[0, n]), be32(&sizes)].concat()));
            stbl.extend(full(b"stco", 0, &be32(&[1, off])));
            let minf = bx(b"minf", &bx(b"stbl", &stbl));
            let mut hd = vec![0u8; 4];
            hd.extend_from_slice(hdlr);
            hd.extend_from_slice(&[0u8; 12]);
            hd.extend_from_slice(b"name\0");
            let mdhd = full(
                b"mdhd",
                0,
                &[be32(&[0, 0, 15360, 2048]), vec![0x15, 0xc7, 0, 0]].concat(),
            );
            let mdia = bx(b"mdia", &[mdhd, full(b"hdlr", 0, &hd), minf].concat());
            let tkhd = full(b"tkhd", 0, &[be32(&[0, 0, 1]), vec![0u8; 68]].concat());
            let elst = full(
                b"elst",
                0,
                &be32(&[2, 100, u32::MAX, 0x10000, 2048, 512, 0x10000]),
            );
            bx(b"trak", &[tkhd, bx(b"edts", &elst), mdia].concat())
        };
    let vtrak = trak(
        b"vide",
        bx(b"avc1", &avc1),
        vs.iter().map(|s| s.len() as u32).collect(),
        v_off,
        true,
    );
    let atrak = trak(
        b"soun",
        bx(b"mp4a", &mp4a),
        asamples.iter().map(|s| s.len() as u32).collect(),
        a_off,
        false,
    );
    let mvhd = full(
        b"mvhd",
        0,
        &[be32(&[0, 0, 1000, 133]), vec![0u8; 80]].concat(),
    );
    let moov = bx(b"moov", &[mvhd, vtrak, atrak].concat());
    [bx(b"ftyp", b"isom\0\0\0\0"), bx(b"mdat", &mdat), moov].concat()
}

/// Positions of box headers (size fields) in a file, found by walking known containers.
fn box_starts(d: &[u8]) -> Vec<usize> {
    let mut out = vec![];
    let mut stack = vec![(0usize, d.len())];
    while let Some((mut p, end)) = stack.pop() {
        while p + 8 <= end {
            let size = u32::from_be_bytes(d[p..p + 4].try_into().unwrap()) as usize;
            let ty = &d[p + 4..p + 8];
            out.push(p);
            if size < 8 || size > end - p {
                break;
            }
            if [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts"]
                .iter()
                .any(|t| ty == *t)
            {
                stack.push((p + 8, p + size));
            }
            p += size;
        }
    }
    out
}

fn mutate(r: &mut Rng, base: &[u8], starts: &[usize]) -> Vec<u8> {
    let mut d = base.to_vec();
    for _ in 0..1 + r.below(4) {
        match r.below(9) {
            0 => {
                // bit flips anywhere
                let i = r.below(d.len() as u64) as usize;
                d[i] ^= 1 << r.below(8);
            }
            1 | 2 => {
                // a box size: 0, 1 (64-bit follows), tiny, huge, off by a little
                let s = starts[r.below(starts.len() as u64) as usize];
                if s + 4 <= d.len() {
                    let cur = u32::from_be_bytes(d[s..s + 4].try_into().unwrap());
                    let v = [
                        0,
                        1,
                        7,
                        8,
                        u32::MAX,
                        u32::MAX - 7,
                        cur.wrapping_add(1),
                        cur.wrapping_sub(1),
                        cur.wrapping_mul(2),
                    ][r.below(9) as usize];
                    d[s..s + 4].copy_from_slice(&v.to_be_bytes());
                }
            }
            3 => {
                // an entry count or table field right after a full-box header: huge or zero
                let s = starts[r.below(starts.len() as u64) as usize] + 12;
                if s + 4 <= d.len() {
                    let v = [0, 1, 0x7fff_ffff, u32::MAX, 4_000_001][r.below(5) as usize];
                    d[s..s + 4].copy_from_slice(&v.to_be_bytes());
                }
            }
            4 => {
                // truncation
                let n = r.below(d.len() as u64) as usize;
                d.truncate(n);
            }
            5 => {
                // random 32-bit word overwrite
                if d.len() >= 4 {
                    let i = r.below((d.len() - 3) as u64) as usize;
                    d[i..i + 4].copy_from_slice(&(r.next() as u32).to_be_bytes());
                }
            }
            6 => {
                // duplicate a box (deeper/longer structures)
                let s = starts[r.below(starts.len() as u64) as usize];
                if s + 8 <= d.len() {
                    let size = u32::from_be_bytes(d[s..s + 4].try_into().unwrap()) as usize;
                    if (8..4096).contains(&size) && s + size <= d.len() {
                        let b = d[s..s + size].to_vec();
                        d.splice(s..s, b);
                    }
                }
            }
            7 => {
                // a 64-bit large size
                let s = starts[r.below(starts.len() as u64) as usize];
                if s + 8 <= d.len() {
                    d[s..s + 4].copy_from_slice(&1u32.to_be_bytes());
                    let v = [u64::MAX, 16, 1 << 40][r.below(3) as usize];
                    d.splice(s + 8..s + 8, v.to_be_bytes());
                }
            }
            _ => {
                // byte noise burst
                let i = r.below(d.len() as u64) as usize;
                for b in d.iter_mut().skip(i).take(1 + r.below(16) as usize) {
                    *b = r.next() as u8;
                }
            }
        }
        if d.is_empty() {
            break;
        }
    }
    d
}

/// Fake H.264 backend: every access unit "decodes".
#[derive(Default)]
struct Fake(Vec<u64>);
impl Backend for Fake {
    type Frame = ();
    fn submit(&mut self, _: &AccessUnit, tag: u64) {
        self.0.push(tag);
    }
    fn collect(&mut self, _: bool) -> Vec<(u64, Result<Option<()>, DecodeError>)> {
        self.0.drain(..).map(|t| (t, Ok(Some(())))).collect()
    }
    fn reset(&mut self) {
        self.0.clear();
    }
}

#[test]
fn seed_is_valid() {
    let file = seed();
    let mut src: &[u8] = &file;
    let movie = mp4::parse(&mut src).expect("seed parses");
    assert_eq!(movie.tracks.len(), 2);
    let mut d = Demuxer::new(movie);
    let mut n = 0;
    while d.read(&mut src).expect("seed demuxes").is_some() {
        n += 1;
    }
    assert_eq!(n, 7);
}

#[test]
fn mp4_mutations() {
    let base = seed();
    let starts = box_starts(&base);
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut ok, mut samples) = (0u64, 0u64);
    for _ in 0..iters(20_000) {
        let d = mutate(&mut r, &base, &starts);
        let mut src: &[u8] = &d;
        let Ok(movie) = mp4::parse(&mut src) else {
            continue;
        };
        ok += 1;
        assert!(movie.tracks.iter().all(|t| t.samples.len() <= 4_000_000));
        let mut dmx = Demuxer::new(movie);
        let mut h264 = H264Decoder::new(Fake::default());
        // every sample is read once at most: demultiplexing ends
        for _ in 0..64 {
            match dmx.read(&mut src) {
                Ok(Some(s)) => {
                    samples += 1;
                    let _ = h264.push(&s.data, None);
                    while h264.pop().is_some() {}
                }
                _ => break,
            }
        }
        dmx.seek((r.next() as i64) >> (r.below(60) as u32));
        let _ = dmx.read(&mut src);
    }
    eprintln!("mp4 mutations: {ok} parsed, {samples} samples read");
    assert!(ok > 0, "some mutations must still parse");
}

#[test]
fn aac_config_and_adts() {
    let mut r = Rng(42);
    for _ in 0..iters(200_000) {
        let len = r.below(24) as usize;
        let b: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        if let Some(c) = AudioConfig::parse(&b) {
            assert!(c.sample_rate > 0 && c.channel_config <= 7);
        }
        let _ = aac::user_data_config(&b, true);
        let _ = aac::user_data_config(&b, false);
        let mut adts = b.clone();
        if adts.len() >= 2 {
            adts[0] = 0xff;
            adts[1] = 0xf0 | (adts[1] & 0x0f);
        }
        if let Some(h) = aac::adts_header(&adts) {
            assert!(h.frame_len >= h.header_len);
        }
    }
}

/// A video track whose sample tables are `tables` (stts/stsc/stsz/stco boxes).
fn video_trak(tables: &[u8]) -> Vec<u8> {
    let base = seed();
    // the seed's avc1 sample entry, cut out of its first stsd
    let at = base.windows(4).position(|w| w == b"avc1").unwrap() - 4;
    let len = u32::from_be_bytes(base[at..at + 4].try_into().unwrap()) as usize;
    let entry = &base[at..at + len];
    let stbl = [
        full(b"stsd", 0, &[be32(&[1]), entry.to_vec()].concat()),
        tables.to_vec(),
    ]
    .concat();
    let minf = bx(b"minf", &bx(b"stbl", &stbl));
    let mut hd = vec![0u8; 4];
    hd.extend_from_slice(b"vide");
    hd.extend_from_slice(&[0u8; 12]);
    hd.push(0);
    let mdhd = full(
        b"mdhd",
        0,
        &[be32(&[0, 0, 15360, 2048]), vec![0x15, 0xc7, 0, 0]].concat(),
    );
    let mdia = bx(b"mdia", &[mdhd, full(b"hdlr", 0, &hd), minf].concat());
    let tkhd = full(b"tkhd", 0, &[be32(&[0, 0, 1]), vec![0u8; 68]].concat());
    bx(b"trak", &[tkhd, mdia].concat())
}

fn movie(traks: &[Vec<u8>]) -> Vec<u8> {
    let mvhd = full(
        b"mvhd",
        0,
        &[be32(&[0, 0, 1000, 133]), vec![0u8; 80]].concat(),
    );
    let moov = bx(b"moov", &[vec![mvhd], traks.to_vec()].concat().concat());
    [bx(b"ftyp", b"isom\0\0\0\0"), moov].concat()
}

/// Review finding (2026-10-18): 4M one-byte samples per ~300-byte track, repeated over tracks,
/// multiplied the sample-table allocation; the budget is now for the whole movie.
#[test]
fn many_tracks_share_one_sample_budget() {
    let n = 4_000_000u32;
    let tables = [
        full(b"stts", 0, &be32(&[1, n, 1])),
        full(b"stsc", 0, &be32(&[1, 1, n, 1])),
        full(b"stsz", 0, &be32(&[1, n])),
        full(b"stco", 0, &be32(&[1, 0])),
    ]
    .concat();
    let one = movie(&[video_trak(&tables)]);
    let mut src: &[u8] = &one;
    assert_eq!(
        mp4::parse(&mut src)
            .expect("one such track is allowed")
            .tracks[0]
            .samples
            .len(),
        n as usize
    );
    let four = movie(&vec![video_trak(&tables); 4]);
    let mut src: &[u8] = &four;
    assert!(
        mp4::parse(&mut src).is_err(),
        "four of them exceed the movie's budget"
    );
    let many = movie(&vec![video_trak(&[]); 65]);
    let mut src: &[u8] = &many;
    assert!(mp4::parse(&mut src).is_err());
}

/// Review finding: a sample-to-chunk table that never assigns samples walked every chunk against
/// every entry (quadratic); entries must now increase and the walk is linear.
#[test]
fn sample_to_chunk_walk_is_linear() {
    let chunks = 400_000u32;
    let n = chunks; // one sample per chunk allowed
    let mut stsc = vec![chunks];
    for i in 0..chunks {
        stsc.extend_from_slice(&[i + 1, 0, 1]); // no samples anywhere
    }
    let mut stco = vec![chunks];
    stco.extend(std::iter::repeat_n(0, chunks as usize));
    let tables = [
        full(b"stts", 0, &be32(&[1, n, 1])),
        full(b"stsc", 0, &be32(&stsc)),
        full(b"stsz", 0, &be32(&[1, n])),
        full(b"stco", 0, &be32(&stco)),
    ]
    .concat();
    let file = movie(&[video_trak(&tables)]);
    let t = std::time::Instant::now();
    let mut src: &[u8] = &file;
    assert!(mp4::parse(&mut src).is_err());
    assert!(t.elapsed().as_secs() < 5, "took {:?}", t.elapsed());
    // decreasing first_chunk is refused
    let tables = [
        full(b"stts", 0, &be32(&[1, 2, 1])),
        full(b"stsc", 0, &be32(&[2, 2, 1, 1, 1, 1, 1])),
        full(b"stsz", 0, &be32(&[1, 2])),
        full(b"stco", 0, &be32(&[2, 0, 0])),
    ]
    .concat();
    let file = movie(&[video_trak(&tables)]);
    let mut src: &[u8] = &file;
    assert!(mp4::parse(&mut src).is_err());
}

/// The DirectShow splitters' parsers (AVI, WAVE, MPEG program/audio/video streams) and the MPEG
/// video access-unit splitter: mutated, truncated and spliced inputs parse or fail cleanly, every
/// packet lies inside the file, packet times never run backwards within a stream.
#[test]
fn dshow_splitter_mutations() {
    use vmmate_media::mpegvideo::AuSplitter;
    use vmmate_media::splitter;
    let seeds: [&[u8]; 3] = [
        include_bytes!("data/tiny.mpg"),
        include_bytes!("data/tiny.mp3"),
        include_bytes!("data/tiny.m1v"),
    ];
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..iters(3000) {
        let base = seeds[r.below(seeds.len() as u64) as usize];
        let mut v = base.to_vec();
        match r.below(4) {
            0 => {
                // byte flips
                for _ in 0..1 + r.below(8) {
                    let at = r.below(v.len() as u64) as usize;
                    v[at] = r.next() as u8;
                }
            }
            1 => v.truncate(r.below(v.len() as u64) as usize),
            2 => {
                // a start code or frame sync dropped somewhere
                let at = r.below(v.len() as u64) as usize;
                let pat: &[u8] = if r.below(2) == 0 {
                    &[0, 0, 1, 0xe0, 0xff, 0xff]
                } else {
                    &[0xff, 0xfb, 0xff, 0xf4]
                };
                for (i, b) in pat.iter().enumerate() {
                    if let Some(x) = v.get_mut(at + i) {
                        *x = *b;
                    }
                }
            }
            _ => {
                // two seeds spliced
                let other = seeds[r.below(seeds.len() as u64) as usize];
                let cut = r.below(v.len() as u64) as usize;
                v.truncate(cut);
                v.extend_from_slice(&other[r.below(other.len() as u64) as usize..]);
            }
        }
        for parsed in [
            splitter::mpeg(&mut v.as_slice()),
            splitter::avi(&mut v.as_slice()),
            splitter::wave(&mut v.as_slice()),
        ]
        .into_iter()
        .flatten()
        {
            for s in &parsed.streams {
                assert!(!s.types.is_empty());
                for p in &s.packets {
                    assert!(p.offset + p.size as u64 <= v.len() as u64);
                    assert!(p.start <= p.stop);
                }
                if !s.video {
                    for w in s.packets.windows(2) {
                        assert!(w[0].start <= w[1].start);
                    }
                }
                assert!(s.first_packet(parsed.duration / 2) <= s.packets.len());
            }
        }
        let mut sp = AuSplitter::new();
        let step = 1 + r.below(64) as usize;
        for c in v.chunks(step) {
            for au in sp.push(c, Some(1)) {
                assert!(au.data.len() <= vmmate_media::mpegvideo::MAX_AU);
            }
        }
        let _ = sp.finish();
    }
}
