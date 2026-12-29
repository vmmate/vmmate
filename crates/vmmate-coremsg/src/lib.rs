//! vmmate's CoreMessaging: the Windows.System.DispatcherQueue family that WinRT and WinUI-era
//! apps (Paint.NET 5, Windows App SDK hosts, CsWinRT projections) create on their UI threads.
//! Wine's coremessaging serves only a stub controller factory (no queue, no
//! `Windows.System.DispatcherQueue` class), so `DispatcherQueue.GetForCurrentThread()` fails
//! with REGDB_E_CLASSNOTREG.
//!
//! Served here: `CreateDispatcherQueueController` (DQTYPE_THREAD_CURRENT and _DEDICATED), the
//! activation factories of `Windows.System.DispatcherQueue` (GetForCurrentThread) and
//! `Windows.System.DispatcherQueueController` (CreateOnDedicatedThread), and the objects behind
//! them: the queue (TryEnqueue with priorities, HasThreadAccess, ShutdownStarting/Completed,
//! CreateTimer), the controller (ShutdownQueueAsync), the timer, the shutdown event arguments
//! with deferrals. A queue is a message-only window of its thread: work runs from that
//! thread's message loop, as on Windows. Every other export forwards to Wine's coremessaging,
//! installed beside this DLL as coremessaging_wine.dll (build.rs), and DllGetActivationFactory
//! hands other class ids to it.

pub mod logic;

#[cfg(windows)]
mod com;
#[cfg(windows)]
mod sys;
