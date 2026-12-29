//! vmmate-mci: a virtual CD audio device for the Media Control Interface (docs/designs/mci-cdaudio.md).
//! Our own code (GPL-3.0-or-later). Sources: Microsoft's MCI documentation (DriverProc, the MCI_
//! command messages, their PARMS structures and the mmsystem/mmddk constants) and the CUE sheet
//! and RIFF WAVE formats.
//!
//! A Mac has no optical drive, so a game that plays its music as CD audio tracks through MCI
//! ("open cdaudio", "play cdaudio from 2 to 3", MM_MCINOTIFY) is silent under Wine, whose
//! mcicda.dll talks to a real drive. This device serves the disc from files instead:
//! `Music\TrackNN.ogg|.wav` beside the game (the layout of digital re-releases) or a `.cue`
//! sheet with its `.bin`/`.wav` images (a ripped disc), found from the game's own folder.
//!
//! - [`msf`]: CD time (frames of 1/75 s) and the MCI time formats (MSF, TMSF, milliseconds).
//! - [`disc`]: the table of contents and what a position or a play range means on it.
//! - [`cue`], [`wav`], [`ogg`]: the image formats; [`source`]: PCM from a track's file.
//! - [`discover`]: where a game's disc is.
//! - [`device`]: the MCI command semantics over a [`device::Player`] (host-tested with a fake).
//! - `driver`, `out` (Windows): the DriverProc entry point and the waveOut player.

pub mod cue;
pub mod device;
pub mod disc;
pub mod discover;
pub mod msf;
pub mod ogg;
pub mod source;
pub mod wav;

#[cfg(windows)]
mod driver;
#[cfg(windows)]
mod out;

/// std's prebuilt i686 objects keep calls to the DWARF unwinder's `_Unwind_Resume` in landing
/// pads that panic=abort never reaches, and the i686 MinGW toolchain's libgcc_eh is the SJLJ
/// one (no such symbol). A panic aborts before any unwinding, so this is never called. Test
/// harnesses unwind and take the real one from a DWARF libgcc_eh (Ubuntu's; engine/README.md).
#[cfg(all(windows, target_arch = "x86", panic = "abort"))]
#[unsafe(no_mangle)]
extern "C" fn _Unwind_Resume() -> ! {
    std::process::abort()
}
