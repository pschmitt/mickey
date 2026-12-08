//! A touchpad passed through whole: its raw multitouch events go to the
//! other PC, which feeds them to a virtual touchpad of its own. That PC's
//! libinput then reads the fingers as if the pad were plugged into it, so
//! three- and four-finger swipes, pinches and everything else its desktop
//! does with a touchpad work there too, with its own settings.
//!
//! `touchpad.rs` turns a pad into what a mouse sends instead; that stays
//! the way for a PC that cannot make a virtual touchpad (Windows, macOS).
//!
//! Every event from the network is untrusted: `sanitize` keeps only the
//! event types and codes a touchpad sends, with values in its ranges.

use crate::input::event::InputEvent;

pub const EV_SYN: u8 = 0;
pub const EV_KEY: u8 = 1;
pub const EV_ABS: u8 = 3;
pub const SYN_REPORT: u16 = 0;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_TOOL_FINGER: u16 = 0x145;
pub const BTN_TOOL_QUINTTAP: u16 = 0x148;
pub const BTN_TOUCH: u16 = 0x14a;
pub const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
pub const BTN_TOOL_TRIPLETAP: u16 = 0x14e;
pub const BTN_TOOL_QUADTAP: u16 = 0x14f;

/// The keys a passed-through touchpad sends: its buttons, `BTN_TOUCH` and
/// the finger counts.
pub const KEYS: [u16; 9] = [
    BTN_LEFT,
    BTN_RIGHT,
    BTN_MIDDLE,
    BTN_TOUCH,
    BTN_TOOL_FINGER,
    BTN_TOOL_DOUBLETAP,
    BTN_TOOL_TRIPLETAP,
    BTN_TOOL_QUADTAP,
    BTN_TOOL_QUINTTAP,
];

/// Touchpads one source passes through at once. A small fixed number, so a
/// hostile peer cannot make a target create devices without end.
pub const MAX_PADS: u8 = 4;
/// Slots (fingers) a virtual touchpad tracks at most.
pub const MAX_SLOTS: u8 = 16;
/// Events in one `Touch` message. Seven bytes each on the wire, so a whole
/// message stays under the link's frame limit; a longer report is split.
pub const MAX_TOUCH_EVENTS: usize = 32;
/// Tracking ids a virtual touchpad accepts: the kernel's usual range.
const MAX_TRACKING_ID: i32 = 0xffff;

/// One absolute axis: its range and its units per millimetre.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Axis {
    pub min: i32,
    pub max: i32,
    pub resolution: i32,
}

/// A device's `struct input_id`: bus type, vendor, product, version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputId {
    pub bus: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

/// The start of every virtual touchpad's name; the real pad's name follows,
/// so the other PC's desktop can tell them apart (Hyprland: `device`
/// blocks named `mickey-virtual-touchpad-for-…`).
pub const NAME_PREFIX: &str = "Mickey virtual touchpad for ";
/// The longest real pad name kept: uinput names are 80 bytes with their
/// terminating zero, and the prefix takes the rest.
pub const PAD_NAME_LEN: usize = 79 - NAME_PREFIX.len();

/// A touchpad's name, cut to `PAD_NAME_LEN` bytes. A fixed array keeps
/// `Geometry`, and so `Message`, `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PadName {
    len: u8,
    bytes: [u8; PAD_NAME_LEN],
}

impl Default for PadName {
    fn default() -> PadName {
        PadName {
            len: 0,
            bytes: [0; PAD_NAME_LEN],
        }
    }
}

impl PadName {
    /// `name` without control characters, cut at a character boundary so
    /// it fits.
    pub fn new(name: &str) -> PadName {
        let mut out = PadName::default();
        for c in name.chars().filter(|c| !c.is_control()) {
            let mut buf = [0; 4];
            let encoded = c.encode_utf8(&mut buf).as_bytes();
            let at = usize::from(out.len);
            if at + encoded.len() > PAD_NAME_LEN {
                break;
            }
            out.bytes[at..at + encoded.len()].copy_from_slice(encoded);
            out.len += encoded.len() as u8;
        }
        out
    }

    /// From the network: `None` when too long; anything else is read as
    /// text and cleaned like a local name.
    pub fn from_wire(bytes: &[u8]) -> Option<PadName> {
        (bytes.len() <= PAD_NAME_LEN).then(|| PadName::new(&String::from_utf8_lossy(bytes)))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len).min(PAD_NAME_LEN)]
    }

    pub fn as_str(&self) -> &str {
        // `new` only ever stores whole characters.
        std::str::from_utf8(self.as_bytes()).unwrap_or_default()
    }
}

/// What the other PC needs to make a touchpad like this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Geometry {
    pub x: Axis,
    pub y: Axis,
    /// How many fingers it tracks (`ABS_MT_SLOT`'s maximum plus one).
    pub slots: u8,
    /// A clickpad: the whole surface is the button (`INPUT_PROP_BUTTONPAD`).
    pub buttonpad: bool,
    /// The real pad's ids. The virtual pad takes them, so the other PC's
    /// libinput applies that pad's quirks and defaults (an Apple trackpad
    /// clicks with fingers, not button areas). All zero: unknown.
    pub id: InputId,
    /// The real pad's name, for the virtual pad's.
    pub name: PadName,
}

impl Geometry {
    /// Whether a peer's geometry is one a virtual device can have.
    pub fn is_sane(&self) -> bool {
        self.x.min < self.x.max
            && self.y.min < self.y.max
            && self.x.resolution >= 0
            && self.y.resolution >= 0
            && (1..=MAX_SLOTS).contains(&self.slots)
    }
}

/// One evdev event of a touchpad, as it travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchEvent {
    pub kind: u8,
    pub code: u16,
    pub value: i32,
}

impl TouchEvent {
    pub const fn syn() -> TouchEvent {
        TouchEvent {
            kind: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        }
    }

    /// Whether a touchpad passed through sends this event at all. Pressure,
    /// touch size and the rest are left out: libinput does without them.
    pub fn is_passed(kind: u16, code: u16) -> bool {
        match u8::try_from(kind) {
            Ok(EV_SYN) => code == SYN_REPORT,
            Ok(EV_KEY) => KEYS.contains(&code),
            Ok(EV_ABS) => matches!(
                code,
                ABS_X
                    | ABS_Y
                    | ABS_MT_SLOT
                    | ABS_MT_TRACKING_ID
                    | ABS_MT_POSITION_X
                    | ABS_MT_POSITION_Y
            ),
            _ => false,
        }
    }

    /// The event as a virtual touchpad of `geometry` may emit it, or `None`
    /// when it is nothing a touchpad sends. Positions are kept in range.
    pub fn sanitize(self, geometry: &Geometry) -> Option<TouchEvent> {
        if !TouchEvent::is_passed(u16::from(self.kind), self.code) {
            return None;
        }
        let value = match (self.kind, self.code) {
            (EV_KEY, _) => match self.value {
                0 | 1 => self.value,
                _ => return None,
            },
            (EV_ABS, ABS_X | ABS_MT_POSITION_X) => self.value.clamp(geometry.x.min, geometry.x.max),
            (EV_ABS, ABS_Y | ABS_MT_POSITION_Y) => self.value.clamp(geometry.y.min, geometry.y.max),
            (EV_ABS, ABS_MT_SLOT) if (0..i32::from(geometry.slots)).contains(&self.value) => {
                self.value
            }
            (EV_ABS, ABS_MT_TRACKING_ID) if (-1..=MAX_TRACKING_ID).contains(&self.value) => {
                self.value
            }
            (EV_SYN, _) => 0,
            _ => return None,
        };
        Some(TouchEvent { value, ..self })
    }
}

/// Up to `MAX_TOUCH_EVENTS` events of one touchpad. A fixed array keeps
/// `Message` `Copy` and the per-event path free of allocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchFrame {
    pub pad: u8,
    pub count: u8,
    pub events: [TouchEvent; MAX_TOUCH_EVENTS],
}

impl TouchFrame {
    pub fn new(pad: u8) -> TouchFrame {
        TouchFrame {
            pad,
            count: 0,
            events: [TouchEvent::default(); MAX_TOUCH_EVENTS],
        }
    }

    pub fn events(&self) -> &[TouchEvent] {
        &self.events[..usize::from(self.count).min(MAX_TOUCH_EVENTS)]
    }

    pub fn is_full(&self) -> bool {
        usize::from(self.count) >= MAX_TOUCH_EVENTS
    }

    /// Adds `event`; the caller sends a full frame before adding more.
    pub fn push(&mut self, event: TouchEvent) {
        if let Some(slot) = self.events.get_mut(usize::from(self.count)) {
            *slot = event;
            self.count += 1;
        }
    }
}

/// What the reader of a passed-through touchpad tells the source.
// The frame is a fixed array on purpose: boxing it would allocate per event.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadEvent {
    /// A touchpad that can be passed through is here, as `pad`.
    Attached { pad: u8, geometry: Geometry },
    /// What `touchpad.rs` made of it: for a PC that gets no raw events.
    Translated { pad: u8, event: InputEvent },
    /// Its raw events, up to and including a `SYN_REPORT` (or a full frame).
    Frame(TouchFrame),
    /// The touchpad went (unplugged, or a Bluetooth pad asleep): whatever
    /// it held down on another PC is let go there, and `pad` is free again.
    Detached { pad: u8 },
}

/// The pad ids in use, one bit each. A touchpad takes the lowest free id
/// and gives it back when its reader ends, so a pad plugged in again gets
/// the same id, and the other PC the same virtual touchpad.
pub struct PadIds(std::sync::atomic::AtomicU8);

impl PadIds {
    pub const fn new() -> PadIds {
        PadIds(std::sync::atomic::AtomicU8::new(0))
    }

    /// The lowest free id, now taken; `None` when all `MAX_PADS` are: that
    /// pad then only sends what a mouse sends.
    pub fn take(&self) -> Option<u8> {
        use std::sync::atomic::Ordering;
        let mut used = self.0.load(Ordering::Acquire);
        loop {
            let pad = (0..MAX_PADS).find(|pad| used & (1 << pad) == 0)?;
            match self.0.compare_exchange_weak(
                used,
                used | (1 << pad),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(pad),
                Err(now) => used = now,
            }
        }
    }

    pub fn give_back(&self, pad: u8) {
        if pad < MAX_PADS {
            self.0
                .fetch_and(!(1 << pad), std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// The fingers down on one touchpad, followed through its raw events, so a
/// PC that starts getting them mid-stroke can be told what is down already.
#[derive(Debug, Clone, Default)]
pub struct Mirror {
    slot: usize,
    /// Per slot: tracking id (-1: no finger), x, y.
    slots: [(i32, i32, i32); MAX_SLOTS as usize],
    /// The keys of `KEYS` that are down.
    keys: [bool; KEYS.len()],
}

impl Mirror {
    pub fn new() -> Mirror {
        Mirror {
            slot: 0,
            slots: [(-1, 0, 0); MAX_SLOTS as usize],
            keys: [false; KEYS.len()],
        }
    }

    pub fn feed(&mut self, event: &TouchEvent) {
        let slot = &mut self.slots[self.slot];
        match (event.kind, event.code) {
            (EV_ABS, ABS_MT_SLOT) => {
                if let Ok(index) = usize::try_from(event.value)
                    && index < self.slots.len()
                {
                    self.slot = index;
                }
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => slot.0 = event.value,
            (EV_ABS, ABS_MT_POSITION_X) => slot.1 = event.value,
            (EV_ABS, ABS_MT_POSITION_Y) => slot.2 = event.value,
            (EV_KEY, code) => {
                if let Some(index) = KEYS.iter().position(|&key| key == code) {
                    self.keys[index] = event.value != 0;
                }
            }
            _ => {}
        }
    }

    /// The events that put a fresh touchpad in this state: each finger
    /// down where it is, the keys held, then one `SYN_REPORT`. Nothing when
    /// no finger and no key is down.
    pub fn snapshot(&self) -> Vec<TouchEvent> {
        let mut events = Vec::new();
        let mut first = None;
        for (index, &(id, x, y)) in self.slots.iter().enumerate() {
            if id < 0 {
                continue;
            }
            first.get_or_insert((x, y));
            for (code, value) in [
                (ABS_MT_SLOT, index as i32),
                (ABS_MT_TRACKING_ID, id),
                (ABS_MT_POSITION_X, x),
                (ABS_MT_POSITION_Y, y),
            ] {
                events.push(TouchEvent {
                    kind: EV_ABS,
                    code,
                    value,
                });
            }
        }
        if let Some((x, y)) = first {
            for (code, value) in [(ABS_X, x), (ABS_Y, y)] {
                events.push(TouchEvent {
                    kind: EV_ABS,
                    code,
                    value,
                });
            }
        }
        for (&code, _) in KEYS.iter().zip(&self.keys).filter(|(_, down)| **down) {
            events.push(TouchEvent {
                kind: EV_KEY,
                code,
                value: 1,
            });
        }
        if events.is_empty() {
            return events;
        }
        // Back to the slot the next raw event means.
        events.push(TouchEvent {
            kind: EV_ABS,
            code: ABS_MT_SLOT,
            value: self.slot as i32,
        });
        events.push(TouchEvent::syn());
        events
    }
}

/// The events that lift every finger and let go of every key on a touchpad
/// of `slots` slots, ending with a `SYN_REPORT`.
pub fn lift_all(slots: u8) -> Vec<TouchEvent> {
    let mut events = Vec::new();
    for slot in 0..i32::from(slots) {
        for (code, value) in [(ABS_MT_SLOT, slot), (ABS_MT_TRACKING_ID, -1)] {
            events.push(TouchEvent {
                kind: EV_ABS,
                code,
                value,
            });
        }
    }
    events.extend(KEYS.iter().map(|&code| TouchEvent {
        kind: EV_KEY,
        code,
        value: 0,
    }));
    events.push(TouchEvent::syn());
    events
}

/// `events` cut into frames of `pad`, at most `MAX_TOUCH_EVENTS` each.
pub fn frames(pad: u8, events: &[TouchEvent]) -> impl Iterator<Item = TouchFrame> + '_ {
    events.chunks(MAX_TOUCH_EVENTS).map(move |chunk| {
        let mut frame = TouchFrame::new(pad);
        for &event in chunk {
            frame.push(event);
        }
        frame
    })
}

/// The virtual touchpads one source's pads are passed through to, on this
/// PC. They vanish with it, when the source disconnects.
#[cfg(target_os = "linux")]
pub struct VirtualPads {
    pads: [Option<(Geometry, crate::platform::uinput::VirtualDevice)>; MAX_PADS as usize],
}

#[cfg(target_os = "linux")]
impl VirtualPads {
    pub fn new() -> VirtualPads {
        VirtualPads {
            pads: std::array::from_fn(|_| None),
        }
    }

    /// Makes the virtual touchpad for `pad` (again, if its shape changed).
    /// Refused where the desktop does not report the real cursor: there
    /// Mickey follows the cursor by the motion it sends itself, and could
    /// not see a touchpad's motion reach the edge.
    pub fn open(&mut self, pad: u8, geometry: Geometry) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        if !geometry.is_sane() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "an impossible touchpad",
            ));
        }
        if !crate::input::emit::cursor_is_real() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "this desktop does not say where the cursor is",
            ));
        }
        let slot = self
            .pads
            .get_mut(usize::from(pad))
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "too many touchpads"))?;
        if slot.as_ref().is_none_or(|(had, _)| *had != geometry) {
            // The old one goes first, so the desktop never has both.
            *slot = None;
            let device = crate::platform::uinput::VirtualDevice::create_touchpad(&geometry)?;
            *slot = Some((geometry, device));
        }
        Ok(())
    }

    /// Emits a frame's events on its pad; events of a pad not made, or
    /// that no touchpad sends, are dropped.
    pub fn emit(&mut self, frame: &TouchFrame) -> std::io::Result<()> {
        let Some(Some((geometry, device))) = self.pads.get_mut(usize::from(frame.pad)) else {
            return Ok(());
        };
        for event in frame.events().iter().filter_map(|e| e.sanitize(geometry)) {
            device.emit(u16::from(event.kind), event.code, event.value);
        }
        device.flush()
    }

    /// The source's `pad` went: its fingers and buttons are let go, then its
    /// virtual touchpad removed.
    pub fn close(&mut self, pad: u8) -> std::io::Result<()> {
        let Some(slot) = self.pads.get_mut(usize::from(pad)) else {
            return Ok(());
        };
        let lifted = match slot.as_mut() {
            Some((geometry, device)) => {
                for event in lift_all(geometry.slots) {
                    device.emit(u16::from(event.kind), event.code, event.value);
                }
                device.flush()
            }
            None => Ok(()),
        };
        *slot = None;
        lifted
    }

    /// Lifts every finger and lets go of every button, on every pad: the
    /// keyboard and mouse left, so nothing may stay pressed here.
    pub fn lift(&mut self) -> std::io::Result<()> {
        for (geometry, device) in self.pads.iter_mut().flatten() {
            for event in lift_all(geometry.slots) {
                device.emit(u16::from(event.kind), event.code, event.value);
            }
            device.flush()?;
        }
        Ok(())
    }
}

/// No virtual touchpads off Linux: the source keeps sending what a mouse
/// sends.
#[cfg(not(target_os = "linux"))]
pub struct VirtualPads;

#[cfg(not(target_os = "linux"))]
impl VirtualPads {
    pub fn new() -> VirtualPads {
        VirtualPads
    }

    pub fn open(&mut self, _pad: u8, _geometry: Geometry) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no virtual touchpads on this system",
        ))
    }

    pub fn emit(&mut self, _frame: &TouchFrame) -> std::io::Result<()> {
        Ok(())
    }

    pub fn close(&mut self, _pad: u8) -> std::io::Result<()> {
        Ok(())
    }

    pub fn lift(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(code: u16, value: i32) -> TouchEvent {
        TouchEvent {
            kind: EV_ABS,
            code,
            value,
        }
    }

    fn key(code: u16, value: i32) -> TouchEvent {
        TouchEvent {
            kind: EV_KEY,
            code,
            value,
        }
    }

    fn pad() -> Geometry {
        Geometry {
            x: Axis {
                min: -3678,
                max: 3934,
                resolution: 46,
            },
            y: Axis {
                min: -2478,
                max: 2587,
                resolution: 45,
            },
            slots: 16,
            buttonpad: true,
            ..Geometry::default()
        }
    }

    #[test]
    fn a_pad_name_is_cut_at_a_character_and_cleaned() {
        let name = PadName::new("Apple Inc. Magic Trackpad USB-C");
        assert_eq!(name.as_str(), "Apple Inc. Magic Trackpad USB-C");
        assert_eq!(PadName::new("a\nb\0c").as_str(), "abc");
        let long = "é".repeat(PAD_NAME_LEN);
        let cut = PadName::new(&long);
        assert!(cut.as_bytes().len() <= PAD_NAME_LEN);
        assert_eq!(cut.as_str().chars().count(), PAD_NAME_LEN / 2);
        assert!(PadName::from_wire(&[b'x'; PAD_NAME_LEN + 1]).is_none());
        assert_eq!(
            PadName::from_wire(&[0xff, b'o', b'k']).unwrap().as_str(),
            "\u{fffd}ok"
        );
        assert!(NAME_PREFIX.len() + PAD_NAME_LEN < 80);
    }

    #[test]
    fn only_touchpad_events_pass() {
        assert!(TouchEvent::is_passed(3, ABS_MT_POSITION_X));
        assert!(TouchEvent::is_passed(1, BTN_TOOL_TRIPLETAP));
        assert!(TouchEvent::is_passed(0, SYN_REPORT));
        assert!(!TouchEvent::is_passed(1, 30), "KEY_A is no touchpad key");
        assert!(!TouchEvent::is_passed(2, 0), "no relative motion");
        assert!(!TouchEvent::is_passed(3, 0x3a), "no pressure");
        assert!(!TouchEvent::is_passed(0x103, 0), "a kind past one byte");
    }

    #[test]
    fn sanitize_keeps_values_in_range() {
        let geometry = pad();
        assert_eq!(
            abs(ABS_MT_POSITION_X, 99_999).sanitize(&geometry),
            Some(abs(ABS_MT_POSITION_X, 3934))
        );
        assert_eq!(
            abs(ABS_Y, -99_999).sanitize(&geometry),
            Some(abs(ABS_Y, -2478))
        );
        assert_eq!(abs(ABS_MT_SLOT, 16).sanitize(&geometry), None);
        assert_eq!(abs(ABS_MT_TRACKING_ID, -2).sanitize(&geometry), None);
        assert_eq!(key(BTN_LEFT, 2).sanitize(&geometry), None);
        assert_eq!(key(30, 1).sanitize(&geometry), None);
        assert_eq!(
            TouchEvent::syn().sanitize(&geometry),
            Some(TouchEvent::syn())
        );
    }

    #[test]
    fn a_hostile_geometry_is_refused() {
        assert!(pad().is_sane());
        assert!(!Geometry { slots: 0, ..pad() }.is_sane());
        assert!(!Geometry { slots: 17, ..pad() }.is_sane());
        let flat = Axis {
            min: 5,
            max: 5,
            resolution: 1,
        };
        assert!(!Geometry { x: flat, ..pad() }.is_sane());
    }

    #[test]
    fn the_mirror_replays_the_fingers_down() {
        let mut mirror = Mirror::new();
        assert!(mirror.snapshot().is_empty(), "nothing down, nothing sent");
        for event in [
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TRACKING_ID, 7),
            abs(ABS_MT_POSITION_X, 100),
            abs(ABS_MT_POSITION_Y, 200),
            abs(ABS_MT_SLOT, 1),
            abs(ABS_MT_TRACKING_ID, 8),
            abs(ABS_MT_POSITION_X, 300),
            abs(ABS_MT_POSITION_Y, 400),
            key(BTN_TOUCH, 1),
            key(BTN_TOOL_DOUBLETAP, 1),
            TouchEvent::syn(),
        ] {
            mirror.feed(&event);
        }
        assert_eq!(
            mirror.snapshot(),
            vec![
                abs(ABS_MT_SLOT, 0),
                abs(ABS_MT_TRACKING_ID, 7),
                abs(ABS_MT_POSITION_X, 100),
                abs(ABS_MT_POSITION_Y, 200),
                abs(ABS_MT_SLOT, 1),
                abs(ABS_MT_TRACKING_ID, 8),
                abs(ABS_MT_POSITION_X, 300),
                abs(ABS_MT_POSITION_Y, 400),
                abs(ABS_X, 100),
                abs(ABS_Y, 200),
                key(BTN_TOUCH, 1),
                key(BTN_TOOL_DOUBLETAP, 1),
                abs(ABS_MT_SLOT, 1),
                TouchEvent::syn(),
            ]
        );
        // The first finger lifts: only the second is replayed.
        for event in [
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TRACKING_ID, -1),
            key(BTN_TOOL_DOUBLETAP, 0),
            key(BTN_TOOL_FINGER, 1),
        ] {
            mirror.feed(&event);
        }
        let replay = mirror.snapshot();
        assert!(replay.contains(&abs(ABS_MT_TRACKING_ID, 8)));
        assert!(!replay.contains(&abs(ABS_MT_TRACKING_ID, 7)));
        assert!(replay.contains(&key(BTN_TOOL_FINGER, 1)));
        assert!(!replay.contains(&key(BTN_TOOL_DOUBLETAP, 1)));
    }

    #[test]
    fn a_hostile_slot_cannot_index_past_the_mirror() {
        let mut mirror = Mirror::new();
        mirror.feed(&abs(ABS_MT_SLOT, 1000));
        mirror.feed(&abs(ABS_MT_SLOT, -1));
        mirror.feed(&abs(ABS_MT_TRACKING_ID, 3));
        assert!(mirror.snapshot().contains(&abs(ABS_MT_TRACKING_ID, 3)));
    }

    #[test]
    fn lifting_ends_every_slot_and_key() {
        let events = lift_all(2);
        assert_eq!(events.len(), 2 * 2 + KEYS.len() + 1);
        assert_eq!(events.last(), Some(&TouchEvent::syn()));
        assert!(events.contains(&abs(ABS_MT_TRACKING_ID, -1)));
        assert!(events.contains(&key(BTN_LEFT, 0)));
    }

    #[test]
    fn a_pad_plugged_in_again_gets_its_id_back() {
        let ids = PadIds::new();
        assert_eq!(ids.take(), Some(0));
        assert_eq!(ids.take(), Some(1));
        ids.give_back(0);
        assert_eq!(ids.take(), Some(0), "the lowest free id, not the next");
        assert_eq!(ids.take(), Some(2));
        assert_eq!(ids.take(), Some(3));
        assert_eq!(ids.take(), None, "only MAX_PADS at once");
        ids.give_back(2);
        ids.give_back(200);
        assert_eq!(ids.take(), Some(2));
    }

    #[test]
    fn long_reports_are_cut_into_frames() {
        let events = vec![key(BTN_TOUCH, 1); MAX_TOUCH_EVENTS + 3];
        let cut: Vec<_> = frames(2, &events).collect();
        assert_eq!(cut.len(), 2);
        assert!(cut[0].is_full());
        assert_eq!(cut[1].events().len(), 3);
        assert!(cut.iter().all(|frame| frame.pad == 2));
    }
}
