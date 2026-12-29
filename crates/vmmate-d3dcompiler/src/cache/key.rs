//! Cache keys: K1 over a call's own inputs, K2 over K1 and the include files the backend opened.
//! Every field is length-prefixed and tagged, so no two different inputs hash the same byte
//! stream; an absent (NULL) string is distinct from an empty one.

use sha2::{Digest, Sha256};

pub type Key = [u8; 32];

/// What the call asks the backend for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Compile,
    Assemble,
}

/// Where `#include` files come from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IncludeMode {
    /// NULL: every `#include` fails.
    None,
    /// The app's ID3DInclude.
    App,
    /// D3D_COMPILE_STANDARD_FILE_INCLUDE.
    Standard,
}

/// A call's inputs (D3DCompile2's arguments, D3DAssemble's in the same shape).
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// SHA-256 of the backend DLL file.
    pub backend: &'a Key,
    /// D3D_COMPILER_VERSION of the module serving the call.
    pub version: u32,
    pub kind: Kind,
    pub name: Option<&'a [u8]>,
    pub source: &'a [u8],
    /// (name, definition) in the caller's order; a NULL definition is None.
    pub defines: &'a [(Vec<u8>, Option<Vec<u8>>)],
    pub include: IncludeMode,
    pub entry: Option<&'a [u8]>,
    pub target: Option<&'a [u8]>,
    pub flags1: u32,
    pub flags2: u32,
    pub secondary_flags: u32,
    pub secondary: Option<&'a [u8]>,
    /// The current directory, when the output may depend on it (D3DCOMPILE_DEBUG, STANDARD
    /// includes); None otherwise.
    pub cwd: Option<&'a [u8]>,
}

/// The parent_data an Open received.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Parent {
    Null,
    /// The main source's pointer.
    Main,
    /// The data pointer an earlier Open (its index) returned.
    Open(u32),
}

/// One ID3DInclude::Open the backend made and what it returned.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Open {
    /// D3D_INCLUDE_TYPE (0 local, 1 system).
    pub ty: u32,
    pub name: Vec<u8>,
    pub parent: Parent,
    pub len: u64,
    pub hash: Key,
}

/// One ID3DInclude call the backend made, in order: an Open, or the Close of the Open with that
/// index (the n-th Open of the sequence).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Event {
    Open(Open),
    Close(u32),
}

struct H(Sha256);

impl H {
    fn u32(&mut self, v: u32) {
        self.0.update(v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.update(v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.0.update(b);
    }
    fn opt(&mut self, b: Option<&[u8]>) {
        match b {
            Some(b) => {
                self.0.update([1]);
                self.bytes(b);
            }
            None => self.0.update([0]),
        }
    }
}

/// SHA-256 of `b`.
#[must_use]
pub fn sha256(b: &[u8]) -> Key {
    Sha256::digest(b).into()
}

/// K1: the direct key of a call.
#[must_use]
pub fn direct(r: &Request<'_>) -> Key {
    let mut h = H(Sha256::new());
    h.0.update(b"vmmate-d3dcompiler-cache-k1\0");
    h.0.update(r.backend);
    h.u32(r.version);
    h.u32(match r.kind {
        Kind::Compile => 1,
        Kind::Assemble => 2,
    });
    h.opt(r.name);
    h.bytes(r.source);
    h.u64(r.defines.len() as u64);
    for (n, v) in r.defines {
        h.bytes(n);
        h.opt(v.as_deref());
    }
    h.u32(match r.include {
        IncludeMode::None => 0,
        IncludeMode::App => 1,
        IncludeMode::Standard => 2,
    });
    h.opt(r.entry);
    h.opt(r.target);
    h.u32(r.flags1);
    h.u32(r.flags2);
    h.u32(r.secondary_flags);
    h.opt(r.secondary);
    h.opt(r.cwd);
    h.0.finalize().into()
}

/// K2: the result key of a call whose backend made `events`.
#[must_use]
pub fn result(k1: &Key, events: &[Event]) -> Key {
    let mut h = H(Sha256::new());
    h.0.update(b"vmmate-d3dcompiler-cache-k2\0");
    h.0.update(k1);
    h.u64(events.len() as u64);
    for e in events {
        let o = match e {
            Event::Close(i) => {
                h.u32(0xc105e);
                h.u32(*i);
                continue;
            }
            Event::Open(o) => o,
        };
        h.u32(o.ty);
        h.bytes(&o.name);
        match o.parent {
            Parent::Null => h.u32(0),
            Parent::Main => h.u32(1),
            Parent::Open(i) => {
                h.u32(2);
                h.u32(i);
            }
        }
        h.u64(o.len);
        h.0.update(o.hash);
    }
    h.0.finalize().into()
}

/// Lower-case hex.
#[must_use]
pub fn hex(b: &[u8]) -> String {
    use core::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base<'a>(backend: &'a Key, defines: &'a [(Vec<u8>, Option<Vec<u8>>)]) -> Request<'a> {
        Request {
            backend,
            version: 47,
            kind: Kind::Compile,
            name: Some(b"a.hlsl"),
            source: b"float4 main() : SV_Target { return 1; }",
            defines,
            include: IncludeMode::App,
            entry: Some(b"main"),
            target: Some(b"ps_5_0"),
            flags1: 0,
            flags2: 0,
            secondary_flags: 0,
            secondary: None,
            cwd: None,
        }
    }

    #[test]
    fn every_field_changes_k1() {
        let b = [7u8; 32];
        let b2 = [8u8; 32];
        let d = vec![(b"A".to_vec(), Some(b"1".to_vec()))];
        let d_null = vec![(b"A".to_vec(), None)];
        let d_empty = vec![(b"A".to_vec(), Some(Vec::new()))];
        let d_two = vec![(b"A".to_vec(), Some(b"1".to_vec())), (b"B".to_vec(), None)];
        let d_swap = vec![(b"B".to_vec(), None), (b"A".to_vec(), Some(b"1".to_vec()))];
        let r = base(&b, &d);
        let k = direct(&r);
        assert_eq!(k, direct(&base(&b, &d)), "deterministic");
        let variants: Vec<Request<'_>> = vec![
            Request { backend: &b2, ..r },
            Request { version: 43, ..r },
            Request {
                kind: Kind::Assemble,
                ..r
            },
            Request { name: None, ..r },
            Request {
                name: Some(b""),
                ..r
            },
            Request {
                name: Some(b"b.hlsl"),
                ..r
            },
            Request {
                source: b"float4 main() : SV_Target { return 2; }",
                ..r
            },
            Request {
                defines: &d_null,
                ..r
            },
            Request {
                defines: &d_empty,
                ..r
            },
            Request {
                defines: &d_two,
                ..r
            },
            Request {
                defines: &d_swap,
                ..r
            },
            Request { defines: &[], ..r },
            Request {
                include: IncludeMode::None,
                ..r
            },
            Request {
                include: IncludeMode::Standard,
                ..r
            },
            Request { entry: None, ..r },
            Request {
                entry: Some(b"main2"),
                ..r
            },
            Request {
                target: Some(b"ps_4_0"),
                ..r
            },
            Request { flags1: 1, ..r },
            Request { flags2: 1, ..r },
            Request {
                secondary_flags: 1,
                ..r
            },
            Request {
                secondary: Some(b""),
                ..r
            },
            Request {
                secondary: Some(b"x"),
                ..r
            },
            Request {
                cwd: Some(b"C:\\"),
                ..r
            },
        ];
        let mut seen = vec![k];
        for v in &variants {
            let kv = direct(v);
            assert!(!seen.contains(&kv), "{v:?}");
            seen.push(kv);
        }
    }

    #[test]
    fn length_prefixes_separate_fields() {
        let b = [0u8; 32];
        let r = base(&b, &[]);
        let a = Request {
            entry: Some(b"ab"),
            target: Some(b"c"),
            ..r
        };
        let c = Request {
            entry: Some(b"a"),
            target: Some(b"bc"),
            ..r
        };
        assert_ne!(direct(&a), direct(&c));
    }

    #[test]
    fn every_open_field_changes_k2() {
        let k1 = [1u8; 32];
        let o = Open {
            ty: 0,
            name: b"x.h".to_vec(),
            parent: Parent::Null,
            len: 3,
            hash: sha256(b"abc"),
        };
        let one = |o: Open| vec![Event::Open(o)];
        let k = result(&k1, &one(o.clone()));
        assert_ne!(k, result(&k1, &[]));
        assert_ne!(k, result(&[2u8; 32], &one(o.clone())));
        assert_ne!(k, result(&k1, &[Event::Open(o.clone()), Event::Close(0)]));
        let z = Open {
            name: b"z.h".to_vec(),
            ..o.clone()
        };
        assert_ne!(
            result(
                &k1,
                &[
                    Event::Open(o.clone()),
                    Event::Close(0),
                    Event::Open(z.clone())
                ]
            ),
            result(
                &k1,
                &[
                    Event::Open(o.clone()),
                    Event::Open(z.clone()),
                    Event::Close(0)
                ]
            ),
            "close order counts"
        );
        for v in [
            Open { ty: 1, ..o.clone() },
            Open {
                name: b"y.h".to_vec(),
                ..o.clone()
            },
            Open {
                parent: Parent::Main,
                ..o.clone()
            },
            Open {
                parent: Parent::Open(0),
                ..o.clone()
            },
            Open {
                len: 4,
                ..o.clone()
            },
            Open {
                hash: sha256(b"abd"),
                ..o.clone()
            },
        ] {
            assert_ne!(k, result(&k1, &one(v)));
        }
        assert_ne!(
            result(&k1, &[Event::Open(o.clone()), Event::Open(z.clone())]),
            result(&k1, &[Event::Open(z), Event::Open(o)]),
            "order counts"
        );
    }
}
