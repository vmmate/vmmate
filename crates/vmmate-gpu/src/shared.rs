//! Textures shared between the executors of one process (protocol 1.22,
//! `Ext::ShareTexture` / `Ext::OpenSharedTexture`): D3D11 shared resources between two
//! devices of an app (for example, Office draws UI surfaces through a texture shared by two
//! devices: Direct2D on Direct3D 10.1 into keyed-mutex textures of its Direct3D 11 device).
//! Every executor of the process uses the system default Metal device, so
//! the opener gets the sharer's very `MTLTexture`: no copy, no IOSurface (unified memory;
//! the bytes never move). Ordering between the two executors' work is the producers' job:
//! a keyed mutex's AcquireSync waits for the releasing device's fence before the acquirer
//! records anything that touches the texture.
//!
//! The table holds weak references: a shared texture lives while any executor's object
//! table (or GPU work in flight) holds it, as a D3D11 shared resource lives while any device
//! holds it. Dead entries go at the next share.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

/// What [`Table`] keeps per key: the texture and the DXGI format it was created with.
type Entry<T> = (Weak<T>, u32);

/// A key -> texture table (generic over the texture type: host-tested without Metal).
pub(crate) struct Table<T> {
    map: Mutex<Option<HashMap<u64, Entry<T>>>>,
}

impl<T> Table<T> {
    pub(crate) const fn new() -> Self {
        Table {
            map: Mutex::new(None),
        }
    }

    /// Shares `tex` under `key` (a later share of the same key replaces it), dropping dead
    /// entries.
    pub(crate) fn share(&self, key: u64, tex: &Arc<T>, format: u32) {
        let Ok(mut g) = self.map.lock() else { return };
        let m = g.get_or_insert_with(HashMap::new);
        m.retain(|_, (w, _)| w.strong_count() > 0);
        m.insert(key, (Arc::downgrade(tex), format));
    }

    /// Whether `tex` is shared under some key: another executor may write it.
    pub(crate) fn holds(&self, tex: &Arc<T>) -> bool {
        let Ok(g) = self.map.lock() else { return true };
        g.as_ref().is_some_and(|m| {
            m.values()
                .any(|(w, _)| std::ptr::eq(w.as_ptr(), Arc::as_ptr(tex)))
        })
    }

    /// The texture shared under `key`, while something still holds it.
    pub(crate) fn open(&self, key: u64) -> Option<(Arc<T>, u32)> {
        let g = self.map.lock().ok()?;
        let (w, f) = g.as_ref()?.get(&key)?;
        Some((w.upgrade()?, *f))
    }
}

/// The process's shared textures.
pub(crate) static SHARED: Table<vmmate_metal::Texture> = Table::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opened_texture_is_the_shared_one_while_held() {
        let t: Table<u32> = Table::new();
        assert!(t.open(1).is_none());
        let a = Arc::new(5u32);
        t.share(1, &a, 87);
        let (o, f) = t.open(1).expect("shared");
        assert!(Arc::ptr_eq(&o, &a));
        assert_eq!(f, 87);
        drop(a);
        // the opener's reference keeps it
        assert!(t.open(1).is_some());
        drop(o);
        assert!(t.open(1).is_none(), "nobody holds it any more");
    }

    #[test]
    fn holds_names_only_shared_textures() {
        let t: Table<u32> = Table::new();
        let (a, b) = (Arc::new(1u32), Arc::new(1u32));
        assert!(!t.holds(&a), "empty table");
        t.share(3, &a, 87);
        assert!(t.holds(&a));
        assert!(!t.holds(&b), "an equal value is not the shared texture");
    }

    #[test]
    fn a_new_share_of_a_key_replaces_it_and_dead_entries_go() {
        let t: Table<u32> = Table::new();
        let a = Arc::new(1u32);
        let b = Arc::new(2u32);
        t.share(7, &a, 87);
        t.share(7, &b, 28);
        let (o, f) = t.open(7).expect("shared");
        assert!(Arc::ptr_eq(&o, &b));
        assert_eq!(f, 28);
        drop(o);
        let c = Arc::new(3u32);
        t.share(8, &c, 87);
        drop(c);
        t.share(9, &a, 87);
        let n = t.map.lock().unwrap().as_ref().unwrap().len();
        assert_eq!(n, 2, "key 8's dead entry dropped at the next share");
    }
}
