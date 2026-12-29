//! Bounds checks for Vorbis I headers, run before `lewton` parses them (a panic or a huge
//! allocation there aborts or hangs the process: panic=abort). lewton 0.10.2 sizes codebook
//! tables and comment strings from the header's fields unchecked: a ~100-byte setup header can
//! ask for entries x dimensions f32 (up to ~4.4 TB) and a comment header for a 4 GB vendor
//! string. Shared by vmmate-media (WebM/Matroska Vorbis) and vmmate-mci (Ogg Vorbis CD tracks).
//! Written from the Vorbis I specification (§3.2.1 codebooks, §5 comment header).

/// Codebook bounds checked before lewton sees a setup header (real encoders stay far below:
/// libvorbis books have at most 8 dimensions and a few thousand entries).
const MAX_BOOK_DIMS: u32 = 16;
const MAX_BOOK_ENTRIES: u32 = 1 << 16;
/// entries x dimensions of one book's value table (f32 each).
const MAX_BOOK_VALUES: u64 = 1 << 20;
/// entries x dimensions over all books of a stream (4 MB of f32 at most), and the entries over
/// all books (lewton keeps ~16 bytes of decode program per entry): real libvorbis setups stay
/// under ~100K of either.
const MAX_TOTAL_VALUES: u64 = 1 << 20;
const MAX_TOTAL_ENTRIES: u64 = 1 << 20;

/// LSB-first bit reader over a Vorbis packet (Vorbis I §2.1.4).
struct Bits<'a> {
    d: &'a [u8],
    pos: u64,
}

impl Bits<'_> {
    fn left(&self) -> u64 {
        (self.d.len() as u64 * 8).saturating_sub(self.pos)
    }

    fn read(&mut self, n: u32) -> Option<u32> {
        if n > 32 || self.left() < n as u64 {
            return None;
        }
        let mut v = 0u64;
        for i in 0..n {
            let byte = self.d[(self.pos / 8) as usize];
            v |= (((byte >> (self.pos % 8)) & 1) as u64) << i;
            self.pos += 1;
        }
        Some(v as u32)
    }

    fn skip(&mut self, n: u64) -> Option<()> {
        (self.left() >= n).then(|| self.pos += n)
    }
}

/// Bits needed for `v` (Vorbis I §9.2.1 ilog).
fn ilog(v: u32) -> u32 {
    32 - v.leading_zeros()
}

/// The largest r with r^dims <= entries (Vorbis I §9.2.3 lookup1_values).
fn lookup1_values(entries: u32, dims: u32) -> u64 {
    let (mut lo, mut hi) = (0u64, entries as u64);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if mid.checked_pow(dims).is_some_and(|p| p <= entries as u64) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Walks a setup header's codebooks (Vorbis I §3.2.1) and says whether lewton may parse it:
/// every book within the dimension, entry and value-table bounds, the codeword lengths at most
/// 32, the lookup table's multiplicands present in the packet, and all books' tables together
/// bounded. What follows the codebooks (floors, residues, mappings, modes) lewton bounds by
/// the block size itself.
pub fn setup_codebooks_fit(setup: &[u8]) -> bool {
    walk_codebooks(setup).is_some()
}

fn walk_codebooks(setup: &[u8]) -> Option<()> {
    if setup.len() < 7 || &setup[..7] != b"\x05vorbis" {
        return None;
    }
    let mut b = Bits {
        d: &setup[7..],
        pos: 0,
    };
    let count = b.read(8)? + 1;
    let (mut total, mut total_entries) = (0u64, 0u64);
    for _ in 0..count {
        if b.read(24)? != 0x564342 {
            return None;
        }
        let dims = b.read(16)?;
        let entries = b.read(24)?;
        let values = entries as u64 * dims as u64;
        if dims == 0 || dims > MAX_BOOK_DIMS || entries == 0 || entries > MAX_BOOK_ENTRIES {
            return None;
        }
        if values > MAX_BOOK_VALUES {
            return None;
        }
        total += values;
        total_entries += entries as u64;
        if total > MAX_TOTAL_VALUES || total_entries > MAX_TOTAL_ENTRIES {
            return None;
        }
        if b.read(1)? == 0 {
            // unordered: a 5-bit length per entry, sparse books flag each entry first
            let sparse = b.read(1)? == 1;
            for _ in 0..entries {
                if !sparse || b.read(1)? == 1 {
                    b.read(5)?;
                }
            }
        } else {
            // ordered: runs of entries per length, lengths growing from the first
            let (mut cur, mut len) = (0u32, b.read(5)? + 1);
            while cur < entries {
                if len > 32 {
                    return None;
                }
                cur = cur.checked_add(b.read(ilog(entries - cur))?)?;
                len += 1;
            }
            if cur > entries {
                return None;
            }
        }
        match b.read(4)? {
            0 => {}
            t @ (1 | 2) => {
                b.skip(64)?; // minimum and delta values
                let bits = b.read(4)? as u64 + 1;
                b.skip(1)?; // sequence_p
                let n = if t == 1 {
                    lookup1_values(entries, dims)
                } else {
                    values
                };
                if n == 0 {
                    return None;
                }
                b.skip(n * bits)?;
            }
            _ => return None,
        }
    }
    Some(())
}

/// Says whether a comment header (Vorbis I §5) is one lewton may parse: the packet type and
/// signature, the vendor string and every comment within the packet (lewton allocates each
/// length before reading it), and the comment count no larger than what the packet can hold.
pub fn comment_fits(c: &[u8]) -> bool {
    walk_comment(c).is_some()
}

fn walk_comment(c: &[u8]) -> Option<()> {
    let mut rest = c.strip_prefix(b"\x03vorbis")?;
    let u32_le = |rest: &mut &[u8]| -> Option<usize> {
        let (n, r) = rest.split_first_chunk::<4>()?;
        *rest = r;
        usize::try_from(u32::from_le_bytes(*n)).ok()
    };
    let vendor = u32_le(&mut rest)?;
    rest = rest.get(vendor..)?;
    let count = u32_le(&mut rest)?;
    // each comment takes at least its 4-byte length
    if count > rest.len() / 4 {
        return None;
    }
    for _ in 0..count {
        let n = u32_le(&mut rest)?;
        rest = rest.get(n..)?;
    }
    // the framing byte
    (!rest.is_empty()).then_some(())
}

/// LSB-first bit writer for hand-built setup headers.
#[doc(hidden)]
#[derive(Default)]
pub struct BitWriter {
    d: Vec<u8>,
    n: u64,
}

impl BitWriter {
    pub fn put(&mut self, v: u64, bits: u32) -> &mut Self {
        for i in 0..bits {
            if self.n.is_multiple_of(8) {
                self.d.push(0);
            }
            let last = self.d.len() - 1;
            self.d[last] |= (((v >> i) & 1) as u8) << (self.n % 8);
            self.n += 1;
        }
        self
    }
}

/// Tests (here and in the decoders' crates): a setup header of one codebook: (dims, entries, ordered, lookup type, value bits - 1),
/// its lengths all 1 (unordered) or one run (ordered), `body` more zero bytes after it.
#[doc(hidden)]
pub fn test_setup_book(
    dims: u64,
    entries: u64,
    ordered: bool,
    lookup: u64,
    vbits: u64,
    body: usize,
) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(0, 8).put(0x564342, 24).put(dims, 16).put(entries, 24);
    if ordered {
        w.put(1, 1).put(0, 5).put(entries, ilog(entries as u32));
    } else {
        w.put(0, 1).put(0, 1);
        for _ in 0..entries.min(1 << 16) {
            w.put(0, 5);
        }
    }
    w.put(lookup, 4);
    if lookup != 0 {
        w.put(0, 32).put(0, 32).put(vbits, 4).put(0, 1);
    }
    let mut s = b"\x05vorbis".to_vec();
    s.extend(&w.d);
    s.resize(s.len() + body, 0);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_codebooks_are_refused_before_lewton() {
        // the maxima: lewton would reserve entries x dims f32 (~4.4 TB) and fill it
        assert!(!setup_codebooks_fit(&test_setup_book(
            65535,
            (1 << 24) - 1,
            true,
            2,
            0,
            64
        )));
        assert!(!setup_codebooks_fit(&test_setup_book(
            65535,
            (1 << 24) - 1,
            true,
            1,
            15,
            64
        )));
        assert!(!setup_codebooks_fit(&test_setup_book(
            0, 16, true, 0, 0, 64
        )));
        assert!(!setup_codebooks_fit(&test_setup_book(
            17, 16, true, 0, 0, 64
        )));
        assert!(!setup_codebooks_fit(&test_setup_book(
            1,
            (1 << 16) + 1,
            true,
            0,
            0,
            64
        )));
        // the largest book allowed: 16 x 2^16 = 2^20 values (4 MB of f32)
        assert!(setup_codebooks_fit(&test_setup_book(
            16,
            1 << 16,
            true,
            0,
            0,
            64
        )));
        // two of them pass the 2^20 total
        let books = |n: u64, dims: u64| {
            let mut w = BitWriter::default();
            w.put(n - 1, 8);
            for _ in 0..n {
                w.put(0x564342, 24)
                    .put(dims, 16)
                    .put(1 << 16, 24)
                    .put(1, 1)
                    .put(0, 5);
                w.put(1 << 16, 17).put(0, 4);
            }
            let mut s = b"\x05vorbis".to_vec();
            s.extend(&w.d);
            s.resize(s.len() + 64, 0);
            s
        };
        assert!(setup_codebooks_fit(&books(1, 16)));
        assert!(
            !setup_codebooks_fit(&books(2, 16)),
            "2 x 2^20 values in total"
        );
        // 128 one-dimensional books of 2^16 entries: a ~2 KB header, ~160 MB in lewton
        assert!(books(128, 1).len() < 2048);
        assert!(!setup_codebooks_fit(&books(128, 1)), "8M entries in total");
        assert!(setup_codebooks_fit(&books(16, 1)), "exactly 2^20 entries");
        assert!(!setup_codebooks_fit(&books(17, 1)));
        // lookup type 2 asking for more multiplicand bits than the packet holds
        assert!(!setup_codebooks_fit(&test_setup_book(
            8, 4096, true, 2, 15, 1000
        )));
        assert!(setup_codebooks_fit(&test_setup_book(
            8, 4096, true, 2, 0, 4096
        )));
        // type 1: lookup1_values(4096, 2) = 64 values
        assert!(setup_codebooks_fit(&test_setup_book(
            2, 4096, false, 1, 7, 64
        )));
        assert!(!setup_codebooks_fit(&test_setup_book(
            2, 4096, false, 1, 7, 10
        )));
        assert!(
            !setup_codebooks_fit(&test_setup_book(2, 16, true, 3, 0, 64)),
            "lookup type 3"
        );
        // an ordered book whose runs never cover the entries: lengths past 32
        let mut w = BitWriter::default();
        w.put(0, 8)
            .put(0x564342, 24)
            .put(1, 16)
            .put(100, 24)
            .put(1, 1)
            .put(0, 5);
        for _ in 0..40 {
            w.put(0, 7);
        }
        let mut s = b"\x05vorbis".to_vec();
        s.extend(&w.d);
        assert!(!setup_codebooks_fit(&s));
        assert_eq!(lookup1_values(4096, 2), 64);
        assert_eq!(lookup1_values(65536, 16), 2);
        assert_eq!(lookup1_values(1, 16), 1);
    }

    fn comment(vendor: &[u8], comments: &[&[u8]]) -> Vec<u8> {
        let mut c = b"\x03vorbis".to_vec();
        c.extend((vendor.len() as u32).to_le_bytes());
        c.extend(vendor);
        c.extend((comments.len() as u32).to_le_bytes());
        for x in comments {
            c.extend((x.len() as u32).to_le_bytes());
            c.extend(*x);
        }
        c.push(1);
        c
    }

    #[test]
    fn comment_lengths_stay_in_the_packet() {
        assert!(comment_fits(&comment(b"Lavf", &[b"ENCODER=x", b"TITLE=y"])));
        assert!(comment_fits(&comment(b"", &[])));
        let mut c = comment(b"Lavf", &[b"A=1"]);
        c[7..11].copy_from_slice(&u32::MAX.to_le_bytes()); // a 4 GB vendor string
        assert!(!comment_fits(&c));
        let mut c = comment(b"Lavf", &[b"A=1"]);
        c[15..19].copy_from_slice(&u32::MAX.to_le_bytes()); // 4G comments
        assert!(!comment_fits(&c));
        let mut c = comment(b"Lavf", &[b"A=1"]);
        c[19..23].copy_from_slice(&0x7fff_ffffu32.to_le_bytes()); // one 2 GB comment
        assert!(!comment_fits(&c));
        let c = comment(b"Lavf", &[b"A=1"]);
        assert!(!comment_fits(&c[..c.len() - 1]), "no framing byte");
        assert!(!comment_fits(b"\x01vorbis"));
        for n in 0..c.len() {
            let _ = comment_fits(&c[..n]);
        }
    }
}
