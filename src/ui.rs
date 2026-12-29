// Menu bar UI, following the mockup in the plan: OUTPUT, MIC, APPS, Reset all.
// App volume, mute and boost only edit settings.json (the engine thread does the audio),
// exactly like the command line. Output device and mic go straight to Core Audio.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{define_class, msg_send, sel, AllocAnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_audio::AudioObjectID;
use objc2_foundation::{MainThreadMarker, NSData, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRectEdge, NSSize, NSString};

use crate::audio::{default_output_device_uid, describe_processes};
use crate::devices::{self, Device, DeviceKind};
use crate::eq::{preset_by_index, preset_name_for, BAND_COUNT, BAND_LABELS, PRESET_GROUPS};
use crate::engine::{self, bundle_matches_app, has_visible_text, is_system_service};
use crate::login_item;
use crate::media_keys::MediaKeys;
use crate::settings::{self, chosen_device_counts, complete_priority, move_among_present, switch_to_multi, switch_to_single, toggle_in_multi, AppSettings, OutputRouting, Settings};
use crate::widgets::*;

pub static QUIT: AtomicBool = AtomicBool::new(false);

const POPOVER_WIDTH: f64 = 420.0;
const SETTINGS_WIDTH: f64 = 440.0;
const PADDING: f64 = 16.0;
const CARD_PADDING: f64 = 12.0;
/// How often the open popover looks at the output volume. Devices and apps are checked every
/// STRUCTURE_CHECK_EVERY ticks, because that check is heavier.
const WATCH_EVERY: f64 = 0.1;
const STRUCTURE_CHECK_EVERY: u32 = 10;
const SNAP_FROM: f64 = 97.0; // the mockup: a slider at 97% or more means 100%

struct ControllerIvars {
    settings_path: PathBuf,
    /// Menu item tag -> mic device id, filled when the mic menu opens.
    mics: RefCell<Vec<Device>>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    popover: OnceCell<Retained<NSPopover>>,
    /// The EQ panel of one app, a second popover next to the main one.
    eq_popover: RefCell<Option<Retained<NSPopover>>>,
    /// The output devices panel of one app (Single or Multi), a popover next to the main one like the EQ panel.
    device_popover: RefCell<Option<Retained<NSPopover>>>,
    /// The app that panel is for: bundle id and name.
    device_app: RefCell<(String, String)>,
    /// The Out button of each app card, to show the routing on it.
    output_buttons: RefCell<HashMap<String, Retained<FlatButton>>>,
    /// The app and sliders of the open EQ panel, for the preset menu.
    eq_key: RefCell<String>,
    eq_sliders: RefCell<Vec<Retained<BandSlider>>>,
    eq_preset_button: RefCell<Option<Retained<FlatButton>>>,
    engine_thread: RefCell<Option<JoinHandle<()>>>,
    settings_window: RefCell<Option<Retained<NSWindow>>>,
    /// The EQ button of each app card, to light it when the EQ stops being flat.
    eq_buttons: RefCell<HashMap<String, Retained<FlatButton>>>,
    /// What the open popover shows (devices and apps), to see when it is out of date.
    shown_signature: RefCell<String>,
    /// True while the popover is being watched for changes.
    watching: Cell<bool>,
    watch_ticks: Cell<u32>,
    /// The slider and percentage of the output volume, kept in step with the real volume while the popover is open.
    output_volume_ui: RefCell<Option<(Retained<FlatSlider>, Retained<NSTextField>)>>,
    /// Present while the volume keys are taken over (Settings: "Volume keys").
    media_keys: RefCell<Option<MediaKeys>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Controller has no Drop.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ControllerIvars]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    impl Controller {
        #[unsafe(method(togglePopover:))]
        fn toggle_popover(&self, _sender: &AnyObject) {
            self.toggle();
        }

        #[unsafe(method(micChosen:))]
        fn mic_chosen(&self, item: &NSMenuItem) {
            let chosen = self.ivars().mics.borrow().get(item.tag() as usize).cloned();
            if let Some(mic) = chosen {
                if let Err(message) = devices::set_default_input(mic.id) {
                    eprintln!("could not change mic: {message}");
                }
                remember_choice(&self.ivars().settings_path, &mic, false);
            }
            self.refresh_later();
        }

        #[unsafe(method(eqPresetChosen:))]
        fn eq_preset_chosen(&self, item: &NSMenuItem) {
            let Some((_, gains)) = preset_by_index(item.tag() as usize) else { return };
            let key = self.ivars().eq_key.borrow().clone();
            edit_app(&self.ivars().settings_path, &key, |app| app.set_eq_gains(gains));
            for (slider, gain) in self.ivars().eq_sliders.borrow().iter().zip(gains) {
                slider.set_value(gain as f64);
            }
            self.refresh_preset_label();
        }

        #[unsafe(method(showEqDebug))]
        fn show_eq_debug(&self) {
            if let Ok(key) = std::env::var("LARAS_SHOW_EQ") {
                self.show_eq(&key, &key);
            }
        }

        #[unsafe(method(showDevicesDebug))]
        fn show_devices_debug(&self) {
            if let Ok(key) = std::env::var("LARAS_SHOW_DEVICES") {
                self.show_devices(&key, &key);
            }
        }

        #[unsafe(method(refreshDevicePanel))]
        fn refresh_device_panel(&self) {
            self.rebuild_device_panel();
        }

        #[unsafe(method(showSettings))]
        fn show_settings_method(&self) {
            self.show_settings();
        }

        #[unsafe(method(refreshSettings))]
        fn refresh_settings(&self) {
            self.show_settings_content();
        }

        #[unsafe(method(watchPopover))]
        fn watch_popover(&self) {
            self.watch_popover_once();
        }

        #[unsafe(method(refresh))]
        fn refresh(&self) {
            if self.ivars().popover.get().is_some_and(|popover| popover.isShown()) {
                self.show_content();
            }
        }
    }
);

// ---------- small helpers ----------

fn fix_width(view: &NSView, width: f64) {
    view.widthAnchor().constraintEqualToConstant(width).setActive(true);
}

fn fix_size(view: &NSView, width: f64, height: f64) {
    fix_width(view, width);
    view.heightAnchor().constraintEqualToConstant(height).setActive(true);
}

fn vertical_stack(mtm: MainThreadMarker, spacing: f64) -> Retained<NSStackView> {
    let stack = NSStackView::new(mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setAlignment(NSLayoutAttribute::Leading);
    stack.setSpacing(spacing);
    stack
}

fn horizontal_stack(mtm: MainThreadMarker, spacing: f64) -> Retained<NSStackView> {
    let stack = NSStackView::new(mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    stack.setAlignment(NSLayoutAttribute::CenterY);
    stack.setSpacing(spacing);
    stack
}

fn section_label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    label(mtm, text, 11.0, true, MUTED_TEXT)
}

/// Loads settings, applies one change, saves. The engine notices the file change.
fn edit_settings(path: &Path, change: impl FnOnce(&mut Settings)) {
    let mut settings = match settings::load(path) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("not saving: {message}");
            return;
        }
    };
    change(&mut settings);
    if let Err(message) = settings::save(path, &settings) {
        eprintln!("could not save settings: {message}");
    }
}

fn edit_app(path: &Path, key: &str, change: impl FnOnce(&mut AppSettings)) {
    edit_settings(path, |settings| change(settings.apps.entry(key.to_string()).or_default()));
}

/// Puts a device at the top of its priority list. Picking an output also unpins every app, so all of them move with it.
fn remember_choice(path: &Path, device: &Device, is_output: bool) {
    edit_settings(path, |settings| {
        let priority = if is_output { &mut settings.output_priority } else { &mut settings.input_priority };
        settings::move_to_front(priority, &device.uid);
        if is_output {
            settings.follow_default_output_everywhere();
        }
    });
}

/// Sets the software volume of one output (slider position, 0.0 to 1.0).
fn edit_software_output_volume(path: &Path, device_uid: &str, slider: f32) {
    edit_settings(path, |settings| settings.set_software_output_slider(device_uid, slider));
}

/// Moves a device one place up or down among the devices that are plugged in.
fn move_priority(path: &Path, present: &[String], uid: &str, is_output: bool, up: bool) {
    edit_settings(path, |settings| {
        let saved = if is_output { &mut settings.output_priority } else { &mut settings.input_priority };
        let mut priority = complete_priority(saved, present);
        if is_output {
            priority = devices::bluetooth_first(&priority, &devices::output_devices().unwrap_or_default());
        }
        move_among_present(&mut priority, present, uid, up);
        *saved = priority;
    });
}

/// Slider plus percentage, for any volume. `set_volume` gets 0.0 to 1.0 and the 97% snap is already applied.
fn volume_row(mtm: MainThreadMarker, volume: f32, width: f64, set_volume: impl Fn(f32) + 'static) -> (Retained<NSStackView>, Retained<FlatSlider>, Retained<NSTextField>) {
    let row = horizontal_stack(mtm, 8.0);
    let percent = label(mtm, &percent_text(volume as f64 * 100.0), 12.0, false, MUTED_TEXT);
    fix_width(&percent, 40.0);
    percent.setAlignment(NSTextAlignment::Right);
    let percent_for_slider = percent.clone();
    let slider = FlatSlider::new(mtm, volume as f64 * 100.0, false, move |raw| {
        let shown = if raw >= SNAP_FROM { 100.0 } else { raw };
        set_volume((shown / 100.0) as f32);
        percent_for_slider.setStringValue(&NSString::from_str(&percent_text(shown)));
        shown
    });
    row.addArrangedSubview(&slider);
    row.addArrangedSubview(&percent);
    slider.heightAnchor().constraintEqualToConstant(24.0).setActive(true);
    fix_width(&row, width);
    (row, slider, percent)
}

/// One device inside a Multi-Output: its name and its own volume, if it has one.
fn sub_device_row(mtm: MainThreadMarker, device: &Device, width: f64) -> Retained<NSStackView> {
    const NAME_WIDTH: f64 = 130.0;
    let id = device.id;
    let name = label(mtm, &device.name, 12.0, false, WHITE);
    fix_width(&name, NAME_WIDTH);

    let row = horizontal_stack(mtm, 8.0);
    row.addArrangedSubview(&name);
    match devices::volume(id) {
        Some(volume) => {
            let (slider_row, _, _) = volume_row(mtm, volume, width - NAME_WIDTH - 8.0, move |volume| {
                let _ = devices::set_volume(id, volume);
            });
            row.addArrangedSubview(&slider_row);
        }
        None => row.addArrangedSubview(&label(mtm, "no volume control", 12.0, false, MUTED_TEXT)),
    }
    fix_width(&row, width);
    row
}

/// The Out button of an app card: its title, and whether it is lit.
/// "Out 2" when the app plays on two devices, "Out 1/2" when one of two is unplugged,
/// and "Out !" (not lit) when every chosen device is unplugged and the app plays on the default output.
fn output_button_look(routing: &OutputRouting, present: &[String]) -> (String, bool) {
    let (chosen, plugged_in) = chosen_device_counts(routing, present);
    if chosen == 0 {
        return ("Out".to_string(), false);
    }
    if plugged_in == 0 {
        return ("Out !".to_string(), false);
    }
    let title = match routing {
        OutputRouting::Multi(_) if plugged_in == chosen => format!("Out {chosen}"),
        OutputRouting::Multi(_) => format!("Out {plugged_in}/{chosen}"),
        _ => "Out".to_string(),
    };
    (title, true)
}

/// How black the popover is, 0.0 clear glass to 1.0 solid. Lower if it feels too dark, higher if text is hard to read.
const POPOVER_TINT: f64 = 0.4;

fn present_output_uids() -> Vec<String> {
    devices::output_devices().unwrap_or_default().into_iter().map(|device| device.uid).collect()
}

/// An SF Symbol tinted in one color.
fn symbol_view(mtm: MainThreadMarker, symbol: &str, color: u8) -> Option<Retained<NSImageView>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(symbol), None)?;
    let view = NSImageView::imageViewWithImage(&image, mtm);
    view.setContentTintColor(Some(&gray(color)));
    Some(view)
}

/// A clickable device line: round icon, name with an optional small line under it, and a mark on the right.
fn device_row(mtm: MainThreadMarker, icon: &str, title: &str, detail: Option<&str>, mark: Option<&str>, selected: bool, width: f64, on_click: impl Fn() + 'static) -> Retained<ClickStack> {
    let row = ClickStack::new(mtm, on_click);
    row.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    row.setAlignment(NSLayoutAttribute::CenterY);
    row.setSpacing(10.0);

    // Round icon: white when selected, #262626 otherwise.
    let circle = NSBox::new(mtm);
    circle.setBoxType(NSBoxType::Custom);
    circle.setTitlePosition(NSTitlePosition::NoTitle);
    circle.setBorderWidth(0.0);
    circle.setCornerRadius(15.0);
    circle.setFillColor(&gray(if selected { WHITE } else { LINE }));
    circle.setContentViewMargins(NSSize::new(0.0, 0.0));
    if let Some(view) = symbol_view(mtm, icon, if selected { BLACK } else { WHITE }) {
        circle.setContentView(Some(&view));
    }
    fix_size(&circle, 30.0, 30.0);

    let words = vertical_stack(mtm, 1.0);
    words.addArrangedSubview(&label(mtm, title, 14.0, selected, WHITE));
    if let Some(detail) = detail {
        words.addArrangedSubview(&label(mtm, detail, 11.0, false, MUTED_TEXT));
    }

    // Icon and name on the left, the mark pinned to the right edge.
    row.addView_inGravity(&circle, NSStackViewGravity::Leading);
    row.addView_inGravity(&words, NSStackViewGravity::Leading);
    if let Some(view) = mark.and_then(|mark| symbol_view(mtm, mark, if selected { WHITE } else { DIM })) {
        row.addView_inGravity(&view, NSStackViewGravity::Trailing);
    }
    fix_width(&row, width);
    row
}

fn preset_button_title(gains: &[f32; BAND_COUNT]) -> String {
    format!("{} ▾", preset_name_for(gains).unwrap_or("Custom"))
}

fn menu_bar_icon() -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(include_bytes!("../assets/menubar@2x.png"));
    let image = NSImage::initWithData(NSImage::alloc(), &data)?;
    image.setSize(NSSize::new(18.0, 18.0)); // the file is 36 px: 18 pt at 2x
    image.setTemplate(true); // macOS tints it for light, dark and highlighted menu bars
    Some(image)
}

fn device_symbol(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Mac => "laptopcomputer",
        DeviceKind::Tv => "tv",
        DeviceKind::Speaker => "speaker.wave.2",
    }
}

fn on_off_text(on: bool) -> &'static str {
    if on {
        "On"
    } else {
        "Off"
    }
}

fn open_accessibility_settings() {
    let _ = std::process::Command::new("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility").spawn();
}

/// A title with a line of explanation on the left and an On/Off button on the right.
/// `toggle` flips the setting and returns what it is now.
fn toggle_row(mtm: MainThreadMarker, title: &str, detail: &str, is_on: bool, width: f64, toggle: impl Fn() -> bool + 'static) -> Retained<NSStackView> {
    let words = vertical_stack(mtm, 1.0);
    words.addArrangedSubview(&label(mtm, title, 13.0, true, WHITE));
    words.addArrangedSubview(&label(mtm, detail, 12.0, false, MUTED_TEXT));
    let button = FlatButton::new(mtm, on_off_text(is_on), is_on, move || {
        let now_on = toggle();
        (now_on, on_off_text(now_on).to_string())
    });
    let row = horizontal_stack(mtm, 8.0);
    row.addView_inGravity(&words, NSStackViewGravity::Leading);
    row.addView_inGravity(&button, NSStackViewGravity::Trailing);
    fix_width(&row, width);
    row
}

fn percent_text(value: f64) -> String {
    format!("{value:.0}%")
}

// ---------- the controller ----------

impl Controller {
    fn new(mtm: MainThreadMarker, settings_path: PathBuf) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ControllerIvars {
            settings_path,
            mics: RefCell::new(Vec::new()),
            status_item: OnceCell::new(),
            popover: OnceCell::new(),
            eq_popover: RefCell::new(None),
            device_popover: RefCell::new(None),
            device_app: RefCell::new((String::new(), String::new())),
            output_buttons: RefCell::new(HashMap::new()),
            eq_key: RefCell::new(String::new()),
            eq_sliders: RefCell::new(Vec::new()),
            eq_preset_button: RefCell::new(None),
            engine_thread: RefCell::new(None),
            settings_window: RefCell::new(None),
            eq_buttons: RefCell::new(HashMap::new()),
            shown_signature: RefCell::new(String::new()),
            watching: Cell::new(false),
            watch_ticks: Cell::new(0),
            output_volume_ui: RefCell::new(None),
            media_keys: RefCell::new(None),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn retained(&self) -> Retained<Controller> {
        unsafe { Retained::retain(self as *const Controller as *mut Controller) }.unwrap()
    }

    fn start_engine(&self) {
        let path = self.ivars().settings_path.clone();
        let handle = std::thread::spawn(move || {
            if let Err(message) = engine::run(&path, &QUIT) {
                eprintln!("engine stopped: {message}");
            }
        });
        *self.ivars().engine_thread.borrow_mut() = Some(handle);
    }

    fn install_status_item(&self, mtm: MainThreadMarker) {
        let status_item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = status_item.button(mtm) {
            match menu_bar_icon() {
                Some(icon) => button.setImage(Some(&icon)),
                None => button.setTitle(&NSString::from_str("Laras")),
            }
            let target: &AnyObject = self;
            unsafe {
                button.setTarget(Some(target));
                button.setAction(Some(sel!(togglePopover:)));
            }
        }
        let popover = NSPopover::new(mtm);
        popover.setBehavior(NSPopoverBehavior::Transient); // closes when you click elsewhere
        if let Some(dark) = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }) {
            popover.setAppearance(Some(&dark));
        }
        let _ = self.ivars().status_item.set(status_item);
        let _ = self.ivars().popover.set(popover);
    }

    fn toggle(&self) {
        let (Some(popover), Some(status_item)) = (self.ivars().popover.get(), self.ivars().status_item.get()) else {
            return;
        };
        if popover.isShown() {
            popover.close();
            return;
        }
        self.show_content();
        let mtm = self.mtm();
        if let Some(button) = status_item.button(mtm) {
            popover.showRelativeToRect_ofView_preferredEdge(button.bounds(), &button, NSRectEdge::MinY);
        }
        NSApplication::sharedApplication(mtm).activate();
        if !self.ivars().watching.replace(true) {
            self.run_after(sel!(watchPopover), WATCH_EVERY);
        }
    }

    /// While the popover is open: keeps the output volume slider in step with the real volume (the volume keys
    /// change it), and rebuilds the popover when a device or an app came or went, so it does not need reopening.
    /// Not while a mouse button is down (a drag would break). The rebuild also waits while the EQ or device panel is open (it would close).
    fn watch_popover_once(&self) {
        let is_shown = self.ivars().popover.get().is_some_and(|popover| popover.isShown());
        if !is_shown {
            self.ivars().watching.set(false);
            return;
        }
        if NSEvent::pressedMouseButtons() == 0 {
            self.sync_output_volume();
            let ticks = self.ivars().watch_ticks.get().wrapping_add(1);
            self.ivars().watch_ticks.set(ticks);
            let side_panel_is_open = self.ivars().eq_popover.borrow().is_some() || self.ivars().device_popover.borrow().is_some();
            if ticks % STRUCTURE_CHECK_EVERY == 0 && !side_panel_is_open && self.content_signature() != *self.ivars().shown_signature.borrow() {
                self.show_content();
            }
        }
        self.run_after(sel!(watchPopover), WATCH_EVERY);
    }

    /// The volume of the default output: its own, or the software slider when it has none.
    fn current_output_volume(&self) -> f32 {
        if let Some(volume) = devices::default_output().ok().and_then(devices::volume) {
            return volume;
        }
        let device_uid = default_output_device_uid().unwrap_or_default();
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        settings.software_output_slider(&device_uid)
    }

    fn sync_output_volume(&self) {
        let ui = self.ivars().output_volume_ui.borrow();
        let Some((slider, percent)) = ui.as_ref() else { return };
        let volume_now = self.current_output_volume() as f64 * 100.0;
        if (slider.value() - volume_now).abs() < 0.5 {
            return;
        }
        slider.set_value(volume_now);
        percent.setStringValue(&NSString::from_str(&percent_text(volume_now)));
    }

    /// Everything on the popover that comes and goes by itself: devices, and the apps that are listed.
    fn content_signature(&self) -> String {
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        let uids = |devices: Vec<Device>| devices.into_iter().map(|device| device.uid).collect::<Vec<String>>();
        format!(
            "{:?} {:?} {:?} {:?} {:?}",
            devices::default_output().ok(),
            devices::default_input().ok(),
            uids(devices::output_devices().unwrap_or_default()),
            uids(devices::input_devices().unwrap_or_default()),
            self.apps_to_show(&settings)
        )
    }

    /// Builds the popover content fresh from the current devices, apps and settings.
    fn show_content(&self) {
        let Some(popover) = self.ivars().popover.get() else { return };
        self.close_side_popovers(); // their anchor view is about to be replaced
        let mtm = self.mtm();
        *self.ivars().shown_signature.borrow_mut() = self.content_signature();
        let content = self.build_content(mtm);
        let view_controller = NSViewController::new(mtm);
        view_controller.setView(&content);
        popover.setContentViewController(Some(&view_controller));
        popover.setContentSize(content.fittingSize());
    }

    /// Rebuild after the current click has finished (a view must not replace itself mid-click).
    fn refresh_later(&self) {
        self.run_later(sel!(refresh));
    }

    fn run_later(&self, selector: Sel) {
        self.run_after(selector, 0.0);
    }

    fn run_after(&self, selector: Sel, seconds: f64) {
        let nothing: Option<&AnyObject> = None;
        let _: () = unsafe { msg_send![self, performSelector: selector, withObject: nothing, afterDelay: seconds] };
    }

    fn quit(&self) {
        QUIT.store(true, Ordering::SeqCst);
        engine::wake();
        // Wait for the engine so every tap is released before we exit.
        if let Some(handle) = self.ivars().engine_thread.borrow_mut().take() {
            let _ = handle.join();
        }
        NSApplication::sharedApplication(self.mtm()).terminate(None);
    }

    // ----- settings window -----

    /// Starts or stops taking over F11/F12. Returns whether they are taken over now.
    fn set_media_keys(&self, wanted: bool) -> bool {
        if !wanted {
            *self.ivars().media_keys.borrow_mut() = None;
            return false;
        }
        if self.ivars().media_keys.borrow().is_some() {
            return true;
        }
        match MediaKeys::start(self.ivars().settings_path.clone()) {
            Ok(keys) => {
                *self.ivars().media_keys.borrow_mut() = Some(keys);
                true
            }
            Err(message) => {
                eprintln!("volume keys: {message}");
                false
            }
        }
    }

    /// Opens the Settings window, or brings it to the front, with fresh content.
    fn show_settings(&self) {
        let mtm = self.mtm();
        if let Some(popover) = self.ivars().popover.get() {
            popover.close();
        }
        if self.ivars().settings_window.borrow().is_none() {
            let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
            let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(SETTINGS_WIDTH, 400.0));
            let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), rect, style, NSBackingStoreType::Buffered, false) };
            unsafe { window.setReleasedWhenClosed(false) }; // closing hides it, and we reopen the same one
            window.setTitle(&NSString::from_str("Laras Settings"));
            if let Some(dark) = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }) {
                window.setAppearance(Some(&dark));
            }
            window.setBackgroundColor(Some(&gray(BLACK)));
            window.center();
            *self.ivars().settings_window.borrow_mut() = Some(window);
        }
        self.show_settings_content();
        if let Some(window) = self.ivars().settings_window.borrow().as_ref() {
            window.makeKeyAndOrderFront(None);
        }
        NSApplication::sharedApplication(mtm).activate();
    }

    fn show_settings_content(&self) {
        let Some(window) = self.ivars().settings_window.borrow().clone() else { return };
        let content = self.build_settings_content(self.mtm());
        window.setContentView(Some(&content));
        window.setContentSize(content.fittingSize());
    }

    fn build_settings_content(&self, mtm: MainThreadMarker) -> Retained<NSBox> {
        let path = self.ivars().settings_path.clone();
        let controller: Retained<Controller> = unsafe { Retained::retain(self as *const Controller as *mut Controller) }.unwrap();
        let settings = settings::load(&path).unwrap_or_default();
        let inner_width = SETTINGS_WIDTH - 2.0 * PADDING;
        let row_width = inner_width - 2.0 * CARD_PADDING;

        let column = vertical_stack(mtm, 8.0);
        let add = |view: &NSView| {
            column.addArrangedSubview(view);
        };
        add(&label(mtm, "Settings", 18.0, true, WHITE));

        add(&section_label(mtm, "GENERAL"));
        let general = vertical_stack(mtm, 10.0);
        let launch_row = toggle_row(mtm, "Launch at login", "Start Laras when you log in", login_item::is_enabled(), row_width, || {
            let wanted = !login_item::is_enabled();
            if let Err(message) = login_item::set_enabled(wanted) {
                eprintln!("launch at login: {message}");
            }
            login_item::is_enabled()
        });
        general.addArrangedSubview(&launch_row);
        let keys_row = toggle_row(mtm, "Volume keys (F11/F12)", "For outputs with no volume control, like a TV", settings.media_keys, row_width, move || {
            let wanted = controller.ivars().media_keys.borrow().is_none();
            let now_on = controller.set_media_keys(wanted);
            if wanted && !now_on {
                open_accessibility_settings(); // macOS only lets the tap run after the permission is given
            }
            edit_settings(&path, |settings| settings.media_keys = now_on);
            now_on
        });
        general.addArrangedSubview(&keys_row);
        let general_card = card(mtm, &general);
        fix_width(&general_card, inner_width);
        add(&general_card);

        add(&section_label(mtm, "OUTPUT PRIORITY"));
        let output_card = self.build_priority_card(mtm, &devices::output_devices().unwrap_or_default(), true, row_width);
        fix_width(&output_card, inner_width);
        add(&output_card);

        add(&section_label(mtm, "MIC PRIORITY"));
        let mic_card = self.build_priority_card(mtm, &devices::input_devices().unwrap_or_default(), false, row_width);
        fix_width(&mic_card, inner_width);
        add(&mic_card);

        add(&label(mtm, "When a device is plugged in or removed, Laras switches to the top one that is present. Bluetooth output goes first.", 11.0, false, MUTED_TEXT));

        let root = NSBox::new(mtm);
        root.setBoxType(NSBoxType::Custom);
        root.setTitlePosition(NSTitlePosition::NoTitle);
        root.setFillColor(&gray(BLACK));
        root.setBorderWidth(0.0);
        root.setContentViewMargins(NSSize::new(PADDING, PADDING));
        root.setContentView(Some(&column));
        fix_width(&root, SETTINGS_WIDTH);
        root
    }

    /// The plugged-in devices in priority order, each with up and down buttons.
    fn build_priority_card(&self, mtm: MainThreadMarker, present_devices: &[Device], is_output: bool, width: f64) -> Retained<NSBox> {
        let path = self.ivars().settings_path.clone();
        let settings = settings::load(&path).unwrap_or_default();
        let saved = if is_output { &settings.output_priority } else { &settings.input_priority };
        let present: Vec<String> = present_devices.iter().map(|device| device.uid.clone()).collect();

        let stack = vertical_stack(mtm, 6.0);
        let mut rank = 0;
        let mut order = complete_priority(saved, &present);
        if is_output {
            order = devices::bluetooth_first(&order, present_devices);
        }
        for uid in order {
            let Some(device) = present_devices.iter().find(|device| device.uid == uid) else { continue };
            rank += 1;
            let row = horizontal_stack(mtm, 6.0);
            row.addView_inGravity(&label(mtm, &format!("{rank}  {}", device.name), 13.0, false, WHITE), NSStackViewGravity::Leading);
            for (symbol, up) in [("▲", true), ("▼", false)] {
                let (path, present, uid, controller) = (path.clone(), present.clone(), uid.clone(), self.retained());
                let button = FlatButton::new(mtm, symbol, false, move || {
                    move_priority(&path, &present, &uid, is_output, up);
                    controller.run_later(sel!(refreshSettings));
                    (false, symbol.to_string())
                });
                row.addView_inGravity(&button, NSStackViewGravity::Trailing);
            }
            fix_width(&row, width);
            stack.addArrangedSubview(&row);
        }
        if rank == 0 {
            stack.addArrangedSubview(&label(mtm, "No devices found", 13.0, false, MUTED_TEXT));
        }
        card(mtm, &stack)
    }

    // ----- content -----

    fn build_content(&self, mtm: MainThreadMarker) -> Retained<NSBox> {
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        let inner_width = POPOVER_WIDTH - 2.0 * PADDING;
        self.ivars().eq_buttons.borrow_mut().clear();
        self.ivars().output_buttons.borrow_mut().clear();

        let column = vertical_stack(mtm, 8.0);
        let add = |view: &NSView| {
            column.addArrangedSubview(view);
        };

        let title = label(mtm, "Laras", 18.0, true, WHITE);
        add(&title);

        // OUTPUT
        let outputs = devices::output_devices().unwrap_or_default();
        let output_label = section_label(mtm, "OUTPUT");
        add(&output_label);
        let output_card = self.build_output_card(mtm, &outputs, inner_width - 2.0 * CARD_PADDING);
        fix_width(&output_card, inner_width);
        add(&output_card);

        // MIC: only when some external gear is plugged in
        let mics = devices::input_devices().unwrap_or_default();
        if mics.iter().any(Device::is_external) || outputs.iter().any(Device::is_external) {
            let mic_row = self.build_mic_row(mtm, &mics);
            fix_width(&mic_row, inner_width);
            add(&mic_row);
        }

        // APPS
        let apps_label = section_label(mtm, "APPS");
        add(&apps_label);
        let apps = self.apps_to_show(&settings);
        if apps.is_empty() {
            let empty = label(mtm, "No apps are playing audio", 13.0, false, MUTED_TEXT);
            add(&empty);
        }
        for (bundle_id, name, is_playing) in &apps {
            let app = settings.apps.get(bundle_id).cloned().unwrap_or_default();
            let card = self.build_app_card(mtm, bundle_id, name, *is_playing, &app, inner_width - 2.0 * CARD_PADDING);
            fix_width(&card, inner_width);
            add(&card);
        }

        // footer
        let footer = self.build_footer(mtm);
        fix_width(&footer, inner_width);
        add(&footer);

        let root = NSBox::new(mtm);
        root.setBoxType(NSBoxType::Custom);
        root.setTitlePosition(NSTitlePosition::NoTitle);
        // Black tint over the popover glass: the desktop still blurs through, but bright
        // wallpapers or video behind it no longer wash out the gray text.
        root.setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, POPOVER_TINT));
        root.setBorderWidth(0.0);
        root.setContentViewMargins(NSSize::new(PADDING, PADDING));
        root.setContentView(Some(&column));
        fix_width(&root, POPOVER_WIDTH);
        root
    }

    fn build_output_card(&self, mtm: MainThreadMarker, outputs: &[Device], width: f64) -> Retained<NSBox> {
        let stack = vertical_stack(mtm, 6.0);
        let default_id = devices::default_output().unwrap_or(0);

        // The device list only exists when something external is plugged in.
        if outputs.iter().any(Device::is_external) {
            for device in outputs {
                let row = self.build_device_row(mtm, device, device.id == default_id, width);
                stack.addArrangedSubview(&row);
            }
        }

        // Volume of the selected output.
        match devices::volume(default_id) {
            Some(volume) => {
                let (row, slider, percent) = volume_row(mtm, volume, width, move |volume| {
                    let _ = devices::set_volume(default_id, volume);
                });
                *self.ivars().output_volume_ui.borrow_mut() = Some((slider, percent));
                stack.addArrangedSubview(&row);
            }
            None => {
                // No hardware control (HDMI TV, Multi-Output): the engine lowers every app's gain instead.
                let device_uid = default_output_device_uid().unwrap_or_default();
                let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
                let volume = settings.software_output_slider(&device_uid);
                let path = self.ivars().settings_path.clone();
                let (row, slider, percent) = volume_row(mtm, volume, width, move |volume| edit_software_output_volume(&path, &device_uid, volume));
                *self.ivars().output_volume_ui.borrow_mut() = Some((slider, percent));
                stack.addArrangedSubview(&row);
            }
        }

        // Inside a Multi-Output Device: one volume per device.
        let sub_devices = devices::sub_devices(default_id);
        if !sub_devices.is_empty() {
            stack.addArrangedSubview(&section_label(mtm, "DEVICES IN THIS OUTPUT"));
            for device in &sub_devices {
                stack.addArrangedSubview(&sub_device_row(mtm, device, width));
            }
        }
        card(mtm, &stack)
    }

    fn build_device_row(&self, mtm: MainThreadMarker, device: &Device, selected: bool, width: f64) -> Retained<ClickStack> {
        let id = device.id;
        let chosen = device.clone();
        let path = self.ivars().settings_path.clone();
        let controller = self.retained();
        let mark = selected.then_some("checkmark");
        device_row(mtm, device_symbol(device.kind()), &device.name, None, mark, selected, width, move || {
            if let Err(message) = devices::set_default_output(id) {
                eprintln!("could not change output: {message}");
            }
            remember_choice(&path, &chosen, true);
            controller.refresh_later();
        })
    }

    fn build_mic_row(&self, mtm: MainThreadMarker, mics: &[Device]) -> Retained<NSStackView> {
        let row = horizontal_stack(mtm, 8.0);
        let title = section_label(mtm, "MIC");
        row.addView_inGravity(&title, NSStackViewGravity::Leading);

        let default_id = devices::default_input().unwrap_or(0);
        let current = mics.iter().find(|mic| mic.id == default_id).map_or("None", |mic| mic.name.as_str());
        let controller: Retained<Controller> = unsafe { Retained::retain(self as *const Controller as *mut Controller) }.unwrap();
        let mics_for_menu: Vec<Device> = mics.to_vec();
        let button = FlatButton::new(mtm, &format!("{current} ▾"), false, move || {
            controller.show_mic_menu(&mics_for_menu, default_id);
            (false, format!("{} ▾", mics_for_menu.iter().find(|mic| mic.id == default_id).map_or("None", |mic| mic.name.as_str())))
        });
        row.addView_inGravity(&button, NSStackViewGravity::Trailing);
        row
    }

    fn show_mic_menu(&self, mics: &[Device], default_id: AudioObjectID) {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        *self.ivars().mics.borrow_mut() = mics.to_vec();
        let target: &AnyObject = self;
        for (index, mic) in mics.iter().enumerate() {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(&mic.name),
                    Some(sel!(micChosen:)),
                    &NSString::from_str(""),
                )
            };
            item.setTag(index as isize);
            unsafe { item.setTarget(Some(target)) };
            if mic.id == default_id {
                item.setState(NSControlStateValueOn);
            }
            menu.addItem(&item);
        }
        let application = NSApplication::sharedApplication(mtm);
        if let Some(event) = application.currentEvent() {
            if let Some(view) = event.window(mtm).and_then(|window| window.contentView()) {
                NSMenu::popUpContextMenu_withEvent_forView(&menu, &event, &view);
            }
        }
    }

    fn build_app_card(&self, mtm: MainThreadMarker, key: &str, name: &str, is_playing: bool, app: &AppSettings, width: f64) -> Retained<NSBox> {
        let path = self.ivars().settings_path.clone();
        let stack = vertical_stack(mtm, 6.0);

        // slider row first, because the mute button dims the slider
        let percent = label(mtm, &percent_text(app.volume as f64 * 100.0), 12.0, false, MUTED_TEXT);
        fix_width(&percent, 40.0);
        percent.setAlignment(NSTextAlignment::Right);

        let slider = {
            let (path, key, percent) = (path.clone(), key.to_string(), percent.clone());
            FlatSlider::new(mtm, app.volume as f64 * 100.0, app.muted, move |raw| {
                let shown = if raw >= SNAP_FROM { 100.0 } else { raw };
                edit_app(&path, &key, |app| app.set_volume((shown / 100.0) as f32));
                percent.setStringValue(&NSString::from_str(&percent_text(shown)));
                shown
            })
        };
        slider.heightAnchor().constraintEqualToConstant(24.0).setActive(true);

        let boost = {
            let (path, key) = (path.clone(), key.to_string());
            FlatButton::new(mtm, &format!("{}x", app.boost), app.boost > 1, move || {
                let mut boost = 1;
                edit_app(&path, &key, |app| {
                    app.boost = if app.boost == 1 { 2 } else { 1 };
                    boost = app.boost;
                });
                (boost > 1, format!("{boost}x"))
            })
        };
        let mute = {
            let (path, key, slider) = (path.clone(), key.to_string(), slider.clone());
            FlatButton::new(mtm, "Mute", app.muted, move || {
                let mut muted = false;
                edit_app(&path, &key, |app| {
                    app.muted = !app.muted;
                    muted = app.muted;
                });
                slider.set_dimmed(muted);
                (muted, "Mute".to_string())
            })
        };

        let eq_button = {
            let controller: Retained<Controller> = unsafe { Retained::retain(self as *const Controller as *mut Controller) }.unwrap();
            let (key, name) = (key.to_string(), name.to_string());
            FlatButton::new(mtm, "EQ", !crate::eq::is_flat(&app.eq_gains), move || {
                controller.show_eq(&key, &name);
                // The panel is open now, so eq_key is this app. Lit while the EQ is not flat.
                (!crate::eq::is_flat(&controller.current_eq_gains()), "EQ".to_string())
            })
        };

        self.ivars().eq_buttons.borrow_mut().insert(key.to_string(), eq_button.clone());

        let output_button = {
            let controller = self.retained();
            let (key, name) = (key.to_string(), name.to_string());
            let (title, lit) = output_button_look(&app.output, &present_output_uids());
            FlatButton::new(mtm, &title, lit, move || {
                controller.show_devices(&key, &name);
                let (title, lit) = output_button_look(&controller.current_routing(&key), &present_output_uids());
                (lit, title)
            })
        };
        self.ivars().output_buttons.borrow_mut().insert(key.to_string(), output_button.clone());

        let who = vertical_stack(mtm, 1.0);
        who.addArrangedSubview(&label(mtm, name, 14.0, true, WHITE));
        who.addArrangedSubview(&label(mtm, if is_playing { "Playing" } else { "Silent" }, 12.0, false, MUTED_TEXT));

        let header = horizontal_stack(mtm, 8.0);
        header.addView_inGravity(&who, NSStackViewGravity::Leading);
        header.addView_inGravity(&output_button, NSStackViewGravity::Trailing);
        header.addView_inGravity(&eq_button, NSStackViewGravity::Trailing);
        header.addView_inGravity(&boost, NSStackViewGravity::Trailing);
        header.addView_inGravity(&mute, NSStackViewGravity::Trailing);
        fix_width(&header, width);
        stack.addArrangedSubview(&header);

        let slider_row = horizontal_stack(mtm, 8.0);
        slider_row.addArrangedSubview(&slider);
        slider_row.addArrangedSubview(&percent);
        fix_width(&slider_row, width);
        stack.addArrangedSubview(&slider_row);

        card(mtm, &stack)
    }

    fn close_eq(&self) {
        if let Some(popover) = self.ivars().eq_popover.borrow_mut().take() {
            popover.close();
        }
    }

    fn close_devices(&self) {
        if let Some(popover) = self.ivars().device_popover.borrow_mut().take() {
            popover.close();
        }
    }

    fn close_side_popovers(&self) {
        self.close_eq();
        self.close_devices();
    }

    /// Opens `content` in a popover beside the place that was clicked (the EQ and device panels use it).
    fn open_side_popover(&self, content: &NSBox) -> Option<Retained<NSPopover>> {
        let mtm = self.mtm();
        let application = NSApplication::sharedApplication(mtm);
        let (view, click) = match application.currentEvent().filter(|event| event.r#type() == NSEventType::LeftMouseDown).and_then(|event| {
            let view = event.window(mtm).and_then(|window| window.contentView())?;
            let point = view.convertPoint_fromView(event.locationInWindow(), None);
            Some((view, point))
        }) {
            Some(found) => found,
            // No click to anchor to (the LARAS_SHOW_EQ and LARAS_SHOW_DEVICES debug aids): use the middle of the main popover.
            None => {
                let view = self.ivars().popover.get().and_then(|popover| popover.contentViewController()).map(|controller| controller.view())?;
                let middle = NSPoint::new(view.bounds().size.width / 2.0, view.bounds().size.height / 2.0);
                (view, middle)
            }
        };

        let view_controller = NSViewController::new(mtm);
        view_controller.setView(content);

        let popover = NSPopover::new(mtm);
        popover.setBehavior(NSPopoverBehavior::Transient);
        if let Some(dark) = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }) {
            popover.setAppearance(Some(&dark));
        }
        popover.setContentViewController(Some(&view_controller));
        popover.setContentSize(content.fittingSize());
        let anchor = NSRect::new(click, NSSize::new(1.0, 1.0));
        popover.showRelativeToRect_ofView_preferredEdge(anchor, &view, NSRectEdge::MaxX);
        Some(popover)
    }

    /// Opens the EQ panel of one app beside the place that was clicked.
    fn show_eq(&self, key: &str, name: &str) {
        self.close_side_popovers();
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        let gains = settings.apps.get(key).map_or([0.0; BAND_COUNT], |app| app.eq_gains);
        let content = self.build_eq_content(self.mtm(), key, name, &gains);
        if let Some(popover) = self.open_side_popover(&content) {
            *self.ivars().eq_popover.borrow_mut() = Some(popover);
        }
    }

    fn current_routing(&self, key: &str) -> OutputRouting {
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        settings.apps.get(key).map_or(OutputRouting::SystemDefault, |app| app.output.clone())
    }

    /// Opens the output devices panel of one app: Single (one device) or Multi (several at once).
    fn show_devices(&self, key: &str, name: &str) {
        self.close_side_popovers();
        *self.ivars().device_app.borrow_mut() = (key.to_string(), name.to_string());
        let content = self.build_device_content(self.mtm(), key, name);
        if let Some(popover) = self.open_side_popover(&content) {
            *self.ivars().device_popover.borrow_mut() = Some(popover);
        }
    }

    /// Redraws the open panel after a click, and the Out button on the app card.
    fn rebuild_device_panel(&self) {
        let Some(popover) = self.ivars().device_popover.borrow().clone() else { return };
        let (key, name) = self.ivars().device_app.borrow().clone();
        let mtm = self.mtm();
        let content = self.build_device_content(mtm, &key, &name);
        let view_controller = NSViewController::new(mtm);
        view_controller.setView(&content);
        popover.setContentViewController(Some(&view_controller));
        popover.setContentSize(content.fittingSize());

        let routing = self.current_routing(&key);
        if let Some(button) = self.ivars().output_buttons.borrow().get(&key) {
            let (title, lit) = output_button_look(&routing, &present_output_uids());
            button.set_on(lit);
            button.set_title(&title);
        }
    }

    fn build_device_content(&self, mtm: MainThreadMarker, key: &str, name: &str) -> Retained<NSBox> {
        const PANEL_WIDTH: f64 = 260.0;
        const ROW_WIDTH: f64 = PANEL_WIDTH - 2.0 * CARD_PADDING;
        let path = self.ivars().settings_path.clone();
        let controller = self.retained();
        let routing = self.current_routing(key);
        let is_multi = matches!(routing, OutputRouting::Multi(_));
        let default_uid = default_output_device_uid().unwrap_or_default();

        let mode_button = |title: &'static str, wants_multi: bool| {
            let (path, key, controller, default_uid) = (path.clone(), key.to_string(), controller.clone(), default_uid.clone());
            FlatButton::new(mtm, title, is_multi == wants_multi, move || {
                edit_app(&path, &key, |app| {
                    app.output = if wants_multi { switch_to_multi(&app.output, &default_uid) } else { switch_to_single(&app.output) };
                });
                controller.run_later(sel!(refreshDevicePanel)); // the list changes with the mode, and not mid-click
                (true, title.to_string())
            })
        };
        let modes = horizontal_stack(mtm, 8.0);
        for (title, wants_multi) in [("Single", false), ("Multi", true)] {
            let button = mode_button(title, wants_multi);
            fix_width(&button, (PANEL_WIDTH - 8.0) / 2.0);
            modes.addArrangedSubview(&button);
        }

        let title = horizontal_stack(mtm, 8.0);
        title.addArrangedSubview(&label(mtm, "Output", 14.0, true, WHITE));
        title.addArrangedSubview(&label(mtm, name, 12.0, false, MUTED_TEXT));

        let outputs = devices::output_devices().unwrap_or_default();
        let default_name = outputs.iter().find(|device| device.uid == default_uid).map_or("", |device| device.name.as_str());

        let list = vertical_stack(mtm, 8.0);
        // Several devices cannot include "whatever the system uses", so multi mode leaves it out.
        if !is_multi {
            let (path, key, controller) = (path.clone(), key.to_string(), controller.clone());
            let selected = routing == OutputRouting::SystemDefault;
            let detail = format!("Follows {default_name}");
            let mark = selected.then_some("checkmark");
            list.addArrangedSubview(&device_row(mtm, "gearshape", "System Audio", Some(&detail), mark, selected, ROW_WIDTH, move || {
                edit_app(&path, &key, |app| app.output = OutputRouting::SystemDefault);
                controller.run_later(sel!(refreshDevicePanel));
            }));
        }

        for device in &outputs {
            if !devices::sub_devices(device.id).is_empty() {
                continue; // a Multi-Output of macOS cannot sit inside our own device
            }
            let uid = device.uid.clone();
            let selected = match &routing {
                OutputRouting::Single(chosen) => *chosen == uid,
                OutputRouting::Multi(chosen) => chosen.contains(&uid),
                OutputRouting::SystemDefault => false,
            };
            // In multi mode every row shows a circle, so it is clear that several can be ticked.
            let mark = match (is_multi, selected) {
                (true, true) => Some("checkmark.circle.fill"),
                (true, false) => Some("circle"),
                (false, true) => Some("checkmark"),
                (false, false) => None,
            };
            let (path, key, controller) = (path.clone(), key.to_string(), controller.clone());
            let row = device_row(mtm, device_symbol(device.kind()), &device.name, None, mark, selected, ROW_WIDTH, move || {
                edit_app(&path, &key, |app| {
                    app.output = match &app.output {
                        OutputRouting::Multi(chosen) => {
                            let mut chosen = chosen.clone();
                            toggle_in_multi(&mut chosen, &uid);
                            OutputRouting::Multi(chosen)
                        }
                        _ => OutputRouting::Single(uid.clone()),
                    };
                });
                controller.run_later(sel!(refreshDevicePanel));
            });
            list.addArrangedSubview(&row);
        }

        let column = vertical_stack(mtm, 10.0);
        column.addArrangedSubview(&title);
        column.addArrangedSubview(&modes);
        if is_multi {
            column.addArrangedSubview(&label(mtm, "Sound plays on every ticked device.", 11.0, false, MUTED_TEXT));
        }
        let list_card = card(mtm, &list);
        fix_width(&list_card, PANEL_WIDTH);
        column.addArrangedSubview(&list_card);

        let root = NSBox::new(mtm);
        root.setBoxType(NSBoxType::Custom);
        root.setTitlePosition(NSTitlePosition::NoTitle);
        root.setFillColor(&NSColor::clearColor());
        root.setBorderWidth(0.0);
        root.setContentViewMargins(NSSize::new(PADDING, PADDING));
        root.setContentView(Some(&column));
        root
    }

    fn current_eq_gains(&self) -> [f32; BAND_COUNT] {
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        let key = self.ivars().eq_key.borrow().clone();
        settings.apps.get(&key).map_or([0.0; BAND_COUNT], |app| app.eq_gains)
    }

    /// The preset button names the preset in use, or "Custom" after a slider was moved by hand.
    fn refresh_preset_label(&self) {
        if let Some(button) = self.ivars().eq_preset_button.borrow().as_ref() {
            button.set_title(&preset_button_title(&self.current_eq_gains()));
        }
        let key = self.ivars().eq_key.borrow().clone();
        if let Some(app_button) = self.ivars().eq_buttons.borrow().get(&key) {
            app_button.set_on(!crate::eq::is_flat(&self.current_eq_gains()));
        }
    }

    fn show_preset_menu(&self) {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        let target: &AnyObject = self;
        let mut index = 0;
        let current = preset_name_for(&self.current_eq_gains());
        for (group, presets) in PRESET_GROUPS {
            let header = NSMenuItem::new(mtm);
            header.setTitle(&NSString::from_str(&group.to_uppercase()));
            header.setEnabled(false);
            menu.addItem(&header);
            for (name, _) in presets.iter() {
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(name),
                        Some(sel!(eqPresetChosen:)),
                        &NSString::from_str(""),
                    )
                };
                item.setTag(index);
                unsafe { item.setTarget(Some(target)) };
                if current == Some(*name) {
                    item.setState(NSControlStateValueOn); // a check mark on the preset in use
                }
                menu.addItem(&item);
                index += 1;
            }
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }
        let application = NSApplication::sharedApplication(mtm);
        if let Some(event) = application.currentEvent() {
            if let Some(view) = event.window(mtm).and_then(|window| window.contentView()) {
                NSMenu::popUpContextMenu_withEvent_forView(&menu, &event, &view);
            }
        }
    }

    fn build_eq_content(&self, mtm: MainThreadMarker, key: &str, name: &str, gains: &[f32; BAND_COUNT]) -> Retained<NSBox> {
        let path = self.ivars().settings_path.clone();

        // one slider per band
        let controller: Retained<Controller> = unsafe { Retained::retain(self as *const Controller as *mut Controller) }.unwrap();
        let mut sliders: Vec<Retained<BandSlider>> = Vec::new();
        let band_row = horizontal_stack(mtm, 6.0);
        for band in 0..BAND_COUNT {
            let (path, key, controller) = (path.clone(), key.to_string(), controller.clone());
            let slider = BandSlider::new(mtm, gains[band] as f64, move |gain_db| {
                edit_app(&path, &key, |app| {
                    let mut bands = app.eq_gains;
                    bands[band] = gain_db as f32;
                    app.set_eq_gains(bands);
                });
                controller.refresh_preset_label();
                gain_db
            });
            let column = vertical_stack(mtm, 4.0);
            column.addArrangedSubview(&slider);
            column.addArrangedSubview(&label(mtm, BAND_LABELS[band], 10.0, false, MUTED_TEXT));
            band_row.addArrangedSubview(&column);
            sliders.push(slider);
        }

        // presets: one button that opens a menu grouped like FineTune's
        *self.ivars().eq_key.borrow_mut() = key.to_string();
        *self.ivars().eq_sliders.borrow_mut() = sliders;
        let presets_button = {
            let controller = controller.clone();
            let title = preset_button_title(gains);
            FlatButton::new(mtm, &title, false, move || {
                controller.show_preset_menu();
                (false, preset_button_title(&controller.current_eq_gains()))
            })
        };
        *self.ivars().eq_preset_button.borrow_mut() = Some(presets_button.clone());

        let title = horizontal_stack(mtm, 8.0);
        title.addArrangedSubview(&label(mtm, "EQ", 14.0, true, WHITE));
        title.addArrangedSubview(&label(mtm, name, 12.0, false, MUTED_TEXT));
        title.addArrangedSubview(&label(mtm, "±12 dB", 12.0, false, MUTED_TEXT));

        let column = vertical_stack(mtm, 10.0);
        column.addArrangedSubview(&title);
        column.addArrangedSubview(&band_row);
        column.addArrangedSubview(&presets_button);

        let root = NSBox::new(mtm);
        root.setBoxType(NSBoxType::Custom);
        root.setTitlePosition(NSTitlePosition::NoTitle);
        root.setFillColor(&NSColor::clearColor());
        root.setBorderWidth(0.0);
        root.setContentViewMargins(NSSize::new(PADDING, PADDING));
        root.setContentView(Some(&column));
        root
    }

    fn build_footer(&self, mtm: MainThreadMarker) -> Retained<NSStackView> {
        let path = self.ivars().settings_path.clone();
        let controller: Retained<Controller> = unsafe { Retained::retain(self as *const Controller as *mut Controller) }.unwrap();
        let reset = {
            let controller = controller.clone();
            FlatButton::new(mtm, "Reset all", false, move || {
                // Only the apps are reset: the TV volume is a device setting, not an app one.
                let mut settings = settings::load(&path).unwrap_or_default();
                settings.apps.clear();
                if let Err(message) = settings::save(&path, &settings) {
                    eprintln!("could not reset: {message}");
                }
                controller.refresh_later();
                (false, "Reset all".to_string())
            })
        };
        let settings_button = {
            let controller = controller.clone();
            FlatButton::new(mtm, "Settings", false, move || {
                controller.run_later(sel!(showSettings)); // after this click: it closes the popover the click is in
                (false, "Settings".to_string())
            })
        };
        let quit = FlatButton::new(mtm, "Quit", false, move || {
            controller.quit();
            (false, "Quit".to_string())
        });
        let footer = horizontal_stack(mtm, 8.0);
        footer.addView_inGravity(&reset, NSStackViewGravity::Leading);
        footer.addView_inGravity(&settings_button, NSStackViewGravity::Leading);
        footer.addView_inGravity(&quit, NSStackViewGravity::Trailing);
        footer
    }

    /// Apps to show: windowed apps that are playing sound, plus silent ones that still have a changed volume, mute or boost.
    fn apps_to_show(&self, settings: &Settings) -> Vec<(String, String, bool)> {
        let playing_bundles: Vec<String> = describe_processes()
            .unwrap_or_default()
            .into_iter()
            .filter(|process| process.is_playing)
            .map(|process| process.bundle_id)
            .collect();

        let mut apps = Vec::new();
        for running in NSWorkspace::sharedWorkspace().runningApplications() {
            if running.activationPolicy() != NSApplicationActivationPolicy::Regular {
                continue;
            }
            let (Some(bundle_id), Some(name)) = (running.bundleIdentifier(), running.localizedName()) else {
                continue;
            };
            let bundle_id = bundle_id.to_string();
            if is_system_service(&bundle_id) || !has_visible_text(&name.to_string()) {
                continue; // would show up as a blank row
            }
            let is_playing = playing_bundles.iter().any(|playing| bundle_matches_app(&bundle_id, playing));
            let has_custom_settings = settings.apps.get(&bundle_id).is_some_and(AppSettings::needs_tap);
            if is_playing || has_custom_settings {
                apps.push((bundle_id, name.to_string(), is_playing));
            }
        }
        apps.sort_by_key(|(_, name, _)| name.to_lowercase());
        apps
    }
}

pub fn run_app(settings_path: PathBuf) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("the UI must start on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory); // menu bar only, no Dock icon

    let controller = Controller::new(mtm, settings_path);
    controller.install_status_item(mtm);
    controller.start_engine();
    if settings::load(&controller.ivars().settings_path).unwrap_or_default().media_keys && !controller.set_media_keys(true) {
        eprintln!("volume keys are on in settings but could not start (Accessibility permission?)");
    }
    if std::env::var("LARAS_SHOW_HUD").is_ok() {
        crate::hud::show("HDMI TV", 0.5, std::env::var("LARAS_SHOW_HUD").is_ok_and(|value| value == "muted"));
    }
    // Debug aid: open the popover right away, so it can be screenshotted without clicking.
    if std::env::var("LARAS_SHOW_POPOVER").is_ok() {
        if let Some(popover) = controller.ivars().popover.get() {
            popover.setBehavior(NSPopoverBehavior::ApplicationDefined); // stays open when another app is active
        }
        let nothing: Option<&AnyObject> = None;
        let _: () = unsafe { msg_send![&*controller, performSelector: sel!(togglePopover:), withObject: nothing, afterDelay: 0.8f64] };
        // Debug aid: LARAS_SHOW_SETTINGS opens the Settings window too.
        if std::env::var("LARAS_SHOW_SETTINGS").is_ok() {
            let _: () = unsafe { msg_send![&*controller, performSelector: sel!(showSettings), withObject: nothing, afterDelay: 1.2f64] };
        }
        // Debug aid: LARAS_SHOW_EQ=<bundle id> (with LARAS_SHOW_POPOVER) also opens that app's EQ panel.
        if std::env::var("LARAS_SHOW_EQ").is_ok() {
            let _: () = unsafe { msg_send![&*controller, performSelector: sel!(showEqDebug), withObject: nothing, afterDelay: 1.6f64] };
        }
        // Debug aid: LARAS_SHOW_DEVICES=<bundle id> (with LARAS_SHOW_POPOVER) opens that app's device panel.
        if std::env::var("LARAS_SHOW_DEVICES").is_ok() {
            let _: () = unsafe { msg_send![&*controller, performSelector: sel!(showDevicesDebug), withObject: nothing, afterDelay: 1.6f64] };
        }
    }
    app.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uids(list: &[&str]) -> Vec<String> {
        list.iter().map(|uid| uid.to_string()).collect()
    }

    #[test]
    fn out_button_shows_when_a_chosen_device_is_missing() {
        let present = uids(&["tv", "pods"]);
        let look = |routing| output_button_look(&routing, &present);
        assert_eq!(look(OutputRouting::SystemDefault), ("Out".to_string(), false));
        assert_eq!(look(OutputRouting::Single("tv".to_string())), ("Out".to_string(), true));
        assert_eq!(look(OutputRouting::Single("gone".to_string())), ("Out !".to_string(), false));
        assert_eq!(look(OutputRouting::Multi(uids(&["tv", "pods"]))), ("Out 2".to_string(), true));
        assert_eq!(look(OutputRouting::Multi(uids(&["tv", "gone"]))), ("Out 1/2".to_string(), true));
        assert_eq!(look(OutputRouting::Multi(uids(&["gone", "lost"]))), ("Out !".to_string(), false));
    }
}
