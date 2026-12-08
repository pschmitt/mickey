//! Hand-written evdev bindings: read input events and grab a device.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::Path;

// ioctl numbers from <linux/input.h>, expanded from the _IOW/_IOR macros.
// `_IOR` puts the buffer size in bits 16..30, hence the `<< 16`.
const EVIOCGRAB: u64 = 0x4004_4590;
const BITS_BYTES: usize = 96; // KEY_MAX (0x2ff) + 1 bits, the largest bitmap
const EVIOCGKEY: u64 = 0x8000_4518 | ((BITS_BYTES as u64) << 16);
const NAME_BYTES: usize = 256;
const EVIOCGNAME: u64 = 0x8000_4506 | ((NAME_BYTES as u64) << 16);
/// `EVIOCGABS(axis)`: one axis' `struct input_absinfo`, six `i32`s.
const ABSINFO_BYTES: usize = 24;
const fn eviocgabs(axis: u16) -> u64 {
    (0x8000_4540 + axis as u64) | ((ABSINFO_BYTES as u64) << 16)
}
/// `EVIOCGID`: the device's `struct input_id`, four `u16`s.
const EVIOCGID: u64 = 0x8008_4502;
/// `EVIOCGPROP`: the device's `INPUT_PROP_*` bits; one byte holds them all
/// that matter here.
const PROP_BYTES: usize = 4;
const EVIOCGPROP: u64 = 0x8000_4509 | ((PROP_BYTES as u64) << 16);
/// `EVIOCGBIT(ev_type)`: which codes of one event type the device has.
const fn eviocgbit(ev_type: u16) -> u64 {
    (0x8000_4520 + ev_type as u64) | ((BITS_BYTES as u64) << 16)
}

// `struct input_event` on 64-bit Linux: a 16-byte timeval, then type, code, value.
const EVENT_SIZE: usize = 24;

unsafe extern "C" {
    /// Shared with `uinput.rs`.
    pub(super) fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn poll(fds: *mut PollFd, count: std::ffi::c_ulong, timeout_ms: i32) -> i32;
}

/// `struct pollfd` from <poll.h>.
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

pub struct Device {
    file: File,
}

impl Device {
    pub fn open(path: &Path) -> io::Result<Device> {
        Ok(Device {
            file: File::open(path)?,
        })
    }

    /// Blocks until the device has events, then puts all it has (up to
    /// 64) in `into`: one system call for a whole batch, such as a move's
    /// X, Y and SYN_REPORT, instead of one per event (#189).
    pub fn read_events(&self, into: &mut Vec<RawEvent>) -> io::Result<()> {
        let mut buf = [0u8; EVENT_SIZE * 64];
        // The kernel only hands out whole events, never part of one.
        let read = (&self.file).read(&mut buf)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        into.clear();
        let (events, _) = buf[..read].as_chunks::<EVENT_SIZE>();
        into.extend(events.iter().map(|e| RawEvent {
            kind: u16::from_ne_bytes([e[16], e[17]]),
            code: u16::from_ne_bytes([e[18], e[19]]),
            value: i32::from_ne_bytes([e[20], e[21], e[22], e[23]]),
        }));
        Ok(())
    }

    /// Waits until the device has events to read, for at most `timeout`.
    /// `true` when `read_events` will not block (also when the device is
    /// gone, so that it reports the error); `false` on a timeout. A touchpad
    /// that stops sending is how a tap's timer gets to run (#18).
    pub fn wait(&self, timeout: std::time::Duration) -> io::Result<bool> {
        let mut fd = PollFd {
            fd: self.file.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        let millis = i32::try_from(timeout.as_millis().max(1)).unwrap_or(i32::MAX);
        // SAFETY: `fd` is one valid `struct pollfd` and the count says 1; it
        // lives for the whole call, and the fd it names is open as long as
        // `self`.
        let ready = unsafe { poll(&mut fd, 1, millis) };
        match ready {
            0 => Ok(false),
            1.. => Ok(true),
            _ => {
                let err = io::Error::last_os_error();
                // A signal arrived: the caller looks at the clock and asks again.
                if err.kind() == io::ErrorKind::Interrupted {
                    Ok(false)
                } else {
                    Err(err)
                }
            }
        }
    }

    pub fn any_key_down(&self) -> io::Result<bool> {
        let state = self.bitmap(EVIOCGKEY)?;
        Ok(state.iter().any(|&byte| byte != 0))
    }

    /// Whether a mouse button (`BTN_LEFT` to `BTN_TASK`) is down. Unlike
    /// `any_key_down`, a finger resting on a touchpad does not count.
    pub fn button_down(&self) -> io::Result<bool> {
        let state = self.bitmap(EVIOCGKEY)?;
        // BTN_LEFT is 0x110: bits 0 to 7 of byte 0x22.
        Ok(state.get(0x110 / 8).is_some_and(|&byte| byte != 0))
    }

    /// Whether the device can send `code` of `ev_type`, e.g. `EV_KEY`, `KEY_A`.
    pub fn supports(&self, ev_type: u16, code: u16) -> io::Result<bool> {
        let bits = self.bitmap(eviocgbit(ev_type))?;
        let code = usize::from(code);
        Ok(bits
            .get(code / 8)
            .is_some_and(|byte| byte & (1 << (code % 8)) != 0))
    }

    /// Device units per millimetre on an absolute axis; 0 when unknown.
    pub fn abs_resolution(&self, axis: u16) -> io::Result<i32> {
        Ok(self.abs_info(axis)?[5])
    }

    /// An absolute axis' `struct input_absinfo`: value, minimum, maximum,
    /// fuzz, flat, resolution.
    pub fn abs_info(&self, axis: u16) -> io::Result<[i32; 6]> {
        let mut info = [0u8; ABSINFO_BYTES];
        self.ioctl_read(eviocgabs(axis), &mut info)?;
        let (fields, _) = info.as_chunks::<4>();
        Ok(std::array::from_fn(|i| i32::from_ne_bytes(fields[i])))
    }

    /// The device's bus type, vendor, product and version.
    pub fn input_id(&self) -> io::Result<[u16; 4]> {
        let mut id = [0u8; 8];
        self.ioctl_read(EVIOCGID, &mut id)?;
        let (fields, _) = id.as_chunks::<2>();
        Ok(std::array::from_fn(|i| u16::from_ne_bytes(fields[i])))
    }

    /// Whether the device has the input property `prop` (`INPUT_PROP_*`,
    /// e.g. 2 for `INPUT_PROP_BUTTONPAD`).
    pub fn has_property(&self, prop: u16) -> io::Result<bool> {
        let mut bits = [0u8; PROP_BYTES];
        self.ioctl_read(EVIOCGPROP, &mut bits)?;
        let prop = usize::from(prop);
        Ok(bits
            .get(prop / 8)
            .is_some_and(|byte| byte & (1 << (prop % 8)) != 0))
    }

    pub fn name(&self) -> io::Result<String> {
        let mut name = [0u8; NAME_BYTES];
        let len = self.ioctl_read(EVIOCGNAME, &mut name)?;
        let name = name[..len].split(|&byte| byte == 0).next().unwrap_or(&[]);
        Ok(String::from_utf8_lossy(name).into_owned())
    }

    fn bitmap(&self, request: u64) -> io::Result<[u8; BITS_BYTES]> {
        let mut bits = [0u8; BITS_BYTES];
        self.ioctl_read(request, &mut bits)?;
        Ok(bits)
    }

    /// Runs a read ioctl whose size field equals `buf.len()`; returns the
    /// number of bytes the kernel wrote.
    fn ioctl_read(&self, request: u64, buf: &mut [u8]) -> io::Result<usize> {
        debug_assert_eq!((request >> 16) & 0x3fff, buf.len() as u64);
        // SAFETY: every caller passes a request whose size field is
        // `buf.len()`, so the kernel writes at most that many bytes into
        // `buf`, which lives for the whole call. The fd is open as long as
        // `self`.
        let written = unsafe { ioctl(self.file.as_raw_fd(), request, buf.as_mut_ptr()) };
        if written < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(written as usize)
    }

    /// Whether the open device is still the node at this path. Linux can reuse
    /// the event number after unplugging, so compare the underlying inodes.
    pub fn still_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        self.file
            .metadata()
            .ok()
            .zip(path.metadata().ok())
            .is_some_and(|(opened, current)| {
                opened.dev() == current.dev() && opened.ino() == current.ino()
            })
    }

    /// Takes the device away from the desktop until the guard is dropped.
    pub fn grab(self: &std::sync::Arc<Self>) -> io::Result<Grab> {
        set_grab(&self.file, true)?;
        Ok(Grab {
            device: self.clone(),
        })
    }
}

/// Releases the grab when dropped, including during a panic. If the process
/// is killed, the kernel releases it when the file is closed.
pub struct Grab {
    device: std::sync::Arc<Device>,
}

impl Drop for Grab {
    fn drop(&mut self) {
        if let Err(err) = set_grab(&self.device.file, false) {
            eprintln!("mickey: failed to release the grab: {err}");
        }
    }
}

fn set_grab(file: &File, on: bool) -> io::Result<()> {
    // SAFETY: EVIOCGRAB takes an int by value, not a pointer, and the fd is
    // open because `file` is borrowed for the whole call.
    let result = unsafe { ioctl(file.as_raw_fd(), EVIOCGRAB, i32::from(on)) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
