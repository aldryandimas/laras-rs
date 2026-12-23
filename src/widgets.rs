// Hand-drawn widgets for the monochrome look: FlatButton, FlatSlider, ClickStack.
// Colors come from the design tokens in the plan: black, #0D0D0D cards, #262626 lines, #404040 buttons.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::{MainThreadMarker, NSDictionary, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

pub fn gray(level: u8) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(level as f64 / 255.0, level as f64 / 255.0, level as f64 / 255.0, 1.0)
}

/// White at a given opacity: cards and lines that let the glass behind them show through.
pub fn white_alpha(alpha: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, alpha)
}

pub const BLACK: u8 = 0x00;
pub const LINE: u8 = 0x26;
pub const BUTTON_LINE: u8 = 0x40;
pub const DIM: u8 = 0x55;
pub const MUTED_TEXT: u8 = 0xC4; // lighter than the mockup's #A1A1A1, which is too faint on glass
pub const WHITE: u8 = 0xFF;

fn text_attributes(color: &NSColor, font: &NSFont) -> Retained<NSDictionary<NSString, AnyObject>> {
    unsafe {
        NSDictionary::from_slices(
            &[NSForegroundColorAttributeName, NSFontAttributeName],
            &[color as &AnyObject, font as &AnyObject],
        )
    }
}

// ---------- FlatButton ----------

pub struct FlatButtonIvars {
    title: RefCell<String>,
    on: Cell<bool>,
    /// Called on click. Returns the new (on, title).
    handler: RefCell<Box<dyn Fn() -> (bool, String)>>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = FlatButtonIvars]
    pub struct FlatButton;

    unsafe impl NSObjectProtocol for FlatButton {}

    impl FlatButton {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            let on = self.ivars().on.get();
            let inner = NSRect::new(NSPoint::new(0.5, 0.5), NSSize::new(bounds.size.width - 1.0, bounds.size.height - 1.0));
            let shape = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(inner, 8.0, 8.0);
            if on {
                gray(WHITE).setFill();
                shape.fill();
            } else {
                gray(BUTTON_LINE).setStroke();
                shape.setLineWidth(1.0);
                shape.stroke();
            }
            let text_color = if on { gray(BLACK) } else { gray(WHITE) };
            let attributes = text_attributes(&text_color, &NSFont::boldSystemFontOfSize(12.0));
            let title = NSString::from_str(&self.ivars().title.borrow());
            let size = unsafe { title.sizeWithAttributes(Some(&attributes)) };
            let origin = NSPoint::new((bounds.size.width - size.width) / 2.0, (bounds.size.height - size.height) / 2.0);
            unsafe { title.drawAtPoint_withAttributes(origin, Some(&attributes)) };
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            let (on, title) = (self.ivars().handler.borrow())();
            self.ivars().on.set(on);
            *self.ivars().title.borrow_mut() = title;
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(intrinsicContentSize))]
        fn intrinsic_content_size(&self) -> NSSize {
            let attributes = text_attributes(&gray(WHITE), &NSFont::boldSystemFontOfSize(12.0));
            let width = unsafe { NSString::from_str(&self.ivars().title.borrow()).sizeWithAttributes(Some(&attributes)).width };
            NSSize::new((width + 24.0).max(44.0), 26.0)
        }
    }
);

impl FlatButton {
    pub fn set_on(&self, on: bool) {
        self.ivars().on.set(on);
        self.setNeedsDisplay(true);
    }

    pub fn set_title(&self, title: &str) {
        *self.ivars().title.borrow_mut() = title.to_string();
        self.invalidateIntrinsicContentSize();
        self.setNeedsDisplay(true);
    }

    pub fn new(mtm: MainThreadMarker, title: &str, on: bool, handler: impl Fn() -> (bool, String) + 'static) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(FlatButtonIvars {
            title: RefCell::new(title.to_string()),
            on: Cell::new(on),
            handler: RefCell::new(Box::new(handler)),
        });
        unsafe { msg_send![super(this), init] }
    }
}

// ---------- FlatSlider ----------

pub struct FlatSliderIvars {
    value: Cell<f64>, // 0 to 100
    /// Scrolling needs the position before the handler snapped it (the 97% snap would trap a scroll down from 100%).
    scroll_raw: Cell<f64>,
    /// The value the last scroll ended on. If `value` differs, a click or drag moved the slider since.
    scroll_shown: Cell<f64>,
    dimmed: Cell<bool>,
    /// Called while dragging with the raw value. Returns the value to show (e.g. snapped to 100).
    handler: RefCell<Box<dyn Fn(f64) -> f64>>,
}

const KNOB: f64 = 14.0;
const TRACK_HEIGHT: f64 = 4.0;

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = FlatSliderIvars]
    pub struct FlatSlider;

    unsafe impl NSObjectProtocol for FlatSlider {}

    impl FlatSlider {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            let middle = bounds.size.height / 2.0;
            let travel = bounds.size.width - KNOB;
            let knob_x = self.ivars().value.get() / 100.0 * travel;
            let fill_color = if self.ivars().dimmed.get() { gray(DIM) } else { gray(WHITE) };

            let track = NSRect::new(NSPoint::new(0.0, middle - TRACK_HEIGHT / 2.0), NSSize::new(bounds.size.width, TRACK_HEIGHT));
            gray(LINE).setFill();
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(track, 2.0, 2.0).fill();

            let filled = NSRect::new(track.origin, NSSize::new(knob_x + KNOB / 2.0, TRACK_HEIGHT));
            fill_color.setFill();
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(filled, 2.0, 2.0).fill();

            let knob = NSRect::new(NSPoint::new(knob_x, middle - KNOB / 2.0), NSSize::new(KNOB, KNOB));
            NSBezierPath::bezierPathWithOvalInRect(knob).fill();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.update_from(event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.update_from(event);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            self.scroll_by(event);
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(intrinsicContentSize))]
        fn intrinsic_content_size(&self) -> NSSize {
            NSSize::new(-1.0, 24.0) // -1 = NSViewNoIntrinsicMetric, so the width is up to the layout
        }
    }
);

impl FlatSlider {
    pub fn new(mtm: MainThreadMarker, value: f64, dimmed: bool, handler: impl Fn(f64) -> f64 + 'static) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(FlatSliderIvars {
            value: Cell::new(value),
            scroll_raw: Cell::new(value),
            scroll_shown: Cell::new(-1.0),
            dimmed: Cell::new(dimmed),
            handler: RefCell::new(Box::new(handler)),
        });
        unsafe { msg_send![super(this), init] }
    }

    pub fn value(&self) -> f64 {
        self.ivars().value.get()
    }

    /// Moves the knob without calling the handler (the value changed somewhere else, like the volume keys).
    pub fn set_value(&self, value: f64) {
        self.ivars().value.set(value);
        self.setNeedsDisplay(true);
    }

    pub fn set_dimmed(&self, dimmed: bool) {
        self.ivars().dimmed.set(dimmed);
        self.setNeedsDisplay(true);
    }

    /// Scrolling over the slider moves it: up is louder, whatever the "natural scrolling" setting is.
    fn scroll_by(&self, event: &NSEvent) {
        let mut delta = event.scrollingDeltaY();
        if event.isDirectionInvertedFromDevice() {
            delta = -delta;
        }
        // A mouse wheel sends whole steps, a trackpad sends many small ones.
        let percent_per_unit = if event.hasPreciseScrollingDeltas() { 0.4 } else { 2.0 };
        let ivars = self.ivars();
        let start = if ivars.value.get() == ivars.scroll_shown.get() { ivars.scroll_raw.get() } else { ivars.value.get() };
        let raw = (start + delta * percent_per_unit).clamp(0.0, 100.0);
        let shown = (ivars.handler.borrow())(raw);
        ivars.scroll_raw.set(raw);
        ivars.scroll_shown.set(shown);
        ivars.value.set(shown);
        self.setNeedsDisplay(true);
    }

    fn update_from(&self, event: &NSEvent) {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let travel = (self.bounds().size.width - KNOB).max(1.0);
        let raw = ((point.x - KNOB / 2.0) / travel * 100.0).clamp(0.0, 100.0).round();
        let shown = (self.ivars().handler.borrow())(raw);
        self.ivars().value.set(shown);
        self.setNeedsDisplay(true);
    }
}

// ---------- BandSlider (vertical, for the EQ) ----------

pub struct BandSliderIvars {
    value: Cell<f64>, // dB, -12 to 12
    /// Called while dragging with the dB value. Returns the value to show.
    handler: RefCell<Box<dyn Fn(f64) -> f64>>,
}

const BAND_RANGE: f64 = 12.0;

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = BandSliderIvars]
    pub struct BandSlider;

    unsafe impl NSObjectProtocol for BandSlider {}

    impl BandSlider {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            let center_x = bounds.size.width / 2.0;
            let travel = bounds.size.height - KNOB;
            let value = self.ivars().value.get();
            let knob_y = (value + BAND_RANGE) / (2.0 * BAND_RANGE) * travel;
            let zero_y = travel / 2.0 + KNOB / 2.0;

            let track = NSRect::new(NSPoint::new(center_x - TRACK_HEIGHT / 2.0, 0.0), NSSize::new(TRACK_HEIGHT, bounds.size.height));
            white_alpha(0.2).setFill(); // a gray track vanishes on the glass behind the panel
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(track, 2.0, 2.0).fill();

            // Filled from the 0 dB line to the knob.
            let knob_center = knob_y + KNOB / 2.0;
            let (low, high) = if knob_center < zero_y { (knob_center, zero_y) } else { (zero_y, knob_center) };
            gray(WHITE).setFill();
            let filled = NSRect::new(NSPoint::new(center_x - TRACK_HEIGHT / 2.0, low), NSSize::new(TRACK_HEIGHT, high - low));
            NSBezierPath::bezierPathWithRect(filled).fill();

            // 0 dB tick
            gray(BUTTON_LINE).setFill();
            NSBezierPath::bezierPathWithRect(NSRect::new(NSPoint::new(center_x - 7.0, zero_y - 0.5), NSSize::new(14.0, 1.0))).fill();

            gray(WHITE).setFill();
            NSBezierPath::bezierPathWithOvalInRect(NSRect::new(NSPoint::new(center_x - KNOB / 2.0, knob_y), NSSize::new(KNOB, KNOB))).fill();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.update_from(event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.update_from(event);
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(intrinsicContentSize))]
        fn intrinsic_content_size(&self) -> NSSize {
            NSSize::new(24.0, 130.0)
        }
    }
);

impl BandSlider {
    pub fn new(mtm: MainThreadMarker, value: f64, handler: impl Fn(f64) -> f64 + 'static) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(BandSliderIvars { value: Cell::new(value), handler: RefCell::new(Box::new(handler)) });
        unsafe { msg_send![super(this), init] }
    }

    /// For presets: moves the knob without calling the handler.
    pub fn set_value(&self, value: f64) {
        self.ivars().value.set(value);
        self.setNeedsDisplay(true);
    }

    fn update_from(&self, event: &NSEvent) {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let travel = (self.bounds().size.height - KNOB).max(1.0);
        let raw = (point.y - KNOB / 2.0) / travel * (2.0 * BAND_RANGE) - BAND_RANGE;
        // Half-dB steps, and a small zone around 0 that snaps to flat.
        let stepped = (raw.clamp(-BAND_RANGE, BAND_RANGE) * 2.0).round() / 2.0;
        let snapped = if stepped.abs() <= 0.5 { 0.0 } else { stepped };
        let shown = (self.ivars().handler.borrow())(snapped);
        self.ivars().value.set(shown);
        self.setNeedsDisplay(true);
    }
}

// ---------- ClickStack ----------

pub struct ClickStackIvars {
    handler: RefCell<Box<dyn Fn()>>,
}

define_class!(
    /// A stack view that runs a closure when clicked (used for the output device rows).
    #[unsafe(super = NSStackView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ClickStackIvars]
    pub struct ClickStack;

    unsafe impl NSObjectProtocol for ClickStack {}

    impl ClickStack {
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            (self.ivars().handler.borrow())();
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }
    }
);

impl ClickStack {
    pub fn new(mtm: MainThreadMarker, handler: impl Fn() + 'static) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ClickStackIvars { handler: RefCell::new(Box::new(handler)) });
        unsafe { msg_send![super(this), init] }
    }
}

// ---------- plain helpers ----------

/// A card: faint white fill and border over the glass, radius 10. Put a stack inside with `set_content`.
pub fn card(mtm: MainThreadMarker, content: &NSView) -> Retained<NSBox> {
    let card = NSBox::new(mtm);
    card.setBoxType(NSBoxType::Custom);
    card.setTitlePosition(NSTitlePosition::NoTitle);
    card.setFillColor(&white_alpha(0.06));
    card.setBorderColor(&white_alpha(0.14));
    card.setBorderWidth(1.0);
    card.setCornerRadius(10.0);
    card.setContentViewMargins(NSSize::new(12.0, 10.0));
    card.setContentView(Some(content));
    card
}

pub fn label(mtm: MainThreadMarker, text: &str, size: f64, bold: bool, color: u8) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    let font = if bold { NSFont::boldSystemFontOfSize(size) } else { NSFont::systemFontOfSize(size) };
    field.setFont(Some(&font));
    field.setTextColor(Some(&gray(color)));
    field
}
