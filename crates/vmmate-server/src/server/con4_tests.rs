// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! CON4 tests of the native server's side: its two objects as the wineserver accepts them, and
//! the controller's snapshot (warm.rs's offsets, healing after truncation and unlinking).

use super::*;
use std::os::unix::fs::MetadataExt;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("con4-native-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[test]
fn the_snapshot_has_the_mirror_header_offsets_the_controller_reads() {
    // the golden header warm.rs's own test parses (5 changes, 3 watched, RUN|SERVICES|LINKED)
    let golden =
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mirror-header-chg.bin"))
            .unwrap();
    let c = (
        u64_at(&golden, layout::W_CHG_GEN),
        u64_at(&golden, layout::W_CHG_WATCH_GEN),
        u64_at(&golden, layout::W_CHG_WATCH_MASK),
    );
    assert_eq!(c.0, 5);
    let page = snapshot_page(c);
    assert_eq!(page.len(), 4096);
    assert_eq!(page[..8], golden[..8], "the mirror magic");
    assert_eq!(
        page[layout::W_CHG_MAGIC..layout::W_CHG_MAGIC + 32],
        golden[layout::W_CHG_MAGIC..layout::W_CHG_MAGIC + 32],
        "the change block"
    );
}

#[test]
fn the_snapshot_is_written_never_mapped_and_heals() {
    let d = dir("snap");
    let p = d.join(MIRROR_NAME);
    // a previous server's (or a planted) entry is replaced, a symlink included
    std::os::unix::fs::symlink("/etc/passwd", &p).unwrap();
    let mut s = Snapshot::create(&d, (0, 0, 8)).unwrap();
    let m = std::fs::symlink_metadata(&p).unwrap();
    assert!(m.file_type().is_file() && m.len() == 4096 && m.mode() & 0o777 == 0o600);
    let read = || std::fs::read(&p).unwrap();
    assert_eq!(u64_at(&read(), layout::W_CHG_WATCH_MASK), 8);
    s.update((3, 1, 9), 10);
    assert_eq!(u64_at(&read(), layout::W_CHG_GEN), 3);
    // truncated by a guest: the next change makes it whole again (warm.rs needs 4 KiB)
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(0)
        .unwrap();
    s.update((4, 1, 9), 20);
    let b = read();
    assert_eq!((b.len(), u64_at(&b, layout::W_CHG_GEN)), (4096, 4));
    assert_eq!(u64_at(&b, 0), layout::MAGIC);
    // unchanged counters: no write
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(0)
        .unwrap();
    s.update((4, 1, 9), 30);
    assert_eq!(read().len(), 0);
    s.update((5, 1, 9), 40);
    // unlinked: a new file at the free name
    std::fs::remove_file(&p).unwrap();
    s.update((6, 1, 9), 50);
    assert_eq!(u64_at(&read(), layout::W_CHG_GEN), 6);
    // renamed away, the name left free: a new file at the name, the old one left as is
    std::fs::rename(&p, d.join("gone")).unwrap();
    s.update((65, 1, 9), 55);
    assert_eq!(u64_at(&read(), layout::W_CHG_GEN), 65);
    assert_eq!(
        u64_at(&std::fs::read(d.join("gone")).unwrap(), layout::W_CHG_GEN),
        6
    );
    // renamed away and a planted file in its place: the planted file is the guest's, untouched
    std::fs::rename(&p, d.join("away")).unwrap();
    std::fs::write(&p, b"planted").unwrap();
    s.update((7, 1, 9), 60);
    assert_eq!(read(), b"planted");
    assert_eq!(
        u64_at(&std::fs::read(d.join("away")).unwrap(), layout::W_CHG_GEN),
        7
    );
    // a planted name the server cannot replace at start: no snapshot (no warm session)
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    assert!(Snapshot::create(&d, (0, 0, 0)).is_none());
    // SAFETY: the test's descriptor.
    unsafe { libc::close(s.fd) };
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn the_native_objects_are_what_the_wineserver_accepts() {
    let (m, r) = server_objects().unwrap();
    assert!(m.len >= layout::TOTAL_SIZE && r.len >= TOTAL_SIZE);
    let mut sv = [-1; 2];
    // SAFETY: plain socketpair into a local array.
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) };
    assert_eq!(rc, 0);
    assert!(crate::shmobj::send_with_fds(sv[0], b'R', &[m.fd, r.fd]));
    let mut fds = [-1; 4];
    let (b, n) = crate::shmobj::recv_with_fds(sv[1], 1000, &mut fds).unwrap();
    assert_eq!((b, n), (b'R', 2));
    assert!(
        crate::shmobj::usable(fds[0], layout::TOTAL_SIZE, false),
        "the mirror, read-only"
    );
    assert!(
        crate::shmobj::usable(fds[1], TOTAL_SIZE, true),
        "the ring, read-write"
    );
    for fd in [sv[0], sv[1], fds[0], fds[1], m.fd, r.fd] {
        // SAFETY: the test's descriptors.
        unsafe { libc::close(fd) };
    }
}
