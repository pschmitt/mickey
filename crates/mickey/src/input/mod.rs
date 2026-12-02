//! The source's keyboard and mouse, per platform (PRD 0008): evdev devices
//! on Linux, low-level hooks on Windows, `CGEventTap` on macOS. `mickey source`
//! only uses this interface, so the focus, hotkey and switcher work the same
//! everywhere.

#[cfg(target_os = "linux")]
pub mod capture;
pub mod emit;
pub mod event;
pub mod held;
pub mod hotkey;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod keymap;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod keymap_macos;
pub mod record;
#[cfg(target_os = "linux")]
pub mod touchpad;
#[cfg(target_os = "linux")]
pub mod touchpad_prefs;

use crate::input::event::InputEvent;
#[cfg(windows)]
use crate::threads::LockAnyway;
use mickey_config as config;
use std::sync::mpsc::Sender;

#[cfg(target_os = "linux")]
pub use linux::Input;
#[cfg(target_os = "linux")]
pub use linux::cursor_now;
#[cfg(target_os = "macos")]
pub use macos::Input;
#[cfg(target_os = "macos")]
pub use macos::cursor_now;
#[cfg(windows)]
pub use windows::Input;
#[cfg(windows)]
pub use windows::cursor_now;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::input::capture;
    use crate::platform::linux::Grab;
    use crate::threads::LockAnyway;
    use async_io::Async;
    use futures_util::future::{Either, select};
    use mickey_config::i18n;
    use std::io;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread::JoinHandle;

    pub struct Input {
        running: Arc<()>,
        // Closing this stream wakes the monitor even when no devices change.
        hotplug_stop: OnceLock<UnixStream>,
        devices: Arc<Mutex<Devices>>,
    }

    struct Attached {
        found: capture::Found,
        reader: Option<JoinHandle<()>>,
        grab: Option<Grab>,
    }

    #[derive(Default)]
    struct Devices {
        attached: Vec<Attached>,
        grabbed: bool,
        keyboard: capture::Keyboard,
        last_key: capture::LastKey,
    }

    impl Devices {
        fn remove_detached(&mut self) {
            self.attached.retain(|device| {
                !device.reader.as_ref().is_some_and(JoinHandle::is_finished)
                    && device.found.device.still_at(&device.found.path)
            });
        }

        fn add(&mut self, found: capture::Found) -> std::io::Result<()> {
            let grab = if self.grabbed && found.forward {
                Some(found.device.grab()?)
            } else {
                None
            };
            let message = match found.kind {
                capture::Kind::Keyboard => {
                    i18n::tf("messages.found_keyboard", &[("name", &found.name)])
                }
                capture::Kind::Mouse => i18n::tf("messages.found_mouse", &[("name", &found.name)]),
                capture::Kind::Touchpad => {
                    i18n::tf("messages.found_touchpad", &[("name", &found.name)])
                }
            };
            println!("{message}");
            self.attached.push(Attached {
                found,
                reader: None,
                grab,
            });
            Ok(())
        }
    }

    /// While this lives, forwarded devices are taken from the desktop,
    /// including devices that attach while focus is remote.
    pub struct Grabbed<'a> {
        input: &'a Input,
    }

    impl Drop for Grabbed<'_> {
        fn drop(&mut self) {
            let mut devices = self.input.devices.lock_anyway();
            devices.grabbed = false;
            let mut grabs = devices
                .attached
                .iter_mut()
                .filter_map(|device| device.grab.take());
            let Some(first) = grabs.next() else {
                return;
            };
            // EVIOCGRAB release waits for RCU grace periods in both evdev
            // and input core. Independent devices can share those waits.
            // Keep the device lock until all releases finish so hotplug and
            // the next grab cannot race an outstanding release.
            std::thread::scope(|scope| {
                for grab in grabs {
                    // If the thread cannot start, dropping its closure
                    // releases the grab on this thread instead.
                    let _ = std::thread::Builder::new()
                        .name("input ungrab".into())
                        .spawn_scoped(scope, move || drop(grab));
                }
                drop(first);
            });
        }
    }

    /// Where the cursor is: a question to Hyprland or the X server,
    /// which may take a few milliseconds (#187).
    pub fn cursor_now() -> Option<(i32, i32)> {
        match crate::desktop::session() {
            crate::desktop::Session::X11 => crate::desktop::x11::cursor().ok(),
            _ => crate::desktop::hyprland::cursor().ok(),
        }
    }

    impl Input {
        /// Every keyboard, mouse and touchpad, with a clear message when we
        /// may not read them. `touchpad` is the `[touchpad]` block of
        /// `config.toml`: its `forward = false` keeps a touchpad on this PC.
        pub fn open(touchpad: &config::Touchpad) -> Result<Input, String> {
            let mut devices = capture::find_devices(|_| false).map_err(|err| match err.kind() {
                std::io::ErrorKind::PermissionDenied => i18n::t("capture.permission_denied").into(),
                _ => i18n::tf("capture.cannot_list", &[("err", &err.to_string())]),
            })?;
            if devices.is_empty() {
                return Err(i18n::t("capture.no_keyboard").into());
            }
            capture::set_forward(&mut devices, touchpad);
            let mut state = Devices::default();
            for found in devices {
                state.add(found).map_err(|err| err.to_string())?;
            }
            Ok(Input {
                running: Arc::new(()),
                hotplug_stop: OnceLock::new(),
                devices: Arc::new(Mutex::new(state)),
            })
        }

        pub fn start<T: From<InputEvent> + Send + 'static>(
            &self,
            events: Sender<T>,
            touchpad: &config::Touchpad,
        ) -> Result<(), String> {
            let devices = Arc::clone(&self.devices);
            let running = Arc::downgrade(&self.running);
            let touchpad = touchpad.clone();
            let start_readers = move |state: &mut Devices, touchpad: &config::Touchpad| {
                *state.keyboard.lock_anyway() = state
                    .attached
                    .iter()
                    .find(|device| device.found.kind == capture::Kind::Keyboard)
                    .map_or_else(Default::default, |device| {
                        Arc::downgrade(&device.found.device)
                    });
                for device in &mut state.attached {
                    if device.found.forward && device.reader.is_none() {
                        device.reader = Some(capture::spawn_reader(
                            &device.found,
                            events.clone(),
                            touchpad,
                            Arc::clone(&state.keyboard),
                            Arc::clone(&state.last_key),
                            running.clone(),
                        ));
                    }
                }
            };
            start_readers(&mut devices.lock_anyway(), &touchpad);
            let (stop, stopped) = UnixStream::pair().map_err(|err| err.to_string())?;
            self.hotplug_stop
                .set(stop)
                .map_err(|_| "input hotplug monitor already started".to_string())?;
            crate::threads::spawn("input hotplug", move || {
                let refresh = || {
                    let mut state = devices.lock_anyway();
                    state.remove_detached();
                    match capture::find_devices(|path| {
                        state
                            .attached
                            .iter()
                            .any(|device| device.found.path == path)
                    }) {
                        Ok(mut found) => {
                            capture::set_forward(&mut found, &touchpad);
                            for device in found {
                                if let Err(err) = state.add(device) {
                                    eprintln!("mickey: cannot grab a new input device: {err}");
                                }
                            }
                        }
                        Err(err) => eprintln!("mickey: cannot rescan input devices: {err}"),
                    }
                    start_readers(&mut state, &touchpad);
                };
                if let Err(err) = watch_devices(stopped, refresh) {
                    eprintln!("mickey: input hotplug monitor stopped: {err}");
                }
            });
            Ok(())
        }

        pub fn any_key_down(&self) -> bool {
            let devices = self.devices.lock_anyway();
            devices
                .attached
                .iter()
                .any(|device| device.found.device.any_key_down().unwrap_or(true))
        }

        pub fn button_down(&self) -> bool {
            let devices = self.devices.lock_anyway();
            devices
                .attached
                .iter()
                .any(|device| device.found.device.button_down().unwrap_or(true))
        }

        /// Takes the forwarded devices from the desktop until focus returns.
        pub fn grab(&self) -> Result<Grabbed<'_>, String> {
            let mut devices = self.devices.lock_anyway();
            devices.remove_detached();
            // Collect first so a failed grab releases the earlier grabs.
            let grabs = devices
                .attached
                .iter()
                .map(|device| {
                    device
                        .found
                        .forward
                        .then(|| device.found.device.grab())
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| format!("cannot grab the input devices: {err}"))?;
            for (device, grab) in devices.attached.iter_mut().zip(grabs) {
                device.grab = grab;
            }
            devices.grabbed = true;
            Ok(Grabbed { input: self })
        }
    }

    fn watch_devices(stopped: UnixStream, refresh: impl Fn()) -> io::Result<()> {
        let stopped = Async::new(stopped)?;
        // Subscribe before reconciling startup devices. Events queued during
        // that scan are handled below, including permissions set by udev.
        let monitor = Async::new(
            udev::MonitorBuilder::new()?
                .match_subsystem("input")?
                .listen()?,
        )?;
        refresh();
        async_io::block_on(async {
            loop {
                match select(
                    std::pin::pin!(stopped.readable()),
                    std::pin::pin!(monitor.readable()),
                )
                .await
                {
                    Either::Left((result, _)) => return result,
                    Either::Right((result, _)) => result?,
                }
                // Drain the queue even after finding a matching event.
                let mut changed = false;
                for event in monitor.get_ref().iter() {
                    changed |= event.sysname().as_encoded_bytes().starts_with(b"event");
                }
                if changed {
                    refresh();
                }
            }
        })
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::input::keymap;
    use crate::platform::hooks::{self, HookEvent, Point};
    use std::marker::PhantomData;
    use std::sync::{Arc, Mutex};

    /// evdev codes for left, right, middle, back and forward.
    const BUTTONS: [u16; 5] = [0x110, 0x111, 0x112, 0x113, 0x114];

    pub struct Input {
        /// Where the cursor was pinned when the focus left; `None` while
        /// local. Motion is measured from it.
        anchor: Arc<Mutex<Option<Point>>>,
    }

    /// While this lives, the hooks swallow every event.
    pub struct Grabbed<'a> {
        anchor: Arc<Mutex<Option<Point>>>,
        /// Where the cursor goes when the grab ends: where it came back
        /// across an edge, if it did (#554).
        pub landing: Option<(i32, i32)>,
        _input: PhantomData<&'a Input>,
    }

    impl Drop for Grabbed<'_> {
        fn drop(&mut self) {
            hooks::set_swallow(false, self.landing);
            *self.anchor.lock_anyway() = None;
        }
    }

    /// Where the cursor is: a local call, cheap.
    pub fn cursor_now() -> Option<(i32, i32)> {
        let point = hooks::cursor_pos();
        Some((point.x, point.y))
    }

    impl Input {
        pub fn open(_touchpad: &config::Touchpad) -> Result<Input, String> {
            println!("{}", mickey_config::i18n::t("capture.capturing_hooks"));
            Ok(Input {
                anchor: Arc::new(Mutex::new(None)),
            })
        }

        /// Installs the hooks; a thread turns what they see into
        /// `InputEvent`s with evdev codes.
        pub fn start<T: From<InputEvent> + Send + 'static>(
            &self,
            events: Sender<T>,
            _touchpad: &config::Touchpad,
        ) -> Result<(), String> {
            let (raw_sender, raw) = std::sync::mpsc::channel();
            hooks::start(raw_sender).map_err(|err| format!("cannot install the hooks: {err}"))?;
            let anchor = Arc::clone(&self.anchor);
            crate::threads::spawn("input translate", move || {
                for event in raw {
                    let anchor = *anchor.lock_anyway();
                    if let Some(event) = translate(event, anchor)
                        && events.send(T::from(event)).is_err()
                    {
                        return;
                    }
                }
            });
            Ok(())
        }

        pub fn any_key_down(&self) -> bool {
            hooks::any_key_down()
        }

        pub fn button_down(&self) -> bool {
            hooks::button_down()
        }

        /// Pins the cursor where it is and starts swallowing.
        pub fn grab(&self) -> Result<Grabbed<'_>, String> {
            *self.anchor.lock_anyway() = Some(hooks::cursor_pos());
            hooks::set_swallow(true, None);
            Ok(Grabbed {
                anchor: Arc::clone(&self.anchor),
                landing: None,
                _input: PhantomData,
            })
        }
    }

    /// Hook events to Mickey's events. Motion only counts while the cursor
    /// is pinned: swallowed moves leave it at `anchor`, so each reported
    /// position minus the anchor is exactly one movement.
    fn translate(event: HookEvent, anchor: Option<Point>) -> Option<InputEvent> {
        match event {
            HookEvent::Key { scan, pressed } => {
                keymap::evdev_code(scan).map(|code| InputEvent::Key { code, pressed })
            }
            HookEvent::Button { button, pressed } => BUTTONS
                .get(usize::from(button))
                .map(|&code| InputEvent::Button { code, pressed }),
            HookEvent::Delta { dx, dy } => Some(InputEvent::Motion { dx, dy }),
            // With raw input, positions are not motion (a game may pin the
            // cursor); without it, motion is measured from the anchor.
            HookEvent::Move { .. } if hooks::raw_mouse_active() => None,
            HookEvent::Move { x, y } => {
                let anchor = anchor?;
                let (dx, dy) = (x - anchor.x, y - anchor.y);
                (dx != 0 || dy != 0).then_some(InputEvent::Motion { dx, dy })
            }
            HookEvent::Wheel {
                vertical,
                horizontal,
            } => Some(InputEvent::Scroll {
                vertical,
                horizontal,
            }),
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use crate::input::keymap_macos;
    use crate::platform::macos as plat;
    use crate::platform::macos_hooks::{self, TapEvent};
    use std::marker::PhantomData;

    /// evdev codes for left, right, middle, back and forward.
    const BUTTONS: [u16; 5] = [0x110, 0x111, 0x112, 0x113, 0x114];

    pub struct Input;

    /// While this lives, the event tap suppresses local input and freezes the
    /// local cursor. Dropping it always restores cursor association.
    pub struct Grabbed<'a> {
        /// Where the cursor goes when the grab ends: where it came back
        /// across an edge, if it did (#554).
        pub landing: Option<(i32, i32)>,
        _input: PhantomData<&'a Input>,
    }

    impl Drop for Grabbed<'_> {
        fn drop(&mut self) {
            macos_hooks::set_swallow(false, self.landing);
        }
    }

    pub fn cursor_now() -> Option<(i32, i32)> {
        plat::cursor_pos()
    }

    impl Input {
        pub fn open(_touchpad: &config::Touchpad) -> Result<Input, String> {
            let mut ax = plat::accessibility_trusted();
            if !ax {
                ax = macos_hooks::request_accessibility();
            }
            let mut listen = macos_hooks::input_monitoring_trusted();
            if !listen {
                listen = macos_hooks::request_input_monitoring();
            }
            if !ax || !listen {
                return Err(format!(
                    "macOS input capture requires Accessibility ({ax}) and Input Monitoring ({listen}) \
                     permissions; enable Mickey (or your terminal) in System Settings > Privacy & Security"
                ));
            }
            println!("{}", mickey_config::i18n::t("capture.capturing_hooks"));
            Ok(Input)
        }

        pub fn start<T: From<InputEvent> + Send + 'static>(
            &self,
            events: Sender<T>,
            _touchpad: &config::Touchpad,
        ) -> Result<(), String> {
            let (raw_sender, raw) = std::sync::mpsc::channel();
            macos_hooks::start(raw_sender)
                .map_err(|err| format!("cannot install the macOS event tap: {err}"))?;
            crate::threads::spawn("input translate", move || {
                for event in raw {
                    if let Some(event) = translate(event)
                        && events.send(T::from(event)).is_err()
                    {
                        return;
                    }
                }
            });
            Ok(())
        }

        pub fn any_key_down(&self) -> bool {
            macos_hooks::any_key_down()
        }

        pub fn button_down(&self) -> bool {
            macos_hooks::button_down()
        }

        pub fn grab(&self) -> Result<Grabbed<'_>, String> {
            macos_hooks::set_swallow(true, None);
            Ok(Grabbed {
                landing: None,
                _input: PhantomData,
            })
        }
    }

    fn translate(event: TapEvent) -> Option<InputEvent> {
        match event {
            TapEvent::Key { vk, pressed } => {
                keymap_macos::evdev_code(vk).map(|code| InputEvent::Key { code, pressed })
            }
            TapEvent::Button { button, pressed } => BUTTONS
                .get(usize::from(button))
                .map(|&code| InputEvent::Button { code, pressed }),
            TapEvent::Delta { dx, dy } => Some(InputEvent::Motion { dx, dy }),
            TapEvent::Wheel {
                vertical,
                horizontal,
            } => Some(InputEvent::Scroll {
                vertical,
                horizontal,
            }),
        }
    }
}
