//! macOS CGEvent sink, Quartz display geometry enumeration, and passive CGEventTap
//! physical takeover + double-Esc monitor.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bungee_protocol::coords::DisplayGeometry;
use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_graphics::display::{
    CGDirectDisplayID, CGDisplay, CGDisplayBounds, CGGetActiveDisplayList, CGMainDisplayID,
};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

use crate::{Button, InputError, Mods, Sink, Step, BUNGEE_EVENT_MAGIC};

const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(800);
const ESC_KEYCODE: i64 = 0x35;
const MOUSE_JITTER_PT: f64 = 10.0;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFDictionaryGetValueIfPresent(
        dict: *const c_void,
        key: *const c_void,
        value: *mut *const c_void,
    ) -> u8;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFRelease(cf: *const c_void);
}

pub fn is_accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

pub fn is_screen_capture_trusted() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Returns `true` when macOS reports `CGSSessionScreenIsLocked == true`.
pub fn is_screen_locked() -> bool {
    use core_foundation::string::CFString;
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return false;
        }
        let key = CFString::from_static_string("CGSSessionScreenIsLocked");
        let mut val: *const c_void = std::ptr::null();
        let present =
            CFDictionaryGetValueIfPresent(dict, key.as_concrete_TypeRef().cast::<c_void>(), &mut val);
        let locked = present != 0 && !val.is_null() && CFBooleanGetValue(val) != 0;
        CFRelease(dict);
        locked
    }
}

/// Enumerates active displays strictly via CoreGraphics (safe from any thread; avoids NSScreen).
pub fn list_displays() -> Vec<DisplayGeometry> {
    let mut ids = [0 as CGDirectDisplayID; 16];
    let mut count = 0u32;
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 || count == 0 {
        let main = unsafe { CGMainDisplayID() };
        return vec![geometry_for_display(main)];
    }
    ids[..count as usize].iter().copied().map(geometry_for_display).collect()
}

pub fn primary_display() -> DisplayGeometry {
    let main = unsafe { CGMainDisplayID() };
    geometry_for_display(main)
}

fn geometry_for_display(id: CGDirectDisplayID) -> DisplayGeometry {
    let bounds = unsafe { CGDisplayBounds(id) };
    let display = CGDisplay::new(id);
    let pixel_w = display.pixels_wide() as f64;
    let scale = if bounds.size.width > 0.0 && pixel_w > 0.0 {
        (pixel_w / bounds.size.width).max(1.0)
    } else {
        1.0
    };
    DisplayGeometry {
        id,
        origin_x: bounds.origin.x,
        origin_y: bounds.origin.y,
        logical_w: bounds.size.width,
        logical_h: bounds.size.height,
        scale_factor: scale,
    }
}

pub struct CgSink {
    source: CGEventSource,
}

fn flags(mods: Mods) -> CGEventFlags {
    let mut f = CGEventFlags::CGEventFlagNull;
    for (m, flag) in [
        (Mods::CMD, CGEventFlags::CGEventFlagCommand),
        (Mods::SHIFT, CGEventFlags::CGEventFlagShift),
        (Mods::ALT, CGEventFlags::CGEventFlagAlternate),
        (Mods::CTRL, CGEventFlags::CGEventFlagControl),
        (Mods::FN, CGEventFlags::CGEventFlagSecondaryFn),
    ] {
        if mods.contains(m) {
            f |= flag;
        }
    }
    f
}

fn cg_button(button: Button) -> CGMouseButton {
    match button {
        Button::Left => CGMouseButton::Left,
        Button::Right => CGMouseButton::Right,
        Button::Middle => CGMouseButton::Center,
    }
}

impl CgSink {
    pub fn new() -> Result<Self, InputError> {
        if !is_accessibility_trusted() {
            return Err(InputError::NotTrusted);
        }
        Self::unchecked()
    }

    pub fn unchecked() -> Result<Self, InputError> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| InputError::EventCreate)?;
        Ok(CgSink { source })
    }

    fn stamp(&self, ev: &CGEvent) {
        ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, BUNGEE_EVENT_MAGIC);
    }

    fn mouse(
        &self,
        kind: CGEventType,
        x: f64,
        y: f64,
        button: Button,
        clicks: u8,
        mods: Mods,
    ) -> Result<CGEvent, InputError> {
        let ev =
            CGEvent::new_mouse_event(self.source.clone(), kind, CGPoint::new(x, y), cg_button(button))
                .map_err(|_| InputError::EventCreate)?;
        ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, i64::from(clicks));
        ev.set_flags(flags(mods));
        self.stamp(&ev);
        Ok(ev)
    }

    fn key(&self, code: u16, down: bool, mods: Mods) -> Result<CGEvent, InputError> {
        let ev = CGEvent::new_keyboard_event(self.source.clone(), code, down)
            .map_err(|_| InputError::EventCreate)?;
        ev.set_flags(flags(mods));
        self.stamp(&ev);
        Ok(ev)
    }

    pub fn build(&self, step: &Step) -> Result<Vec<CGEvent>, InputError> {
        Ok(match step {
            Step::Move { x, y, dragging, mods } => {
                let (kind, button) = match dragging {
                    None => (CGEventType::MouseMoved, Button::Left),
                    Some(Button::Left) => (CGEventType::LeftMouseDragged, Button::Left),
                    Some(Button::Right) => (CGEventType::RightMouseDragged, Button::Right),
                    Some(Button::Middle) => (CGEventType::OtherMouseDragged, Button::Middle),
                };
                vec![self.mouse(kind, *x, *y, button, 0, *mods)?]
            }
            Step::Down { button, x, y, clicks, mods } => {
                let kind = match button {
                    Button::Left => CGEventType::LeftMouseDown,
                    Button::Right => CGEventType::RightMouseDown,
                    Button::Middle => CGEventType::OtherMouseDown,
                };
                vec![self.mouse(kind, *x, *y, *button, *clicks, *mods)?]
            }
            Step::Up { button, x, y, clicks, mods } => {
                let kind = match button {
                    Button::Left => CGEventType::LeftMouseUp,
                    Button::Right => CGEventType::RightMouseUp,
                    Button::Middle => CGEventType::OtherMouseUp,
                };
                vec![self.mouse(kind, *x, *y, *button, *clicks, *mods)?]
            }
            Step::Scroll { dx, dy, mods } => {
                let ev = CGEvent::new_scroll_event(
                    self.source.clone(),
                    ScrollEventUnit::PIXEL,
                    2,
                    *dy,
                    *dx,
                    0,
                )
                .map_err(|_| InputError::EventCreate)?;
                ev.set_flags(flags(*mods));
                self.stamp(&ev);
                vec![ev]
            }
            Step::KeyDown { code, mods } => vec![self.key(*code, true, *mods)?],
            Step::KeyUp { code, mods } => vec![self.key(*code, false, *mods)?],
            Step::Text { chunk } => {
                let down = self.key(0, true, Mods::NONE)?;
                down.set_string(chunk);
                let up = self.key(0, false, Mods::NONE)?;
                up.set_string(chunk);
                vec![down, up]
            }
            Step::Pause(_) => Vec::new(),
        })
    }
}

impl Sink for CgSink {
    fn emit(&mut self, step: &Step) -> Result<(), InputError> {
        if let Step::Pause(d) = step {
            std::thread::sleep(*d);
            return Ok(());
        }
        for ev in self.build(step)? {
            ev.post(CGEventTapLocation::HID);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeoverReason {
    PhysicalInput,
    DoubleEsc,
}

struct TapState {
    armed_esc: Option<Instant>,
    last_mouse: Option<(f64, f64)>,
    triggered: Option<TakeoverReason>,
    notify: tokio::sync::watch::Sender<Option<TakeoverReason>>,
}

struct TapContext {
    tap: *mut c_void,
    stop: Arc<AtomicBool>,
    state: Mutex<TapState>,
}

/// Passive `CGEventTap` monitor that fires on physical user mouse/keyboard input
/// (ignoring events tagged with `BUNGEE_EVENT_MAGIC`) or double-Esc within 800 ms.
pub struct TakeoverMonitor {
    stop: Arc<AtomicBool>,
    rx: tokio::sync::watch::Receiver<Option<TakeoverReason>>,
    runloop: Arc<Mutex<Option<CFRunLoop>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TakeoverMonitor {
    pub fn start() -> Result<Self, InputError> {
        if !is_accessibility_trusted() {
            return Err(InputError::NotTrusted);
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let runloop_slot: Arc<Mutex<Option<CFRunLoop>>> = Arc::new(Mutex::new(None));
        let rl_bg = Arc::clone(&runloop_slot);
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), InputError>>(1);

        let handle = thread::Builder::new()
            .name("bungee-takeover-tap".into())
            .spawn(move || {
                // kCGHIDEventTap = 0, kCGHeadInsertEventTap = 0, kCGEventTapOptionListenOnly = 1
                let mask: u64 = (1 << 1)  // LeftMouseDown
                    | (1 << 3)            // RightMouseDown
                    | (1 << 5)            // MouseMoved
                    | (1 << 10)           // KeyDown
                    | (1 << 22)           // ScrollWheel
                    | (1 << 25);          // OtherMouseDown

                let ctx = Box::new(TapContext {
                    tap: std::ptr::null_mut(),
                    stop: stop_bg,
                    state: Mutex::new(TapState {
                        armed_esc: None,
                        last_mouse: None,
                        triggered: None,
                        notify: tx,
                    }),
                });
                let ctx_ptr = Box::into_raw(ctx);
                let tap = unsafe {
                    CGEventTapCreate(0, 0, 1, mask, tap_callback, ctx_ptr.cast::<c_void>())
                };
                if tap.is_null() {
                    unsafe {
                        drop(Box::from_raw(ctx_ptr));
                    }
                    let _ = init_tx.send(Err(InputError::NotTrusted));
                    return;
                }
                unsafe {
                    (*ctx_ptr).tap = tap;
                    let src = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
                    let current = CFRunLoop::get_current();
                    CFRunLoopAddSource(
                        current.as_concrete_TypeRef() as *mut c_void,
                        src,
                        kCFRunLoopCommonModes as *const c_void,
                    );
                    CGEventTapEnable(tap, true);
                    *rl_bg.lock().unwrap() = Some(current);
                    let _ = init_tx.send(Ok(()));
                    CFRunLoop::run_current();
                    CGEventTapEnable(tap, false);
                    CFRelease(src);
                    CFRelease(tap);
                    drop(Box::from_raw(ctx_ptr));
                }
            })
            .map_err(|e| InputError::Backend(format!("failed to spawn takeover tap: {e}")))?;

        init_rx
            .recv()
            .map_err(|_| InputError::Backend("takeover tap exited during init".into()))??;

        Ok(Self { stop, rx, runloop: runloop_slot, thread: Some(handle) })
    }

    pub fn receiver(&self) -> tokio::sync::watch::Receiver<Option<TakeoverReason>> {
        self.rx.clone()
    }
}

impl Drop for TakeoverMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(rl) = self.runloop.lock().unwrap().take() {
            rl.stop();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

extern "C" fn tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    if user_info.is_null() || event.is_null() {
        return event;
    }
    let ctx = unsafe { &*user_info.cast::<TapContext>() };
    // kCGEventTapDisabledByTimeout = 0xFFFFFFFE
    if event_type == 0xFFFFFFFE && !ctx.stop.load(Ordering::Acquire) {
        unsafe {
            CGEventTapEnable(ctx.tap, true);
        }
        return event;
    }
    let user_data = unsafe { CGEventGetIntegerValueField(event, EventField::EVENT_SOURCE_USER_DATA) };
    if user_data == BUNGEE_EVENT_MAGIC {
        return event;
    }

    if let Ok(mut st) = ctx.state.lock() {
        if st.triggered.is_some() {
            return event;
        }
        let reason = match event_type {
            10 => {
                // KeyDown
                let keycode =
                    unsafe { CGEventGetIntegerValueField(event, EventField::KEYBOARD_EVENT_KEYCODE) };
                if keycode == ESC_KEYCODE {
                    let now = Instant::now();
                    if st.armed_esc.is_some_and(|t| now.duration_since(t) <= DOUBLE_ESC_WINDOW) {
                        Some(TakeoverReason::DoubleEsc)
                    } else {
                        st.armed_esc = Some(now);
                        Some(TakeoverReason::PhysicalInput)
                    }
                } else {
                    Some(TakeoverReason::PhysicalInput)
                }
            }
            5 => {
                // MouseMoved with jitter deadzone
                let pt = unsafe { CGEventGetLocation(event) };
                let moved = match st.last_mouse {
                    Some((lx, ly)) => (pt.x - lx).hypot(pt.y - ly) > MOUSE_JITTER_PT,
                    None => {
                        st.last_mouse = Some((pt.x, pt.y));
                        false
                    }
                };
                if moved {
                    Some(TakeoverReason::PhysicalInput)
                } else {
                    None
                }
            }
            1 | 3 | 22 | 25 => Some(TakeoverReason::PhysicalInput),
            _ => None,
        };
        if let Some(r) = reason {
            st.triggered = Some(r);
            let _ = st.notify.send(Some(r));
        }
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(step: Step) -> CGEvent {
        let sink = CgSink::unchecked().expect("event source");
        sink.build(&step).expect("build").remove(0)
    }

    #[test]
    fn synthetic_events_carry_bungee_magic_sentinel() {
        let ev = one(Step::Down {
            button: Button::Left,
            x: 321.0,
            y: 123.0,
            clicks: 2,
            mods: Mods::CMD.with(Mods::SHIFT),
        });
        assert_eq!(
            ev.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            BUNGEE_EVENT_MAGIC
        );
        assert_eq!(ev.location().x, 321.0);
        assert_eq!(ev.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE), 2);
        let f = ev.get_flags();
        assert!(f.contains(CGEventFlags::CGEventFlagCommand | CGEventFlags::CGEventFlagShift));
    }

    #[test]
    fn key_and_scroll_and_text_events_carry_sentinel_and_expected_fields() {
        let key = one(Step::KeyDown { code: 0x08, mods: Mods::CMD });
        assert_eq!(
            key.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            BUNGEE_EVENT_MAGIC
        );
        assert_eq!(key.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE), 0x08);

        let scroll = one(Step::Scroll { dx: 0, dy: -120, mods: Mods::NONE });
        assert_eq!(scroll.get_type() as u32, CGEventType::ScrollWheel as u32);
        assert_eq!(
            scroll.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            BUNGEE_EVENT_MAGIC
        );

        let sink = CgSink::unchecked().expect("event source");
        let evs = sink.build(&Step::Text { chunk: "한글".into() }).expect("build");
        assert_eq!(evs.len(), 2);
        assert_eq!(
            evs[0].get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            BUNGEE_EVENT_MAGIC
        );
    }

    #[test]
    fn core_graphics_display_list_works_off_main_thread() {
        let displays = thread::spawn(list_displays).join().unwrap();
        assert!(!displays.is_empty());
        assert!(displays[0].logical_w > 0.0 && displays[0].logical_h > 0.0);
    }
}
