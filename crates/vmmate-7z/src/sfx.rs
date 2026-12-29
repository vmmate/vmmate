//! 7-Zip SFX support: locate the archive inside a PE stub and parse the
//! `;!@Install@!UTF-8! ... ;!@InstallEnd@!` configuration block.

use crate::header::{SIGNATURE, START_HEADER_SIZE, parse_start_header};
use crate::{Result, Source};

/// How far into a file we look for an embedded archive (SFX stubs are small).
pub const MAX_SFX_SCAN: u64 = 16 << 20;
const BEGIN: &[u8] = b";!@Install@!UTF-8!";
const END: &[u8] = b";!@InstallEnd@!";
const MAX_CONFIG: usize = 64 << 10;

/// Offset of the first valid 7z start header within the first [`MAX_SFX_SCAN`] bytes.
/// A candidate must have a valid start-header CRC and a next header inside the file.
pub fn find_archive(src: &dyn Source) -> Result<Option<u64>> {
    let len = src.len();
    let scan_end = len.min(MAX_SFX_SCAN);
    const CHUNK: usize = 1 << 20;
    let mut buf = vec![0u8; CHUNK + 32];
    let mut off = 0u64;
    while off < scan_end {
        let want = ((len - off) as usize).min(buf.len());
        let n = crate::read_full_at(src, &mut buf[..want], off)?;
        let window = &buf[..n];
        let mut i = 0usize;
        while i + SIGNATURE.len() <= window.len() && off + (i as u64) < scan_end {
            match memfind(&window[i..], &SIGNATURE[..2]) {
                None => break,
                Some(k) => i += k,
            }
            let at = off + i as u64;
            if window[i..].starts_with(&SIGNATURE) {
                let mut hdr = [0u8; 32];
                if crate::read_full_at(src, &mut hdr, at)? == 32
                    && let Some(sh) = parse_start_header(&hdr)
                {
                    let end = at
                        .checked_add(START_HEADER_SIZE)
                        .and_then(|v| v.checked_add(sh.next_offset))
                        .and_then(|v| v.checked_add(sh.next_size));
                    if end.is_some_and(|e| e <= len) {
                        return Ok(Some(at));
                    }
                }
            }
            i += 1;
        }
        if n < buf.len() {
            break;
        }
        off += CHUNK as u64;
    }
    Ok(None)
}

fn memfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Parsed SFX configuration (`Key="Value"` lines, in file order).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SfxConfig {
    pub entries: Vec<(String, String)>,
}

impl SfxConfig {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Find and parse the SFX config block in `prefix` (the bytes before the archive).
pub fn parse_config(prefix: &[u8]) -> Option<SfxConfig> {
    let start = prefix.windows(BEGIN.len()).rposition(|w| w == BEGIN)? + BEGIN.len();
    let rel_end = prefix[start..].windows(END.len()).position(|w| w == END)?;
    if rel_end > MAX_CONFIG {
        return None;
    }
    let text = String::from_utf8_lossy(&prefix[start..start + rel_end]);
    let mut cfg = SfxConfig::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(v);
        cfg.entries.push((k.trim().to_string(), unescape(v)));
    }
    Some(cfg)
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(o) => out.push(o),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_parses_quoted_values_and_escapes() {
        let mut blob = b"MZ junk ;!@Install@!UTF-8!\r\nTitle=\"Portable\"\r\nInstallPath=\"%%S\\\\PortableGit\"\r\nRunProgram=\"git-bash.exe --x\"\r\n;!@InstallEnd@!7z".to_vec();
        blob.extend_from_slice(&[0; 4]);
        let c = parse_config(&blob).unwrap();
        assert_eq!(c.get("Title"), Some("Portable"));
        assert_eq!(c.get("InstallPath"), Some("%%S\\PortableGit"));
        assert_eq!(c.get("RunProgram"), Some("git-bash.exe --x"));
        assert!(parse_config(b"no config here").is_none());
        assert!(parse_config(b";!@Install@!UTF-8! never ends").is_none());
    }
}
