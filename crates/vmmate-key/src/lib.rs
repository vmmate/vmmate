//! VMMate licence keys and 14-day trial state.
//!
//! Format 1 keys are verified offline against P-256 public keys from `vmmate-update`, with no
//! network requests. Key and trial files live in the VMMate data folder.

#![cfg(unix)]

pub mod format;
pub mod store;
pub mod updates;

pub use format::{Key, KeyError, Versions, clean, date_text, read};
pub use store::{
    EARLIEST_START, EnterError, KEY_FILE, Licence, NOTICE_DAYS, NOTICE_FILE, SavedKey, State,
    TRIAL_DAYS, TRIAL_FILE, begin_trial, claim_notice, current, enter, on, release_notice, trusted,
};

#[cfg(test)]
mod tests;
