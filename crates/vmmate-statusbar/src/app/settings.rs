//! The "VMMate Settings" window (`⌘,` and Settings… in the menu). Built only when opened and
//! reused while open; rows come from `view::settings`, rendered in rounded `NSBox` groups with
//! label + secondary Callout explanation on the left and standard AppKit controls on the right.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSBackingStoreType, NSBezelStyle, NSButton, NSColor, NSFontTextStyleBody,
    NSFontTextStyleCallout, NSFontTextStyleHeadline, NSLayoutAttribute,
    NSLayoutConstraintOrientation, NSPopUpButton, NSResponder, NSStackView, NSStackViewGravity,
    NSSwitch, NSTextField, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSEdgeInsets, NSPoint, NSRect, NSSize};

use crate::copy;
use crate::model::Action;
use crate::view::{SettingControl, SettingGroup, SettingId};

use super::render::{
    fill_group, font, inset_separator, ns, pin_row, rounded_group_box, stack, width,
};

pub const SETTINGS_CONTENT_W: f64 = 460.0;
pub const SETTINGS_MARGIN: f64 = 20.0;
pub const SETTINGS_W: f64 = SETTINGS_CONTENT_W + 2.0 * SETTINGS_MARGIN;

define_class!(
    // SAFETY: NSWindow may be subclassed; SettingsWindow adds no ivars and no Drop.
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMSettingsWindow"]
    pub struct SettingsWindow;

    impl SettingsWindow {
        /// Esc closes the Settings window.
        #[unsafe(method(cancelOperation:))]
        fn cancel_operation(&self, _sender: Option<&AnyObject>) {
            self.performClose(None);
        }
    }
);

enum ControlRef {
    Switch(SettingId, Retained<NSSwitch>),
    PopUp(SettingId, Retained<NSPopUpButton>),
    Button(Action, Retained<NSButton>),
}

struct RowRef {
    detail: Option<Retained<NSTextField>>,
    control: ControlRef,
}

pub struct SettingsUi {
    stack: Retained<NSStackView>,
    rows: Vec<RowRef>,
}

/// Create the Settings window and its controls without ordering it on screen.
pub fn create_settings_window(
    mtm: MainThreadMarker,
    target: &AnyObject,
    groups: &[SettingGroup],
) -> (Retained<SettingsWindow>, SettingsUi) {
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(SETTINGS_W, 420.0));
    // Minimise and zoom off, per HIG for Settings windows.
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
    // SAFETY: designated initializer of NSWindow, inherited by SettingsWindow.
    let w: Retained<SettingsWindow> = unsafe {
        msg_send![
            SettingsWindow::alloc(mtm),
            initWithContentRect: rect,
            styleMask: style,
            backing: NSBackingStoreType::Buffered,
            defer: false
        ]
    };
    // SAFETY: we keep our own reference; AppKit must not release it on close.
    unsafe { w.setReleasedWhenClosed(false) };
    w.setTitle(&ns(copy::SETTINGS_TITLE));
    w.setAutorecalculatesKeyViewLoop(true);
    w.center();

    let ui = SettingsUi::new(&w, mtm, target, groups);
    fit_height(&w, ui.fitting_height());
    (w, ui)
}

impl SettingsUi {
    fn new(
        window: &NSWindow,
        mtm: MainThreadMarker,
        target: &AnyObject,
        groups: &[SettingGroup],
    ) -> SettingsUi {
        let root = stack(mtm, true, 16.0);
        root.setEdgeInsets(NSEdgeInsets {
            top: SETTINGS_MARGIN,
            left: SETTINGS_MARGIN,
            bottom: SETTINGS_MARGIN,
            right: SETTINGS_MARGIN,
        });
        root.setHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);

        let mut rows = Vec::new();
        for g in groups {
            let section = stack(mtm, true, 6.0);
            width(&section, SETTINGS_CONTENT_W);

            let heading = NSTextField::labelWithString(&ns(&g.title), mtm);
            // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
            heading.setFont(Some(&font(unsafe { NSFontTextStyleHeadline })));
            heading.setTextColor(Some(&NSColor::labelColor()));
            section.addArrangedSubview(&heading);

            let group_box = rounded_group_box(mtm, SETTINGS_CONTENT_W);
            let rows_stack = stack(mtm, true, 0.0);
            width(&rows_stack, SETTINGS_CONTENT_W);

            for (idx, row) in g.rows.iter().enumerate() {
                if idx > 0 {
                    let sep = inset_separator(mtm, SETTINGS_CONTENT_W, 12.0);
                    rows_stack.addArrangedSubview(&sep);
                }
                let hrow = stack(mtm, false, 12.0);
                hrow.setAlignment(NSLayoutAttribute::CenterY);
                hrow.setEdgeInsets(NSEdgeInsets {
                    top: 10.0,
                    left: 12.0,
                    bottom: 10.0,
                    right: 12.0,
                });
                width(&hrow, SETTINGS_CONTENT_W);

                let text_col = stack(mtm, true, 2.0);
                let text_w = SETTINGS_CONTENT_W - 156.0;
                let lbl = NSTextField::wrappingLabelWithString(&ns(&row.label), mtm);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                lbl.setFont(Some(&font(unsafe { NSFontTextStyleBody })));
                lbl.setTextColor(Some(&NSColor::labelColor()));
                lbl.setPreferredMaxLayoutWidth(text_w);
                text_col.addArrangedSubview(&lbl);

                let detail = row.detail.as_deref().map(|detail| {
                    let det = NSTextField::wrappingLabelWithString(&ns(detail), mtm);
                    // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                    det.setFont(Some(&font(unsafe { NSFontTextStyleCallout })));
                    det.setTextColor(Some(&NSColor::secondaryLabelColor()));
                    det.setPreferredMaxLayoutWidth(text_w);
                    text_col.addArrangedSubview(&det);
                    det
                });
                hrow.addView_inGravity(&text_col, NSStackViewGravity::Leading);

                let control = match &row.control {
                    SettingControl::Switch { id, on } => {
                        let sw = NSSwitch::new(mtm);
                        sw.setState(if *on { 1 } else { 0 });
                        sw.setTag(id.tag());
                        sw.setAccessibilityLabel(Some(&ns(&row.label)));
                        sw.setAccessibilityHelp(row.detail.as_deref().map(ns).as_deref());
                        // SAFETY: target is the live app/capture delegate; `onSettingsSwitch:` exists.
                        unsafe {
                            sw.setTarget(Some(target));
                            sw.setAction(Some(sel!(onSettingsSwitch:)));
                        }
                        hrow.addView_inGravity(&sw, NSStackViewGravity::Trailing);
                        pin_row(&hrow, &[&text_col, &sw], &sw, 10.0);
                        ControlRef::Switch(*id, sw)
                    }
                    SettingControl::PopUp {
                        id,
                        options,
                        selected,
                    } => {
                        let pop = NSPopUpButton::initWithFrame_pullsDown(
                            NSPopUpButton::alloc(mtm),
                            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(124.0, 26.0)),
                            false,
                        );
                        for opt in options {
                            pop.addItemWithTitle(&ns(opt));
                        }
                        pop.selectItemAtIndex(*selected as isize);
                        pop.setTag(id.tag());
                        pop.setAccessibilityLabel(Some(&ns(&row.label)));
                        pop.setAccessibilityHelp(row.detail.as_deref().map(ns).as_deref());
                        // SAFETY: target is the live app/capture delegate; `onSettingsPopUp:` exists.
                        unsafe {
                            pop.setTarget(Some(target));
                            pop.setAction(Some(sel!(onSettingsPopUp:)));
                        }
                        hrow.addView_inGravity(&pop, NSStackViewGravity::Trailing);
                        pin_row(&hrow, &[&text_col, &pop], &pop, 10.0);
                        ControlRef::PopUp(*id, pop)
                    }
                    SettingControl::Button {
                        action,
                        title,
                        enabled,
                        destructive,
                    } => {
                        // SAFETY: target is the live app/capture delegate; `onAction:` exists.
                        let b = unsafe {
                            NSButton::buttonWithTitle_target_action(
                                &ns(title),
                                Some(target),
                                Some(sel!(onAction:)),
                                mtm,
                            )
                        };
                        b.setBezelStyle(NSBezelStyle::Push);
                        b.setTag(action.tag());
                        b.setEnabled(*enabled);
                        if *destructive {
                            b.setHasDestructiveAction(true);
                        }
                        b.setAccessibilityLabel(Some(&ns(&format!(
                            "{}: {}",
                            row.label,
                            title.trim_end_matches('…')
                        ))));
                        b.setAccessibilityHelp(row.detail.as_deref().map(ns).as_deref());
                        hrow.addView_inGravity(&b, NSStackViewGravity::Trailing);
                        pin_row(&hrow, &[&text_col, &b], &b, 10.0);
                        ControlRef::Button(*action, b)
                    }
                };
                rows.push(RowRef { detail, control });
                rows_stack.addArrangedSubview(&hrow);
            }

            fill_group(&group_box, &rows_stack);
            section.addArrangedSubview(&group_box);
            root.addArrangedSubview(&section);
        }

        window.setContentView(Some(&root));
        SettingsUi { stack: root, rows }
    }

    pub fn fitting_height(&self) -> f64 {
        self.stack.layoutSubtreeIfNeeded();
        self.stack.fittingSize().height.ceil().max(1.0)
    }

    /// Update control states in place from the latest `view::settings` snapshot.
    pub fn update(&self, groups: &[SettingGroup]) {
        for g in groups {
            for row in &g.rows {
                match &row.control {
                    SettingControl::Switch { id, on } => {
                        if let Some(RowRef {
                            detail,
                            control: ControlRef::Switch(_, sw),
                        }) = self
                            .rows
                            .iter()
                            .find(|r| matches!(r.control, ControlRef::Switch(cid, _) if cid == *id))
                        {
                            let want = if *on { 1 } else { 0 };
                            if sw.state() != want {
                                sw.setState(want);
                            }
                            if let (Some(det), Some(text)) = (detail, &row.detail)
                                && det.stringValue().to_string() != *text
                            {
                                det.setStringValue(&ns(text));
                                sw.setAccessibilityHelp(Some(&ns(text)));
                            }
                        }
                    }
                    SettingControl::PopUp { id, selected, .. } => {
                        if let Some(RowRef {
                            detail,
                            control: ControlRef::PopUp(_, pop),
                        }) = self
                            .rows
                            .iter()
                            .find(|r| matches!(r.control, ControlRef::PopUp(cid, _) if cid == *id))
                        {
                            let want = *selected as isize;
                            if pop.indexOfSelectedItem() != want {
                                pop.selectItemAtIndex(want);
                            }
                            if let (Some(det), Some(text)) = (detail, &row.detail)
                                && det.stringValue().to_string() != *text
                            {
                                det.setStringValue(&ns(text));
                                pop.setAccessibilityHelp(Some(&ns(text)));
                            }
                        }
                    }
                    SettingControl::Button {
                        action,
                        title,
                        enabled,
                        ..
                    } => {
                        if let Some(RowRef {
                            detail,
                            control: ControlRef::Button(_, b),
                        }) = self.rows.iter().find(
                            |r| matches!(r.control, ControlRef::Button(ca, _) if ca == *action),
                        ) {
                            if b.title().to_string() != *title {
                                b.setTitle(&ns(title));
                                b.setAccessibilityLabel(Some(&ns(&format!(
                                    "{}: {}",
                                    row.label,
                                    title.trim_end_matches('…')
                                ))));
                            }
                            b.setEnabled(*enabled);
                            if let (Some(det), Some(text)) = (detail, &row.detail)
                                && det.stringValue().to_string() != *text
                            {
                                det.setStringValue(&ns(text));
                                b.setAccessibilityHelp(Some(&ns(text)));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Fit the Settings window height tightly to its groups (top edge anchored).
pub fn fit_height(w: &NSWindow, content_h: f64) {
    let want = content_h.ceil().max(1.0);
    let content = w.contentRectForFrameRect(w.frame());
    if (content.size.height - want).abs() < 1.0 {
        return;
    }
    let mut c = content;
    c.origin.y += c.size.height - want;
    c.size.height = want;
    let f = w.frameRectForContentRect(c);
    w.setFrame_display(f, true);
}
