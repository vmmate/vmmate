// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bcrypt/LICENSE)
//! A host replay of tests/engine/difffuzz/dfz_bcrypt.c's case interpreter on our exports: it reads a case's
//! bytes exactly as the probe does and records the same items (status, lengths, the FNV of every buffer), so
//! a diff-fuzz finding's "ours" side is reproduced and pinned by a crate test. A call our module declines to
//! Wine (None: Wine's copy is absent on the host) records "wine" and leaves the handle NULL, so only cases
//! whose differing call stays on our handles reproduce here.

#![allow(
    clippy::undocumented_unsafe_blocks,
    reason = "the replay passes the probe's own arguments"
)]

use super::*;

struct In<'a> {
    p: &'a [u8],
    i: usize,
}

impl In<'_> {
    fn u8(&mut self) -> u32 {
        let v = self.p.get(self.i).copied().unwrap_or(0);
        if self.i < self.p.len() {
            self.i += 1;
        }
        u32::from(v)
    }
    fn u16(&mut self) -> u32 {
        let a = self.u8();
        a | self.u8() << 8
    }
    fn u32(&mut self) -> u32 {
        let a = self.u16();
        a | self.u16() << 16
    }
    fn pick(&mut self, n: u32) -> u32 {
        if n == 0 { 0 } else { self.u8() % n }
    }
    fn more(&self) -> bool {
        self.i < self.p.len()
    }
    fn len(&mut self, want: u32, max: u32) -> u32 {
        let r = self.u8();
        let v = match r & 7 {
            0 => 0,
            1 => want,
            2 => want.saturating_sub(1),
            3 => want + 1,
            4 => 1,
            _ => {
                let lo = self.u8();
                lo | if r & 0x80 != 0 { self.u8() << 8 } else { 0 }
            }
        };
        v.min(max)
    }
    fn bytes(&mut self, d: &mut [u8]) {
        for x in d {
            *x = self.u8() as u8;
        }
    }
    fn head(&mut self, d: &mut [u8], n: usize, cap: usize) {
        self.bytes(&mut d[..n.min(cap)]);
        if n > cap {
            d[cap..n].fill(0x5a);
        }
    }
}

pub(super) fn fnv(p: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in p {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The probe's dfz_buf item.
pub(super) fn buf_item(name: &str, p: Option<&[u8]>) -> String {
    let Some(b) = p else {
        return format!("{name}=null");
    };
    let (mut rng, mut r, mut changed, mut i) = (String::new(), 0usize, 0usize, 0usize);
    while i < b.len() {
        if b[i] == 0xcd {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < b.len() && b[j] != 0xcd {
            j += 1;
            changed += 1;
        }
        if r < 6 {
            rng += &format!("{}{}-{}", if r > 0 { "," } else { "" }, i, j - 1);
        }
        r += 1;
        i = j + 1;
    }
    if r > 6 {
        rng += &format!(",+{}", r - 6);
    }
    format!(
        "{name}[{}] chg={changed}{{{rng}}} #{:016x}",
        b.len(),
        fnv(b)
    )
}

const NS: usize = 4;
const ALG: [&str; 16] = [
    "MD5",
    "SHA1",
    "SHA256",
    "SHA384",
    "SHA512",
    "AES",
    "AES",
    "AES",
    "RSA",
    "ECDSA_P256",
    "RC4",
    "3DES",
    "MD4",
    "ECDH_P256",
    "PBKDF2",
    "NoSuchAlg",
];
const PSEUDO: [usize; 12] = [
    0x21, 0x31, 0x41, 0x51, 0x61, 0x91, 0xa1, 0xb1, 0xc1, 0xd1, 0x1e1, 0x7,
];
const PROP: [&str; 15] = [
    "ObjectLength",
    "HashDigestLength",
    "BlockLength",
    "HashBlockLength",
    "ChainingMode",
    "KeyLength",
    "KeyLengths",
    "AuthTagLength",
    "AlgorithmName",
    "KeyObjectLength",
    "MessageBlockLength",
    "PaddingSchemes",
    "ProviderHandle",
    "KeyStrength",
    "NoSuchProp",
];
const MODE: [&str; 7] = [
    "ChainingModeECB",
    "ChainingModeCBC",
    "ChainingModeCFB",
    "ChainingModeGCM",
    "ChainingModeCCM",
    "ChainingModeN/A",
    "Bogus",
];
const BLOBT: [&str; 6] = [
    "KeyDataBlob",
    "OpaqueKeyBlob",
    "Rfc3565KeyWrapBlob",
    "RSAPUBLICBLOB",
    "ECCPUBLICBLOB",
    "NoSuchBlob",
];
const HMAC_FLAG: u32 = 8;

#[repr(C)]
struct AuthInfo {
    cb_size: u32,
    dw_info_version: u32,
    pb_nonce: *mut u8,
    cb_nonce: u32,
    pb_auth_data: *mut u8,
    cb_auth_data: u32,
    pb_tag: *mut u8,
    cb_tag: u32,
    pb_mac_context: *mut u8,
    cb_mac_context: u32,
    cb_aad: u32,
    cb_data: u64,
    dw_flags: u32,
}

/// The probe's state for one case.
pub(super) struct Replay {
    algs: [usize; NS],
    algfl: [u32; NS],
    hashes: [usize; NS],
    keys: [usize; NS],
    keyrand: [bool; NS],
    hobj: Vec<[u8; 1024]>,
    kobj: Vec<[u8; 1024]>,
    blob: [u8; 1024],
    bloblen: u32,
    a: [u8; 1024],
    b: [u8; 1024],
    c: [u8; 1024],
    hs: Vec<usize>,
    /// A provider only Wine opens gets a stand-in (zeroed memory with no magic of ours: every call on it
    /// declines, "wine"), so the handle picks after it follow the engine's arms.
    pub(super) wine_stand_ins: bool,
    pub(super) rec: Vec<String>,
}

fn st(r: Option<i32>) -> String {
    r.map_or_else(|| "wine".into(), |v| format!("{:x}", v as u32))
}

impl Replay {
    pub(super) fn new() -> Self {
        Self {
            algs: [0; NS],
            algfl: [0; NS],
            hashes: [0; NS],
            keys: [0; NS],
            keyrand: [false; NS],
            hobj: vec![[0; 1024]; NS],
            kobj: vec![[0; 1024]; NS],
            blob: [0; 1024],
            bloblen: 0,
            a: [0; 1024],
            b: [0; 1024],
            c: [0; 1024],
            hs: Vec::new(),
            wine_stand_ins: false,
            rec: Vec::new(),
        }
    }

    fn h(&mut self, v: usize) -> usize {
        if v == 0 {
            return 0;
        }
        if let Some(i) = self.hs.iter().position(|&x| x == v) {
            return i + 1;
        }
        self.hs.push(v);
        self.hs.len()
    }

    fn hclose(&mut self, v: usize) {
        for x in &mut self.hs {
            if v != 0 && *x == v {
                *x = usize::MAX;
            }
        }
    }

    fn rec(&mut self, s: String) {
        self.rec.push(s);
    }

    fn buf(&mut self, name: &str, live: bool, which: u8, n: usize) {
        let it = {
            let src: &[u8] = match which {
                0 => &self.a,
                1 => &self.blob,
                _ => unreachable!(),
            };
            buf_item(name, live.then(|| &src[..n]))
        };
        self.rec(it);
    }

    fn pick_h(&mut self, inp: &mut In<'_>, kind: u32) -> usize {
        let r = inp.u8();
        let s = ((r >> 3) as usize) % NS;
        if r < 200 {
            for i in 0..NS {
                let h = match kind {
                    0 => self.algs[(s + i) % NS],
                    1 => self.hashes[(s + i) % NS],
                    _ => self.keys[(s + i) % NS],
                };
                if h != 0 {
                    return h;
                }
            }
        }
        match r & 7 {
            0 => 0,
            1 => {
                if kind == 0 {
                    self.hashes[s]
                } else {
                    self.algs[s]
                }
            }
            2 => {
                if kind == 2 {
                    self.hashes[s]
                } else {
                    self.keys[s]
                }
            }
            3 => {
                if kind != 0 {
                    0
                } else {
                    PSEUDO[s % PSEUDO.len()]
                }
            }
            _ => match kind {
                0 => self.algs[s],
                1 => self.hashes[s],
                _ => self.keys[s],
            },
        }
    }

    fn hmac_alg(&self, h: usize) -> i32 {
        if h == 0 {
            return -1;
        }
        for i in 0..NS {
            if self.algs[i] == h {
                return i32::from(self.algfl[i] & HMAC_FLAG != 0);
            }
        }
        if h & 1 == 0 {
            return -1;
        }
        let v = h >> 4;
        i32::from((9..=13).contains(&v) || v == 18 || v == 19)
    }

    fn ensure(&mut self, inp: &mut In<'_>, kind: u32) {
        let live = (0..NS).any(|i| {
            if kind == 1 {
                self.hashes[i] != 0
            } else {
                self.keys[i] != 0
            }
        });
        if live || inp.u8() >= 220 {
            return;
        }
        if kind == 1 && self.algs[0] != 0 && self.hashes[0] == 0 {
            let mut sec = [0u8; 32];
            let mut n = 1 + inp.pick(32);
            inp.bytes(&mut sec[..n as usize]);
            if self.hmac_alg(self.algs[0]) != 1 {
                n = 0;
            }
            let mut h = 0usize;
            let r = unsafe {
                create_hash(
                    self.algs[0],
                    &mut h,
                    ptr::null_mut(),
                    0,
                    if n > 0 {
                        sec.as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    },
                    n,
                    0,
                )
            };
            if r != Some(0) {
                h = 0;
            }
            self.hashes[0] = h;
            let id = self.h(h);
            self.rec(format!("ensure hash {n} = {} h{id}", st(r)));
        } else if kind == 2 && self.algs[1] != 0 && self.keys[0] == 0 {
            let mut sec = [0u8; 32];
            let n = 16 + 8 * inp.pick(3);
            inp.bytes(&mut sec[..n as usize]);
            let mut k = 0usize;
            let r = unsafe {
                generate_symmetric_key(
                    self.algs[1],
                    &mut k,
                    ptr::null_mut(),
                    0,
                    sec.as_mut_ptr(),
                    n,
                    0,
                )
            };
            if r != Some(0) {
                k = 0;
            }
            self.keys[0] = k;
            self.keyrand[0] = false;
            let id = self.h(k);
            self.rec(format!("ensure key {n} = {} h{id}", st(r)));
        }
    }

    fn maybe(inp: &mut In<'_>) -> bool {
        inp.u8() & 15 != 0
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one arm per probe op, as dfz_bcrypt.c"
    )]
    pub(super) fn run(&mut self, data: &[u8]) {
        let mut inp = In { p: data, i: 0 };
        let inp = &mut inp;
        {
            let hn = ["MD5", "SHA1", "SHA256", "SHA384", "SHA512"];
            let hi = inp.pick(5) as usize;
            let hm = inp.u8() & 1;
            let mi = inp.pick(4) as usize;
            let name = w(hn[hi]);
            let mut h = 0usize;
            let fl = if hm != 0 { HMAC_FLAG } else { 0 };
            let r = unsafe { open_algorithm_provider(&mut h, name.as_ptr(), ptr::null(), fl) };
            if r == Some(0) {
                self.algs[0] = h;
                self.algfl[0] = fl;
            }
            let id = self.h(self.algs[0]);
            self.rec(format!("pre {} {hm} = {} h{id}", hn[hi], st(r)));
            let name = w("AES");
            let mut h = 0usize;
            let mut r = unsafe { open_algorithm_provider(&mut h, name.as_ptr(), ptr::null(), 0) };
            if r == Some(0) {
                self.algs[1] = h;
                let mut m = w(MODE[mi]);
                let n = (m.len() * 2) as u32;
                let p = w("ChainingMode");
                r = unsafe { set_property(h, p.as_ptr(), m.as_mut_ptr().cast(), n, 0) };
            }
            let id = self.h(self.algs[1]);
            self.rec(format!("pre AES {} = {} h{id}", MODE[mi], st(r)));
        }
        let mut ops = 0;
        while inp.more() && ops < 40 {
            ops += 1;
            let op = inp.u8() % 22;
            let s = (inp.u8() as usize) % NS;
            match op {
                0 | 1 => {
                    let ai = inp.pick(16) as usize;
                    let fl = inp.u8();
                    let mut flags = match fl & 3 {
                        1 => HMAC_FLAG,
                        2 => 0x20,
                        _ => 0,
                    };
                    if fl == 0xff {
                        flags = inp.u32();
                    }
                    if self.algs[s] != 0 {
                        continue;
                    }
                    let name = w(ALG[ai]);
                    let mut h = 0usize;
                    let mut r = unsafe {
                        open_algorithm_provider(&mut h, name.as_ptr(), ptr::null(), flags)
                    };
                    if r.is_none() && self.wine_stand_ins && ALG[ai] != "NoSuchAlg" {
                        h = Box::leak(Box::new([0u64; 16])).as_ptr() as usize;
                        r = Some(0);
                    }
                    if r == Some(0) {
                        self.algs[s] = h;
                        self.algfl[s] = flags;
                    }
                    let id = self.h(self.algs[s]);
                    self.rec(format!("open {s} {} {flags:x} = {} h{id}", ALG[ai], st(r)));
                    if r == Some(0) && (6..=7).contains(&ai) {
                        let mstr = MODE[if ai == 6 { 1 } else { 3 }];
                        let mut m = w(mstr);
                        let p = w("ChainingMode");
                        let r = unsafe {
                            set_property(
                                h,
                                p.as_ptr(),
                                m.as_mut_ptr().cast(),
                                (m.len() * 2) as u32,
                                0,
                            )
                        };
                        self.rec(format!("mode {mstr} = {}", st(r)));
                    }
                }
                2 => {
                    let k = inp.pick(3);
                    let h = self.pick_h(inp, k);
                    let pi = inp.pick(15) as usize;
                    let n = inp.len(4, 1024);
                    let live = Self::maybe(inp);
                    self.a.fill(0xcd);
                    let mut got = 0xcccc_ccccu32;
                    let p = w(PROP[pi]);
                    let r = unsafe {
                        get_property(
                            h,
                            p.as_ptr(),
                            if live {
                                self.a.as_mut_ptr()
                            } else {
                                ptr::null_mut()
                            },
                            n,
                            &mut got,
                            0,
                        )
                    };
                    let id = self.h(h);
                    self.rec(format!(
                        "getprop h{id} {} {n} = {} got={got:x}",
                        PROP[pi],
                        st(r)
                    ));
                    if pi != 12 {
                        self.buf("prop", live, 0, n as usize);
                    }
                }
                3 => {
                    let k = if inp.pick(3) == 2 { 2 } else { 0 };
                    let h = self.pick_h(inp, k);
                    let pi = inp.pick(8) as usize;
                    if pi < 7 {
                        let m = w(MODE[pi]);
                        let mut n = (m.len() * 2) as u32;
                        if inp.u8() < 32 {
                            n = inp.len(n, 64);
                        }
                        self.a.fill(0);
                        for (i, c) in m.iter().enumerate() {
                            self.a[2 * i..2 * i + 2].copy_from_slice(&c.to_le_bytes());
                        }
                        let p = w("ChainingMode");
                        let r = unsafe { set_property(h, p.as_ptr(), self.a.as_mut_ptr(), n, 0) };
                        let id = self.h(h);
                        self.rec(format!("setprop h{id} {} {n} = {}", MODE[pi], st(r)));
                    } else {
                        let mut v = inp.pick(4) * 4 + 12;
                        let p = w("AuthTagLength");
                        let r = unsafe { set_property(h, p.as_ptr(), (&raw mut v).cast(), 4, 0) };
                        let id = self.h(h);
                        self.rec(format!("settag h{id} {v} = {}", st(r)));
                    }
                }
                4 | 5 => {
                    let alg = self.pick_h(inp, 0);
                    let mut on = inp.len(0, 1024);
                    let sn = inp.len(16, 1024);
                    let fl = inp.u8();
                    let obj = inp.u8() & 3 == 3;
                    let flags = match fl & 7 {
                        1 => 0x20,
                        2 => inp.u32(),
                        _ => 0,
                    };
                    if self.hashes[s] != 0 {
                        continue;
                    }
                    let mut b = self.b;
                    inp.head(&mut b, sn as usize, 64);
                    self.b = b;
                    if !obj {
                        on = 0;
                    }
                    let objp = if obj {
                        self.hobj[s].as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    };
                    let nosec = fl & 8 != 0;
                    let mut h = 0usize;
                    let r = unsafe {
                        create_hash(
                            alg,
                            &mut h,
                            objp,
                            on,
                            if nosec {
                                ptr::null_mut()
                            } else {
                                self.b.as_mut_ptr()
                            },
                            if nosec { 0 } else { sn },
                            flags,
                        )
                    };
                    if r != Some(0) {
                        h = 0;
                    }
                    let id = self.h(alg);
                    if !nosec && self.hmac_alg(alg) == 0 {
                        if h != 0 {
                            unsafe { destroy_hash(h) };
                        }
                        self.rec(format!(
                            "nohmac hash {s} alg h{id} obj {on} sec {sn} fl {flags:x} = {}",
                            st(r)
                        ));
                        continue;
                    }
                    self.hashes[s] = h;
                    let hid = self.h(h);
                    self.rec(format!(
                        "hash {s} alg h{id} obj {on} sec {sn} fl {flags:x} = {} h{hid}",
                        st(r)
                    ));
                }
                6 | 7 => {
                    self.ensure(inp, 1);
                    let h = self.pick_h(inp, 1);
                    let n = inp.len(64, 1024);
                    let mut a = self.a;
                    inp.head(&mut a, n as usize, 48);
                    self.a = a;
                    let live = inp.u8() & 15 != 0;
                    let r = unsafe {
                        hash_data(
                            h,
                            if live {
                                self.a.as_mut_ptr()
                            } else {
                                ptr::null_mut()
                            },
                            n,
                            0,
                        )
                    };
                    let id = self.h(h);
                    self.rec(format!("data h{id} {n} = {}", st(r)));
                }
                8 => {
                    self.ensure(inp, 1);
                    let h = self.pick_h(inp, 1);
                    let n = inp.len(32, 128);
                    let live = Self::maybe(inp);
                    self.a.fill(0xcd);
                    let r = unsafe {
                        finish_hash(
                            h,
                            if live {
                                self.a.as_mut_ptr()
                            } else {
                                ptr::null_mut()
                            },
                            n,
                            0,
                        )
                    };
                    let id = self.h(h);
                    self.rec(format!("finish h{id} {n} = {}", st(r)));
                    self.buf("digest", live, 0, n as usize);
                }
                9 => {
                    let h = self.pick_h(inp, 1);
                    let d = (s + 1) % NS;
                    let mut on = inp.len(0, 1024);
                    let obj = inp.u8() & 1 != 0;
                    if self.hashes[d] != 0 || self.hashes[s] == 0 {
                        continue;
                    }
                    if !obj {
                        on = 0;
                    }
                    let objp = if obj {
                        self.hobj[d].as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    };
                    let mut c = 0usize;
                    let r = unsafe { duplicate_hash(h, &mut c, objp, on, 0) };
                    if r != Some(0) {
                        c = 0;
                    }
                    self.hashes[d] = c;
                    let (id, cid) = (self.h(h), self.h(c));
                    self.rec(format!("duphash h{id} obj {on} = {} h{cid}", st(r)));
                }
                10 => {
                    if self.hashes[s] == 0 {
                        continue;
                    }
                    let h = self.hashes[s];
                    let r = unsafe { destroy_hash(h) };
                    let id = self.h(h);
                    self.rec(format!("destroyhash h{id} = {}", st(r)));
                    self.hclose(h);
                    self.hashes[s] = 0;
                }
                11 => {
                    let alg = self.pick_h(inp, 0);
                    let sn = inp.len(16, 128);
                    let n = inp.len(64, 1024);
                    let on = inp.len(32, 128);
                    let mut b = self.b;
                    inp.head(&mut b, n as usize, 48);
                    self.b = b;
                    let mut c = self.c;
                    inp.head(&mut c, sn as usize, 32);
                    self.c = c;
                    self.a.fill(0xcd);
                    let sec = inp.u8() & 1 != 0;
                    let r = unsafe {
                        hash(
                            alg,
                            if sec {
                                self.c.as_mut_ptr()
                            } else {
                                ptr::null_mut()
                            },
                            sn,
                            self.b.as_mut_ptr(),
                            n,
                            self.a.as_mut_ptr(),
                            on,
                        )
                    };
                    let id = self.h(alg);
                    let nh = if sec && self.hmac_alg(alg) == 0 {
                        "nohmac "
                    } else {
                        ""
                    };
                    self.rec(format!(
                        "{nh}bhash h{id} sec {sn} in {n} out {on} = {}",
                        st(r)
                    ));
                    self.buf("digest", true, 0, on as usize);
                }
                12 => {
                    let alg = self.pick_h(inp, 0);
                    let pn = inp.len(8, 64);
                    let sn = inp.len(16, 64);
                    let dn = inp.len(32, 200);
                    let it = u64::from(inp.pick(4));
                    let mut b = self.b;
                    inp.bytes(&mut b[..pn as usize]);
                    self.b = b;
                    let mut c = self.c;
                    inp.bytes(&mut c[..sn as usize]);
                    self.c = c;
                    self.a.fill(0xcd);
                    let salt = inp.u8() & 7 != 0;
                    let r = unsafe {
                        derive_key_pbkdf2(
                            alg,
                            self.b.as_mut_ptr(),
                            pn,
                            if salt {
                                self.c.as_mut_ptr()
                            } else {
                                ptr::null_mut()
                            },
                            sn,
                            it,
                            self.a.as_mut_ptr(),
                            dn,
                            0,
                        )
                    };
                    let id = self.h(alg);
                    self.rec(format!(
                        "pbkdf2 h{id} pwd {pn} salt {sn} it {it} dk {dn} = {}",
                        st(r)
                    ));
                    self.buf("dk", true, 0, dn as usize);
                }
                13 => {
                    let h = self.pick_h(inp, 1);
                    let alg = if inp.u8() & 1 != 0 {
                        self.pick_h(inp, 0)
                    } else {
                        0
                    };
                    let n = inp.len(32, 200);
                    self.a.fill(0xcd);
                    let r = unsafe { derive_key_capi(h, alg, self.a.as_mut_ptr(), n, 0) };
                    let (id, aid) = (self.h(h), self.h(alg));
                    self.rec(format!("capi h{id} h{aid} {n} = {}", st(r)));
                    self.buf("key", true, 0, n as usize);
                }
                14 => {
                    let alg = self.pick_h(inp, 0);
                    let sn = if inp.u8() < 200 {
                        16 + 8 * inp.pick(3)
                    } else {
                        inp.len(16, 64)
                    };
                    let mut on = inp.len(0, 1024);
                    let obj = inp.u8() & 3 == 3;
                    if self.keys[s] != 0 {
                        continue;
                    }
                    let mut b = self.b;
                    inp.bytes(&mut b[..sn as usize]);
                    self.b = b;
                    if !obj {
                        on = 0;
                    }
                    let objp = if obj {
                        self.kobj[s].as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    };
                    let mut k = 0usize;
                    let r = unsafe {
                        generate_symmetric_key(alg, &mut k, objp, on, self.b.as_mut_ptr(), sn, 0)
                    };
                    if r != Some(0) {
                        k = 0;
                    }
                    self.keys[s] = k;
                    self.keyrand[s] = false;
                    let (id, kid) = (self.h(alg), self.h(k));
                    self.rec(format!(
                        "symkey {s} alg h{id} sec {sn} obj {on} = {} h{kid}",
                        st(r)
                    ));
                }
                15 | 16 => {
                    let p3 = inp.pick(3);
                    let n = inp.len(16 * (1 + p3), 256);
                    let ivn = inp.len(16, 32);
                    let on = inp.len(n + 16, 1024);
                    let m = inp.u8();
                    let flags = match m & 3 {
                        1 => 1,
                        2 => inp.u32() & 0xff,
                        _ => 0,
                    };
                    let mut nonce = [0u8; 16];
                    let mut tag = [0u8; 32];
                    let mut aad = [0u8; 16];
                    let mut iv = [0u8; 32];
                    let ivlive = m & 4 == 0;
                    let outlive = m & 8 == 0;
                    let auth = m & 0x30 == 0x10 || m & 0x30 == 0x20;
                    self.ensure(inp, 2);
                    let k = self.pick_h(inp, 2);
                    let rnd = (0..NS).any(|i| self.keys[i] == k && self.keyrand[i]);
                    let mut b = self.b;
                    inp.head(&mut b, n as usize, 64);
                    self.b = b;
                    inp.bytes(&mut iv[..ivn as usize]);
                    let mut ai = AuthInfo {
                        cb_size: size_of::<AuthInfo>() as u32,
                        dw_info_version: 1,
                        pb_nonce: ptr::null_mut(),
                        cb_nonce: 0,
                        pb_auth_data: ptr::null_mut(),
                        cb_auth_data: 0,
                        pb_tag: ptr::null_mut(),
                        cb_tag: 0,
                        pb_mac_context: ptr::null_mut(),
                        cb_mac_context: 0,
                        cb_aad: 0,
                        cb_data: 0,
                        dw_flags: 0,
                    };
                    if auth {
                        inp.head(&mut nonce, 16, 12);
                        inp.bytes(&mut aad);
                        ai.pb_nonce = nonce.as_mut_ptr();
                        ai.cb_nonce = if m & 0x40 != 0 { 12 } else { inp.len(12, 16) };
                        if m & 0x80 != 0 {
                            ai.pb_auth_data = aad.as_mut_ptr();
                            ai.cb_auth_data = 16;
                        }
                        ai.pb_tag = tag.as_mut_ptr();
                        ai.cb_tag = inp.len(16, 32);
                        tag.fill(0xcd);
                        if op == 16 {
                            inp.bytes(&mut tag[..16]);
                        }
                        if m & 0x30 == 0x20 {
                            ai.dw_info_version = inp.u8();
                        }
                    }
                    self.a.fill(0xcd);
                    let mut got = 0xcccc_ccccu32;
                    let aip: *mut c_void = if auth {
                        (&raw mut ai).cast()
                    } else {
                        ptr::null_mut()
                    };
                    let ivp = if ivlive {
                        iv.as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    };
                    let outp = if outlive {
                        self.a.as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    };
                    let f = if op == 15 { encrypt } else { decrypt };
                    let r = unsafe {
                        f(
                            k,
                            self.b.as_mut_ptr(),
                            n,
                            aip,
                            ivp,
                            if ivlive { ivn } else { 0 },
                            outp,
                            if outlive { on } else { 0 },
                            &mut got,
                            flags,
                        )
                    };
                    let mut mc = "-";
                    if k != 0 {
                        let mut mode = [0u16; 40];
                        let mut ml = 0u32;
                        let p = w("ChainingMode");
                        if unsafe {
                            get_property(k, p.as_ptr(), mode.as_mut_ptr().cast(), 78, &mut ml, 0)
                        } == Some(0)
                        {
                            let z = mode.iter().position(|&c| c == 0).unwrap_or(40);
                            mc = match String::from_utf16_lossy(&mode[..z]).as_str() {
                                "ChainingModeECB" => "ECB",
                                "ChainingModeCBC" => "CBC",
                                "ChainingModeCFB" => "CFB",
                                "ChainingModeGCM" => "GCM",
                                "ChainingModeCCM" => "CCM",
                                _ => "other",
                            };
                        }
                    }
                    let id = self.h(k);
                    self.rec(format!(
                        "{} h{id} m{mc} in {n} iv{} {} out{} {} fl {flags:x} auth {} v{} n{} t{} = {} got={got:x}",
                        if op == 15 { "enc" } else { "dec" },
                        if ivlive { "" } else { "-null" },
                        if ivlive { ivn } else { 0 },
                        if outlive { "" } else { "-null" },
                        if outlive { on } else { 0 },
                        i32::from(auth),
                        if auth { ai.dw_info_version } else { 0 },
                        if auth { ai.cb_nonce } else { 0 },
                        if auth { ai.cb_tag } else { 0 },
                        st(r)
                    ));
                    if rnd {
                        continue;
                    }
                    self.buf("out", outlive, 0, if outlive { on as usize } else { 0 });
                    self.rec(buf_item("iv", ivlive.then(|| &iv[..ivn as usize])));
                    if auth {
                        self.rec(buf_item("tag", Some(&tag)));
                    }
                }
                17 => {
                    let bi = inp.pick(6) as usize;
                    let on = inp.len(44, 1024);
                    let outlive = inp.u8() & 3 != 0;
                    self.ensure(inp, 2);
                    let k = self.pick_h(inp, 2);
                    let rnd = (0..NS).any(|i| self.keys[i] == k && self.keyrand[i]);
                    self.blob.fill(0xcd);
                    let mut got = 0xcccc_ccccu32;
                    let t = w(BLOBT[bi]);
                    let r = unsafe {
                        export_key(
                            k,
                            0,
                            t.as_ptr(),
                            if outlive {
                                self.blob.as_mut_ptr()
                            } else {
                                ptr::null_mut()
                            },
                            if outlive { on } else { 0 },
                            &mut got,
                            0,
                        )
                    };
                    let id = self.h(k);
                    self.rec(format!(
                        "export h{id} {} {} = {} got={got:x}",
                        BLOBT[bi],
                        if outlive { on } else { 0 },
                        st(r)
                    ));
                    if !rnd && bi != 1 {
                        self.buf("blob", outlive, 1, if outlive { on as usize } else { 0 });
                    }
                    self.bloblen = if r == Some(0) && outlive && got <= 1024 {
                        got
                    } else {
                        0
                    };
                }
                18 => {
                    let alg = self.pick_h(inp, 0);
                    let bi = inp.pick(3) as usize;
                    let mut n = self.bloblen;
                    let mut on = inp.len(0, 1024);
                    let m = inp.u8();
                    let obj = m & 1 != 0;
                    if self.keys[s] != 0 {
                        continue;
                    }
                    if n == 0 || m & 6 == 6 {
                        n = inp.len(44, 128);
                        let mut bl = self.blob;
                        inp.bytes(&mut bl[..n as usize]);
                        self.blob = bl;
                    } else if m & 6 == 4 {
                        let at = (inp.u8() % n) as usize;
                        self.blob[at] ^= (inp.u8() | 1) as u8;
                    } else if m & 6 == 2 {
                        n = inp.len(n, if n + 8 < 1024 { n + 8 } else { 1024 });
                    }
                    if !obj {
                        on = 0;
                    }
                    let objp = if obj {
                        self.kobj[s].as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    };
                    let t = w(BLOBT[bi]);
                    let mut k = 0usize;
                    let r = unsafe {
                        import_key(
                            alg,
                            0,
                            t.as_ptr(),
                            &mut k,
                            objp,
                            on,
                            self.blob.as_mut_ptr(),
                            n,
                            0,
                        )
                    };
                    if r != Some(0) {
                        k = 0;
                    }
                    self.keys[s] = k;
                    self.keyrand[s] = false;
                    let (id, kid) = (self.h(alg), self.h(k));
                    self.rec(format!(
                        "import {s} alg h{id} {} in {n} obj {on} = {} h{kid}",
                        BLOBT[bi],
                        st(r)
                    ));
                }
                19 => {
                    if self.keys[s] == 0 {
                        continue;
                    }
                    if inp.u8() & 1 != 0 {
                        let d = (s + 1) % NS;
                        let mut on = inp.len(0, 1024);
                        let obj = inp.u8() & 1 != 0;
                        if self.keys[d] != 0 {
                            continue;
                        }
                        if !obj {
                            on = 0;
                        }
                        let objp = if obj {
                            self.kobj[d].as_mut_ptr()
                        } else {
                            ptr::null_mut()
                        };
                        let mut c = 0usize;
                        let r = unsafe { duplicate_key(self.keys[s], &mut c, objp, on, 0) };
                        if r != Some(0) {
                            c = 0;
                        }
                        self.keys[d] = c;
                        self.keyrand[d] = self.keyrand[s];
                        let (id, cid) = (self.h(self.keys[s]), self.h(c));
                        self.rec(format!("dupkey h{id} obj {on} = {} h{cid}", st(r)));
                    } else {
                        let k = self.keys[s];
                        let r = unsafe { destroy_key(k) };
                        let id = self.h(k);
                        self.rec(format!("destroykey h{id} = {}", st(r)));
                        self.hclose(k);
                        self.keys[s] = 0;
                    }
                }
                20 => {
                    let alg = self.pick_h(inp, 0);
                    const BITS: [u32; 8] = [512, 1024, 512, 256, 384, 0, 1000, 521];
                    let bits = BITS[inp.pick(8) as usize];
                    if self.keys[s] != 0 {
                        continue;
                    }
                    let mut name = [0u16; 32];
                    let mut got = 0u32;
                    let p = w("AlgorithmName");
                    let r = unsafe {
                        get_property(alg, p.as_ptr(), name.as_mut_ptr().cast(), 62, &mut got, 0)
                    };
                    let z = name.iter().position(|&c| c == 0).unwrap_or(32);
                    let nm = String::from_utf16_lossy(&name[..z]);
                    if r != Some(0)
                        || !(nm.starts_with("RSA") || nm.starts_with("EC") || nm.starts_with("DSA"))
                    {
                        self.rec(format!(
                            "genpair skipped (getprop {} name {nm:?} alg {alg:#x} bits {bits})",
                            st(r)
                        ));
                        continue;
                    }
                    let mut k = 0usize;
                    let r = unsafe { generate_key_pair(alg, &mut k, bits, 0) };
                    let id = self.h(alg);
                    self.rec(format!("genpair {s} alg h{id} {bits} = {}", st(r)));
                    if r == Some(0) {
                        self.keys[s] = k;
                        self.keyrand[s] = true;
                        if inp.u8() & 3 != 0 {
                            let r = unsafe { finalize_key_pair(k, 0) };
                            self.rec(format!("finalize = {}", st(r)));
                        }
                    }
                }
                _ => {
                    let live = (0..NS).any(|i| self.hashes[i] != 0 || self.keys[i] != 0);
                    if self.algs[s] == 0 || live {
                        continue;
                    }
                    let a = self.algs[s];
                    let r = unsafe { close_algorithm_provider(a, 0) };
                    let id = self.h(a);
                    self.rec(format!("close h{id} = {}", st(r)));
                    self.hclose(a);
                    self.algs[s] = 0;
                }
            }
        }
        for i in 0..NS {
            if self.hashes[i] != 0 {
                let r = unsafe { destroy_hash(self.hashes[i]) };
                self.rec(format!("end destroyhash {}", st(r)));
            }
            if self.keys[i] != 0 {
                let r = unsafe { destroy_key(self.keys[i]) };
                self.rec(format!("end destroykey {}", st(r)));
            }
        }
        for i in 0..NS {
            if self.algs[i] != 0 {
                let r = unsafe { close_algorithm_provider(self.algs[i], 0) };
                self.rec(format!("end close {}", st(r)));
            }
        }
    }
}

fn w(s: &str) -> Vec<u16> {
    wide_z(s)
}

pub(super) fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn regress_case(n: u32) -> String {
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/engine/difffuzz/regress/bcrypt.cases"
    );
    let f = std::fs::read_to_string(p).unwrap();
    let pre = format!("{n} ");
    f.lines()
        .find_map(|l| l.strip_prefix(&pre))
        .unwrap()
        .to_owned()
}

/// BC3 (2026-11-14): ours' side of the diff-fuzz findings of BC2r2's seed 1-3 run, replayed from the regress
/// set (entries 71-77): what ours answers in each class, item for item as the probe records it.
#[test]
fn bc3b_regress_cases_on_ours() {
    let want: [(u32, &[&str]); 7] = [
        // seed 1 case 4766: CAPI spends the HMAC hash, the data and finish after it are refused, nothing written
        (
            71,
            &[
                "capi h3 h0 32 = 0",
                "data h3 64 = c0000008",
                "finish h3 32 = c0000008",
                "digest[32] chg=0{} #6e29aa47607d8f45",
            ],
        ),
        // seed 1 case 5198: a secret on a plain provider is refused; CAPI spends the hash
        (
            72,
            &[
                "nohmac hash 2 alg h1 obj 0 sec 15 fl 0 = c000000d",
                "data h3 1 = c0000008",
                "capi h3 h0 32 = c0000008",
                "key[32] chg=0{} #6e29aa47607d8f45",
            ],
        ),
        // seed 1 case 11062: AES-192-GCM, empty nonce
        (
            73,
            &[
                "dec h3 mGCM in 0 iv-null 0 out 16 fl 0 auth 1 v1 n0 t16 = c000000d got=0",
                "out[16] chg=0{} #ad40fa0e258b81f5",
            ],
        ),
        // seed 2 case 8071, seed 3 case 13238: data after a finish, CAPI from a fresh state
        (
            74,
            &[
                "finish h3 32 = 0",
                "data h3 1 = 0",
                "capi h3 h0 1 = 0",
                "key[1] chg=1{0-0} #af648e4c86031b02",
            ],
        ),
        // seed 2 case 12317: SHA-256 of the 65 bytes hashed after the finish
        (
            75,
            &[
                "data h3 65 = 0",
                "finish h3 32 = 0",
                "digest[32] chg=32{0-31} #ee7e3595f351e228",
            ],
        ),
        (
            76,
            &[
                "data h3 1024 = 0",
                "capi h3 h0 31 = 0",
                "key[31] chg=31{0-30} #cd422975be690e22",
            ],
        ),
        // seed 1 case 17746 (crash-both): the 3DES handle is Wine's, ours declines the NULL-buffer query
        (
            77,
            &[
                "open 2 3DES 0 = 0 h4",
                "getprop h4 ChainingMode 1024 = wine got=cccccccc",
            ],
        ),
    ];
    for (n, items) in want {
        let mut r = Replay::new();
        r.wine_stand_ins = true;
        r.run(&unhex(&regress_case(n)));
        let mut at = 0;
        for it in items {
            at = r.rec[at..]
                .iter()
                .position(|x| x == it)
                .map(|i| at + i + 1)
                .unwrap_or_else(|| {
                    panic!("regress {n}: {it:?} not after item {at} in {:#?}", r.rec)
                });
        }
    }
    // an unwritten 32-byte buffer (the probe's 0xCD fill), as entries 71 and 72 record it
    assert_eq!(fnv(&[0xcd; 32]), 0x6e29_aa47_607d_8f45);
}

/// dfz.h's dfz_gen with dfz_bcrypt.c's DFZ_CASE_LEN (192): the bytes of case `idx` of `seed`.
pub(super) fn case_bytes(seed: u64, idx: u64) -> Vec<u8> {
    const LEN: u64 = 192;
    let mut s =
        seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (idx + 1).wrapping_mul(0xd1b5_4a32_d192_ed03);
    let mut mix = || {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let n = LEN / 2 + mix() % (LEN / 2 + 1);
    (0..n).map(|_| mix() as u8).collect()
}

#[test]
#[ignore = "a tool: DFZ_SCAN=<file> DFZ_SEEDS=1,2,3 DFZ_CASES=40000 writes every case's host trace"]
fn dfz_scan() {
    use std::io::Write;
    let path = std::env::var("DFZ_SCAN").unwrap();
    let seeds = std::env::var("DFZ_SEEDS").unwrap_or_else(|_| "1".into());
    let cases: u64 = std::env::var("DFZ_CASES").map_or(40000, |v| v.parse().unwrap());
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    for seed in seeds.split(',').map(|s| s.parse::<u64>().unwrap()) {
        for idx in 0..cases {
            let mut r = Replay::new();
            r.wine_stand_ins = true;
            r.run(&case_bytes(seed, idx));
            writeln!(f, "{seed}\t{idx}\t{}", r.rec.join(";")).unwrap();
        }
    }
}

#[test]
#[ignore = "a tool: cargo test --release -p vmmate-bcrypt hash_speed -- --ignored --nocapture"]
fn hash_speed() {
    let big = vec![0x5au8; 1 << 20];
    let mut d = [0u8; 64];
    for (name, alg, ol) in [
        ("sha256", 0x41usize, 32u32),
        ("sha1", 0x31, 20),
        ("sha512", 0x61, 64),
    ] {
        for dit in [true, false] {
            let t = std::time::Instant::now();
            let mut n = 0u32;
            while t.elapsed().as_secs_f64() < 0.5 {
                if dit {
                    unsafe {
                        hash(
                            alg,
                            ptr::null_mut(),
                            0,
                            big.as_ptr().cast_mut(),
                            1 << 20,
                            d.as_mut_ptr(),
                            ol,
                        )
                    };
                } else {
                    let a = match name {
                        "sha256" => hash::Alg::Sha256,
                        "sha1" => hash::Alg::Sha1,
                        _ => hash::Alg::Sha512,
                    };
                    let mut h = Hasher::new(a);
                    h.update(&big);
                    h.finish_into(&mut d);
                }
                n += 1;
            }
            println!(
                "{name} 1MB dit={dit}: {:.1} MB/s",
                f64::from(n) / t.elapsed().as_secs_f64()
            );
        }
    }
}

/// Per-call cost of the small one-shot rows of bcryptprobe's bench: BCryptHash of 64 bytes through our
/// entry point (SHA-256 and HMAC-SHA256 pseudo-handles) against the bare hasher, in ns per call.
#[test]
#[ignore = "a tool: cargo test --release -p vmmate-bcrypt small_call_speed -- --ignored --nocapture"]
fn small_call_speed() {
    let data = [0x5au8; 64];
    let mut key = *b"key";
    let mut d = [0u8; 32];
    let time = |f: &mut dyn FnMut()| {
        let t = std::time::Instant::now();
        let mut n = 0u64;
        while t.elapsed().as_secs_f64() < 0.5 {
            for _ in 0..1000 {
                f();
            }
            n += 1000;
        }
        t.elapsed().as_secs_f64() * 1e9 / n as f64
    };
    let entry = time(&mut || unsafe {
        hash(
            0x41,
            ptr::null_mut(),
            0,
            data.as_ptr().cast_mut(),
            64,
            d.as_mut_ptr(),
            32,
        );
    });
    let bare = time(&mut || {
        let mut h = Hasher::new(hash::Alg::Sha256);
        h.update(&data);
        h.finish_into(&mut d);
    });
    let hmac = time(&mut || unsafe {
        hash(
            0xb1,
            key.as_mut_ptr(),
            3,
            data.as_ptr().cast_mut(),
            64,
            d.as_mut_ptr(),
            32,
        );
    });
    println!(
        "sha256 64B: entry {entry:.0} ns/call, bare hasher {bare:.0} ns/call; hmac-sha256 64B entry {hmac:.0} ns/call"
    );
}

#[test]
#[ignore = "a tool: DFZ_HEX=<case> cargo test -p vmmate-bcrypt dfz_trace -- --ignored --nocapture"]
fn dfz_trace() {
    let hex = std::env::var("DFZ_HEX").unwrap_or_default();
    let mut r = Replay::new();
    r.wine_stand_ins = std::env::var_os("DFZ_WINE_STANDINS").is_some();
    r.run(&unhex(hex.trim()));
    for (i, l) in r.rec.iter().enumerate() {
        println!("{i:3} {l}");
    }
}
