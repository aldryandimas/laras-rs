// A small panel in the lower middle of the screen that shows the volume after F11/F12, then fades away.
// It never takes focus and ignores the mouse.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, ClassType, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

use crate::widgets::{gray, label, MUTED_TEXT, WHITE};

const WIDTH: f64 = 240.0;
const HEIGHT: f64 = 84.0;
const SHOW_FOR: f64 = 1.2;
const BAR_STEPS: usize = 16; // the same 1/16 as one key press

struct HudIvars {
    panel: Retained<NSPanel>,
    title: Retained<NSTextField>,
    bar: Retained<NSTextField>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = HudIvars]
    struct Hud;

    unsafe impl NSObjectProtocol for Hud {}

    impl Hud {
        #[unsafe(method(hide))]
        fn hide(&self) {
            self.ivars().panel.orderOut(None);
        }
    }
);

thread_local! {
    /// Built on the first key press. Lives on the main thread, where the event tap callback runs.
    static HUD: RefCell<Option<Retained<Hud>>> = const { RefCell::new(None) };
}

/// The bar as text: "■■■■■□□□□□□□□□□□" for 5/16.
fn bar_text(volume: f32) -> String {
    let filled = (volume.clamp(0.0, 1.0) * BAR_STEPS as f32).round() as usize;
    format!("{}{}", "■".repeat(filled), "□".repeat(BAR_STEPS - filled))
}

fn build(mtm: MainThreadMarker) -> Retained<Hud> {
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT));
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(NSPanel::alloc(mtm), rect, style, NSBackingStoreType::Buffered, false);
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setLevel(NSStatusWindowLevel);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setIgnoresMouseEvents(true);
    panel.setCollectionBehavior(NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::Stationary);

    let title = label(mtm, "", 13.0, true, WHITE);
    let bar = label(mtm, "", 12.0, false, MUTED_TEXT);
    for text in [&title, &bar] {
        text.setAlignment(NSTextAlignment::Center);
    }
    let column = NSStackView::new(mtm);
    column.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    column.setSpacing(8.0);
    column.addArrangedSubview(&title);
    column.addArrangedSubview(&bar);

    let background = NSBox::new(mtm);
    background.setBoxType(NSBoxType::Custom);
    background.setTitlePosition(NSTitlePosition::NoTitle);
    background.setFillColor(&NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.78));
    background.setBorderColor(&gray(0x40));
    background.setBorderWidth(1.0);
    background.setCornerRadius(14.0);
    background.setContentViewMargins(NSSize::new(16.0, 16.0));
    background.setContentView(Some(&column));
    panel.setContentView(Some(&background));

    let this = Hud::alloc(mtm).set_ivars(HudIvars { panel, title, bar });
    unsafe { msg_send![super(this), init] }
}

/// Shows "Device name" over a bar of the volume (0.0 to 1.0) for a moment. A muted output shows "Muted" and an empty bar.
pub fn show(device_name: &str, volume: f32, muted: bool) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let hud = HUD.with(|slot| slot.borrow_mut().get_or_insert_with(|| build(mtm)).clone());
    let ivars = hud.ivars();
    let state = if muted { "Muted".to_string() } else { format!("{:.0}%", volume * 100.0) };
    ivars.title.setStringValue(&NSString::from_str(&format!("{device_name}  {state}")));
    ivars.bar.setStringValue(&NSString::from_str(&bar_text(if muted { 0.0 } else { volume })));

    if let Some(screen) = NSScreen::mainScreen(mtm) {
        let area = screen.visibleFrame();
        let x = area.origin.x + (area.size.width - WIDTH) / 2.0;
        let y = area.origin.y + 120.0;
        ivars.panel.setFrame_display(NSRect::new(NSPoint::new(x, y), NSSize::new(WIDTH, HEIGHT)), true);
    }
    ivars.panel.orderFrontRegardless();

    if std::env::var("LARAS_SHOW_HUD").is_ok() {
        return; // debug aid: stays up so it can be screenshotted
    }
    // Every key press restarts the countdown, so holding the key keeps the panel up.
    let nothing: Option<&AnyObject> = None;
    unsafe {
        let _: () = msg_send![NSObject::class(), cancelPreviousPerformRequestsWithTarget: &*hud];
        let _: () = msg_send![&*hud, performSelector: sel!(hide), withObject: nothing, afterDelay: SHOW_FOR];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_fills_in_sixteenths() {
        assert_eq!(bar_text(0.0), "□□□□□□□□□□□□□□□□");
        assert_eq!(bar_text(1.0), "■■■■■■■■■■■■■■■■");
        assert_eq!(bar_text(0.5).chars().filter(|c| *c == '■').count(), 8);
        assert_eq!(bar_text(5.0), bar_text(1.0));
    }
}
