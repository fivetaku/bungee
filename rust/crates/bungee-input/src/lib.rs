//! In-process mouse/keyboard injection with strict reverse-order release, two-layer
//! cancellation, chunked text/scroll, dry-run isolation, and physical takeover detection.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub mod executor;
#[cfg(target_os = "macos")]
pub mod macos;

/// 64-bit magic sentinel stamped onto every synthetic CGEvent (`EVENT_SOURCE_USER_DATA`)
/// so the passive event tap distinguishes bungee's own events from physical user input.
pub const BUNGEE_EVENT_MAGIC: i64 = 0x4255_4E47_4545_0001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "left" | "primary" => Some(Self::Left),
            "right" | "secondary" => Some(Self::Right),
            "middle" | "center" => Some(Self::Middle),
            _ => None,
        }
    }
}

/// Modifier key bitset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Mods(u8);

impl Mods {
    pub const NONE: Mods = Mods(0);
    pub const CMD: Mods = Mods(1);
    pub const SHIFT: Mods = Mods(1 << 1);
    pub const ALT: Mods = Mods(1 << 2);
    pub const CTRL: Mods = Mods(1 << 3);
    pub const FN: Mods = Mods(1 << 4);

    pub fn contains(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }
    pub fn with(self, other: Mods) -> Mods {
        Mods(self.0 | other.0)
    }
    pub fn without(self, other: Mods) -> Mods {
        Mods(self.0 & !other.0)
    }
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn parse(name: &str) -> Option<Mods> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" => Mods::CMD,
            "shift" => Mods::SHIFT,
            "alt" | "option" | "opt" => Mods::ALT,
            "ctrl" | "control" => Mods::CTRL,
            "fn" | "function" => Mods::FN,
            _ => return None,
        })
    }

    pub fn wire_name(self) -> &'static str {
        match self {
            Mods::CMD => "cmd",
            Mods::SHIFT => "shift",
            Mods::ALT => "option",
            Mods::CTRL => "ctrl",
            _ => "fn",
        }
    }

    pub fn keycode(self) -> u16 {
        match self {
            Mods::CMD => 0x37,
            Mods::SHIFT => 0x38,
            Mods::ALT => 0x3A,
            Mods::CTRL => 0x3B,
            _ => 0x3F,
        }
    }
}

/// Named key virtual keycodes (macOS HIToolbox).
pub fn named_keycode(name: &str) -> Option<u16> {
    let lower = name.trim().to_ascii_lowercase();
    Some(match lower.as_str() {
        "enter" | "return" => 0x24,
        "tab" => 0x30,
        "space" => 0x31,
        "backspace" => 0x33,
        "delete" | "forwarddelete" | "fwd-delete" => 0x75,
        "escape" | "esc" => 0x35,
        "left" | "arrowleft" => 0x7B,
        "right" | "arrowright" => 0x7C,
        "down" | "arrowdown" => 0x7D,
        "up" | "arrowup" => 0x7E,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" => 0x74,
        "pagedown" => 0x79,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        _ => return None,
    })
}

/// Character virtual keycode and Shift flag (US ANSI physical positions for shortcuts).
pub fn char_keycode(c: char) -> Option<(u16, bool)> {
    const PLAIN: &[(char, u16)] = &[
        ('a', 0x00), ('s', 0x01), ('d', 0x02), ('f', 0x03), ('h', 0x04), ('g', 0x05),
        ('z', 0x06), ('x', 0x07), ('c', 0x08), ('v', 0x09), ('b', 0x0B), ('q', 0x0C),
        ('w', 0x0D), ('e', 0x0E), ('r', 0x0F), ('y', 0x10), ('t', 0x11), ('1', 0x12),
        ('2', 0x13), ('3', 0x14), ('4', 0x15), ('6', 0x16), ('5', 0x17), ('=', 0x18),
        ('9', 0x19), ('7', 0x1A), ('-', 0x1B), ('8', 0x1C), ('0', 0x1D), (']', 0x1E),
        ('o', 0x1F), ('u', 0x20), ('[', 0x21), ('i', 0x22), ('p', 0x23), ('l', 0x25),
        ('j', 0x26), ('\'', 0x27), ('k', 0x28), (';', 0x29), ('\\', 0x2A), (',', 0x2B),
        ('/', 0x2C), ('n', 0x2D), ('m', 0x2E), ('.', 0x2F), ('`', 0x32), (' ', 0x31),
    ];
    const SHIFTED: &[(char, char)] = &[
        ('!', '1'), ('@', '2'), ('#', '3'), ('$', '4'), ('%', '5'), ('^', '6'),
        ('&', '7'), ('*', '8'), ('(', '9'), (')', '0'), ('_', '-'), ('+', '='),
        ('{', '['), ('}', ']'), ('|', '\\'), (':', ';'), ('"', '\''), ('<', ','),
        ('>', '.'), ('?', '/'), ('~', '`'),
    ];
    let find = |ch: char| PLAIN.iter().find(|(k, _)| *k == ch).map(|(_, code)| *code);
    if let Some(code) = find(c) {
        return Some((code, false));
    }
    if c.is_ascii_uppercase() {
        return find(c.to_ascii_lowercase()).map(|code| (code, true));
    }
    SHIFTED
        .iter()
        .find(|(s, _)| *s == c)
        .and_then(|(_, base)| find(*base))
        .map(|code| (code, true))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldItem {
    Button(Button),
    Modifier(Mods),
    Key(u16),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Move { x: f64, y: f64, dragging: Option<Button>, mods: Mods },
    Down { button: Button, x: f64, y: f64, clicks: u8, mods: Mods },
    Up { button: Button, x: f64, y: f64, clicks: u8, mods: Mods },
    Scroll { dx: i32, dy: i32, mods: Mods },
    KeyDown { code: u16, mods: Mods },
    KeyUp { code: u16, mods: Mods },
    Text { chunk: String },
    Pause(Duration),
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum InputError {
    NotTrusted,
    EventCreate,
    Unmappable(char),
    UnknownKey(String),
    ButtonHeld,
    InvalidTextNul,
    Cancelled,
    Disabled,
    Backend(String),
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputError::NotTrusted => write!(f, "accessibility permission is not granted"),
            InputError::EventCreate => write!(f, "could not create a system event"),
            InputError::Unmappable(c) => write!(f, "no key for {c:?} with modifiers held"),
            InputError::UnknownKey(k) => write!(f, "unknown key name {k:?}"),
            InputError::ButtonHeld => write!(f, "a mouse button is already held"),
            InputError::InvalidTextNul => write!(f, "text contains NUL byte"),
            InputError::Cancelled => write!(f, "input action cancelled"),
            InputError::Disabled => write!(f, "live input is disabled (dry-run / observe-only)"),
            InputError::Backend(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for InputError {}

pub trait Sink {
    fn emit(&mut self, step: &Step) -> Result<(), InputError>;
}

/// Records emitted steps without touching OS input (for tests and previews).
#[derive(Default)]
pub struct Recorder {
    pub steps: Vec<Step>,
}

impl Recorder {
    pub fn events(&self) -> Vec<Step> {
        self.steps.iter().filter(|s| !matches!(s, Step::Pause(_))).cloned().collect()
    }
}

impl Sink for Recorder {
    fn emit(&mut self, step: &Step) -> Result<(), InputError> {
        self.steps.push(step.clone());
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub press_gap: Duration,
    pub multi_click: Duration,
    pub multi_click_radius: f64,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            press_gap: Duration::from_millis(8),
            multi_click: Duration::from_millis(500),
            multi_click_radius: 4.0,
        }
    }
}

struct LastClick {
    at: Instant,
    pos: (f64, f64),
    button: Button,
    count: u8,
}

/// Text chunk size in characters for cancellation responsiveness (also well under 20 UTF-16 units).
pub const TEXT_CHUNK_CHARS: usize = 8;
/// Scroll chunk size in discrete ticks for cancellation responsiveness.
pub const SCROLL_CHUNK_TICKS: i32 = 4;

pub struct Injector<S: Sink> {
    sink: S,
    timing: Timing,
    pos: (f64, f64),
    /// Unified acquisition-order stack of currently held buttons, modifiers, and keys.
    held: Vec<HeldItem>,
    last_click: Option<LastClick>,
}

impl<S: Sink> Injector<S> {
    pub fn new(sink: S) -> Self {
        Self::with_timing(sink, Timing::default())
    }

    pub fn with_timing(sink: S, timing: Timing) -> Self {
        Injector { sink, timing, pos: (0.0, 0.0), held: Vec::new(), last_click: None }
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    pub fn position(&self) -> (f64, f64) {
        self.pos
    }

    pub fn held_button(&self) -> Option<Button> {
        self.held.iter().rev().find_map(|item| match item {
            HeldItem::Button(b) => Some(*b),
            _ => None,
        })
    }

    pub fn held_items(&self) -> &[HeldItem] {
        &self.held
    }

    pub fn held_modifier_names(&self) -> Vec<String> {
        self.held
            .iter()
            .filter_map(|item| match item {
                HeldItem::Modifier(m) => Some(m.wire_name().to_string()),
                _ => None,
            })
            .collect()
    }

    fn mods(&self) -> Mods {
        self.held.iter().fold(Mods::NONE, |all, item| match item {
            HeldItem::Modifier(m) => all.with(*m),
            _ => all,
        })
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<(), InputError> {
        self.pos = (x, y);
        let step = Step::Move { x, y, dragging: self.held_button(), mods: self.mods() };
        self.sink.emit(&step)
    }

    pub fn move_by(&mut self, dx: f64, dy: f64) -> Result<(), InputError> {
        self.move_to(self.pos.0 + dx, self.pos.1 + dy)
    }

    pub fn click(&mut self, button: Button, count: u8) -> Result<(), InputError> {
        self.click_at(button, count, Instant::now())
    }

    fn click_at(&mut self, button: Button, count: u8, now: Instant) -> Result<(), InputError> {
        if self.held_button().is_some() {
            return Err(InputError::ButtonHeld);
        }
        let count = count.clamp(1, 3);
        let first = if count == 1 { self.chained_count(button, now) } else { 1 };
        let last = if count == 1 { first } else { count };
        let (x, y) = self.pos;
        let mods = self.mods();
        for clicks in first..=last {
            if clicks > first {
                self.sink.emit(&Step::Pause(self.timing.press_gap))?;
            }
            self.sink.emit(&Step::Down { button, x, y, clicks, mods })?;
            self.sink.emit(&Step::Pause(self.timing.press_gap))?;
            self.sink.emit(&Step::Up { button, x, y, clicks, mods })?;
        }
        self.last_click = Some(LastClick { at: now, pos: self.pos, button, count: last });
        Ok(())
    }

    fn chained_count(&self, button: Button, now: Instant) -> u8 {
        match &self.last_click {
            Some(prev)
                if prev.button == button
                    && prev.count < 3
                    && now.saturating_duration_since(prev.at) <= self.timing.multi_click
                    && (prev.pos.0 - self.pos.0).hypot(prev.pos.1 - self.pos.1)
                        <= self.timing.multi_click_radius =>
            {
                prev.count + 1
            }
            _ => 1,
        }
    }

    /// Holds a mouse button down. Records in `held` ONLY after `sink.emit` succeeds.
    pub fn press(&mut self, button: Button) -> Result<(), InputError> {
        if self.held.contains(&HeldItem::Button(button)) {
            return Ok(());
        }
        if self.held_button().is_some() {
            return Err(InputError::ButtonHeld);
        }
        let (x, y) = self.pos;
        self.sink.emit(&Step::Down { button, x, y, clicks: 1, mods: self.mods() })?;
        self.held.push(HeldItem::Button(button));
        self.last_click = None;
        Ok(())
    }

    pub fn release_button(&mut self, button: Option<Button>) -> Result<bool, InputError> {
        let idx = match button {
            Some(target) => self.held.iter().rposition(|i| *i == HeldItem::Button(target)),
            None => self.held.iter().rposition(|i| matches!(i, HeldItem::Button(_))),
        };
        let Some(pos) = idx else {
            return Ok(false);
        };
        let HeldItem::Button(btn) = self.held[pos] else {
            unreachable!()
        };
        let (x, y) = self.pos;
        self.sink.emit(&Step::Up { button: btn, x, y, clicks: 1, mods: self.mods() })?;
        self.held.remove(pos);
        Ok(true)
    }

    /// Interpolates a drag from current/start position to `to`, guaranteeing button release
    /// even if a mid-drag move fails or is cancelled.
    pub fn drag_to(
        &mut self,
        button: Button,
        from: Option<(f64, f64)>,
        to: (f64, f64),
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<(), InputError> {
        if let Some((fx, fy)) = from {
            self.move_to(fx, fy)?;
        }
        let (sx, sy) = self.pos;
        self.press(button)?;
        let steps = 8u32;
        let mut outcome = Ok(());
        for i in 1..=steps {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                outcome = Err(InputError::Cancelled);
                break;
            }
            let t = f64::from(i) / f64::from(steps);
            let nx = sx + (to.0 - sx) * t;
            let ny = sy + (to.1 - sy) * t;
            if let Err(e) = self.move_to(nx, ny) {
                outcome = Err(e);
                break;
            }
            let _ = self.sink.emit(&Step::Pause(Duration::from_millis(12)));
        }
        let release_res = self.release_button(Some(button));
        outcome?;
        release_res?;
        Ok(())
    }

    /// Emits scroll in chunks of `SCROLL_CHUNK_TICKS` so cancellation responds quickly.
    pub fn scroll_chunked(
        &mut self,
        mut dx: i32,
        mut dy: i32,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<(), InputError> {
        let mods = self.mods();
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        while dx != 0 || dy != 0 {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(InputError::Cancelled);
            }
            let sx = dx.clamp(-SCROLL_CHUNK_TICKS, SCROLL_CHUNK_TICKS);
            let sy = dy.clamp(-SCROLL_CHUNK_TICKS, SCROLL_CHUNK_TICKS);
            self.sink.emit(&Step::Scroll { dx: sx, dy: sy, mods })?;
            dx -= sx;
            dy -= sy;
        }
        Ok(())
    }

    pub fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), InputError> {
        self.scroll_chunked(dx, dy, None)
    }

    /// Holds a modifier key down. Records in `held` ONLY after `sink.emit` succeeds.
    pub fn hold(&mut self, m: Mods) -> Result<(), InputError> {
        if self.held.contains(&HeldItem::Modifier(m)) {
            return Ok(());
        }
        let next_mods = self.mods().with(m);
        self.sink.emit(&Step::KeyDown { code: m.keycode(), mods: next_mods })?;
        self.held.push(HeldItem::Modifier(m));
        Ok(())
    }

    pub fn unhold(&mut self, m: Mods) -> Result<(), InputError> {
        let Some(idx) = self.held.iter().rposition(|h| *h == HeldItem::Modifier(m)) else {
            return Ok(());
        };
        let next_mods = self.mods().without(m);
        self.sink.emit(&Step::KeyUp { code: m.keycode(), mods: next_mods })?;
        self.held.remove(idx);
        Ok(())
    }

    /// Holds a non-modifier virtual keycode down.
    pub fn hold_key(&mut self, code: u16) -> Result<(), InputError> {
        if self.held.contains(&HeldItem::Key(code)) {
            return Ok(());
        }
        self.sink.emit(&Step::KeyDown { code, mods: self.mods() })?;
        self.held.push(HeldItem::Key(code));
        Ok(())
    }

    pub fn release_key(&mut self, code: u16) -> Result<bool, InputError> {
        let Some(idx) = self.held.iter().rposition(|h| *h == HeldItem::Key(code)) else {
            return Ok(false);
        };
        self.sink.emit(&Step::KeyUp { code, mods: self.mods() })?;
        self.held.remove(idx);
        Ok(true)
    }

    fn tap(&mut self, code: u16, mods: Mods) -> Result<(), InputError> {
        self.sink.emit(&Step::KeyDown { code, mods })?;
        self.sink.emit(&Step::Pause(self.timing.press_gap))?;
        self.sink.emit(&Step::KeyUp { code, mods })
    }

    pub fn key_named(&mut self, name: &str) -> Result<(), InputError> {
        let code = named_keycode(name).ok_or_else(|| InputError::UnknownKey(name.to_string()))?;
        self.tap(code, self.mods())
    }

    pub fn key_char(&mut self, c: char) -> Result<(), InputError> {
        let held = self.mods();
        match char_keycode(c) {
            Some((code, shift)) => {
                let mods = if shift { held.with(Mods::SHIFT) } else { held };
                self.tap(code, mods)
            }
            None if held.is_empty() || held == Mods::SHIFT => {
                self.text_chunked(c.encode_utf8(&mut [0; 4]), None)
            }
            None => Err(InputError::Unmappable(c)),
        }
    }

    /// Executes a hotkey chord (`mods + final_key`) while preserving already-held modifiers
    /// and reverse-releasing ONLY the newly acquired modifiers even on error.
    pub fn hotkey(&mut self, modifiers: &[Mods], key: &str) -> Result<(), InputError> {
        let mut acquired = Vec::new();
        for &m in modifiers {
            if !self.held.contains(&HeldItem::Modifier(m)) {
                if let Err(e) = self.hold(m) {
                    for prev in acquired.into_iter().rev() {
                        let _ = self.unhold(prev);
                    }
                    return Err(e);
                }
                acquired.push(m);
            }
        }
        let tap_res = if let Some(code) = named_keycode(key) {
            self.tap(code, self.mods())
        } else {
            let mut chars = key.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => self.key_char(c),
                _ => Err(InputError::UnknownKey(key.to_string())),
            }
        };
        let mut release_err = None;
        for m in acquired.into_iter().rev() {
            if let Err(e) = self.unhold(m) {
                if release_err.is_none() {
                    release_err = Some(e);
                }
            }
        }
        tap_res?;
        if let Some(e) = release_err {
            return Err(e);
        }
        Ok(())
    }

    /// Types UTF-8 text in bounded chunks (`<= 8` chars), rejecting NUL bytes BEFORE emitting
    /// chunk 0 and decomposing `\n`, `\r`, `\t` into key presses.
    pub fn text_chunked(
        &mut self,
        s: &str,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<(), InputError> {
        if s.contains('\0') {
            return Err(InputError::InvalidTextNul);
        }
        let mut chunk = String::new();
        let mut count = 0usize;

        let flush = |sink: &mut S, buf: &mut String| -> Result<(), InputError> {
            if !buf.is_empty() {
                sink.emit(&Step::Text { chunk: std::mem::take(buf) })?;
            }
            Ok(())
        };

        for c in s.chars() {
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(InputError::Cancelled);
            }
            match c {
                '\n' | '\r' => {
                    flush(&mut self.sink, &mut chunk)?;
                    count = 0;
                    self.tap(0x24, Mods::NONE)?;
                }
                '\t' => {
                    flush(&mut self.sink, &mut chunk)?;
                    count = 0;
                    self.tap(0x30, Mods::NONE)?;
                }
                other => {
                    if count >= TEXT_CHUNK_CHARS {
                        flush(&mut self.sink, &mut chunk)?;
                        count = 0;
                    }
                    chunk.push(other);
                    count += 1;
                }
            }
        }
        flush(&mut self.sink, &mut chunk)?;
        Ok(())
    }

    pub fn text(&mut self, s: &str) -> Result<(), InputError> {
        self.text_chunked(s, None)
    }

    /// Releases ALL held buttons, keys, and modifiers strictly in reverse acquisition order.
    /// Continues releasing remaining items if one release fails (retaining failed items in
    /// `held` for `Drop` retry) and returns the first error encountered.
    pub fn release_all(&mut self) -> Result<(), InputError> {
        let snapshot: Vec<HeldItem> = self.held.iter().copied().rev().collect();
        let mut first_err: Option<InputError> = None;
        for item in snapshot {
            let res = match item {
                HeldItem::Button(b) => self.release_button(Some(b)).map(|_| ()),
                HeldItem::Modifier(m) => self.unhold(m),
                HeldItem::Key(code) => self.release_key(code).map(|_| ()),
            };
            if let Err(e) = res {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl<S: Sink> Drop for Injector<S> {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn injector() -> Injector<Recorder> {
        Injector::new(Recorder::default())
    }

    #[test]
    fn modifier_is_carried_on_mouse_events() {
        let mut inj = injector();
        inj.move_to(100.0, 50.0).unwrap();
        inj.hold(Mods::CMD).unwrap();
        inj.click(Button::Left, 1).unwrap();
        let ev = inj.sink().events();
        assert_eq!(ev[1], Step::KeyDown { code: 0x37, mods: Mods::CMD });
        assert_eq!(
            ev[2],
            Step::Down { button: Button::Left, x: 100.0, y: 50.0, clicks: 1, mods: Mods::CMD }
        );
        assert_eq!(
            ev[3],
            Step::Up { button: Button::Left, x: 100.0, y: 50.0, clicks: 1, mods: Mods::CMD }
        );
    }

    fn click_counts(inj: &Injector<Recorder>) -> Vec<u8> {
        inj.sink()
            .events()
            .iter()
            .filter_map(|s| if let Step::Down { clicks, .. } = s { Some(*clicks) } else { None })
            .collect()
    }

    #[test]
    fn quick_repeated_single_clicks_become_a_double_click() {
        let mut inj = injector();
        let t0 = Instant::now();
        inj.move_to(10.0, 10.0).unwrap();
        inj.click_at(Button::Left, 1, t0).unwrap();
        inj.click_at(Button::Left, 1, t0 + Duration::from_millis(120)).unwrap();
        assert_eq!(click_counts(&inj), vec![1, 2]);
    }

    #[test]
    fn strict_reverse_acquisition_order_across_mixed_buttons_keys_and_modifiers() {
        let mut inj = injector();
        // Acquire: SHIFT -> Left button -> key 'x' (0x07)
        inj.hold(Mods::SHIFT).unwrap();
        inj.press(Button::Left).unwrap();
        inj.hold_key(0x07).unwrap();
        // Duplicate hold must not duplicate release.
        inj.hold(Mods::SHIFT).unwrap();
        inj.release_all().unwrap();

        let ev = inj.sink().events();
        let tail = &ev[ev.len() - 3..];
        assert_eq!(tail[0], Step::KeyUp { code: 0x07, mods: Mods::SHIFT });
        assert!(matches!(tail[1], Step::Up { button: Button::Left, mods: Mods::SHIFT, .. }));
        assert_eq!(tail[2], Step::KeyUp { code: 0x38, mods: Mods::NONE });
        assert!(inj.held_items().is_empty());
    }

    #[test]
    fn partial_release_failure_continues_releasing_remaining_items() {
        struct FailOnceOnKeyUp {
            failed_once: bool,
            events: Vec<Step>,
        }
        impl Sink for FailOnceOnKeyUp {
            fn emit(&mut self, step: &Step) -> Result<(), InputError> {
                if matches!(step, Step::KeyUp { code: 0x07, .. }) && !self.failed_once {
                    self.failed_once = true;
                    return Err(InputError::EventCreate);
                }
                self.events.push(step.clone());
                Ok(())
            }
        }
        let mut inj = Injector::new(FailOnceOnKeyUp { failed_once: false, events: Vec::new() });
        inj.hold(Mods::CMD).unwrap();
        inj.press(Button::Left).unwrap();
        inj.hold_key(0x07).unwrap();

        let err = inj.release_all().unwrap_err();
        assert_eq!(err, InputError::EventCreate);
        // Button and CMD were still released even though 0x07 failed!
        assert_eq!(inj.held_items(), &[HeldItem::Key(0x07)]);
        // Second release retries the remaining item cleanly.
        inj.release_all().unwrap();
        assert!(inj.held_items().is_empty());
    }

    #[test]
    fn text_rejects_nul_before_emitting_any_chunk_and_handles_korean() {
        let mut inj = injector();
        assert_eq!(inj.text("abc\0def"), Err(InputError::InvalidTextNul));
        assert!(inj.sink().events().is_empty());

        inj.text("안녕하세요\t번지 테스트입니다\n끝").unwrap();
        let ev = inj.sink().events();
        assert!(ev.iter().any(|s| matches!(s, Step::Text { chunk } if chunk.contains("안녕"))));
        assert!(ev.iter().any(|s| matches!(s, Step::KeyDown { code: 0x30, .. })));
        assert!(ev.iter().any(|s| matches!(s, Step::KeyDown { code: 0x24, .. })));
    }

    #[test]
    fn hotkey_preserves_preexisting_modifiers_and_releases_only_acquired() {
        let mut inj = injector();
        inj.hold(Mods::SHIFT).unwrap();
        inj.hotkey(&[Mods::CMD, Mods::SHIFT], "c").unwrap();
        assert_eq!(inj.held_items(), &[HeldItem::Modifier(Mods::SHIFT)]);
    }
}
