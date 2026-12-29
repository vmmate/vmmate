// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
//! MSZIP: one deflate stream per CFDATA block, after the "CK" signature, with Wine's history rule.
//!
//! Wine inflates every block into its 32 KiB output buffer from position 0, and a distance reaches back
//! into that buffer circularly, so a block sees the previous block's bytes (or older ones where the
//! previous block was shorter). Here the buffer is the first half of a 64 KiB area: `miniz_oxide`
//! inflates into the second half with the first half as its history (non-wrapping mode), which gives
//! the same bytes, and the block is then copied to the front. Wine returns its buffer's first `outlen`
//! bytes whatever the stream produced, and so does this.

use crate::lzx::Error;
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

const WSIZE: usize = 32768;

pub struct MsZip {
    buf: Box<[u8; 2 * WSIZE]>,
    state: Box<DecompressorOxide>,
}

impl Default for MsZip {
    fn default() -> Self {
        Self::new()
    }
}

impl MsZip {
    pub fn new() -> Self {
        MsZip {
            buf: Box::new([0; 2 * WSIZE]),
            state: Box::default(),
        }
    }

    /// A new folder: the history reads as zeros.
    pub fn reset(&mut self) {
        self.buf[..WSIZE].fill(0);
    }

    pub fn decode_frame(&mut self, input: &[u8], out: &mut [u8]) -> Result<(), Error> {
        if out.len() > WSIZE {
            return Err(Error::DataFormat);
        }
        let Some(stream) = input.strip_prefix(b"CK") else {
            return Err(Error::IllegalData);
        };
        self.state.init();
        let (status, _, produced) = decompress(
            &mut self.state,
            stream,
            &mut self.buf[..],
            WSIZE,
            inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        if status != TINFLStatus::Done {
            return Err(Error::IllegalData);
        }
        self.buf.copy_within(WSIZE..WSIZE + produced, 0);
        out.copy_from_slice(&self.buf[..out.len()]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored deflate block: final bit, type 0, LEN, NLEN, bytes.
    fn stored(data: &[u8]) -> Vec<u8> {
        let mut v = b"CK".to_vec();
        v.push(1);
        let n = data.len() as u16;
        v.extend_from_slice(&n.to_le_bytes());
        v.extend_from_slice(&(!n).to_le_bytes());
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn stored_block_and_signature() {
        let mut z = MsZip::new();
        let mut out = [0u8; 5];
        z.decode_frame(&stored(b"hello"), &mut out).unwrap();
        assert_eq!(&out, b"hello");
        assert_eq!(z.decode_frame(b"XX\x01", &mut out), Err(Error::IllegalData));
    }

    #[test]
    fn short_stream_returns_wines_buffer() {
        let mut z = MsZip::new();
        let mut out = [0u8; 5];
        z.decode_frame(&stored(b"abcde"), &mut out).unwrap();
        let mut out = [0u8; 5];
        z.decode_frame(&stored(b"xy"), &mut out).unwrap();
        assert_eq!(&out, b"xycde");
    }

    #[test]
    fn distance_reaches_previous_block() {
        // block 1: 32768 bytes stored; block 2: fixed Huffman, a match of length 3 at distance 32768
        let first: Vec<u8> = (0..WSIZE).map(|i| (i % 251) as u8).collect();
        let mut z = MsZip::new();
        let mut in1 = b"CK".to_vec();
        in1.push(0);
        in1.extend_from_slice(&(WSIZE as u16).to_le_bytes());
        in1.extend_from_slice(&(!(WSIZE as u16)).to_le_bytes());
        in1.extend_from_slice(&first);
        in1.push(1);
        in1.extend_from_slice(&0u16.to_le_bytes());
        in1.extend_from_slice(&0xffffu16.to_le_bytes());
        let mut out = vec![0u8; WSIZE];
        z.decode_frame(&in1, &mut out).unwrap();
        assert_eq!(out, first);
        // fixed block: BFINAL=1, BTYPE=01; length code 257 (len 3) = 0000001 (7 bits);
        // distance code 29 (base 24577, 13 extra bits) = 11101, extra 8191 -> distance 32768;
        // end of block 256 = 0000000
        let mut bits: Vec<u8> = vec![1, 1, 0];
        bits.extend([0, 0, 0, 0, 0, 0, 1]);
        bits.extend([1, 1, 1, 0, 1]);
        bits.extend((0..13).map(|i| ((8191u32 >> i) & 1) as u8));
        bits.extend([0, 0, 0, 0, 0, 0, 0]);
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (i, b) in bits.iter().enumerate() {
            bytes[i / 8] |= b << (i % 8);
        }
        let mut in2 = b"CK".to_vec();
        in2.extend_from_slice(&bytes);
        let mut out = [0u8; 3];
        z.decode_frame(&in2, &mut out).unwrap();
        assert_eq!(out, [first[0], first[1], first[2]]);
    }
}
