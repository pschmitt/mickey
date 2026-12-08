//! Hand-written uinput bindings: a virtual keyboard and mouse. The kernel
//! hands their events to the compositor exactly like a real device's, so
//! this works on any Linux desktop (PRD 0008).

use super::linux::ioctl;
use crate::input::touch::{self, Geometry};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;

const PATH: &str = "/dev/uinput";
/// The name Mickey gives its virtual device, so capture can skip it.
pub const DEVICE_NAME: &str = "Mickey virtual input";
/// The name of its absolute pointer (`create_absolute`), skipped likewise.
pub const POINTER_NAME: &str = "Mickey virtual pointer";
/// The name of a touchpad passed through from another PC (`create_touchpad`),
/// when the real pad's name is unknown; else it starts `touch::NAME_PREFIX`.
pub const TOUCHPAD_NAME: &str = "Mickey virtual touchpad";

/// Whether a device is one of Mickey's own: capturing it would read back
/// what Mickey itself emitted. A virtual touchpad may carry a real pad's
/// ids, so only the name tells.
pub fn is_mickeys(name: &str) -> bool {
    name == DEVICE_NAME || name == POINTER_NAME || name.starts_with(TOUCHPAD_NAME)
}

// ioctl numbers from <linux/uinput.h>, checked against the C headers.
const UI_SET_EVBIT: u64 = 0x4004_5564;
const UI_SET_KEYBIT: u64 = 0x4004_5565;
const UI_SET_RELBIT: u64 = 0x4004_5566;
const UI_SET_ABSBIT: u64 = 0x4004_5567;
const UI_SET_PROPBIT: u64 = 0x4004_556e;
const UI_ABS_SETUP: u64 = 0x401c_5504;
const UI_DEV_SETUP: u64 = 0x405c_5503;
const UI_DEV_CREATE: u64 = 0x5501;
const UI_DEV_DESTROY: u64 = 0x5502;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
const SYN_REPORT: u16 = 0;
const BUS_VIRTUAL: u16 = 6;
const INPUT_PROP_POINTER: u16 = 0;
const INPUT_PROP_BUTTONPAD: u16 = 2;

/// Every keyboard key (1-255) and the mouse buttons Mickey sends.
const KEYS: std::ops::RangeInclusive<u16> = 1..=255;
const BUTTONS: std::ops::RangeInclusive<u16> = 0x110..=0x117;
/// REL_X, REL_Y, REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES.
const AXES: [u16; 6] = [0, 1, 6, 8, 11, 12];

/// `struct uinput_setup`: an 8-byte `input_id`, an 80-byte name and a
/// `u32`, 92 bytes in all.
const SETUP_LEN: usize = 92;
const NAME_LEN: usize = 80;
/// `struct uinput_abs_setup`: a `u16` axis code, 2 bytes of padding, then a
/// `struct input_absinfo` of six `i32` (value, minimum, maximum, fuzz,
/// flat, resolution): 28 bytes.
const ABS_SETUP_LEN: usize = 28;

pub struct VirtualDevice {
    file: File,
    /// Events queued since the last `sync`, as `struct input_event`s.
    batch: Vec<u8>,
}

impl VirtualDevice {
    /// Creates the device. Fails with `PermissionDenied` unless the user
    /// may write to `/dev/uinput` (see the README's udev rule).
    pub fn create(name: &str) -> io::Result<VirtualDevice> {
        let file = OpenOptions::new().write(true).open(PATH)?;
        let device = VirtualDevice {
            file,
            batch: Vec::with_capacity(4 * 24),
        };
        for kind in [EV_SYN, EV_KEY, EV_REL] {
            device.set(UI_SET_EVBIT, kind)?;
        }
        for code in KEYS.chain(BUTTONS) {
            device.set(UI_SET_KEYBIT, code)?;
        }
        for axis in AXES {
            device.set(UI_SET_RELBIT, axis)?;
        }
        device.finish(name)?;
        Ok(device)
    }

    /// Creates an absolute pointer, like a drawing tablet: `ABS_X` and
    /// `ABS_Y` from 0 to `width - 1` and `height - 1`. The compositor puts
    /// the cursor at the matching point of the desktop, exactly and with no
    /// acceleration, on any Linux desktop: how Mickey places the cursor
    /// where no portal or compositor IPC can (#459). The buttons only make
    /// libinput treat it as a pointer; clicks still go through `create`'s
    /// device.
    pub fn create_absolute(width: i32, height: i32) -> io::Result<VirtualDevice> {
        let file = OpenOptions::new().write(true).open(PATH)?;
        let device = VirtualDevice {
            file,
            batch: Vec::with_capacity(3 * 24),
        };
        for kind in [EV_SYN, EV_KEY, EV_ABS] {
            device.set(UI_SET_EVBIT, kind)?;
        }
        for code in [0x110, 0x111, 0x112] {
            device.set(UI_SET_KEYBIT, code)?;
        }
        for (axis, size) in [(ABS_X, width), (ABS_Y, height)] {
            device.set_abs(axis, 0, size.max(1) - 1, 0)?;
        }
        device.finish(POINTER_NAME)?;
        Ok(device)
    }

    /// Creates a touchpad like another PC's (`geometry`), for its raw events
    /// passed through: this PC's libinput reads it like a real one, gestures
    /// included. A clickpad has only the left button, as libinput expects.
    pub fn create_touchpad(geometry: &Geometry) -> io::Result<VirtualDevice> {
        let file = OpenOptions::new().write(true).open(PATH)?;
        let device = VirtualDevice {
            file,
            batch: Vec::with_capacity(touch::MAX_TOUCH_EVENTS * 24),
        };
        for kind in [EV_SYN, EV_KEY, EV_ABS] {
            device.set(UI_SET_EVBIT, kind)?;
        }
        for code in touch::KEYS {
            let other_button = matches!(code, touch::BTN_RIGHT | touch::BTN_MIDDLE);
            if !(geometry.buttonpad && other_button) {
                device.set(UI_SET_KEYBIT, code)?;
            }
        }
        device.set(UI_SET_PROPBIT, INPUT_PROP_POINTER)?;
        if geometry.buttonpad {
            device.set(UI_SET_PROPBIT, INPUT_PROP_BUTTONPAD)?;
        }
        for (axes, range) in [
            ([touch::ABS_X, touch::ABS_MT_POSITION_X], geometry.x),
            ([touch::ABS_Y, touch::ABS_MT_POSITION_Y], geometry.y),
        ] {
            for axis in axes {
                device.set_abs(axis, range.min, range.max, range.resolution)?;
            }
        }
        let last_slot = i32::from(geometry.slots.max(1)) - 1;
        device.set_abs(touch::ABS_MT_SLOT, 0, last_slot, 0)?;
        device.set_abs(touch::ABS_MT_TRACKING_ID, 0, 0xffff, 0)?;
        let name = match geometry.name.as_str() {
            "" => TOUCHPAD_NAME.to_string(),
            real => format!("{}{real}", touch::NAME_PREFIX),
        };
        // The real pad's ids, when known, so libinput treats it like that
        // pad; else a plain virtual device.
        let id = match geometry.id {
            touch::InputId { bus: 0, .. } => touch::InputId {
                bus: BUS_VIRTUAL,
                ..touch::InputId::default()
            },
            real => real,
        };
        device.finish_as(id, &name)?;
        Ok(device)
    }

    /// Declares the absolute axis `axis` with its range and resolution.
    fn set_abs(&self, axis: u16, minimum: i32, maximum: i32, resolution: i32) -> io::Result<()> {
        self.set(UI_SET_ABSBIT, axis)?;
        let setup = abs_setup(axis, minimum, maximum, resolution);
        // SAFETY: UI_ABS_SETUP reads `sizeof(struct uinput_abs_setup)` (28)
        // bytes from the pointer; `setup` is exactly that long and lives for
        // the whole call. The fd is open for as long as `self`.
        check(unsafe { ioctl(self.fd(), UI_ABS_SETUP, setup.as_ptr()) })
    }

    /// Names the device and asks the kernel to make it.
    fn finish(&self, name: &str) -> io::Result<()> {
        let id = touch::InputId {
            bus: BUS_VIRTUAL,
            ..touch::InputId::default()
        };
        self.finish_as(id, name)
    }

    /// The same, with these ids (`struct input_id`: bus, vendor, product,
    /// version) instead of a plain virtual device's.
    fn finish_as(&self, id: touch::InputId, name: &str) -> io::Result<()> {
        let device = self;
        let mut setup = [0u8; SETUP_LEN];
        for (at, value) in [id.bus, id.vendor, id.product, id.version]
            .into_iter()
            .enumerate()
        {
            setup[2 * at..2 * at + 2].copy_from_slice(&value.to_ne_bytes());
        }
        let name = name.as_bytes();
        // Leave room for the terminating zero.
        let len = name.len().min(NAME_LEN - 1);
        setup[8..8 + len].copy_from_slice(&name[..len]);
        // SAFETY: UI_DEV_SETUP reads `sizeof(struct uinput_setup)` (92)
        // bytes from the pointer, and `setup` is exactly that long and lives
        // for the whole call. The fd is open for as long as `device`.
        let result = unsafe { ioctl(device.fd(), UI_DEV_SETUP, setup.as_ptr()) };
        check(result)?;
        // SAFETY: UI_DEV_CREATE takes no argument; the fd is open.
        check(unsafe { ioctl(device.fd(), UI_DEV_CREATE) })
    }

    /// Queues one event; it reaches the kernel with the rest of its batch,
    /// at `sync`.
    pub fn emit(&mut self, kind: u16, code: u16, value: i32) {
        // `struct input_event` on 64-bit Linux: a 16-byte timeval (zero:
        // the kernel stamps it), type, code, value.
        let mut event = [0u8; 24];
        event[16..18].copy_from_slice(&kind.to_ne_bytes());
        event[18..20].copy_from_slice(&code.to_ne_bytes());
        event[20..24].copy_from_slice(&value.to_ne_bytes());
        self.batch.extend_from_slice(&event);
    }

    /// Ends a batch with `SYN_REPORT` and hands it to the kernel in one
    /// write: one system call per key or motion instead of one per event
    /// (#189). uinput takes any whole number of events per write.
    pub fn sync(&mut self) -> io::Result<()> {
        self.emit(EV_SYN, SYN_REPORT, 0);
        self.flush()
    }

    /// Hands the queued events to the kernel as they are, with no
    /// `SYN_REPORT` added: for raw events that carry their own.
    pub fn flush(&mut self) -> io::Result<()> {
        let written = self.file.write_all(&self.batch);
        self.batch.clear();
        written
    }

    fn set(&self, request: u64, code: u16) -> io::Result<()> {
        // SAFETY: the UI_SET_* requests take an int by value, not a
        // pointer; the fd is open for as long as `self`.
        check(unsafe { ioctl(self.fd(), request, i32::from(code)) })
    }

    fn fd(&self) -> i32 {
        self.file.as_raw_fd()
    }
}

/// The kernel would also remove the device when the file closes; destroying
/// it explicitly makes it vanish at once.
impl Drop for VirtualDevice {
    fn drop(&mut self) {
        // SAFETY: UI_DEV_DESTROY takes no argument; the fd is still open
        // because `self.file` is dropped only after this returns.
        let _ = unsafe { ioctl(self.fd(), UI_DEV_DESTROY) };
    }
}

/// `struct uinput_abs_setup` for `axis`, from `minimum` to `maximum`.
fn abs_setup(axis: u16, minimum: i32, maximum: i32, resolution: i32) -> [u8; ABS_SETUP_LEN] {
    let mut setup = [0u8; ABS_SETUP_LEN];
    setup[0..2].copy_from_slice(&axis.to_ne_bytes());
    // value 4..8 stays 0; fuzz 16..20 and flat 20..24 too.
    setup[8..12].copy_from_slice(&minimum.to_ne_bytes());
    setup[12..16].copy_from_slice(&maximum.to_ne_bytes());
    setup[24..28].copy_from_slice(&resolution.to_ne_bytes());
    setup
}

fn check(result: i32) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    #[test]
    fn an_abs_setup_is_laid_out_like_the_c_struct() {
        let setup = abs_setup(ABS_Y, 0, 799, 0);
        assert_eq!(&setup[0..2], &ABS_Y.to_ne_bytes(), "the axis code");
        assert_eq!(&setup[2..12], &[0; 10], "padding, value and minimum");
        assert_eq!(&setup[12..16], &799i32.to_ne_bytes(), "the maximum");
        assert_eq!(&setup[16..], &[0; 12], "fuzz, flat and resolution");
        let setup = abs_setup(ABS_X, -3678, 3934, 46);
        assert_eq!(&setup[8..12], &(-3678i32).to_ne_bytes(), "the minimum");
        assert_eq!(&setup[24..28], &46i32.to_ne_bytes(), "the resolution");
    }

    #[test]
    fn mickeys_own_devices_are_recognised() {
        assert!(is_mickeys(DEVICE_NAME));
        assert!(is_mickeys(POINTER_NAME));
        assert!(is_mickeys(TOUCHPAD_NAME));
        assert!(is_mickeys(
            "Mickey virtual touchpad for Apple Inc. Magic Trackpad USB-C"
        ));
        assert!(!is_mickeys("AT Translated Set 2 keyboard"));
    }

    /// Spike #459, run by hand: `cargo test -- --ignored uinput_absolute`.
    /// Puts the cursor at the middle of a 1280x800 desktop, then a quarter
    /// in: on a bigger desktop, at the same fractions of it.
    #[test]
    #[ignore = "creates a real input device and moves the cursor; run by hand"]
    fn uinput_absolute_places_the_cursor() {
        let mut device = VirtualDevice::create_absolute(1280, 800).expect("needs /dev/uinput");
        sleep(Duration::from_secs(1));
        for (x, y) in [(640, 400), (320, 200)] {
            device.emit(EV_ABS, ABS_X, x);
            device.emit(EV_ABS, ABS_Y, y);
            device.sync().unwrap();
            sleep(Duration::from_millis(500));
        }
    }

    /// Measurement for #189, run by hand:
    /// `cargo test -- --ignored uinput_motions --nocapture`. Wiggles the
    /// cursor one unit right and back, 2000 times (it ends where it
    /// started), and counts the write calls (`syscw` in /proc/self/io).
    #[test]
    #[ignore = "creates a real input device; run by hand"]
    fn uinput_motions() {
        let mut device = VirtualDevice::create("Mickey measure").expect("needs /dev/uinput");
        sleep(Duration::from_secs(1));
        let writes = || {
            let io = std::fs::read_to_string("/proc/self/io").unwrap();
            let line = io.lines().find(|l| l.starts_with("syscw:")).unwrap();
            line[6..].trim().parse::<u64>().unwrap()
        };
        let before = writes();
        let start = std::time::Instant::now();
        for n in 0..2000 {
            let dx = if n % 2 == 0 { 1 } else { -1 };
            device.emit(EV_REL, 0, dx); // REL_X
            device.emit(EV_REL, 1, 0); // REL_Y, unchanged
            device.sync().unwrap();
        }
        let elapsed = start.elapsed();
        eprintln!("2000 motions: {} writes, {elapsed:?}", writes() - before);
    }

    /// Spike #69, run by hand: `cargo test -- --ignored uinput_spike`.
    /// It types `a` into the focused window and moves the cursor 200 units
    /// right, so focus a harmless window first.
    #[test]
    #[ignore = "creates a real input device; run by hand"]
    fn uinput_spike_types_and_moves() {
        let mut device = VirtualDevice::create("Mickey spike").expect("needs /dev/uinput");
        // Give the compositor time to notice the new device.
        sleep(Duration::from_secs(1));
        for value in [1, 0] {
            device.emit(EV_KEY, 30, value); // KEY_A
            device.sync().unwrap();
        }
        for _ in 0..20 {
            device.emit(EV_REL, 0, 10); // REL_X
            device.sync().unwrap();
            sleep(Duration::from_millis(10));
        }
        sleep(Duration::from_millis(200));
    }
}
