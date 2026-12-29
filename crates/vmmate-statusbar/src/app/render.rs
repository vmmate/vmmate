//! Renders a `view::Screen` into the task window with standard AppKit controls: semantic
//! colours, AppKit text styles, SF Symbols, 8 pt within-group / 16–20 pt between-group spacing,
//! 20 pt margins, unified toolbar for the app list, and an `NSScrollView`
//! so long lists scroll above 640 pt. A screen with the same shape as the last one is updated in
//! place, so typing, focus, scroll and VoiceOver position survive progress updates; a new shape
//! rebuilds the rows.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAccessibility, NSBezelStyle, NSBorderType, NSBox, NSBoxType, NSButton, NSButtonType, NSColor,
    NSControlSize, NSFont, NSFontTextStyle, NSFontTextStyleBody, NSFontTextStyleCallout,
    NSFontTextStyleTitle2, NSFontWeight, NSFontWeightMedium, NSFontWeightRegular, NSImage,
    NSImageNameApplicationIcon, NSImageScaling, NSImageSymbolConfiguration, NSImageView,
    NSLayoutAttribute, NSLayoutConstraintOrientation, NSMenu, NSMenuItem, NSPopUpArrowPosition,
    NSPopUpButton, NSPopUpButtonCell, NSProgressIndicator, NSProgressIndicatorStyle, NSResponder,
    NSScrollView, NSSearchField, NSSearchFieldDelegate, NSStackView, NSStackViewDistribution,
    NSStackViewGravity, NSTextAlignment, NSTextField, NSTextFieldDelegate, NSTitlePosition,
    NSToolbar, NSToolbarDelegate, NSToolbarDisplayMode, NSToolbarFlexibleSpaceItemIdentifier,
    NSToolbarItem, NSToolbarItemIdentifier, NSUserInterfaceLayoutOrientation, NSView, NSWindow,
    NSWindowToolbarStyle, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSBundle, NSCopying, NSDictionary, NSEdgeInsets, NSPoint, NSRect, NSSize, NSString,
};

use crate::model::Action;
use crate::view::{AppRow, Button, El, Focus, Screen, StepItem, Tone, ToolbarState};

#[link(name = "UniformTypeIdentifiers", kind = "framework")]
unsafe extern "C" {}

pub const CONTENT_W: f64 = 480.0;
pub const MARGIN: f64 = 20.0;
pub const WINDOW_W: f64 = CONTENT_W + 2.0 * MARGIN;
pub const MAX_CONTENT_H: f64 = 640.0;

const TB_INSTALL: &str = "app.toolbar.install";

pub struct Targets<'a> {
    pub mtm: MainThreadMarker,
    pub target: &'a AnyObject,
    pub search_delegate: &'a ProtocolObject<dyn NSSearchFieldDelegate>,
    pub text_delegate: &'a ProtocolObject<dyn NSTextFieldDelegate>,
    pub reduce_motion: bool,
}

struct StepView {
    icon: Retained<NSImageView>,
    spinner: Retained<NSProgressIndicator>,
    label: Retained<NSTextField>,
    detail: Retained<NSTextField>,
}

struct AppRowView {
    icon: Retained<NSImageView>,
    icon_path: Option<std::path::PathBuf>,
    name: Retained<NSTextField>,
    dot: Retained<NSImageView>,
    state_row: Retained<NSStackView>,
    state: Retained<NSTextField>,
    primary: Retained<NSButton>,
    more_btn: Retained<NSPopUpButton>,
    /// The app and the commands the menu was made for.
    more_app: String,
    more_sig: Vec<(isize, String, bool)>,
}

enum Row {
    Label(Retained<NSTextField>),
    Banner(Retained<NSTextField>, Vec<(Action, Retained<NSButton>)>),
    SetupHeader {
        title: Retained<NSTextField>,
        subtitle: Retained<NSTextField>,
    },
    Status {
        container: Retained<NSStackView>,
        icon: Retained<NSImageView>,
        title: Retained<NSTextField>,
        text: Retained<NSTextField>,
    },
    Issue {
        icon: Retained<NSImageView>,
        text: Retained<NSTextField>,
    },
    Steps(Vec<StepView>),
    /// The bar, its label, and whether its indeterminate animation runs.
    Progress(Retained<NSProgressIndicator>, Retained<NSTextField>, bool),
    Search(Retained<NSSearchField>),
    Key(Retained<NSTextField>),
    Buttons(Vec<(Action, Retained<NSButton>)>),
    Details {
        toggle: Retained<NSButton>,
        title_btn: Retained<NSButton>,
        text: Retained<NSTextField>,
    },
    AppList(Vec<AppRowView>),
    EmptyState {
        title: Retained<NSTextField>,
        text: Retained<NSTextField>,
        button: Retained<NSButton>,
    },
}

define_class!(
    // SAFETY: NSView may be subclassed; FlippedView adds no ivars and no Drop.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMFlippedView"]
    struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

struct ToolbarIvars {
    target: usize,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; ToolbarDelegate has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMToolbarDelegate"]
    #[ivars = ToolbarIvars]
    struct ToolbarDelegate;

    unsafe impl NSObjectProtocol for ToolbarDelegate {}

    unsafe impl NSToolbarDelegate for ToolbarDelegate {
        #[unsafe(method_id(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn item_for_identifier(
            &self,
            _toolbar: &NSToolbar,
            item_identifier: &NSToolbarItemIdentifier,
            _flag: bool,
        ) -> Option<Retained<NSToolbarItem>> {
            self.item(item_identifier)
        }

        #[unsafe(method_id(toolbarDefaultItemIdentifiers:))]
        fn default_identifiers(
            &self,
            _toolbar: &NSToolbar,
        ) -> Retained<NSArray<NSToolbarItemIdentifier>> {
            toolbar_items()
        }

        #[unsafe(method_id(toolbarAllowedItemIdentifiers:))]
        fn allowed_identifiers(
            &self,
            _toolbar: &NSToolbar,
        ) -> Retained<NSArray<NSToolbarItemIdentifier>> {
            toolbar_items()
        }
    }
);

/// Install, at the trailing edge.
fn toolbar_items() -> Retained<NSArray<NSToolbarItemIdentifier>> {
    // SAFETY: NSToolbarFlexibleSpaceItemIdentifier is an immutable AppKit constant.
    let flex = unsafe { NSToolbarFlexibleSpaceItemIdentifier };
    NSArray::from_slice(&[flex, &*ns(TB_INSTALL)])
}

impl ToolbarDelegate {
    fn item(&self, item_identifier: &NSToolbarItemIdentifier) -> Option<Retained<NSToolbarItem>> {
        let mtm = self.mtm();
        let id = item_identifier.to_string();
        let (label, sym, action) = match id.as_str() {
            TB_INSTALL => (crate::copy::INSTALL_BUTTON, "plus", Action::InstallApp),
            _ => return None,
        };
        let item =
            NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), item_identifier);
        item.setLabel(&ns(label));
        item.setPaletteLabel(&ns(label));
        item.setToolTip(Some(&ns(label)));
        item.setBordered(true);
        item.setAutovalidates(false);
        item.setTag(action.tag());
        if let Some(img) =
            NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(sym), Some(&ns(label)))
        {
            item.setImage(Some(&img));
        }
        let target = self.ivars().target as *const AnyObject;
        // SAFETY: target is the live app/capture delegate, which implements `onToolbar:`.
        unsafe {
            item.setTarget(Some(&*target));
            item.setAction(Some(sel!(onToolbar:)));
        }
        Some(item)
    }

    fn new(mtm: MainThreadMarker, target: &AnyObject) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ToolbarIvars {
            target: target as *const AnyObject as usize,
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// VMMate's data folder, where the only icons this app loads are (set once at start).
static ICON_HOME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub fn set_icon_home(home: &std::path::Path) {
    let _ = ICON_HOME.set(home.to_path_buf());
}

type IconKey = (std::path::PathBuf, u64);

thread_local! {
    /// Decoded icons by path and point size (each of VMMate's PNGs is decoded once).
    static ICONS: std::cell::RefCell<std::collections::HashMap<IconKey, Retained<NSImage>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// VMMate's icon, read from the bundle: right after the app is copied to the Mac the system's own
/// copy is still an empty placeholder, which is just when the setup window opens.
fn own_icon() -> Option<Retained<NSImage>> {
    NSBundle::mainBundle()
        .pathForResource_ofType(Some(&ns("vmmate")), Some(&ns("icns")))
        .and_then(|p| NSImage::initWithContentsOfFile(NSImage::alloc(), &p))
        // SAFETY: NSImageNameApplicationIcon is an immutable AppKit constant.
        .or_else(|| NSImage::imageNamed(unsafe { NSImageNameApplicationIcon }))
}

/// The system's generic application icon (`UTType` `com.apple.application-bundle`).
fn generic_app_icon() -> Retained<NSImage> {
    if let Some(cls) = objc2::runtime::AnyClass::get(c"UTType") {
        // SAFETY: UniformTypeIdentifiers is linked above; `typeWithIdentifier:` returns an
        // autoreleased UTType or nil, and `iconForContentType:` returns an autoreleased NSImage
        // which `Retained::retain` retains.
        let img = unsafe {
            let ut: *mut AnyObject = msg_send![
                cls,
                typeWithIdentifier: &*ns("com.apple.application-bundle")
            ];
            if ut.is_null() {
                None
            } else {
                let ws = NSWorkspace::sharedWorkspace();
                let ptr: *mut NSImage = msg_send![&*ws, iconForContentType: ut];
                Retained::retain(ptr)
            }
        };
        if let Some(img) = img {
            return img;
        }
    }
    // SAFETY: NSImageNameApplicationIcon is an immutable AppKit constant.
    NSImage::imageNamed(unsafe { NSImageNameApplicationIcon })
        .unwrap_or_else(|| NSImage::initWithSize(NSImage::alloc(), NSSize::new(32.0, 32.0)))
}

/// An app's icon at `size` points, or the generic application icon. Only VMMate's own PNG
/// (re-encoded by the controller from the program's icon, its size checked before it is
/// decoded: `apps::icon_png`) is ever loaded; a guest's `.ico` never reaches ImageIO here.
pub fn app_image(path: Option<&std::path::Path>, size: f64) -> Retained<NSImage> {
    let key = path.map(|p| (p.to_path_buf(), size.to_bits()));
    if let Some(k) = &key
        && let Some(img) = ICONS.with(|c| c.borrow().get(k).cloned())
    {
        return img;
    }
    let img = path
        .zip(ICON_HOME.get())
        .and_then(|(p, home)| crate::apps::icon_png(home, p))
        .and_then(|png| {
            let data = objc2_foundation::NSData::with_bytes(&png);
            NSImage::initWithData(NSImage::alloc(), &data)
        })
        .filter(|i| {
            let s = i.size();
            s.width > 0.0 && s.width <= 256.0 && s.height > 0.0 && s.height <= 256.0
        });
    let ours = img.is_some();
    // A copy: the system's icon is shared, and the size below would change it everywhere.
    let img = img.unwrap_or_else(|| generic_app_icon().copy());
    img.setSize(NSSize::new(size, size));
    if ours && let Some(k) = key {
        ICONS.with(|c| {
            let mut c = c.borrow_mut();
            if c.len() > 256 {
                c.clear();
            }
            c.insert(k, img.clone());
        });
    }
    img
}

/// Configure an SF Symbol at `point_size` and `weight`, optionally tinted with `color`.
pub(super) fn symbol_image(
    name: &str,
    point_size: f64,
    weight: NSFontWeight,
    color: Option<&NSColor>,
) -> Option<Retained<NSImage>> {
    if name.is_empty() {
        return None;
    }
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), None)?;
    let size_cfg =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(point_size, weight);
    let cfg = match color {
        Some(c) => size_cfg.configurationByApplyingConfiguration(
            &NSImageSymbolConfiguration::configurationWithHierarchicalColor(c),
        ),
        None => size_cfg,
    };
    base.imageWithSymbolConfiguration(&cfg).or(Some(base))
}

/// Keep a decorative image from VoiceOver, which reads the image view's cell, not the view.
fn hide_image(v: &NSImageView) {
    v.setAccessibilityElement(false);
    if let Some(cell) = v.cell() {
        cell.setAccessibilityElement(false);
    }
}

/// A rounded group container (`controlBackgroundColor` fill, `separatorColor` border, radius 10).
pub(super) fn rounded_group_box(mtm: MainThreadMarker, width_pt: f64) -> Retained<NSBox> {
    let b = NSBox::new(mtm);
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setFillColor(&NSColor::controlBackgroundColor());
    b.setBorderColor(&NSColor::separatorColor());
    b.setBorderWidth(1.0);
    b.setCornerRadius(10.0);
    b.setContentViewMargins(NSSize::new(0.0, 0.0));
    width(&b, width_pt);
    b
}

/// Put `content` in a [`rounded_group_box`]. `NSBox` does not size itself to a content view laid out
/// with constraints, so the edges are pinned here.
pub(super) fn fill_group(group: &NSBox, content: &NSView) {
    content.setTranslatesAutoresizingMaskIntoConstraints(false);
    group.addSubview(content);
    for c in [
        content
            .topAnchor()
            .constraintEqualToAnchor(&group.topAnchor()),
        content
            .bottomAnchor()
            .constraintEqualToAnchor(&group.bottomAnchor()),
        content
            .leadingAnchor()
            .constraintEqualToAnchor(&group.leadingAnchor()),
        content
            .trailingAnchor()
            .constraintEqualToAnchor(&group.trailingAnchor()),
    ] {
        c.setActive(true);
    }
}

/// Keep `views` at least `pad` points from the top and bottom of `row`, and `last` at its trailing
/// edge. A centred stack view treats its own insets as a preference and lets tall views eat them.
pub(super) fn pin_row(row: &NSView, views: &[&NSView], last: &NSView, pad: f64) {
    for v in views {
        v.topAnchor()
            .constraintGreaterThanOrEqualToAnchor_constant(&row.topAnchor(), pad)
            .setActive(true);
        v.bottomAnchor()
            .constraintLessThanOrEqualToAnchor_constant(&row.bottomAnchor(), -pad)
            .setActive(true);
    }
    last.trailingAnchor()
        .constraintEqualToAnchor_constant(&row.trailingAnchor(), -12.0)
        .setActive(true);
}

/// A 1 pt horizontal separator line inset on the leading edge by `leading_inset` points.
pub(super) fn inset_separator(
    mtm: MainThreadMarker,
    width_pt: f64,
    leading_inset: f64,
) -> Retained<NSView> {
    let container = NSView::new(mtm);
    container.setTranslatesAutoresizingMaskIntoConstraints(false);
    width(&container, width_pt);
    container
        .heightAnchor()
        .constraintEqualToConstant(1.0)
        .setActive(true);
    let line = NSBox::new(mtm);
    line.setTranslatesAutoresizingMaskIntoConstraints(false);
    line.setBoxType(NSBoxType::Custom);
    line.setTitlePosition(NSTitlePosition::NoTitle);
    line.setFillColor(&NSColor::separatorColor());
    line.setBorderWidth(0.0);
    container.addSubview(&line);
    line.leadingAnchor()
        .constraintEqualToAnchor_constant(&container.leadingAnchor(), leading_inset)
        .setActive(true);
    line.trailingAnchor()
        .constraintEqualToAnchor(&container.trailingAnchor())
        .setActive(true);
    line.topAnchor()
        .constraintEqualToAnchor(&container.topAnchor())
        .setActive(true);
    line.bottomAnchor()
        .constraintEqualToAnchor(&container.bottomAnchor())
        .setActive(true);
    container
}

pub struct Ui {
    doc: Retained<FlippedView>,
    stack: Retained<NSStackView>,
    toolbar: Option<(Retained<NSToolbar>, Retained<ToolbarDelegate>)>,
    toolbar_shown: bool,
    key: Vec<String>,
    rows: Vec<Row>,
}

pub(super) fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

pub(super) fn font(style: &NSFontTextStyle) -> Retained<NSFont> {
    // SAFETY: an empty options dictionary is valid for every text style.
    unsafe { NSFont::preferredFontForTextStyle_options(style, &NSDictionary::new()) }
}

pub(super) fn stack(mtm: MainThreadMarker, vertical: bool, spacing: f64) -> Retained<NSStackView> {
    let s = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
    s.setOrientation(if vertical {
        NSUserInterfaceLayoutOrientation::Vertical
    } else {
        NSUserInterfaceLayoutOrientation::Horizontal
    });
    s.setAlignment(if vertical {
        NSLayoutAttribute::Leading
    } else {
        NSLayoutAttribute::FirstBaseline
    });
    s.setSpacing(spacing);
    s
}

pub(super) fn label(
    mtm: MainThreadMarker,
    text: &str,
    style: &NSFontTextStyle,
) -> Retained<NSTextField> {
    let l = NSTextField::wrappingLabelWithString(&ns(text), mtm);
    l.setFont(Some(&font(style)));
    l.setPreferredMaxLayoutWidth(CONTENT_W);
    l.setSelectable(true);
    l
}

fn status_symbol_color(t: Tone) -> Retained<NSColor> {
    match t {
        Tone::Normal => NSColor::secondaryLabelColor(),
        Tone::Success => NSColor::systemGreenColor(),
        Tone::Warning => NSColor::systemOrangeColor(),
        Tone::Failure => NSColor::systemRedColor(),
    }
}

fn button(t: &Targets, b: &Button) -> Retained<NSButton> {
    // SAFETY: the target is the app/capture delegate, alive for the whole app; `onAction:` exists.
    let btn = unsafe {
        NSButton::buttonWithTitle_target_action(
            &ns(&b.title),
            Some(t.target),
            Some(sel!(onAction:)),
            t.mtm,
        )
    };
    btn.setTag(b.action.tag());
    update_button(&btn, b);
    btn
}

fn update_button(btn: &NSButton, b: &Button) {
    btn.setTitle(&ns(&b.title));
    btn.setEnabled(b.enabled);
    // Return = primary (6A); the system draws it in the accent colour.
    btn.setKeyEquivalent(&ns(if b.primary { "\r" } else { "" }));
    btn.setBezelStyle(NSBezelStyle::Push);
}

pub(super) fn width(v: &NSView, w: f64) {
    v.widthAnchor().constraintEqualToConstant(w).setActive(true);
}

pub(super) fn height(v: &NSView, h: f64) {
    v.heightAnchor()
        .constraintEqualToConstant(h)
        .setActive(true);
}

fn spinner(t: &Targets) -> Retained<NSProgressIndicator> {
    let p = NSProgressIndicator::new(t.mtm);
    p.setStyle(NSProgressIndicatorStyle::Spinning);
    p.setControlSize(NSControlSize::Small);
    p.setDisplayedWhenStopped(false);
    p
}

fn set_spinning(p: &NSProgressIndicator, on: bool, reduce_motion: bool) {
    p.setHidden(!on);
    // SAFETY: plain AppKit calls on the main thread.
    unsafe {
        if on && !reduce_motion {
            p.startAnimation(None);
        } else {
            p.stopAnimation(None);
        }
    }
}

fn row_key(e: &El) -> String {
    match e {
        El::Buttons(b) => format!(
            "buttons:{}",
            b.iter()
                .map(|b| b.action.tag().to_string())
                .collect::<Vec<_>>()
                .join(",")
        ),
        El::Banner { button, .. } => format!("banner:{}", button.is_some()),
        El::Steps { items, .. } => format!("steps:{}", items.len()),
        El::AppList(rows) => format!("app-list:{}", rows.len()),
        e => e.kind().to_string(),
    }
}

impl Ui {
    pub fn new(window: &NSWindow, mtm: MainThreadMarker) -> Ui {
        let initial = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WINDOW_W, 120.0));
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), initial);
        scroll.setHasVerticalScroller(true);
        scroll.setHasHorizontalScroller(false);
        scroll.setAutohidesScrollers(true);
        scroll.setDrawsBackground(false);
        scroll.setBorderType(NSBorderType::NoBorder);

        // SAFETY: FlippedView inherits NSView's designated initializer `initWithFrame:`.
        let doc: Retained<FlippedView> =
            unsafe { msg_send![FlippedView::alloc(mtm), initWithFrame: initial] };

        let s = stack(mtm, true, 16.0);
        s.setTranslatesAutoresizingMaskIntoConstraints(false);
        s.setEdgeInsets(NSEdgeInsets {
            top: MARGIN,
            left: MARGIN,
            bottom: MARGIN,
            right: MARGIN,
        });
        s.setHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
        doc.addSubview(&s);
        s.topAnchor()
            .constraintEqualToAnchor(&doc.topAnchor())
            .setActive(true);
        s.leadingAnchor()
            .constraintEqualToAnchor(&doc.leadingAnchor())
            .setActive(true);
        s.trailingAnchor()
            .constraintEqualToAnchor(&doc.trailingAnchor())
            .setActive(true);
        width(&s, WINDOW_W);

        scroll.setDocumentView(Some(&doc));
        window.setContentView(Some(&scroll));
        Ui {
            doc,
            stack: s,
            toolbar: None,
            toolbar_shown: false,
            key: vec![],
            rows: vec![],
        }
    }

    /// The height the rows need; updates the scroll document view's height to match.
    pub fn fitting_height(&self) -> f64 {
        self.stack.layoutSubtreeIfNeeded();
        let h = self.stack.fittingSize().height.ceil().max(1.0);
        self.doc.setFrameSize(NSSize::new(WINDOW_W, h));
        h
    }

    fn sync_toolbar(&mut self, window: &NSWindow, state: Option<ToolbarState>, t: &Targets) {
        match state {
            Some(st) => {
                if self.toolbar.is_none() {
                    let del = ToolbarDelegate::new(t.mtm, t.target);
                    let tb = NSToolbar::initWithIdentifier(
                        NSToolbar::alloc(t.mtm),
                        &ns("VMMateAppsToolbar"),
                    );
                    tb.setDisplayMode(NSToolbarDisplayMode::IconOnly);
                    tb.setAllowsUserCustomization(false);
                    tb.setAllowsDisplayModeCustomization(false);
                    tb.setDelegate(Some(ProtocolObject::from_ref(&*del)));
                    self.toolbar = Some((tb, del));
                }
                if !self.toolbar_shown
                    && let Some((tb, _)) = &self.toolbar
                {
                    window.setToolbarStyle(NSWindowToolbarStyle::Unified);
                    window.setToolbar(Some(tb));
                    self.toolbar_shown = true;
                }
                if let Some((tb, _)) = &self.toolbar {
                    for item in tb.items().iter() {
                        if item.itemIdentifier().to_string() == TB_INSTALL {
                            item.setEnabled(st.install_enabled);
                        }
                    }
                }
            }
            None => {
                if self.toolbar_shown {
                    window.setToolbar(None);
                    self.toolbar_shown = false;
                }
            }
        }
    }

    /// The primary button, if shown.
    fn primary(&self) -> Option<&Retained<NSButton>> {
        self.rows.iter().find_map(|r| match r {
            Row::Buttons(b) | Row::Banner(_, b) => b
                .iter()
                .find(|(_, b)| b.keyEquivalent().to_string() == "\r")
                .map(|(_, b)| b),
            Row::EmptyState { button, .. } if button.keyEquivalent().to_string() == "\r" => {
                Some(button)
            }
            _ => None,
        })
    }

    fn focus_responder(&self, focus: Focus) -> Option<Retained<NSResponder>> {
        match focus {
            Focus::Value => self.rows.iter().find_map(|r| match r {
                Row::Search(field) => Some(Retained::into_super(Retained::into_super(
                    Retained::into_super(Retained::into_super(field.clone())),
                ))),
                Row::Key(field) => Some(Retained::into_super(Retained::into_super(
                    Retained::into_super(field.clone()),
                ))),
                _ => None,
            }),
            Focus::Primary => self.primary().map(|b| {
                Retained::into_super(Retained::into_super(Retained::into_super(b.clone())))
            }),
        }
    }

    /// Render; returns true when the rows were rebuilt.
    pub fn render(&mut self, window: &NSWindow, screen: &Screen, t: &Targets) -> bool {
        if window.title().to_string() != screen.title {
            window.setTitle(&ns(&screen.title));
        }
        self.sync_toolbar(window, screen.toolbar, t);

        let key: Vec<String> = screen.els.iter().map(row_key).collect();
        let rebuilt = key != self.key;
        if rebuilt {
            for v in self.stack.arrangedSubviews().iter() {
                self.stack.removeArrangedSubview(&v);
                v.removeFromSuperview();
            }
            self.rows = screen.els.iter().map(|e| self.build(e, t)).collect();
            self.apply_spacing(&screen.els);
            self.key = key;
        }
        for (row, el) in self.rows.iter_mut().zip(&screen.els) {
            update(row, el, t);
        }
        if rebuilt {
            self.doc.scrollPoint(NSPoint::new(0.0, 0.0));
            window.recalculateKeyViewLoop();
            if let Some(focus) = screen.focus
                && let Some(r) = self.focus_responder(focus)
            {
                window.makeFirstResponder(Some(&r));
            }
        }
        rebuilt
    }

    /// 8 pt within a group, 16–20 pt between groups.
    fn apply_spacing(&self, els: &[El]) {
        let views = self.stack.arrangedSubviews();
        for i in 0..els.len().saturating_sub(1) {
            let Some(view) = views.iter().nth(i) else {
                continue;
            };
            let spacing = match (&els[i], &els[i + 1]) {
                (_, El::Buttons(_)) => 20.0,
                (
                    El::Title(_) | El::IssueRow { .. },
                    El::Text(_) | El::Muted(_) | El::IssueRow { .. },
                )
                | (El::Text(_) | El::Muted(_), El::Text(_) | El::Muted(_))
                | (El::Status { .. }, El::Text(_) | El::Muted(_)) => 8.0,
                _ => 16.0,
            };
            self.stack.setCustomSpacing_afterView(spacing, &view);
        }
    }

    fn add(&self, v: &NSView) {
        self.stack.addArrangedSubview(v);
    }

    fn build(&self, e: &El, t: &Targets) -> Row {
        let mtm = t.mtm;
        match e {
            El::SetupHeader { title, subtitle } => {
                let row = stack(mtm, false, 16.0);
                row.setAlignment(NSLayoutAttribute::CenterY);
                let icon = NSImageView::new(mtm);
                width(&icon, 64.0);
                height(&icon, 64.0);
                icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
                if let Some(img) = own_icon() {
                    icon.setImage(Some(&img));
                }
                hide_image(&icon);

                let col = stack(mtm, true, 4.0);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let title_lbl = label(mtm, title, unsafe { NSFontTextStyleTitle2 });
                title_lbl.setPreferredMaxLayoutWidth(CONTENT_W - 80.0);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let sub_lbl = label(mtm, subtitle, unsafe { NSFontTextStyleCallout });
                sub_lbl.setTextColor(Some(&NSColor::secondaryLabelColor()));
                sub_lbl.setPreferredMaxLayoutWidth(CONTENT_W - 80.0);
                col.addArrangedSubview(&title_lbl);
                col.addArrangedSubview(&sub_lbl);

                row.addArrangedSubview(&icon);
                row.addArrangedSubview(&col);
                width(&row, CONTENT_W);
                self.add(&row);
                Row::SetupHeader {
                    title: title_lbl,
                    subtitle: sub_lbl,
                }
            }
            El::Status { .. } => {
                let row = stack(mtm, false, 12.0);
                row.setAlignment(NSLayoutAttribute::Top);
                let icon = NSImageView::new(mtm);
                width(&icon, 36.0);
                height(&icon, 36.0);
                icon.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                hide_image(&icon);

                let col = stack(mtm, true, 4.0);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let title_lbl = label(mtm, "", unsafe { NSFontTextStyleTitle2 });
                title_lbl.setTextColor(Some(&NSColor::labelColor()));
                title_lbl.setPreferredMaxLayoutWidth(CONTENT_W - 48.0);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let text_lbl = label(mtm, "", unsafe { NSFontTextStyleBody });
                text_lbl.setTextColor(Some(&NSColor::secondaryLabelColor()));
                text_lbl.setPreferredMaxLayoutWidth(CONTENT_W - 48.0);
                col.addArrangedSubview(&title_lbl);
                col.addArrangedSubview(&text_lbl);

                row.addArrangedSubview(&icon);
                row.addArrangedSubview(&col);
                width(&row, CONTENT_W);
                self.add(&row);
                Row::Status {
                    container: row,
                    icon,
                    title: title_lbl,
                    text: text_lbl,
                }
            }
            El::IssueRow { .. } => {
                let row = stack(mtm, false, 10.0);
                row.setAlignment(NSLayoutAttribute::Top);
                let icon = NSImageView::new(mtm);
                width(&icon, 20.0);
                height(&icon, 20.0);
                icon.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                hide_image(&icon);

                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let text_lbl = label(mtm, "", unsafe { NSFontTextStyleBody });
                text_lbl.setTextColor(Some(&NSColor::labelColor()));
                text_lbl.setPreferredMaxLayoutWidth(CONTENT_W - 30.0);

                row.addArrangedSubview(&icon);
                row.addArrangedSubview(&text_lbl);
                width(&row, CONTENT_W);
                self.add(&row);
                Row::Issue {
                    icon,
                    text: text_lbl,
                }
            }
            El::Title(s) => {
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let l = label(mtm, s, unsafe { NSFontTextStyleTitle2 });
                self.add(&l);
                Row::Label(l)
            }
            El::Text(s) => {
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let l = label(mtm, s, unsafe { NSFontTextStyleBody });
                self.add(&l);
                Row::Label(l)
            }
            El::Muted(s) => {
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let l = label(mtm, s, unsafe { NSFontTextStyleCallout });
                l.setTextColor(Some(&NSColor::secondaryLabelColor()));
                self.add(&l);
                Row::Label(l)
            }
            El::Banner { text, button: b } => {
                let row = stack(mtm, false, 8.0);
                row.setAlignment(NSLayoutAttribute::CenterY);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let l = label(mtm, text, unsafe { NSFontTextStyleCallout });
                l.setPreferredMaxLayoutWidth(CONTENT_W - 180.0);
                row.addView_inGravity(&l, NSStackViewGravity::Leading);
                let mut bs = vec![];
                if let Some(b) = b {
                    let btn = button(t, b);
                    row.addView_inGravity(&btn, NSStackViewGravity::Trailing);
                    bs.push((b.action, btn));
                }
                width(&row, CONTENT_W);
                self.add(&row);
                Row::Banner(l, bs)
            }
            El::Steps { items, .. } => {
                let col = stack(mtm, true, 8.0);
                width(&col, CONTENT_W);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let body_size = font(unsafe { NSFontTextStyleBody }).pointSize();
                let mut rows = Vec::with_capacity(items.len());
                for _ in items {
                    let row = stack(mtm, false, 8.0);
                    row.setAlignment(NSLayoutAttribute::CenterY);
                    width(&row, CONTENT_W);

                    let slot = NSView::new(mtm);
                    slot.setTranslatesAutoresizingMaskIntoConstraints(false);
                    width(&slot, 18.0);
                    height(&slot, 18.0);

                    let icon = NSImageView::new(mtm);
                    icon.setTranslatesAutoresizingMaskIntoConstraints(false);
                    width(&icon, 16.0);
                    height(&icon, 16.0);
                    icon.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                    hide_image(&icon);

                    let sp = spinner(t);
                    sp.setTranslatesAutoresizingMaskIntoConstraints(false);
                    width(&sp, 16.0);
                    height(&sp, 16.0);
                    sp.setAccessibilityElement(false);

                    slot.addSubview(&icon);
                    slot.addSubview(&sp);
                    icon.centerXAnchor()
                        .constraintEqualToAnchor(&slot.centerXAnchor())
                        .setActive(true);
                    icon.centerYAnchor()
                        .constraintEqualToAnchor(&slot.centerYAnchor())
                        .setActive(true);
                    sp.centerXAnchor()
                        .constraintEqualToAnchor(&slot.centerXAnchor())
                        .setActive(true);
                    sp.centerYAnchor()
                        .constraintEqualToAnchor(&slot.centerYAnchor())
                        .setActive(true);

                    let l = NSTextField::labelWithString(&ns(""), mtm);
                    // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                    l.setFont(Some(&font(unsafe { NSFontTextStyleBody })));

                    let d = NSTextField::labelWithString(&ns(""), mtm);
                    d.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
                        body_size,
                        // SAFETY: reads AppKit's NSFontWeightRegular constant.
                        unsafe { NSFontWeightRegular },
                    )));
                    d.setTextColor(Some(&NSColor::secondaryLabelColor()));
                    d.setAccessibilityElement(false);

                    row.addView_inGravity(&slot, NSStackViewGravity::Leading);
                    row.addView_inGravity(&l, NSStackViewGravity::Leading);
                    row.addView_inGravity(&d, NSStackViewGravity::Trailing);
                    col.addArrangedSubview(&row);
                    rows.push(StepView {
                        icon,
                        spinner: sp,
                        label: l,
                        detail: d,
                    });
                }
                self.add(&col);
                Row::Steps(rows)
            }
            El::Progress { .. } => {
                let col = stack(mtm, true, 6.0);
                let p = NSProgressIndicator::new(mtm);
                p.setStyle(NSProgressIndicatorStyle::Bar);
                p.setMinValue(0.0);
                p.setMaxValue(1.0);
                width(&p, CONTENT_W);
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let l = label(mtm, "", unsafe { NSFontTextStyleCallout });
                l.setTextColor(Some(&NSColor::secondaryLabelColor()));
                col.addArrangedSubview(&p);
                col.addArrangedSubview(&l);
                self.add(&col);
                Row::Progress(p, l, false)
            }
            El::SearchField {
                text,
                placeholder,
                a11y,
            } => {
                let f = NSSearchField::new(mtm);
                f.setStringValue(&ns(text));
                f.setPlaceholderString(Some(&ns(placeholder)));
                f.setAccessibilityLabel(Some(&ns(a11y)));
                f.setSendsSearchStringImmediately(true);
                if let Some(cell) = f.cell() {
                    cell.setSendsActionOnEndEditing(false);
                }
                // SAFETY: the delegate and target live as long as the app; `onSearch:` exists.
                unsafe {
                    f.setDelegate(Some(t.search_delegate));
                    f.setTarget(Some(t.target));
                    f.setAction(Some(sel!(onSearch:)));
                }
                width(&f, CONTENT_W);
                self.add(&f);
                Row::Search(f)
            }
            El::KeyField {
                text,
                placeholder,
                a11y,
            } => {
                let f = NSTextField::textFieldWithString(&ns(text), mtm);
                f.setUsesSingleLineMode(true);
                if let Some(cell) = f.cell() {
                    cell.setWraps(false);
                    cell.setScrollable(true);
                }
                f.setPlaceholderString(Some(&ns(placeholder)));
                f.setAccessibilityLabel(Some(&ns(a11y)));
                // SAFETY: the delegate lives as long as the app.
                unsafe {
                    f.setDelegate(Some(t.text_delegate));
                }
                width(&f, CONTENT_W);
                self.add(&f);
                Row::Key(f)
            }
            El::Buttons(bs) => {
                let row = stack(mtm, false, 8.0);
                let mut v = vec![];
                for b in bs {
                    let btn = button(t, b);
                    // Reading the terms, reporting a problem or finding a lost key answers nothing: apart from the rest.
                    let side = if matches!(
                        b.action,
                        Action::ConsentTerms | Action::ReportInstall | Action::LicenceFindKey
                    ) {
                        NSStackViewGravity::Leading
                    } else {
                        NSStackViewGravity::Trailing
                    };
                    row.addView_inGravity(&btn, side);
                    v.push((b.action, btn));
                }
                width(&row, CONTENT_W);
                self.add(&row);
                Row::Buttons(v)
            }
            El::Details { title, .. } => {
                let col = stack(mtm, true, 6.0);
                let header = stack(mtm, false, 4.0);
                header.setAlignment(NSLayoutAttribute::CenterY);

                // SAFETY: target is the live app/capture delegate; `onAction:` exists.
                let toggle = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &ns(""),
                        Some(t.target),
                        Some(sel!(onAction:)),
                        mtm,
                    )
                };
                toggle.setButtonType(NSButtonType::PushOnPushOff);
                toggle.setBezelStyle(NSBezelStyle::Disclosure);
                toggle.setTag(Action::ToggleDetails.tag());

                // SAFETY: target is the live app/capture delegate; `onAction:` exists.
                let title_btn = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &ns(title),
                        Some(t.target),
                        Some(sel!(onAction:)),
                        mtm,
                    )
                };
                title_btn.setBordered(false);
                title_btn.setRefusesFirstResponder(true);
                title_btn.setAccessibilityElement(false);
                title_btn.setTag(Action::ToggleDetails.tag());
                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                title_btn.setFont(Some(&font(unsafe { NSFontTextStyleCallout })));

                header.addArrangedSubview(&toggle);
                header.addArrangedSubview(&title_btn);

                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let text = label(mtm, "", unsafe { NSFontTextStyleCallout });
                text.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(
                    11.0,
                    // SAFETY: reads AppKit's NSFontWeightRegular constant.
                    unsafe { NSFontWeightRegular },
                )));
                text.setTextColor(Some(&NSColor::secondaryLabelColor()));
                text.setSelectable(true);
                col.addArrangedSubview(&header);
                col.addArrangedSubview(&text);
                self.add(&col);
                Row::Details {
                    toggle,
                    title_btn,
                    text,
                }
            }
            El::AppList(app_rows) => {
                let group = rounded_group_box(mtm, CONTENT_W);
                let list = stack(mtm, true, 0.0);
                list.setEdgeInsets(NSEdgeInsets {
                    top: 0.0,
                    left: 0.0,
                    bottom: 0.0,
                    right: 0.0,
                });
                width(&list, CONTENT_W);

                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let body_size = font(unsafe { NSFontTextStyleBody }).pointSize();
                // SAFETY: reads AppKit's NSFontWeightMedium constant.
                let name_font =
                    NSFont::systemFontOfSize_weight(body_size, unsafe { NSFontWeightMedium });
                let dot_img = symbol_image(
                    "circle.fill",
                    8.0,
                    // SAFETY: reads AppKit's NSFontWeightRegular constant.
                    unsafe { NSFontWeightRegular },
                    Some(&NSColor::systemGreenColor()),
                );
                let more_img = symbol_image(
                    "ellipsis.circle",
                    16.0,
                    // SAFETY: reads AppKit's NSFontWeightRegular constant.
                    unsafe { NSFontWeightRegular },
                    None,
                )
                .unwrap_or_else(|| {
                    NSImage::initWithSize(NSImage::alloc(), NSSize::new(16.0, 16.0))
                });

                let mut views = Vec::with_capacity(app_rows.len());
                for (idx, r) in app_rows.iter().enumerate() {
                    if idx > 0 {
                        // Separator inset to the app name text: 12 pt padding + 40 pt icon + 12 pt gap = 64 pt.
                        let sep = inset_separator(mtm, CONTENT_W, 64.0);
                        list.addArrangedSubview(&sep);
                    }
                    let row = stack(mtm, false, 12.0);
                    row.setAlignment(NSLayoutAttribute::CenterY);
                    row.setEdgeInsets(NSEdgeInsets {
                        top: 10.0,
                        left: 12.0,
                        bottom: 10.0,
                        right: 12.0,
                    });
                    width(&row, CONTENT_W);

                    let icon = NSImageView::new(mtm);
                    width(&icon, 40.0);
                    height(&icon, 40.0);
                    icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
                    hide_image(&icon);

                    let info = stack(mtm, true, 2.0);
                    let name = NSTextField::wrappingLabelWithString(&ns(""), mtm);
                    name.setFont(Some(&name_font));
                    name.setTextColor(Some(&NSColor::labelColor()));
                    name.setPreferredMaxLayoutWidth(CONTENT_W - 225.0);
                    name.setSelectable(true);

                    let state_row = stack(mtm, false, 5.0);
                    state_row.setAlignment(NSLayoutAttribute::CenterY);
                    let dot = NSImageView::new(mtm);
                    width(&dot, 8.0);
                    height(&dot, 8.0);
                    dot.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                    dot.setImage(dot_img.as_deref());
                    dot.setContentTintColor(Some(&NSColor::systemGreenColor()));
                    hide_image(&dot);

                    // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                    let state = label(mtm, "", unsafe { NSFontTextStyleCallout });
                    state.setTextColor(Some(&NSColor::secondaryLabelColor()));
                    // Room for the widest button, "Force Quit…".
                    state.setPreferredMaxLayoutWidth(CONTENT_W - 240.0);
                    state_row.addArrangedSubview(&dot);
                    state_row.addArrangedSubview(&state);

                    info.addArrangedSubview(&name);
                    info.addArrangedSubview(&state_row);

                    let primary = button(t, &r.primary);

                    let more_menu = NSMenu::new(mtm);
                    more_menu.setAutoenablesItems(false);
                    let more_btn =
                        NSPopUpButton::pullDownButtonWithImage_menu(&more_img, &more_menu);
                    more_btn.setBordered(false);
                    more_btn.setAutoenablesItems(false);
                    if let Some(cell) = more_btn.cell()
                        && let Ok(pop_cell) = cell.downcast::<NSPopUpButtonCell>()
                    {
                        pop_cell.setArrowPosition(NSPopUpArrowPosition::NoArrow);
                    }
                    width(&more_btn, 28.0);
                    height(&more_btn, 24.0);

                    let trailing = stack(mtm, false, 6.0);
                    trailing.setAlignment(NSLayoutAttribute::CenterY);
                    trailing.addArrangedSubview(&primary);
                    trailing.addArrangedSubview(&more_btn);

                    // Only the text column may stretch, so the buttons stay at the trailing edge
                    // whatever the state line says.
                    row.setDistribution(NSStackViewDistribution::Fill);
                    info.setHuggingPriority_forOrientation(
                        1.0,
                        NSLayoutConstraintOrientation::Horizontal,
                    );
                    trailing.setHuggingPriority_forOrientation(
                        999.0,
                        NSLayoutConstraintOrientation::Horizontal,
                    );
                    row.addArrangedSubview(&icon);
                    row.addArrangedSubview(&info);
                    row.addArrangedSubview(&trailing);
                    pin_row(&row, &[&icon, &info, &trailing], &trailing, 8.0);
                    list.addArrangedSubview(&row);

                    views.push(AppRowView {
                        icon,
                        icon_path: Some(std::path::PathBuf::from("\0unset")),
                        name,
                        dot,
                        state_row,
                        state,
                        primary,
                        more_btn,
                        more_app: String::new(),
                        more_sig: Vec::new(),
                    });
                }

                fill_group(&group, &list);
                self.add(&group);
                Row::AppList(views)
            }
            El::EmptyState {
                symbol,
                title,
                text,
                button: b,
            } => {
                let col = stack(mtm, true, 10.0);
                col.setAlignment(NSLayoutAttribute::CenterX);
                col.setEdgeInsets(NSEdgeInsets {
                    top: 24.0,
                    left: 24.0,
                    bottom: 24.0,
                    right: 24.0,
                });
                width(&col, CONTENT_W);

                let icon = NSImageView::new(mtm);
                width(&icon, 56.0);
                height(&icon, 56.0);
                icon.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                let sym_color = NSColor::secondaryLabelColor();
                if let Some(img) = symbol_image(
                    symbol,
                    48.0,
                    // SAFETY: reads AppKit's NSFontWeightRegular constant.
                    unsafe { NSFontWeightRegular },
                    Some(&sym_color),
                ) {
                    icon.setImage(Some(&img));
                }
                icon.setContentTintColor(Some(&sym_color));
                hide_image(&icon);

                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let title_lbl = label(mtm, title, unsafe { NSFontTextStyleTitle2 });
                title_lbl.setAlignment(NSTextAlignment::Center);
                title_lbl.setPreferredMaxLayoutWidth(CONTENT_W - 64.0);

                // SAFETY: reads an AppKit NSFontTextStyle constant (an immutable NSString static).
                let text_lbl = label(mtm, text, unsafe { NSFontTextStyleBody });
                text_lbl.setTextColor(Some(&NSColor::secondaryLabelColor()));
                text_lbl.setAlignment(NSTextAlignment::Center);
                text_lbl.setPreferredMaxLayoutWidth(CONTENT_W - 64.0);

                let btn = button(t, b);

                col.addArrangedSubview(&icon);
                col.addArrangedSubview(&title_lbl);
                col.addArrangedSubview(&text_lbl);
                col.addArrangedSubview(&btn);
                col.setCustomSpacing_afterView(16.0, &text_lbl);
                self.add(&col);
                Row::EmptyState {
                    title: title_lbl,
                    text: text_lbl,
                    button: btn,
                }
            }
        }
    }
}

pub(super) fn set_text(l: &NSTextField, s: &str) {
    if l.stringValue().to_string() != s {
        l.setStringValue(&ns(s));
    }
}

fn update_step(sv: &StepView, item: &StepItem, idx: usize, current: usize, t: &Targets) {
    set_text(&sv.label, &item.label);
    let color = if idx == current {
        NSColor::labelColor()
    } else {
        NSColor::secondaryLabelColor()
    };
    sv.label.setTextColor(Some(&color));

    if let Some(d) = &item.detail {
        set_text(&sv.detail, d);
        sv.detail.setHidden(false);
    } else {
        set_text(&sv.detail, "");
        sv.detail.setHidden(true);
    }

    if idx < current {
        set_spinning(&sv.spinner, false, t.reduce_motion);
        let green = NSColor::systemGreenColor();
        sv.icon.setImage(
            symbol_image(
                "checkmark.circle.fill",
                14.0,
                // SAFETY: reads AppKit's NSFontWeightMedium constant.
                unsafe { NSFontWeightMedium },
                Some(&green),
            )
            .as_deref(),
        );
        sv.icon.setContentTintColor(Some(&green));
        sv.icon.setHidden(false);
    } else if idx == current {
        if t.reduce_motion {
            set_spinning(&sv.spinner, false, true);
            let fg = NSColor::labelColor();
            sv.icon.setImage(
                symbol_image(
                    "ellipsis.circle",
                    14.0,
                    // SAFETY: reads AppKit's NSFontWeightRegular constant.
                    unsafe { NSFontWeightRegular },
                    Some(&fg),
                )
                .as_deref(),
            );
            sv.icon.setContentTintColor(Some(&fg));
            sv.icon.setHidden(false);
        } else {
            sv.icon.setHidden(true);
            set_spinning(&sv.spinner, true, false);
        }
    } else {
        set_spinning(&sv.spinner, false, t.reduce_motion);
        let tertiary = NSColor::tertiaryLabelColor();
        sv.icon.setImage(
            symbol_image(
                "circle",
                14.0,
                // SAFETY: reads AppKit's NSFontWeightRegular constant.
                unsafe { NSFontWeightRegular },
                Some(&tertiary),
            )
            .as_deref(),
        );
        sv.icon.setContentTintColor(Some(&tertiary));
        sv.icon.setHidden(false);
    }

    let full = match &item.detail {
        Some(d) => format!("{} ({d})", item.label),
        None => item.label.clone(),
    };
    sv.label.setAccessibilityLabel(Some(&ns(&if idx < current {
        format!("Done: {full}")
    } else if idx == current {
        format!("Current step: {full}")
    } else {
        format!("Next: {full}")
    })));
}

/// Remember the app `item` acts on, for the click (`menu_app`).
pub(super) fn set_menu_app(item: &NSMenuItem, id: &str) {
    // SAFETY: any object may be stored; the item retains it.
    unsafe { item.setRepresentedObject(Some(&ns(id))) };
}

fn update_app_row(view: &mut AppRowView, data: &AppRow, t: &Targets) {
    if view.icon_path != data.icon {
        view.icon
            .setImage(Some(&app_image(data.icon.as_deref(), 40.0)));
        view.icon_path = data.icon.clone();
    }
    set_text(&view.name, &data.name);
    view.dot.setHidden(!data.running);
    set_text(&view.state, &data.state);
    view.state_row.setHidden(data.state.is_empty());

    view.primary.setTag(data.primary.action.tag());
    update_button(&view.primary, &data.primary);
    view.primary.setAccessibilityLabel(Some(&ns(&format!(
        "{} {}",
        data.primary.title.trim_end_matches('…'),
        data.name
    ))));

    view.more_btn
        .setAccessibilityLabel(Some(&ns(&format!("More actions for {}", data.name))));
    view.more_btn.setHidden(data.more.is_empty());

    let sig: Vec<(isize, String, bool)> = data
        .more
        .iter()
        .map(|b| (b.action.tag(), b.title.clone(), b.enabled))
        .collect();
    if view.more_app != data.id || view.more_sig != sig {
        // A new menu: an open one keeps the commands, and the app, it was opened with.
        let menu = NSMenu::new(t.mtm);
        menu.setAutoenablesItems(false);
        // AppKit hides a pull-down menu's first item.
        let first = NSMenuItem::new(t.mtm);
        first.setHidden(true);
        menu.addItem(&first);
        for b in &data.more {
            // SAFETY: designated initializer; `onMenuAction:` exists on the delegate.
            let it = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(t.mtm),
                    &ns(&b.title),
                    Some(sel!(onMenuAction:)),
                    &ns(""),
                )
            };
            // SAFETY: the delegate outlives every menu item.
            unsafe { it.setTarget(Some(t.target)) };
            it.setTag(b.action.tag());
            it.setEnabled(b.enabled);
            set_menu_app(&it, &data.id);
            menu.addItem(&it);
        }
        view.more_btn.setMenu(Some(&menu));
        view.more_app = data.id.clone();
        view.more_sig = sig;
    }
}

fn update(row: &mut Row, el: &El, t: &Targets) {
    match (row, el) {
        (
            Row::SetupHeader { title, subtitle },
            El::SetupHeader {
                title: t1,
                subtitle: s1,
            },
        ) => {
            set_text(title, t1);
            set_text(subtitle, s1);
        }
        (
            Row::Status {
                container,
                icon,
                title,
                text,
            },
            El::Status {
                symbol,
                tone,
                title: t1,
                text: s1,
            },
        ) => {
            let empty = t1.is_empty() && s1.is_empty();
            container.setHidden(empty);
            if empty {
                return;
            }
            let sym_color = status_symbol_color(*tone);
            icon.setImage(
                symbol_image(
                    symbol,
                    30.0,
                    // SAFETY: reads AppKit's NSFontWeightRegular constant.
                    unsafe { NSFontWeightRegular },
                    Some(&sym_color),
                )
                .as_deref(),
            );
            icon.setContentTintColor(Some(&sym_color));
            hide_image(icon);

            set_text(title, t1);
            title.setTextColor(Some(&NSColor::labelColor()));
            match tone {
                Tone::Failure => title.setAccessibilityLabel(Some(&ns(&format!("Error: {t1}")))),
                Tone::Warning => title.setAccessibilityLabel(Some(&ns(&format!("Warning: {t1}")))),
                Tone::Success | Tone::Normal => title.setAccessibilityLabel(None),
            }

            set_text(text, s1);
            text.setHidden(s1.is_empty());
        }
        (
            Row::Issue { icon, text },
            El::IssueRow {
                symbol,
                tone,
                text: s1,
            },
        ) => {
            let sym_color = status_symbol_color(*tone);
            icon.setImage(
                symbol_image(
                    symbol,
                    16.0,
                    // SAFETY: reads AppKit's NSFontWeightMedium constant.
                    unsafe { NSFontWeightMedium },
                    Some(&sym_color),
                )
                .as_deref(),
            );
            icon.setContentTintColor(Some(&sym_color));
            set_text(text, s1);
        }
        (Row::Label(l), El::Title(s) | El::Text(s) | El::Muted(s)) => {
            set_text(l, s);
            l.setHidden(s.is_empty());
        }
        (Row::Banner(l, bs), El::Banner { text, button: b }) => {
            set_text(l, text);
            if let (Some((_, btn)), Some(b)) = (bs.first(), b) {
                update_button(btn, b);
            }
        }
        (Row::Steps(views), El::Steps { items, current }) => {
            for (i, (sv, item)) in views.iter().zip(items).enumerate() {
                update_step(sv, item, i, *current, t);
            }
        }
        (Row::Progress(p, l, animating), El::Progress { value, label: text }) => {
            match value {
                Some(v) => {
                    if *animating {
                        // SAFETY: plain AppKit call on the main thread.
                        unsafe { p.stopAnimation(None) };
                        *animating = false;
                    }
                    p.setIndeterminate(false);
                    p.setDoubleValue(*v);
                }
                None => {
                    if !p.isIndeterminate() {
                        p.setIndeterminate(true);
                    }
                    p.setHidden(false);
                    if !t.reduce_motion && !*animating {
                        // SAFETY: plain AppKit calls on the main thread.
                        unsafe {
                            p.setUsesThreadedAnimation(true);
                            p.startAnimation(None);
                        }
                        *animating = true;
                    }
                }
            }
            set_text(l, text);
            l.setHidden(text.is_empty());
        }
        (Row::Search(f), El::SearchField { text, a11y, .. }) => {
            // Never rewrite what the person is typing.
            if f.stringValue().to_string() != *text {
                f.setStringValue(&ns(text));
            }
            f.setAccessibilityLabel(Some(&ns(a11y)));
        }
        (Row::Key(f), El::KeyField { text, a11y, .. }) => {
            // Never rewrite what the person is typing.
            if f.stringValue().to_string() != *text {
                f.setStringValue(&ns(text));
            }
            f.setAccessibilityLabel(Some(&ns(a11y)));
        }
        (Row::Buttons(bs), El::Buttons(b)) => {
            for ((_, btn), b) in bs.iter().zip(b) {
                update_button(btn, b);
            }
        }
        (
            Row::Details {
                toggle,
                title_btn,
                text,
            },
            El::Details {
                title,
                text: t2,
                open,
            },
        ) => {
            toggle.setState(if *open { 1 } else { 0 });
            toggle.setAccessibilityLabel(Some(&ns(&format!(
                "{title}, {}",
                if *open { "expanded" } else { "collapsed" }
            ))));
            title_btn.setTitle(&ns(title));
            set_text(text, t2);
            text.setHidden(!*open);
        }
        (Row::AppList(views), El::AppList(rows)) => {
            for (v, r) in views.iter_mut().zip(rows) {
                update_app_row(v, r, t);
            }
        }
        (
            Row::EmptyState {
                title,
                text,
                button: btn,
            },
            El::EmptyState {
                title: t1,
                text: s1,
                button: b,
                ..
            },
        ) => {
            set_text(title, t1);
            set_text(text, s1);
            update_button(btn, b);
        }
        _ => {}
    }
}
