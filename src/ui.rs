// Menu bar UI, minimal: an icon, and a popover with one row per app (slider, mute, boost).
// It only edits settings.json, exactly like the command line. The engine (a background
// thread) does the audio.

use std::cell::{OnceCell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::{MainThreadMarker, NSEdgeInsets, NSObject, NSObjectProtocol, NSRectEdge, NSString};

use crate::audio::describe_processes;
use crate::engine::{self, bundle_matches_app};
use crate::settings::{self, AppSettings, Settings};

pub static QUIT: AtomicBool = AtomicBool::new(false);

struct ControllerIvars {
    settings_path: PathBuf,
    /// Row index (the control's tag) -> app bundle id.
    keys: RefCell<Vec<String>>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    popover: OnceCell<Retained<NSPopover>>,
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

        #[unsafe(method(volumeChanged:))]
        fn volume_changed(&self, slider: &NSSlider) {
            let volume = (slider.doubleValue() / 100.0) as f32;
            self.edit_app(slider.tag(), |app| app.set_volume(volume));
        }

        #[unsafe(method(muteClicked:))]
        fn mute_clicked(&self, button: &NSButton) {
            let mut muted = false;
            self.edit_app(button.tag(), |app| {
                app.muted = !app.muted;
                muted = app.muted;
            });
            button.setTitle(&NSString::from_str(if muted { "Muted" } else { "Mute" }));
        }

        #[unsafe(method(boostClicked:))]
        fn boost_clicked(&self, button: &NSButton) {
            let mut boost = 1;
            self.edit_app(button.tag(), |app| {
                app.boost = if app.boost == 1 { 2 } else { 1 };
                boost = app.boost;
            });
            button.setTitle(&NSString::from_str(&format!("{boost}x")));
        }

        #[unsafe(method(quitClicked:))]
        fn quit_clicked(&self, _sender: &AnyObject) {
            self.quit();
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker, settings_path: PathBuf) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ControllerIvars {
            settings_path,
            keys: RefCell::new(Vec::new()),
            status_item: OnceCell::new(),
            popover: OnceCell::new(),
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
            let icon = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("slider.horizontal.3"),
                Some(&NSString::from_str("Laras")),
            );
            match icon {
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
        let mtm = self.mtm();
        let Some(button) = status_item.button(mtm) else { return };

        let content = self.build_content(mtm);
        let controller = NSViewController::new(mtm);
        controller.setView(&content);
        popover.setContentViewController(Some(&controller));
        popover.setContentSize(content.fittingSize());
        popover.showRelativeToRect_ofView_preferredEdge(button.bounds(), &button, NSRectEdge::MinY);
        NSApplication::sharedApplication(mtm).activate();
    }

    /// Apps to show: windowed apps that are playing sound, plus any app that has settings.
    fn apps_to_show(&self, settings: &Settings) -> Vec<(String, String)> {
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
            let is_playing = playing_bundles.iter().any(|playing| bundle_matches_app(&bundle_id, playing));
            if is_playing || settings.apps.contains_key(&bundle_id) {
                apps.push((bundle_id, name.to_string()));
            }
        }
        apps.sort_by_key(|(_, name)| name.to_lowercase());
        apps
    }

    fn build_content(&self, mtm: MainThreadMarker) -> Retained<NSStackView> {
        let settings = settings::load(&self.ivars().settings_path).unwrap_or_default();
        let apps = self.apps_to_show(&settings);
        *self.ivars().keys.borrow_mut() = apps.iter().map(|(bundle_id, _)| bundle_id.clone()).collect();

        let column = NSStackView::new(mtm);
        column.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        column.setAlignment(NSLayoutAttribute::Leading);
        column.setSpacing(10.0);
        column.setEdgeInsets(NSEdgeInsets { top: 14.0, left: 14.0, bottom: 14.0, right: 14.0 });

        let title = NSTextField::labelWithString(&NSString::from_str("Laras"), mtm);
        title.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
        column.addArrangedSubview(&title);

        if apps.is_empty() {
            let empty = NSTextField::labelWithString(&NSString::from_str("No apps are playing audio"), mtm);
            empty.setTextColor(Some(&NSColor::secondaryLabelColor()));
            column.addArrangedSubview(&empty);
        }
        for (index, (bundle_id, name)) in apps.iter().enumerate() {
            let app = settings.apps.get(bundle_id).cloned().unwrap_or_default();
            column.addArrangedSubview(&self.build_row(mtm, index, name, &app));
        }

        let quit = unsafe {
            let target: &AnyObject = self;
            NSButton::buttonWithTitle_target_action(&NSString::from_str("Quit Laras"), Some(target), Some(sel!(quitClicked:)), mtm)
        };
        column.addArrangedSubview(&quit);
        column
    }

    fn build_row(&self, mtm: MainThreadMarker, index: usize, name: &str, app: &AppSettings) -> Retained<NSStackView> {
        let target: &AnyObject = self;
        let row = NSStackView::new(mtm);
        row.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        row.setSpacing(8.0);

        let label = NSTextField::labelWithString(&NSString::from_str(name), mtm);
        label.widthAnchor().constraintEqualToConstant(130.0).setActive(true);

        let slider = unsafe {
            NSSlider::sliderWithValue_minValue_maxValue_target_action(
                (app.volume * 100.0) as f64,
                0.0,
                100.0,
                Some(target),
                Some(sel!(volumeChanged:)),
                mtm,
            )
        };
        slider.setTag(index as isize);
        slider.setContinuous(true);
        slider.widthAnchor().constraintEqualToConstant(140.0).setActive(true);

        let mute = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(if app.muted { "Muted" } else { "Mute" }),
                Some(target),
                Some(sel!(muteClicked:)),
                mtm,
            )
        };
        mute.setTag(index as isize);

        let boost = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(&format!("{}x", app.boost)),
                Some(target),
                Some(sel!(boostClicked:)),
                mtm,
            )
        };
        boost.setTag(index as isize);

        row.addArrangedSubview(&label);
        row.addArrangedSubview(&slider);
        row.addArrangedSubview(&mute);
        row.addArrangedSubview(&boost);
        row
    }

    /// Loads settings, changes one app, saves. The engine notices the file change.
    fn edit_app(&self, tag: isize, change: impl FnOnce(&mut AppSettings)) {
        let Some(key) = self.ivars().keys.borrow().get(tag as usize).cloned() else { return };
        let path = &self.ivars().settings_path;
        let mut settings = match settings::load(path) {
            Ok(settings) => settings,
            Err(message) => {
                eprintln!("not saving: {message}");
                return;
            }
        };
        change(settings.apps.entry(key).or_default());
        if let Err(message) = settings::save(path, &settings) {
            eprintln!("could not save settings: {message}");
        }
    }

    fn quit(&self) {
        QUIT.store(true, Ordering::SeqCst);
        // Wait for the engine so every tap is released before we exit.
        if let Some(handle) = self.ivars().engine_thread.borrow_mut().take() {
            let _ = handle.join();
        }
        NSApplication::sharedApplication(self.mtm()).terminate(None);
    }
}

pub fn run_app(settings_path: PathBuf) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("the UI must start on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory); // menu bar only, no Dock icon

    let controller = Controller::new(mtm, settings_path);
    controller.install_status_item(mtm);
    controller.start_engine();
    app.run();
    Ok(())
}
