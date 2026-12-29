//! vmmate's Windows Animation Manager (uianimation.dll). Wine's uianimation answers almost
//! every method with E_NOTIMPL and never animates a variable; Paint.NET 5.1 stops at start-up
//! on IUIAnimationTransitionLibrary::CreateSmoothStopTransition (E_NOTIMPL).
//!
//! Served here, the v1 API: `UIAnimationManager` (variables, storyboards with key frames,
//! loops and holds, scheduling with the priority comparisons, update, pause, finish/abandon,
//! tags, shutdown; it is also the timer's IUIAnimationTimerUpdateHandler),
//! `UIAnimationTimer` (QueryPerformanceCounter time and a frame thread calling the update
//! handler about every 16 ms while it is busy), `UIAnimationTransitionLibrary` (the twelve
//! library transitions) and `UIAnimationTransitionFactory` (transitions over an app's
//! IUIAnimationInterpolator). The animation model (transition curves, key frames, loops,
//! scheduling, conflicts, update) is `logic`, host-tested; the COM objects are `com`.
//! DllGetClassObject hands other class ids to Wine's DLL, installed beside this one as
//! uianimation_wine.dll, and the other exports forward to it (build.rs).

pub mod guard;
pub mod logic;

#[cfg(windows)]
mod com;
#[cfg(windows)]
mod sys;
