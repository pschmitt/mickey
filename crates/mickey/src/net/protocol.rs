//! The wire format. TCP delivers a stream of bytes, not messages, so every
//! message is a frame: one length byte, then a body of that many bytes.
//!
//! ```text
//! [len] [type] [payload...]     len = 1 + payload length
//! ```
//!
//! Numbers are big-endian. Every byte from the network is untrusted, so
//! decoding returns an error for anything unexpected and never panics.

use crate::input::event::InputEvent;
use crate::input::touch::{
    Axis, Geometry, InputId, MAX_TOUCH_EVENTS, PadName, TouchEvent, TouchFrame,
};
use crate::monitors::Monitor;
use std::fmt;

/// 2: messages travel inside the secure link (PRD 0002).
/// 3: `Monitors`, `Enter` and `Leave` (PRD 0005), `Focus` (PRD 0009); later
/// `Arrange`, `Refused`, `Picked` and `NotPaired`, and the touchpad passed
/// through (`Touchpad`, `TouchpadReady`, `Touch`, `Push`, `TouchpadGone`),
/// without a new
/// number.
pub const VERSION: u8 = 3;

/// Longest frame, a full `Touch`: length, type, pad and count bytes, then
/// 7 bytes per event. A full `Monitors` (3 + 16 per monitor) is shorter.
/// Sealed, it must stay within the link's 256-byte Noise message.
pub const MAX_FRAME: usize = 4 + 7 * MAX_TOUCH_EVENTS;
const _: () = assert!(3 + 16 * MAX_MONITORS <= MAX_FRAME);
/// The most monitors one `Monitors` message carries.
pub const MAX_MONITORS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    Hello {
        version: u8,
    },
    Input(InputEvent),
    ReleaseAll,
    Ping {
        id: u32,
    },
    Pong {
        id: u32,
    },
    /// The sender's monitors (PRD 0005); a fixed array keeps `Message`
    /// `Copy` and the per-event path free of allocations.
    Monitors {
        count: u8,
        list: [Monitor; MAX_MONITORS],
    },
    /// To the target: the cursor crossed onto your desktop at `x, y`.
    Enter {
        x: i32,
        y: i32,
    },
    /// To the source: the cursor is pushing off my desktop onto `x, y`
    /// (just off my monitors, in my coordinates).
    Leave {
        x: i32,
        y: i32,
    },
    /// To the target: on your desktop, I sit at `x, y` (my point 0,0 is
    /// your `x, y`). Sent when the owner places PCs on the sender, so both
    /// PCs agree on the layout (PRD 0005).
    Arrange {
        x: i32,
        y: i32,
    },
    /// To the source: this PC's system refused the input I was sent (on
    /// Windows, a window running as administrator in front). Take the
    /// keyboard and mouse back.
    Refused,
    /// To the source: the owner picked this card in the switcher shown on
    /// me (0 is the source itself, `i + 1` its peer `i`); 255: none.
    Picked {
        card: u8,
    },
    /// To the target: the source's keyboard and mouse now control you
    /// (`here`), or not any more (PRD 0009).
    Focus {
        here: bool,
    },
    /// To a PC that asked to pair: no, and why, so it can say so instead
    /// of showing a code nobody can compare (#420). Sent once, before the
    /// connection closes.
    NotPaired {
        why: NotPairedWhy,
    },
    /// To the target: I have a touchpad like this, as `pad`; can you make a
    /// virtual one, to get its raw events (`Touch`)?
    Touchpad {
        pad: u8,
        geometry: Geometry,
    },
    /// To the source: the virtual touchpad for `pad` is made (`ok`), or
    /// cannot be: keep sending what a mouse sends.
    TouchpadReady {
        pad: u8,
        ok: bool,
    },
    /// To the target: raw events of a touchpad passed through.
    Touch(TouchFrame),
    /// To the target: my touchpad `pad` went (unplugged); let go of what it
    /// held and remove its virtual touchpad.
    TouchpadGone {
        pad: u8,
    },
    /// To the target: the cursor motion the touchpad just made, for the edge
    /// check only; the virtual touchpad already moves the cursor.
    Push {
        dx: i32,
        dy: i32,
    },
}

/// Why a PC did not pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotPairedWhy {
    /// Its pairing is closed: its owner has to open it.
    Closed,
    /// Another PC is asking right now, or this one asked a moment ago.
    Busy,
    /// Its owner said no.
    Declined,
}

const HELLO: u8 = 1;
const KEY: u8 = 2;
const BUTTON: u8 = 3;
const MOTION: u8 = 4;
const SCROLL: u8 = 5;
const RELEASE_ALL: u8 = 6;
const PING: u8 = 7;
const PONG: u8 = 8;
const MONITORS: u8 = 9;
const ENTER: u8 = 10;
const LEAVE: u8 = 11;
const FOCUS: u8 = 12;
const ARRANGE: u8 = 13;
const REFUSED: u8 = 14;
const PICKED: u8 = 15;
const NOT_PAIRED: u8 = 16;
const TOUCHPAD: u8 = 17;
const TOUCHPAD_READY: u8 = 18;
const TOUCH: u8 = 19;
const PUSH: u8 = 20;
const TOUCHPAD_GONE: u8 = 21;

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    UnknownType(u8),
    WrongLength { kind: u8, len: usize },
    BadBool(u8),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            DecodeError::Empty => write!(f, "empty frame"),
            DecodeError::UnknownType(kind) => write!(f, "unknown message type {kind}"),
            DecodeError::WrongLength { kind, len } => {
                write!(f, "message type {kind} has a {len}-byte payload")
            }
            DecodeError::BadBool(byte) => write!(f, "{byte} is not 0 or 1"),
        }
    }
}

/// Writes `message` as a whole frame into `frame` and returns its length.
/// Uses a caller-owned buffer so the per-event path does not allocate.
pub fn encode(message: &Message, frame: &mut [u8; MAX_FRAME]) -> usize {
    // Byte 0 is the length; it is known only at the end.
    let mut len = 1;
    let mut put = |bytes: &[u8]| {
        frame[len..len + bytes.len()].copy_from_slice(bytes);
        len += bytes.len();
    };
    match *message {
        Message::Hello { version } => put(&[HELLO, version]),
        Message::Input(InputEvent::Key { code, pressed }) => {
            put(&[KEY]);
            put(&code.to_be_bytes());
            put(&[u8::from(pressed)]);
        }
        Message::Input(InputEvent::Button { code, pressed }) => {
            put(&[BUTTON]);
            put(&code.to_be_bytes());
            put(&[u8::from(pressed)]);
        }
        Message::Input(InputEvent::Motion { dx, dy }) => {
            put(&[MOTION]);
            put(&dx.to_be_bytes());
            put(&dy.to_be_bytes());
        }
        Message::Input(InputEvent::Scroll {
            vertical,
            horizontal,
        }) => {
            put(&[SCROLL]);
            put(&vertical.to_be_bytes());
            put(&horizontal.to_be_bytes());
        }
        Message::ReleaseAll => put(&[RELEASE_ALL]),
        Message::Ping { id } => {
            put(&[PING]);
            put(&id.to_be_bytes());
        }
        Message::Pong { id } => {
            put(&[PONG]);
            put(&id.to_be_bytes());
        }
        Message::Monitors { count, list } => {
            put(&[MONITORS, count]);
            for monitor in &list[..usize::from(count).min(MAX_MONITORS)] {
                for value in [monitor.x, monitor.y, monitor.width, monitor.height] {
                    put(&value.to_be_bytes());
                }
            }
        }
        Message::Enter { x, y } => {
            put(&[ENTER]);
            put(&x.to_be_bytes());
            put(&y.to_be_bytes());
        }
        Message::Leave { x, y } => {
            put(&[LEAVE]);
            put(&x.to_be_bytes());
            put(&y.to_be_bytes());
        }
        Message::Focus { here } => put(&[FOCUS, u8::from(here)]),
        Message::Refused => put(&[REFUSED]),
        Message::Picked { card } => put(&[PICKED, card]),
        Message::NotPaired { why } => put(&[
            NOT_PAIRED,
            match why {
                NotPairedWhy::Closed => 0,
                NotPairedWhy::Busy => 1,
                NotPairedWhy::Declined => 2,
            },
        ]),
        Message::Arrange { x, y } => {
            put(&[ARRANGE]);
            put(&x.to_be_bytes());
            put(&y.to_be_bytes());
        }
        Message::Touchpad { pad, geometry } => {
            put(&[TOUCHPAD, pad, geometry.slots, u8::from(geometry.buttonpad)]);
            for axis in [geometry.x, geometry.y] {
                for value in [axis.min, axis.max, axis.resolution] {
                    put(&value.to_be_bytes());
                }
            }
            let id = geometry.id;
            for value in [id.bus, id.vendor, id.product, id.version] {
                put(&value.to_be_bytes());
            }
            let name = geometry.name.as_bytes();
            put(&[name.len() as u8]);
            put(name);
        }
        Message::TouchpadReady { pad, ok } => put(&[TOUCHPAD_READY, pad, u8::from(ok)]),
        Message::TouchpadGone { pad } => put(&[TOUCHPAD_GONE, pad]),
        Message::Touch(frame) => {
            let events = frame.events();
            put(&[TOUCH, frame.pad, events.len() as u8]);
            for event in events {
                put(&[event.kind]);
                put(&event.code.to_be_bytes());
                put(&event.value.to_be_bytes());
            }
        }
        Message::Push { dx, dy } => {
            put(&[PUSH]);
            put(&dx.to_be_bytes());
            put(&dy.to_be_bytes());
        }
    }
    // At most MAX_FRAME (228), so it always fits in the length byte.
    frame[0] = (len - 1) as u8;
    len
}

impl Message {
    /// The `Monitors` message for up to `MAX_MONITORS` of `found`.
    pub fn monitors(found: &[Monitor]) -> Message {
        let mut list = [Monitor::default(); MAX_MONITORS];
        let count = found.len().min(MAX_MONITORS);
        list[..count].copy_from_slice(&found[..count]);
        Message::Monitors {
            count: count as u8,
            list,
        }
    }
}

/// Decodes a frame body: everything after the length byte.
pub fn decode(body: &[u8]) -> Result<Message, DecodeError> {
    let (&kind, payload) = body.split_first().ok_or(DecodeError::Empty)?;
    let message = match kind {
        HELLO => {
            let [version] = exact(kind, payload)?;
            Message::Hello { version }
        }
        KEY => {
            let (code, pressed) = press(kind, payload)?;
            Message::Input(InputEvent::Key { code, pressed })
        }
        BUTTON => {
            let (code, pressed) = press(kind, payload)?;
            Message::Input(InputEvent::Button { code, pressed })
        }
        MOTION => {
            let (dx, dy) = two_i32(kind, payload)?;
            Message::Input(InputEvent::Motion { dx, dy })
        }
        SCROLL => {
            let (vertical, horizontal) = two_i32(kind, payload)?;
            Message::Input(InputEvent::Scroll {
                vertical,
                horizontal,
            })
        }
        RELEASE_ALL => {
            let [] = exact(kind, payload)?;
            Message::ReleaseAll
        }
        PING => Message::Ping {
            id: u32::from_be_bytes(exact(kind, payload)?),
        },
        PONG => Message::Pong {
            id: u32::from_be_bytes(exact(kind, payload)?),
        },
        ENTER | LEAVE | ARRANGE => {
            let bytes: [u8; 8] = exact(kind, payload)?;
            let x = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let y = i32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            match kind {
                ENTER => Message::Enter { x, y },
                LEAVE => Message::Leave { x, y },
                _ => Message::Arrange { x, y },
            }
        }
        PICKED => {
            let [card] = exact(kind, payload)?;
            Message::Picked { card }
        }
        NOT_PAIRED => {
            let [why] = exact(kind, payload)?;
            Message::NotPaired {
                why: match why {
                    0 => NotPairedWhy::Closed,
                    1 => NotPairedWhy::Busy,
                    _ => NotPairedWhy::Declined,
                },
            }
        }
        REFUSED => {
            let [] = exact(kind, payload)?;
            Message::Refused
        }
        TOUCHPAD => {
            // 27 bytes of shape; then, from a newer source, 8 of ids and
            // the name after its length byte.
            let wrong = || DecodeError::WrongLength {
                kind,
                len: payload.len(),
            };
            let (bytes, rest) = payload.split_first_chunk::<27>().ok_or_else(wrong)?;
            let (id, name) = match rest {
                [] => (InputId::default(), PadName::default()),
                [b0, b1, b2, b3, b4, b5, b6, b7, len, name @ ..]
                    if name.len() == usize::from(*len) =>
                {
                    let id = InputId {
                        bus: u16::from_be_bytes([*b0, *b1]),
                        vendor: u16::from_be_bytes([*b2, *b3]),
                        product: u16::from_be_bytes([*b4, *b5]),
                        version: u16::from_be_bytes([*b6, *b7]),
                    };
                    (id, PadName::from_wire(name).ok_or_else(wrong)?)
                }
                _ => return Err(wrong()),
            };
            let at =
                |i: usize| i32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
            let axis = |i: usize| Axis {
                min: at(i),
                max: at(i + 4),
                resolution: at(i + 8),
            };
            Message::Touchpad {
                pad: bytes[0],
                geometry: Geometry {
                    slots: bytes[1],
                    buttonpad: boolean(bytes[2])?,
                    x: axis(3),
                    y: axis(15),
                    id,
                    name,
                },
            }
        }
        TOUCHPAD_READY => {
            let [pad, ok] = exact(kind, payload)?;
            Message::TouchpadReady {
                pad,
                ok: boolean(ok)?,
            }
        }
        TOUCH => {
            let wrong = DecodeError::WrongLength {
                kind,
                len: payload.len(),
            };
            let [pad, count, events @ ..] = payload else {
                return Err(wrong);
            };
            let count = usize::from(*count);
            if count > MAX_TOUCH_EVENTS || events.len() != 7 * count {
                return Err(wrong);
            }
            let mut frame = TouchFrame::new(*pad);
            for event in events.as_chunks::<7>().0 {
                frame.push(TouchEvent {
                    kind: event[0],
                    code: u16::from_be_bytes([event[1], event[2]]),
                    value: i32::from_be_bytes([event[3], event[4], event[5], event[6]]),
                });
            }
            Message::Touch(frame)
        }
        PUSH => {
            let (dx, dy) = two_i32(kind, payload)?;
            Message::Push { dx, dy }
        }
        TOUCHPAD_GONE => {
            let [pad] = exact(kind, payload)?;
            Message::TouchpadGone { pad }
        }
        FOCUS => {
            let [here] = exact(kind, payload)?;
            match here {
                0 => Message::Focus { here: false },
                1 => Message::Focus { here: true },
                other => return Err(DecodeError::BadBool(other)),
            }
        }
        MONITORS => {
            let (&count, rects) = payload
                .split_first()
                .ok_or(DecodeError::WrongLength { kind, len: 0 })?;
            if usize::from(count) > MAX_MONITORS || rects.len() != 16 * usize::from(count) {
                return Err(DecodeError::WrongLength {
                    kind,
                    len: payload.len(),
                });
            }
            let mut list = [Monitor::default(); MAX_MONITORS];
            let (rects, _) = rects.as_chunks::<16>();
            for (slot, bytes) in list.iter_mut().zip(rects) {
                let at = |i: usize| {
                    i32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
                };
                *slot = Monitor {
                    x: at(0),
                    y: at(4),
                    width: at(8),
                    height: at(12),
                };
            }
            Message::Monitors { count, list }
        }
        other => return Err(DecodeError::UnknownType(other)),
    };
    Ok(message)
}

/// The payload as an array of exactly `N` bytes, or a length error.
fn exact<const N: usize>(kind: u8, payload: &[u8]) -> Result<[u8; N], DecodeError> {
    payload.try_into().map_err(|_| DecodeError::WrongLength {
        kind,
        len: payload.len(),
    })
}

fn press(kind: u8, payload: &[u8]) -> Result<(u16, bool), DecodeError> {
    let [hi, lo, pressed] = exact(kind, payload)?;
    Ok((u16::from_be_bytes([hi, lo]), boolean(pressed)?))
}

fn boolean(byte: u8) -> Result<bool, DecodeError> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(DecodeError::BadBool(other)),
    }
}

fn two_i32(kind: u8, payload: &[u8]) -> Result<(i32, i32), DecodeError> {
    let [a0, a1, a2, a3, b0, b1, b2, b3] = exact(kind, payload)?;
    Ok((
        i32::from_be_bytes([a0, a1, a2, a3]),
        i32::from_be_bytes([b0, b1, b2, b3]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::touch;

    fn round_trip(message: Message) {
        let mut frame = [0u8; MAX_FRAME];
        let len = encode(&message, &mut frame);
        assert_eq!(usize::from(frame[0]), len - 1, "length byte of {message:?}");
        assert_eq!(decode(&frame[1..len]), Ok(message));
    }

    #[test]
    fn every_message_survives_a_round_trip() {
        round_trip(Message::Hello { version: VERSION });
        round_trip(Message::Input(InputEvent::Key {
            code: 30,
            pressed: true,
        }));
        round_trip(Message::Input(InputEvent::Button {
            code: 0x110,
            pressed: false,
        }));
        round_trip(Message::Input(InputEvent::Motion {
            dx: i32::MIN,
            dy: i32::MAX,
        }));
        round_trip(Message::Input(InputEvent::Scroll {
            vertical: -120,
            horizontal: 240,
        }));
        round_trip(Message::ReleaseAll);
        round_trip(Message::Ping { id: 7 });
        round_trip(Message::Pong { id: u32::MAX });
        round_trip(Message::Enter { x: -1536, y: 216 });
        round_trip(Message::Focus { here: true });
        round_trip(Message::Arrange { x: 1536, y: -216 });
        round_trip(Message::Refused);
        round_trip(Message::Picked { card: 2 });
        round_trip(Message::NotPaired {
            why: NotPairedWhy::Closed,
        });
        round_trip(Message::NotPaired {
            why: NotPairedWhy::Declined,
        });
        round_trip(Message::Focus { here: false });
        assert_eq!(decode(&[FOCUS, 2]), Err(DecodeError::BadBool(2)));
        round_trip(Message::Leave {
            x: i32::MIN,
            y: i32::MAX,
        });
        round_trip(monitors(&[
            Monitor {
                x: 0,
                y: 0,
                width: 2560,
                height: 1080,
            },
            Monitor {
                x: 2560,
                y: -845,
                width: 1080,
                height: 1920,
            },
        ]));
        round_trip(monitors(&[]));
        round_trip(Message::Touchpad {
            pad: 1,
            geometry: Geometry {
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
                id: InputId {
                    bus: 3,
                    vendor: 0x05ac,
                    product: 0x0324,
                    version: 0x110,
                },
                name: PadName::new("Apple Inc. Magic Trackpad USB-C"),
            },
        });
        round_trip(Message::Touchpad {
            pad: 0,
            geometry: Geometry {
                x: Axis {
                    min: 0,
                    max: 1000,
                    resolution: 0,
                },
                y: Axis {
                    min: 0,
                    max: 600,
                    resolution: 0,
                },
                slots: 2,
                ..Geometry::default()
            },
        });
        round_trip(Message::TouchpadReady { pad: 3, ok: false });
        round_trip(Message::TouchpadGone { pad: 1 });
        round_trip(Message::Push { dx: -5, dy: 7 });
        round_trip(Message::Touch(TouchFrame::new(0)));
        let mut full = TouchFrame::new(2);
        for n in 0..MAX_TOUCH_EVENTS {
            full.push(TouchEvent {
                kind: touch::EV_ABS,
                code: touch::ABS_MT_POSITION_X,
                value: i32::MIN + n as i32,
            });
        }
        round_trip(Message::Touch(full));
    }

    #[test]
    fn a_full_touch_frame_fits_the_frame_limit() {
        let mut full = TouchFrame::new(0);
        for _ in 0..MAX_TOUCH_EVENTS {
            full.push(TouchEvent::syn());
        }
        let mut frame = [0u8; MAX_FRAME];
        assert_eq!(encode(&Message::Touch(full), &mut frame), MAX_FRAME);
    }

    #[test]
    fn a_touch_count_that_disagrees_with_the_length_is_refused() {
        assert!(decode(&[TOUCH]).is_err());
        assert!(decode(&[TOUCH, 0]).is_err());
        assert!(decode(&[TOUCH, 0, 1]).is_err());
        assert!(decode(&[TOUCH, 0, 1, 3, 0, 0x35, 0, 0, 0]).is_err());
        let mut too_many = vec![TOUCH, 0, 33];
        too_many.extend([0; 7 * 33]);
        assert!(decode(&too_many).is_err());
        assert_eq!(
            decode(&[TOUCHPAD_READY, 0, 2]),
            Err(DecodeError::BadBool(2))
        );
    }

    #[test]
    fn a_touchpad_without_ids_and_name_is_still_read() {
        let mut body = vec![TOUCHPAD, 1, 5, 1];
        for value in [0i32, 100, 10, 0, 50, 10] {
            body.extend(value.to_be_bytes());
        }
        let Ok(Message::Touchpad { pad, geometry }) = decode(&body) else {
            panic!("the older 27-byte form is read");
        };
        assert_eq!((pad, geometry.slots, geometry.x.max), (1, 5, 100));
        assert_eq!(geometry.id, InputId::default());
        assert_eq!(geometry.name.as_str(), "");
        // A name length that disagrees with what follows is refused.
        body.extend([0; 8]);
        body.extend([3, b'a', b'b']);
        assert!(decode(&body).is_err());
    }

    #[test]
    fn a_monitors_count_that_disagrees_with_the_length_is_refused() {
        assert!(decode(&[MONITORS, 1]).is_err());
        assert!(decode(&[MONITORS, 9]).is_err());
        assert!(decode(&[MONITORS]).is_err());
        assert!(decode(&[ENTER, 0, 0, 0, 1]).is_err());
    }

    #[test]
    fn numbers_are_big_endian() {
        let mut frame = [0u8; MAX_FRAME];
        let message = Message::Input(InputEvent::Key {
            code: 0x0102,
            pressed: true,
        });
        let len = encode(&message, &mut frame);
        assert_eq!(&frame[..len], &[4, KEY, 0x01, 0x02, 1]);
    }

    #[test]
    fn malformed_bodies_are_errors() {
        assert_eq!(decode(&[]), Err(DecodeError::Empty));
        assert_eq!(decode(&[99]), Err(DecodeError::UnknownType(99)));
        assert_eq!(
            decode(&[KEY, 0, 30]),
            Err(DecodeError::WrongLength { kind: KEY, len: 2 })
        );
        assert_eq!(
            decode(&[RELEASE_ALL, 0]),
            Err(DecodeError::WrongLength {
                kind: RELEASE_ALL,
                len: 1
            })
        );
        assert_eq!(decode(&[BUTTON, 1, 16, 2]), Err(DecodeError::BadBool(2)));
    }

    fn monitors(found: &[Monitor]) -> Message {
        Message::monitors(found)
    }
}
