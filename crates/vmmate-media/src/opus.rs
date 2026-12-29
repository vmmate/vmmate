//! Opus stream facts the decoder needs before AudioToolbox sees a byte: the identification
//! header (OpusHead, RFC 7845 §5.1: Matroska's CodecPrivate and the MF type's user data) and a
//! packet's duration from its TOC byte (RFC 6716 §3.1), which AudioToolbox takes per packet
//! (a variable-duration stream: its converter is made with 0 frames per packet).
//!
//! Every packet is checked here (TOC, frame count, the 120 ms limit) so a hostile packet is
//! refused with an error, never handed on with a duration that does not match its bytes.

/// Opus always decodes at 48 kHz.
pub const RATE: u32 = 48000;
/// The longest packet (120 ms at 48 kHz, RFC 6716 §3.2.5).
pub const MAX_PACKET_FRAMES: u32 = 5760;
/// The largest packet accepted: 48 frames (120 ms of 2.5 ms frames) of at most 1275 bytes
/// each plus their headers (RFC 6716 §3.2.1, §3.4 R2) round up to this.
pub const MAX_PACKET_BYTES: usize = 64 << 10;
/// Channels vmmate decodes: mono and stereo (channel mapping family 0, or family 1 with one or
/// two channels). Surround Opus (family 1, 3-8 channels) is refused at the type.
pub const MAX_CHANNELS: u8 = 2;

/// The identification header's fields the decoder uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub channels: u8,
    /// Samples (at 48 kHz) to discard at the start of the stream.
    pub pre_skip: u16,
    /// The encoder's input rate (informational only: output is always 48 kHz).
    pub input_rate: u32,
    /// Output gain, Q7.8 dB.
    pub gain: i16,
    pub family: u8,
}

impl Head {
    /// Parses an OpusHead packet; None when it is not one or not a stream vmmate decodes
    /// (version 0.x only, 1-2 channels, mapping family 0 or 1).
    pub fn parse(b: &[u8]) -> Option<Head> {
        if b.len() < 19 || &b[..8] != b"OpusHead" {
            return None;
        }
        // RFC 7845 §5.1: the major version (upper nibble) must be 0; minor versions are compatible
        if b[8] >> 4 != 0 {
            return None;
        }
        let channels = b[9];
        let family = b[18];
        if channels == 0 || channels > MAX_CHANNELS {
            return None;
        }
        match family {
            0 => {}
            // family 1 carries a mapping table: stream count, coupled count, one byte per channel
            1 => {
                let table = b.get(19..21 + channels as usize)?;
                let (streams, coupled) = (table[0], table[1]);
                // one stream (coupled for stereo) with the identity mapping is family 0's layout
                if streams != 1 || coupled != (channels == 2) as u8 {
                    return None;
                }
                if table[2..].iter().enumerate().any(|(i, &m)| m as usize != i) {
                    return None;
                }
            }
            _ => return None,
        }
        Some(Head {
            channels,
            pre_skip: u16::from_le_bytes([b[10], b[11]]),
            input_rate: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
            gain: i16::from_le_bytes([b[16], b[17]]),
            family,
        })
    }
}

/// The duration of one frame of a TOC configuration (0-31), in 48 kHz samples.
fn frame_samples(config: u8) -> u32 {
    match config {
        // SILK-only: 10, 20, 40, 60 ms
        0..=11 => [480, 960, 1920, 2880][(config & 3) as usize],
        // Hybrid: 10, 20 ms
        12..=15 => [480, 960][(config & 1) as usize],
        // CELT-only: 2.5, 5, 10, 20 ms
        _ => [120, 240, 480, 960][(config & 3) as usize],
    }
}

/// The longest frame (RFC 6716 §3.4 R2).
const MAX_FRAME_BYTES: usize = 1275;

/// A frame length (RFC 6716 §3.2.1: one byte below 252, else two) at `p[i..]`: (length, bytes
/// used), None when the packet ends first.
fn frame_len(p: &[u8], i: usize) -> Option<(usize, usize)> {
    match *p.get(i)? {
        n @ 0..=251 => Some((n as usize, 1)),
        n => Some(((*p.get(i + 1)? as usize) * 4 + n as usize, 2)),
    }
}

/// A packet's duration in 48 kHz samples, or None when the packet is malformed per RFC 6716
/// §3.4's rules R1-R7 (empty, a frame over 1275 bytes, a code 1 packet with an odd payload, a
/// code 2 first frame past the end, a code 3 packet with no frame count, zero frames, more than
/// 120 ms, padding past the end, CBR frames that do not split the payload evenly, or VBR
/// lengths past the end).
pub fn packet_samples(p: &[u8]) -> Option<u32> {
    if p.is_empty() || p.len() > MAX_PACKET_BYTES {
        return None;
    }
    let toc = p[0];
    let per = frame_samples(toc >> 3);
    let n = p.len() - 1;
    let frames = match toc & 3 {
        0 => {
            // R2
            if n > MAX_FRAME_BYTES {
                return None;
            }
            1
        }
        1 => {
            // R3: two equal frames (R2 for each)
            if !n.is_multiple_of(2) || n / 2 > MAX_FRAME_BYTES {
                return None;
            }
            2
        }
        2 => {
            // R4: the first frame's length (one or two bytes) fits the packet; R2 for both
            let (len, used) = frame_len(p, 1)?;
            if len > n - used || len > MAX_FRAME_BYTES || n - used - len > MAX_FRAME_BYTES {
                return None;
            }
            2
        }
        _ => {
            // R5: the frame count byte (VBR flag, padding flag, M), at least one frame
            let b = *p.get(1)?;
            let m = (b & 0x3f) as usize;
            if m == 0 {
                return None;
            }
            let mut i = 2;
            let mut pad = 0usize;
            if b & 0x40 != 0 {
                // padding length: each 255 adds 254 and continues (§3.2.5)
                loop {
                    let v = *p.get(i)? as usize;
                    i += 1;
                    if v == 255 {
                        pad += 254;
                    } else {
                        pad += v;
                        break;
                    }
                }
            }
            // R6/R7: the padding fits; what is left holds the frame lengths and the frames
            let rest = p.len().checked_sub(i)?.checked_sub(pad)?;
            if b & 0x80 != 0 {
                // R7 (VBR): M-1 lengths, then the frames, the last one taking what is left
                let mut used = 0usize;
                for _ in 1..m {
                    let (len, k) = frame_len(p, i)?;
                    if len > MAX_FRAME_BYTES {
                        return None;
                    }
                    i += k;
                    used += k + len;
                }
                if used > rest || rest - used > MAX_FRAME_BYTES {
                    return None;
                }
            } else if !rest.is_multiple_of(m) || rest / m > MAX_FRAME_BYTES {
                // R6 (CBR): M frames of one size
                return None;
            }
            m as u32
        }
    };
    let total = per * frames;
    (total <= MAX_PACKET_FRAMES).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(channels: u8, family: u8, table: &[u8]) -> Vec<u8> {
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, channels, 0x38, 0x01, 0x80, 0xbb, 0, 0, 0, 0, family]);
        h.extend_from_slice(table);
        h
    }

    #[test]
    fn heads() {
        let h = Head::parse(&head(2, 0, &[])).unwrap();
        assert_eq!((h.channels, h.pre_skip, h.input_rate), (2, 312, 48000));
        assert!(Head::parse(&head(1, 1, &[1, 0, 0])).is_some());
        assert!(Head::parse(&head(2, 1, &[1, 1, 0, 1])).is_some());
        // surround, unknown families, swapped channels, a short table, a later major version
        assert!(Head::parse(&head(6, 1, &[4, 2, 0, 4, 1, 2, 3, 5])).is_none());
        assert!(Head::parse(&head(2, 255, &[])).is_none());
        assert!(Head::parse(&head(2, 1, &[1, 1, 1, 0])).is_none());
        assert!(Head::parse(&head(2, 1, &[1, 1])).is_none());
        let mut v2 = head(2, 0, &[]);
        v2[8] = 0x10;
        assert!(Head::parse(&v2).is_none());
        assert!(Head::parse(&head(0, 0, &[])).is_none());
        assert!(Head::parse(b"OpusHead").is_none());
        assert!(Head::parse(b"OpusTags...........").is_none());
    }

    #[test]
    fn durations() {
        // CELT 20 ms, one frame (the usual libopus packet)
        assert_eq!(packet_samples(&[0xfc, 1, 2, 3]), Some(960));
        // SILK 60 ms (config 3), one frame
        assert_eq!(packet_samples(&[3 << 3, 0]), Some(2880));
        // CELT 2.5 ms, code 3 with 48 frames = 120 ms; 49 frames is too long
        assert_eq!(packet_samples(&[(16 << 3) | 3, 48]), Some(5760));
        assert_eq!(packet_samples(&[(16 << 3) | 3, 49]), None);
        // SILK 60 ms twice (code 1, even payload) is 120 ms; three frames are not
        assert_eq!(packet_samples(&[(3 << 3) | 1, 0, 0]), Some(5760));
        assert_eq!(packet_samples(&[(3 << 3) | 1, 0]), None, "odd payload");
        assert_eq!(packet_samples(&[(3 << 3) | 3, 3]), None);
        // code 2: the first frame's length fits
        assert_eq!(packet_samples(&[(31 << 3) | 2, 2, 9, 9, 9]), Some(1920));
        assert_eq!(packet_samples(&[(31 << 3) | 2, 9, 9]), None);
        assert_eq!(packet_samples(&[(31 << 3) | 2, 252, 1, 0]), None);
        // R2: a 1276-byte frame
        let mut big = vec![0xfc; 1277];
        assert_eq!(packet_samples(&big), None);
        big.pop();
        assert_eq!(packet_samples(&big), Some(960));
        // code 3 CBR: 3 frames of 2 bytes split evenly; 7 bytes do not
        let c3 = (31 << 3) | 3;
        assert_eq!(packet_samples(&[c3, 3, 1, 1, 2, 2, 3, 3]), Some(2880));
        assert_eq!(packet_samples(&[c3, 3, 1, 1, 2, 2, 3, 3, 4]), None);
        // padded (flag 0x40): 2 bytes of padding after the frames; padding past the end is not
        assert_eq!(packet_samples(&[c3, 0x42, 2, 1, 2, 9, 9]), Some(1920));
        assert_eq!(packet_samples(&[c3, 0x42, 9, 1, 2]), None);
        // 255 continues the padding length (254 + 1)
        let mut long = vec![c3, 0x41, 255, 1];
        long.extend(std::iter::repeat_n(0, 255));
        assert_eq!(packet_samples(&long), Some(960));
        long.pop();
        assert_eq!(packet_samples(&long), None);
        // VBR (0x80): lengths 1 and 2 then a last frame of 3; a length past the end is refused
        assert_eq!(
            packet_samples(&[c3, 0x83, 1, 2, 7, 8, 8, 9, 9, 9]),
            Some(2880)
        );
        assert_eq!(packet_samples(&[c3, 0x83, 1, 2, 7, 8]), None);
        assert_eq!(packet_samples(&[c3, 0x82, 200, 1, 2]), None);
        // VBR with padding: the padding is not frame data
        assert_eq!(packet_samples(&[c3, 0xc2, 1, 1, 7, 8, 0]), Some(1920));
        assert_eq!(packet_samples(&[c3, 0xc2, 3, 1, 7, 8]), None);
        // empty, no count byte, zero frames
        assert_eq!(packet_samples(&[]), None);
        assert_eq!(packet_samples(&[(16 << 3) | 3]), None);
        assert_eq!(packet_samples(&[(16 << 3) | 3, 0x40]), None);
    }

    #[test]
    fn every_toc_and_count_is_bounded() {
        for toc in 0..=255u8 {
            for c in 0..=255u8 {
                if let Some(n) = packet_samples(&[toc, c, 0, 0, 0]) {
                    assert!(n > 0 && n <= MAX_PACKET_FRAMES);
                }
            }
        }
    }
}
