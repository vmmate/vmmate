// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bcrypt/LICENSE)
//! Wine's own bcrypt exports (for the calls that go to
//! Wine with a stand-in handle).

/// Wine's export `name` of bcrypt_wine.dll, as a function of type `F`.
///
/// # Safety
/// `F` is the export's signature.
pub unsafe fn wine<F: Copy>(name: &str) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    let a = crate::BCRYPT.wine_proc(name)?;
    // SAFETY: an export address of Wine's copy, with this signature by the caller's contract.
    Some(unsafe { core::mem::transmute_copy::<usize, F>(&a) })
}
