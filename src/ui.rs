// Menu bar UI, following the mockup in the plan: OUTPUT, MIC, APPS, Reset all.
// App volume, mute and boost only edit settings.json (the engine thread does the audio),
// exactly like the command line. Output device and mic go straight to Core Audio.

use std::cell::{OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, AllocAnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_audio::AudioObjectID;
use objc2_foundation::{MainThreadMarker, NSData, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRectEdge, NSSize, NSString};

use crate::audio::{default_output_device_uid, describe_processes};
use crate::devices::{self, Device, DeviceKind};
use crate::eq::{preset_by_index, preset_name_for, BAND_COUNT, BAND_LABELS, PRESET_GROUPS};
use crate::engine::{self, bundle_matches_app, has_visible_text, is_system_service};
use crate::settings::{self, AppSettings, Settings};
use crate::widgets::*;

pub static QUIT: AtomicBool = AtomicBool::new(false);

const POPOVER_WIDTH: f64 = 420.0;
const PADDING: f64 = 16.0;
const CARD_PADDING: f64 = 12.0;
const SNAP_FROM: f64 = 97.0; // the mockup: a slider at 97% or more means 100%

struct ControllerIvars {
    settings_path: PathBuf,
    /// Menu item tag -> mic device id, filled when the mic menu opens.
    mics: RefCell<Vec<Device>>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    popover: OnceCell<Retained<NSPopover>>,
    /// The EQ panel of one app, a second popover next to the main one.
    eq_popover: RefCell<Option<Retained<NSPopover>>>,
    /// The app and sliders of the open EQ panel, for the preset menu.
    eq_key: RefCell<String>,
    eq_sliders: RefCell<Vec<Retained<BandSlider>>>,
    eq_preset_button: RefCell<Option<Retained<FlatButton>>>,
    engine_thread: RefCell<Option<JoinHandle<()>>>,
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

/// Loads settings, changes one app, saves. The engine notices the file change.
fn edit_app(path: &Path, key: &str, change: impl FnOnce(&mut AppSettings)) {
    let mut settings = match settings::load(path) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("not saving: {message}");
            return;
        }
    };
    change(settings.apps.entry(key.to_string()).or_default());
    if let Err(message) = settings::save(path, &settings) {
        eprintln!("could not save settings: {message}");
    }
}

/// Loads settings, puts a device at the top of its priority list, saves.
fn remember_choice(path: &Path, device: &Device, is_output: bool) {
    let mut settings = match settings::load(path) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("not saving: {message}");
            return;
        }
    };
    let priority = if is_output { &mut settings.output_priority } else { &mut settings.input_priority };
    settings::move_to_front(priority, &device.uid);
    if let Err(message) = settings::save(path, &settings) {
        eprintln!("could not save settings: {message}");
    }
}

/// Loads settings, changes the software volume of one output, saves. Same flow as `edit_app`.
fn edit_software_output_volume(path: &Path, device_uid: &str, slider: f32) {
    let mut settings = match settings::load(path) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("not saving: {message}");
            return;
        }
    };
    settings.software_output_volume.insert(device_uid.to_string(), slider);
    if let Err(message) = settings::save(path, &settings) {
        eprintln!("could not save settings: {message}");
    }
}

/// Slider plus percentage, for any volume. `set_volume` gets 0.0 to 1.0 and the 97% snap is already applied.
fn volume_row(mtm: MainThreadMarker, volume: f32, width: f64, set_volume: impl Fn(f32) + 'static) -> Retained<NSStackView> {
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
    row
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
            let slider_row = volume_row(mtm, volume, width - NAME_WIDTH - 8.0, move |volume| {
                let _ = devices::set_volume(id, volume);
            });
            row.addArrangedSubview(&slider_row);
        }
        None => row.addArrangedSubview(&label(mtm, "no volume control", 12.0, false, MUTED_TEXT)),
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
            eq_key: RefCell::new(String::new()),
            eq_sliders: RefCell::new(Vec::new()),
            eq_preset_button: RefCell::new(None),
            engine_thread: RefCell::new(None),
        });
        unsafe { msg_send![super(this), init] }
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
    }

    /// Builds the popover content fresh from the current devices, apps and settings.
    fn show_content(&self) {
        let Some(popover) = self.ivars().popover.get() else { return };
        self.close_eq(); // its anchor view is about to be replaced
        let mtm = self.mtm();
        let content = self.build_content(mtm);
        let view_controller = NSViewController::new(mtm);
        view_controller.setView(&content);
        popover.setContentViewController(Some(&view_controller));
        popover.setContentSize(content.fittingSize());
    }

    /// Rebuild after the current click has finished (a view must not replace itself mid-click).
    fn refresh_later(&self) {
        let nothing: Option<&AnyObject> = None;
        let _: () = unsafe { msg_send![self, performSelector: sel!(refresh), withObject: nothing, afterDelay: 0.0f64] };
    }

    fn quit(&self) {
        QUIT.store(true, Ordering::SeqCst);
        // Wait for the engine so every tap is released before we exit.
        if let Some(handle) = self.ivars().engine_thread.borrow_mut().take() {
            let _ = handle.join();
        }
        NSApplication::sharedApplication(self.mtm()).terminate(None);
    }

    // ----- content -----

    fn build_content(&self, mtm: MainThreadMarker) -> Retained<NSBox> {
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        let inner_width = POPOVER_WIDTH - 2.0 * PADDING;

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
        // Half-black tint over the popover glass: the desktop still blurs through, but bright
        // wallpapers or video behind it no longer wash out the gray text.
        root.setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.5));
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
                let row = self.build_device_row(mtm, device, device.id == default_id);
                fix_width(&row, width);
                stack.addArrangedSubview(&row);
            }
        }

        // Volume of the selected output.
        match devices::volume(default_id) {
            Some(volume) => {
                let row = volume_row(mtm, volume, width, move |volume| {
                    let _ = devices::set_volume(default_id, volume);
                });
                stack.addArrangedSubview(&row);
            }
            None => {
                // No hardware control (HDMI TV, Multi-Output): the engine lowers every app's gain instead.
                let device_uid = default_output_device_uid().unwrap_or_default();
                let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
                let volume = settings.software_output_volume.get(&device_uid).copied().unwrap_or(1.0);
                let path = self.ivars().settings_path.clone();
                let row = volume_row(mtm, volume, width, move |volume| edit_software_output_volume(&path, &device_uid, volume));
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

    fn build_device_row(&self, mtm: MainThreadMarker, device: &Device, selected: bool) -> Retained<ClickStack> {
        let id = device.id;
        let chosen = device.clone();
        let path = self.ivars().settings_path.clone();
        let controller: Retained<Controller> = unsafe { Retained::retain(self as *const Controller as *mut Controller) }.unwrap();
        let row = ClickStack::new(mtm, move || {
            if let Err(message) = devices::set_default_output(id) {
                eprintln!("could not change output: {message}");
            }
            remember_choice(&path, &chosen, true);
            controller.refresh_later();
        });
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
        let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(device_symbol(device.kind())), None);
        if let Some(symbol) = symbol {
            let icon = NSImageView::imageViewWithImage(&symbol, mtm);
            icon.setContentTintColor(Some(&gray(if selected { BLACK } else { WHITE })));
            circle.setContentView(Some(&icon));
        }
        fix_size(&circle, 30.0, 30.0);

        let name = label(mtm, &device.name, 14.0, selected, WHITE);
        let check = label(mtm, if selected { "✓" } else { "" }, 14.0, false, WHITE);
        // Icon and name on the left, the check mark pinned to the right edge.
        row.addView_inGravity(&circle, NSStackViewGravity::Leading);
        row.addView_inGravity(&name, NSStackViewGravity::Leading);
        row.addView_inGravity(&check, NSStackViewGravity::Trailing);
        row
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
                (false, "EQ".to_string()) // the lit state is drawn from the settings next time the popover opens
            })
        };

        let who = vertical_stack(mtm, 1.0);
        who.addArrangedSubview(&label(mtm, name, 14.0, true, WHITE));
        who.addArrangedSubview(&label(mtm, if is_playing { "Playing" } else { "Silent" }, 12.0, false, MUTED_TEXT));

        let header = horizontal_stack(mtm, 8.0);
        header.addView_inGravity(&who, NSStackViewGravity::Leading);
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

    /// Opens the EQ panel of one app beside the place that was clicked.
    fn show_eq(&self, key: &str, name: &str) {
        self.close_eq();
        let mtm = self.mtm();
        let application = NSApplication::sharedApplication(mtm);
        let (view, click) = match application.currentEvent().filter(|event| event.r#type() == NSEventType::LeftMouseDown).and_then(|event| {
            let view = event.window(mtm).and_then(|window| window.contentView())?;
            let point = view.convertPoint_fromView(event.locationInWindow(), None);
            Some((view, point))
        }) {
            Some(found) => found,
            // No click to anchor to (the LARAS_SHOW_EQ debug aid): use the middle of the main popover.
            None => {
                let Some(view) = self.ivars().popover.get().and_then(|popover| popover.contentViewController()).map(|controller| controller.view()) else {
                    return;
                };
                let middle = NSPoint::new(view.bounds().size.width / 2.0, view.bounds().size.height / 2.0);
                (view, middle)
            }
        };

        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        let gains = settings.apps.get(key).map_or([0.0; BAND_COUNT], |app| app.eq_gains);
        let content = self.build_eq_content(mtm, key, name, &gains);
        let view_controller = NSViewController::new(mtm);
        view_controller.setView(&content);

        let popover = NSPopover::new(mtm);
        popover.setBehavior(NSPopoverBehavior::Transient);
        if let Some(dark) = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }) {
            popover.setAppearance(Some(&dark));
        }
        popover.setContentViewController(Some(&view_controller));
        popover.setContentSize(content.fittingSize());
        let anchor = NSRect::new(click, NSSize::new(1.0, 1.0));
        popover.showRelativeToRect_ofView_preferredEdge(anchor, &view, NSRectEdge::MaxX);
        *self.ivars().eq_popover.borrow_mut() = Some(popover);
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
        let quit = FlatButton::new(mtm, "Quit", false, move || {
            controller.quit();
            (false, "Quit".to_string())
        });
        let footer = horizontal_stack(mtm, 8.0);
        footer.addView_inGravity(&reset, NSStackViewGravity::Leading);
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
    // Debug aid: open the popover right away, so it can be screenshotted without clicking.
    if std::env::var("LARAS_SHOW_POPOVER").is_ok() {
        if let Some(popover) = controller.ivars().popover.get() {
            popover.setBehavior(NSPopoverBehavior::ApplicationDefined); // stays open when another app is active
        }
        let nothing: Option<&AnyObject> = None;
        let _: () = unsafe { msg_send![&*controller, performSelector: sel!(togglePopover:), withObject: nothing, afterDelay: 0.8f64] };
        // Debug aid: LARAS_SHOW_EQ=<bundle id> (with LARAS_SHOW_POPOVER) also opens that app's EQ panel.
        if std::env::var("LARAS_SHOW_EQ").is_ok() {
            let _: () = unsafe { msg_send![&*controller, performSelector: sel!(showEqDebug), withObject: nothing, afterDelay: 1.6f64] };
        }
    }
    app.run();
    Ok(())
}
