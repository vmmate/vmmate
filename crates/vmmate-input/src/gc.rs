//! GameController.framework under the pad table: controllers with the extended gamepad profile
//! (Xbox, DualShock/DualSense, Switch Pro, MFi) fill slots 0-3 in connection order; their
//! `valueChangedHandler` publishes each change at once (no polling of inputs); rumble requests
//! from the table play through CoreHaptics engines of the controller's handles.
//!
//! Everything here runs on the main thread: the handlers' queue is the main queue, which the
//! service drains while it runs the main run loop ([`Service::tick`]). No permission prompt:
//! GameController asks for none for game controllers (Input Monitoring is never involved).

use crate::{
    F_CONNECTED, F_FFB, Pad, RumbleRecords, RumbleTracker, SLOTS, SlotWriter, Snapshot, Table,
    XBOX360_PID, XBOX360_VID, battery, button,
};
use block2::RcBlock;
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{class, msg_send, sel};
use std::cell::RefCell;
use std::rc::Rc;

#[link(name = "GameController", kind = "framework")]
unsafe extern "C" {
    static GCHapticsLocalityDefault: *const AnyObject;
    static GCHapticsLocalityLeftHandle: *const AnyObject;
    static GCHapticsLocalityRightHandle: *const AnyObject;
}

#[link(name = "CoreHaptics", kind = "framework")]
unsafe extern "C" {
    static CHHapticEventTypeHapticContinuous: *const AnyObject;
    static CHHapticEventParameterIDHapticIntensity: *const AnyObject;
    static CHHapticEventParameterIDHapticSharpness: *const AnyObject;
    static CHHapticDynamicParameterIDHapticIntensityControl: *const AnyObject;
}

type Handler = RcBlock<dyn Fn(*mut AnyObject, *mut AnyObject)>;

/// One CoreHaptics player looping a continuous event; its intensity follows one motor.
struct Motor {
    engine: Retained<AnyObject>,
    player: Retained<AnyObject>,
    playing: bool,
    level: f32,
}

impl Motor {
    /// `locality` of the controller's haptics; `sharpness` 0 (heavy, the left motor) .. 1.
    fn new(haptics: &AnyObject, locality: *const AnyObject, sharpness: f32) -> Option<Self> {
        if locality.is_null() {
            return None;
        }
        // SAFETY: GCDeviceHaptics / CHHapticEngine / CHHapticPattern messages with their documented
        // signatures; nil results are checked; the constant strings are the frameworks'.
        unsafe {
            let engine: Option<Retained<AnyObject>> =
                msg_send![haptics, createEngineWithLocality: locality];
            let engine = engine?;
            let mut err: *mut AnyObject = core::ptr::null_mut();
            let ok: Bool = msg_send![&*engine, startAndReturnError: &mut err];
            if !ok.as_bool() {
                return None;
            }
            let param = |id: *const AnyObject, v: f32| -> Option<Retained<AnyObject>> {
                let a: Allocated<AnyObject> = msg_send![class!(CHHapticEventParameter), alloc];
                msg_send![a, initWithParameterID: id, value: v]
            };
            let ps = [
                param(CHHapticEventParameterIDHapticIntensity, 1.0)?,
                param(CHHapticEventParameterIDHapticSharpness, sharpness)?,
            ];
            let params = array(&ps);
            let a: Allocated<AnyObject> = msg_send![class!(CHHapticEvent), alloc];
            let event: Option<Retained<AnyObject>> = msg_send![a,
                initWithEventType: CHHapticEventTypeHapticContinuous,
                parameters: &*params,
                relativeTime: 0.0f64,
                duration: 30.0f64];
            let events = array(&[event?]);
            let empty = array(&[]);
            let a: Allocated<AnyObject> = msg_send![class!(CHHapticPattern), alloc];
            let pattern: Option<Retained<AnyObject>> =
                msg_send![a, initWithEvents: &*events, parameters: &*empty, error: &mut err];
            let player: Option<Retained<AnyObject>> =
                msg_send![&*engine, createAdvancedPlayerWithPattern: &*pattern?, error: &mut err];
            let player = player?;
            let _: () = msg_send![&*player, setLoopEnabled: Bool::YES];
            Some(Self {
                engine,
                player,
                playing: false,
                level: 0.0,
            })
        }
    }

    /// Motor speed 0..65535 -> intensity 0..1 (0 stops the player).
    fn set(&mut self, speed: u16) {
        let v = f32::from(speed) / 65535.0;
        if v == self.level && (v > 0.0) == self.playing {
            return;
        }
        self.level = v;
        // SAFETY: CHHapticAdvancedPatternPlayer / CHHapticEngine messages with their signatures.
        unsafe {
            let mut err: *mut AnyObject = core::ptr::null_mut();
            if v == 0.0 {
                if self.playing {
                    let _: Bool = msg_send![&*self.player, stopAtTime: 0.0f64, error: &mut err];
                    self.playing = false;
                }
                return;
            }
            let a: Allocated<AnyObject> = msg_send![class!(CHHapticDynamicParameter), alloc];
            let dp: Option<Retained<AnyObject>> = msg_send![a,
                initWithParameterID: CHHapticDynamicParameterIDHapticIntensityControl,
                value: v,
                relativeTime: 0.0f64];
            let Some(dp) = dp else { return };
            let dps = array(&[dp]);
            let mut ok: Bool =
                msg_send![&*self.player, sendParameters: &*dps, atTime: 0.0f64, error: &mut err];
            if !self.playing {
                ok = msg_send![&*self.player, startAtTime: 0.0f64, error: &mut err];
                if !ok.as_bool() {
                    // the engine stops when the system reclaims it: start it again once
                    let _: Bool = msg_send![&*self.engine, startAndReturnError: &mut err];
                    ok = msg_send![&*self.player, startAtTime: 0.0f64, error: &mut err];
                }
                self.playing = ok.as_bool();
            }
        }
    }
}

/// An NSArray of the objects (retained by the array).
fn array(objs: &[Retained<AnyObject>]) -> Retained<AnyObject> {
    let ptrs: Vec<*const AnyObject> = objs.iter().map(Retained::as_ptr).collect();
    // SAFETY: `ptrs` holds `len` valid objects for the duration of the call.
    let a: Option<Retained<AnyObject>> =
        unsafe { msg_send![class!(NSArray), arrayWithObjects: ptrs.as_ptr(), count: ptrs.len()] };
    a.expect("NSArray")
}

/// Rumble outputs of one controller: both handles (left = heavy motor, right = light) or one
/// engine for the whole controller (the stronger motor).
enum Rumble {
    Handles(Motor, Motor),
    Whole(Motor),
}

impl Rumble {
    fn new(controller: &AnyObject) -> Option<Self> {
        // SAFETY: GCController.haptics (macOS 11) and NSSet messages; nil checked.
        unsafe {
            if !responds(controller, sel!(haptics)) {
                return None;
            }
            let h: Option<Retained<AnyObject>> = msg_send![controller, haptics];
            let h = h?;
            let set: Option<Retained<AnyObject>> = msg_send![&*h, supportedLocalities];
            let has = |l: *const AnyObject| -> bool {
                !l.is_null()
                    && set.as_ref().is_some_and(|s| {
                        let b: Bool = msg_send![&**s, containsObject: l];
                        b.as_bool()
                    })
            };
            if has(GCHapticsLocalityLeftHandle)
                && has(GCHapticsLocalityRightHandle)
                && let (Some(l), Some(r)) = (
                    Motor::new(&h, GCHapticsLocalityLeftHandle, 0.2),
                    Motor::new(&h, GCHapticsLocalityRightHandle, 0.8),
                )
            {
                return Some(Self::Handles(l, r));
            }
            Motor::new(&h, GCHapticsLocalityDefault, 0.5).map(Self::Whole)
        }
    }

    fn set(&mut self, left: u16, right: u16) {
        match self {
            Self::Handles(l, r) => {
                l.set(left);
                r.set(right);
            }
            Self::Whole(m) => m.set(left.max(right)),
        }
    }
}

fn responds(obj: &AnyObject, s: objc2::runtime::Sel) -> bool {
    // SAFETY: respondsToSelector: on an NSObject.
    let b: Bool = unsafe { msg_send![obj, respondsToSelector: s] };
    b.as_bool()
}

/// A child element's `isPressed` (false when the controller lacks it).
fn pressed(parent: &AnyObject, get: objc2::runtime::Sel) -> bool {
    // SAFETY: an element getter of GCExtendedGamepad / GCControllerDirectionPad (nullable).
    unsafe {
        let e: Option<Retained<AnyObject>> = objc2::msg_send![parent, performSelector: get];
        e.is_some_and(|e| {
            let b: Bool = msg_send![&*e, isPressed];
            b.as_bool()
        })
    }
}

fn value(parent: &AnyObject, get: objc2::runtime::Sel) -> f32 {
    // SAFETY: as in `pressed`; `value` is a float on buttons and axes.
    unsafe {
        let e: Option<Retained<AnyObject>> = msg_send![parent, performSelector: get];
        e.map_or(0.0, |e| msg_send![&*e, value])
    }
}

fn stick(parent: &AnyObject, get: objc2::runtime::Sel) -> (f32, f32) {
    // SAFETY: a GCControllerDirectionPad getter; its axes are GCControllerAxisInput.
    unsafe {
        let d: Option<Retained<AnyObject>> = msg_send![parent, performSelector: get];
        d.map_or((0.0, 0.0), |d| {
            (value(&d, sel!(xAxis)), value(&d, sel!(yAxis)))
        })
    }
}

/// The extended gamepad's current inputs.
fn snapshot(gp: &AnyObject) -> Snapshot {
    // SAFETY: GCExtendedGamepad's dpad getter (non-null on the profile).
    let dpad: Option<Retained<AnyObject>> = unsafe { msg_send![gp, dpad] };
    let dp = |s| dpad.as_ref().is_some_and(|d| pressed(d, s));
    let (left_x, left_y) = stick(gp, sel!(leftThumbstick));
    let (right_x, right_y) = stick(gp, sel!(rightThumbstick));
    let opt = |s| responds(gp, s) && pressed(gp, s);
    Snapshot {
        a: pressed(gp, sel!(buttonA)),
        b: pressed(gp, sel!(buttonB)),
        x: pressed(gp, sel!(buttonX)),
        y: pressed(gp, sel!(buttonY)),
        left_shoulder: pressed(gp, sel!(leftShoulder)),
        right_shoulder: pressed(gp, sel!(rightShoulder)),
        back: opt(sel!(buttonOptions)),
        start: opt(sel!(buttonMenu)),
        guide: opt(sel!(buttonHome)),
        left_thumb: opt(sel!(leftThumbstickButton)),
        right_thumb: opt(sel!(rightThumbstickButton)),
        dpad_up: dp(sel!(up)),
        dpad_down: dp(sel!(down)),
        dpad_left: dp(sel!(left)),
        dpad_right: dp(sel!(right)),
        left_x,
        left_y,
        right_x,
        right_y,
        left_trigger: value(gp, sel!(leftTrigger)),
        right_trigger: value(gp, sel!(rightTrigger)),
    }
}

fn battery_of(controller: &AnyObject) -> (u8, u8) {
    // SAFETY: GCController.battery (macOS 11, nullable) and GCDeviceBattery's properties.
    let b = unsafe {
        if responds(controller, sel!(battery)) {
            let b: Option<Retained<AnyObject>> = msg_send![controller, battery];
            b.map(|b| {
                let level: f32 = msg_send![&*b, batteryLevel];
                let state: isize = msg_send![&*b, batteryState];
                (level, state as i64)
            })
        } else {
            None
        }
    };
    battery::from_gc(b)
}

/// The XInput view of a controller other than its inputs.
fn base_pad(controller: &AnyObject, gp: &AnyObject, ffb: bool) -> Pad {
    let mut caps = button::ALL;
    for (s, bit) in [
        (sel!(buttonOptions), button::BACK),
        (sel!(leftThumbstickButton), button::LEFT_THUMB),
        (sel!(rightThumbstickButton), button::RIGHT_THUMB),
    ] {
        // SAFETY: optional GCExtendedGamepad element getters.
        let has = responds(gp, s)
            && unsafe {
                let e: Option<Retained<AnyObject>> = msg_send![gp, performSelector: s];
                e.is_some()
            };
        if !has {
            caps &= !bit;
        }
    }
    let (battery_type, battery_level) = battery_of(controller);
    Pad {
        flags: F_CONNECTED | if ffb { F_FFB } else { 0 },
        vendor: XBOX360_VID,
        product: XBOX360_PID,
        battery_type,
        battery_level,
        caps_buttons: caps,
        ..Pad::default()
    }
}

struct Slot {
    controller: Retained<AnyObject>,
    gamepad: Retained<AnyObject>,
    _handler: Handler,
    rumble: Option<Rumble>,
    base: Rc<RefCell<Pad>>,
}

/// The GameController side of the service.
pub struct Service {
    table: Table,
    writer: Rc<RefCell<SlotWriter>>,
    slots: [Option<Slot>; SLOTS],
    rumble: RumbleTracker,
    ticks: u32,
}

impl Service {
    /// Starts watching controllers; `table` must have been initialised.
    #[must_use]
    pub fn new(table: Table) -> Self {
        // the service is never the frontmost app: deliver input in the background too (macOS 11.3)
        let cls: &AnyClass = class!(GCController);
        // SAFETY: class messages of GCController with their documented signatures.
        unsafe {
            let ok: Bool =
                msg_send![cls, respondsToSelector: sel!(setShouldMonitorBackgroundEvents:)];
            if ok.as_bool() {
                let _: () = msg_send![cls, setShouldMonitorBackgroundEvents: Bool::YES];
            }
        }
        let mut s = Self {
            table,
            writer: Rc::default(),
            slots: Default::default(),
            rumble: RumbleTracker::default(),
            ticks: 0,
        };
        s.reconcile();
        s
    }

    /// Connected controllers with the extended gamepad profile.
    fn controllers() -> Vec<(Retained<AnyObject>, Retained<AnyObject>)> {
        let mut v = Vec::new();
        // SAFETY: +[GCController controllers] and NSArray access.
        unsafe {
            let list: Option<Retained<AnyObject>> = msg_send![class!(GCController), controllers];
            let Some(list) = list else { return v };
            let n: usize = msg_send![&*list, count];
            for i in 0..n {
                let c: Option<Retained<AnyObject>> = msg_send![&*list, objectAtIndex: i];
                let Some(c) = c else { continue };
                let gp: Option<Retained<AnyObject>> = msg_send![&*c, extendedGamepad];
                if let Some(gp) = gp {
                    v.push((c, gp));
                }
            }
        }
        v
    }

    /// Hot-plug: slots follow the controller list (a new controller takes the first free slot).
    fn reconcile(&mut self) {
        let now = Self::controllers();
        for i in 0..SLOTS {
            let gone = self.slots[i].as_ref().is_some_and(|s| {
                !now.iter()
                    .any(|(c, _)| Retained::as_ptr(c) == Retained::as_ptr(&s.controller))
            });
            if gone {
                if let Some(mut s) = self.slots[i].take() {
                    if let Some(r) = s.rumble.as_mut() {
                        r.set(0, 0);
                    }
                    // SAFETY: clearing the handler we installed.
                    unsafe {
                        let nil: *const block2::Block<dyn Fn(*mut AnyObject, *mut AnyObject)> =
                            core::ptr::null();
                        let _: () = msg_send![&*s.gamepad, setValueChangedHandler: nil];
                    }
                }
                self.writer.borrow_mut().disconnect(&self.table, i);
            }
        }
        for (c, gp) in now {
            let known = self
                .slots
                .iter()
                .flatten()
                .any(|s| Retained::as_ptr(&s.controller) == Retained::as_ptr(&c));
            if known {
                continue;
            }
            let Some(i) = self.slots.iter().position(Option::is_none) else {
                break;
            };
            // SAFETY: GCController.playerIndex (GCControllerPlayerIndex1.. = 0..): the light shows the slot.
            unsafe {
                let _: () = msg_send![&*c, setPlayerIndex: i as isize];
            }
            let mut rumble = Rumble::new(&c);
            // a request the game made before this controller came (and still refreshes)
            if let Some(m) = rumble.as_mut() {
                let (l, r) = self.rumble.want(i);
                if (l, r) != (0, 0) {
                    m.set(l, r);
                }
            }
            let base = Rc::new(RefCell::new(base_pad(&c, &gp, rumble.is_some())));
            let (table, writer, b) = (self.table, self.writer.clone(), base.clone());
            let handler: Handler = RcBlock::new(move |gp: *mut AnyObject, _el: *mut AnyObject| {
                // SAFETY: GameController passes the live gamepad profile.
                let Some(gp) = (unsafe { gp.as_ref() }) else {
                    return;
                };
                let pad = Pad {
                    gamepad: snapshot(gp).gamepad(),
                    ..*b.borrow()
                };
                writer.borrow_mut().update(&table, i, pad);
            });
            // SAFETY: setValueChangedHandler: takes a block (GCExtendedGamepad *, GCControllerElement *).
            unsafe {
                let _: () = msg_send![&*gp, setValueChangedHandler: &*handler];
            }
            let pad = Pad {
                gamepad: snapshot(&gp).gamepad(),
                ..*base.borrow()
            };
            self.writer.borrow_mut().update(&self.table, i, pad);
            self.slots[i] = Some(Slot {
                controller: c,
                gamepad: gp,
                _handler: handler,
                rumble,
                base,
            });
        }
    }

    /// One service step (call it between run-loop slices) with the rumble records just read
    /// (`TableFile::read_rumble`): rumble changes, and every 25th call hot-plug and battery.
    pub fn tick(&mut self, rumble: &RumbleRecords) {
        autoreleasepool(|_| {
            // an orphaned request (its game exited or crashed while rumbling) is not played
            let changed = self.rumble.update(rumble, crate::host::now_secs());
            for i in 0..SLOTS {
                if changed & (1 << i) == 0 {
                    continue;
                }
                if let Some(m) = self.slots[i].as_mut().and_then(|s| s.rumble.as_mut()) {
                    let (l, r) = self.rumble.want(i);
                    m.set(l, r);
                }
            }
            self.ticks = self.ticks.wrapping_add(1);
            if self.ticks.is_multiple_of(25) {
                self.reconcile();
                for i in 0..SLOTS {
                    let Some(s) = self.slots[i].as_ref() else {
                        continue;
                    };
                    let (t, l) = battery_of(&s.controller);
                    let mut b = s.base.borrow_mut();
                    if (b.battery_type, b.battery_level) != (t, l) {
                        b.battery_type = t;
                        b.battery_level = l;
                        let pad = Pad {
                            gamepad: snapshot(&s.gamepad).gamepad(),
                            ..*b
                        };
                        drop(b);
                        self.writer.borrow_mut().update(&self.table, i, pad);
                    }
                }
            }
        });
    }

    /// What the table should show (`TableFile::check` compares the file with it).
    #[must_use]
    pub fn writer(&self) -> std::cell::Ref<'_, SlotWriter> {
        self.writer.borrow()
    }

    /// Writes every slot again (after `TableFile::renew` gave the table a fresh file).
    pub fn republish(&self) {
        self.writer.borrow().republish(&self.table);
    }

    /// Controllers in slots now.
    #[must_use]
    pub fn connected(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// Whether any slot's controller can rumble (the caller ticks faster then).
    #[must_use]
    pub fn any_rumble(&self) -> bool {
        self.slots.iter().flatten().any(|s| s.rumble.is_some())
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        for s in self.slots.iter_mut().flatten() {
            if let Some(r) = s.rumble.as_mut() {
                r.set(0, 0);
            }
        }
    }
}
