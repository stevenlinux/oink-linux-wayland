//! uinput-backed virtual keyboard and absolute pointer.
//!
//! Wayland gives no client the right to move or click another application's
//! pointer, but compositors do consume ordinary Linux input devices. Oink
//! therefore presents itself as two USB devices: a keyboard and an absolute
//! pointer whose axes span the whole virtual desktop (the same shape QEMU uses
//! for `usb-tablet`). Because the pointer is absolute, injected positions are
//! not re-accelerated by the compositor and the capture ledger stays exact.

use std::collections::{BTreeMap, BTreeSet};

use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, PropType, RelativeAxisCode,
    SynchronizationCode, UinputAbsSetup, uinput::VirtualDevice,
};
use oink_foundation::{
    Point, Rect,
    contacts::{Frame, Phase, Surface},
};

use super::keymap;

const ABS_MIN: i32 = 0;
const ABS_MAX: i32 = 65_535;
/// libinput advertises gesture support only for touchpads with MT slots.
const TOUCH_SLOTS: i32 = 5;
const TRACKING_MAX: i32 = 65_535;

pub(crate) struct Injector {
    keyboard: VirtualDevice,
    pointer: VirtualDevice,
    /// A second MT device. libinput must see a touchpad-shaped device for the
    /// compositor to run its own gesture recognizers, which is how pinch,
    /// rotation and multi-finger swipes reach native KWin/COSMIC handling.
    touchpad: Option<VirtualDevice>,
    /// Contact id → MT slot, and the button state that tracks any live contact.
    touch_slots: BTreeMap<u32, i32>,
    touch_btn: bool,
    /// Current BTN_TOOL_* finger-count bit, as libinput's fake-finger path
    /// requires it to match the number of live slots.
    touch_tool: Option<KeyCode>,
    /// Union of the local displays, in Wayland logical coordinates.
    desktop: Rect,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u16>,
    wheel_x: f64,
    wheel_y: f64,
}

impl std::fmt::Debug for Injector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Injector")
            .field("desktop", &self.desktop)
            .field("pressed_keys", &self.pressed_keys.len())
            .finish_non_exhaustive()
    }
}

fn build_keyboard() -> std::io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in super::keymap::linux_keyboard_codes() {
        keys.insert(KeyCode(code));
    }
    VirtualDevice::builder()?
        .name("Oink Virtual Keyboard")
        .input_id(evdev::InputId::new(evdev::BusType::BUS_USB, 0x1209, 0x0001, 1))
        .with_keys(&keys)?
        .build()
}

fn build_pointer() -> std::io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in [
        KeyCode::BTN_LEFT,
        KeyCode::BTN_RIGHT,
        KeyCode::BTN_MIDDLE,
        KeyCode::BTN_SIDE,
        KeyCode::BTN_EXTRA,
        KeyCode::BTN_FORWARD,
        KeyCode::BTN_BACK,
        KeyCode::BTN_TASK,
    ] {
        keys.insert(code);
    }
    let mut wheel = AttributeSet::<RelativeAxisCode>::new();
    wheel.insert(RelativeAxisCode::REL_WHEEL);
    wheel.insert(RelativeAxisCode::REL_HWHEEL);
    wheel.insert(RelativeAxisCode::REL_WHEEL_HI_RES);
    wheel.insert(RelativeAxisCode::REL_HWHEEL_HI_RES);

    let x = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, AbsInfo::new(0, ABS_MIN, ABS_MAX, 0, 0, 0));
    let y = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, ABS_MIN, ABS_MAX, 0, 0, 0));
    VirtualDevice::builder()?
        .name("Oink Virtual Pointer")
        .input_id(evdev::InputId::new(evdev::BusType::BUS_USB, 0x1209, 0x0002, 1))
        .with_keys(&keys)?
        .with_relative_axes(&wheel)?
        .with_absolute_axis(&x)?
        .with_absolute_axis(&y)?
        .build()
}

fn build_touchpad() -> std::io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::BTN_TOUCH);
    // udev classifies a device as a touchpad only when BTN_TOOL_FINGER is
    // present (BTN_TOUCH alone makes it a touchscreen), and the compositor's
    // gesture recognizers are attached to the touchpad class. libinput also
    // counts fingers from these tool bits when the device has no pressure
    // axes, so every count we can inject needs its bit.
    for code in [
        KeyCode::BTN_TOOL_FINGER,
        KeyCode::BTN_TOOL_DOUBLETAP,
        KeyCode::BTN_TOOL_TRIPLETAP,
        KeyCode::BTN_TOOL_QUADTAP,
        KeyCode::BTN_TOOL_QUINTTAP,
    ] {
        keys.insert(code);
    }
    let mut props = AttributeSet::<PropType>::new();
    props.insert(PropType::POINTER);
    let slot = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_MT_SLOT,
        AbsInfo::new(0, ABS_MIN, TOUCH_SLOTS - 1, 0, 0, 0),
    );
    let tracking = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_MT_TRACKING_ID,
        AbsInfo::new(0, ABS_MIN, TRACKING_MAX, 0, 0, 0),
    );
    // libinput derives gesture thresholds from the physical size in mm. A zero
    // resolution makes the touchpad dimensionless and gesture recognition
    // unreliable, so declare roughly 100 x 70 mm for the 65535-unit span.
    let x = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_MT_POSITION_X,
        AbsInfo::new(0, ABS_MIN, ABS_MAX, 0, 0, 655),
    );
    let y = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_MT_POSITION_Y,
        AbsInfo::new(0, ABS_MIN, ABS_MAX, 0, 0, 936),
    );
    // udev classifies a device that has only MT axes as a touchscreen; real
    // touchpads also expose the single-touch axes, which is what selects the
    // touchpad class (and therefore the compositor's gesture recognizers).
    let x_legacy = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, AbsInfo::new(0, ABS_MIN, ABS_MAX, 0, 0, 655));
    let y_legacy = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, ABS_MIN, ABS_MAX, 0, 0, 936));
    VirtualDevice::builder()?
        .name("Oink Virtual Touchpad")
        .input_id(evdev::InputId::new(evdev::BusType::BUS_USB, 0x1209, 0x0003, 1))
        .with_keys(&keys)?
        .with_properties(&props)?
        .with_absolute_axis(&slot)?
        .with_absolute_axis(&tracking)?
        .with_absolute_axis(&x)?
        .with_absolute_axis(&y)?
        .with_absolute_axis(&x_legacy)?
        .with_absolute_axis(&y_legacy)?
        .build()
}

fn scaled(contact: &oink_foundation::contacts::Contact, surface: &Surface) -> (i32, i32) {
    let width = f64::from(surface.width.max(1));
    let height = f64::from(surface.height.max(1));
    let x = (f64::from(contact.x) / width * f64::from(ABS_MAX)).clamp(0.0, f64::from(ABS_MAX));
    let y = (f64::from(contact.y) / height * f64::from(ABS_MAX)).clamp(0.0, f64::from(ABS_MAX));
    (x as i32, y as i32)
}

impl Injector {
    pub(crate) fn new(desktop: Rect) -> std::io::Result<Self> {
        let touchpad = match build_touchpad() {
            Ok(device) => Some(device),
            Err(error) => {
                tracing::warn!(%error, "touchpad injection is unavailable; multi-finger gestures will not replay locally");
                None
            }
        };
        Ok(Self {
            keyboard: build_keyboard()?,
            pointer: build_pointer()?,
            touchpad,
            touch_slots: BTreeMap::new(),
            touch_btn: false,
            touch_tool: None,
            desktop,
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            wheel_x: 0.0,
            wheel_y: 0.0,
        })
    }

    pub(crate) fn touchpad_available(&self) -> bool {
        self.touchpad.is_some()
    }

    fn free_slot(slots: &BTreeMap<u32, i32>) -> Option<i32> {
        (0..TOUCH_SLOTS).find(|slot| !slots.values().any(|used| used == slot))
    }

    /// Replays a source contact frame as a real MT touchpad, so the local
    /// compositor's own recognizers (pinch, rotation, three-finger swipe)
    /// produce the same native behavior as the source machine.
    pub(crate) fn touchpad_frame(&mut self, frame: &Frame) -> std::io::Result<()> {
        let Some(device) = self.touchpad.as_mut() else {
            return Ok(());
        };
        let mut events: Vec<InputEvent> = Vec::new();
        if frame.phase.ends() {
            for slot in std::mem::take(&mut self.touch_slots).into_values() {
                events.push(InputEvent::new(
                    EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_MT_SLOT.0,
                    slot,
                ));
                events.push(InputEvent::new(
                    EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_MT_TRACKING_ID.0,
                    -1,
                ));
            }
        } else {
            for change in frame.changes() {
                let id = change.contact.id;
                match change.phase {
                    Phase::Begin => {
                        let slot = match self.touch_slots.get(&id).copied() {
                            Some(slot) => slot,
                            None => {
                                let Some(slot) = Self::free_slot(&self.touch_slots) else {
                                    continue;
                                };
                                self.touch_slots.insert(id, slot);
                                events.push(InputEvent::new(
                                    EventType::ABSOLUTE.0,
                                    AbsoluteAxisCode::ABS_MT_SLOT.0,
                                    slot,
                                ));
                                events.push(InputEvent::new(
                                    EventType::ABSOLUTE.0,
                                    AbsoluteAxisCode::ABS_MT_TRACKING_ID.0,
                                    i32::try_from(id).unwrap_or(TRACKING_MAX).clamp(1, TRACKING_MAX),
                                ));
                                slot
                            }
                        };
                        // A repeated Begin for a live contact keeps its slot
                        // instead of claiming a second one for the same touch.
                        events.push(InputEvent::new(
                            EventType::ABSOLUTE.0,
                            AbsoluteAxisCode::ABS_MT_SLOT.0,
                            slot,
                        ));
                    }
                    Phase::Move => {
                        let Some(slot) = self.touch_slots.get(&id).copied() else {
                            continue;
                        };
                        events.push(InputEvent::new(
                            EventType::ABSOLUTE.0,
                            AbsoluteAxisCode::ABS_MT_SLOT.0,
                            slot,
                        ));
                    }
                    Phase::End | Phase::Cancel => {
                        let Some(slot) = self.touch_slots.remove(&id) else {
                            continue;
                        };
                        events.push(InputEvent::new(
                            EventType::ABSOLUTE.0,
                            AbsoluteAxisCode::ABS_MT_SLOT.0,
                            slot,
                        ));
                        events.push(InputEvent::new(
                            EventType::ABSOLUTE.0,
                            AbsoluteAxisCode::ABS_MT_TRACKING_ID.0,
                            -1,
                        ));
                        continue;
                    }
                }
                let (x, y) = scaled(&change.contact, &frame.surface);
                events.push(InputEvent::new(
                    EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_MT_POSITION_X.0,
                    x,
                ));
                events.push(InputEvent::new(
                    EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_MT_POSITION_Y.0,
                    y,
                ));
            }
        }
        // libinput has no pressure axis here, so it derives the finger count from
        // the BTN_TOOL_* bits; they must move together with the live slots.
        let tool = match self.touch_slots.len() {
            0 => None,
            1 => Some(KeyCode::BTN_TOOL_FINGER),
            2 => Some(KeyCode::BTN_TOOL_DOUBLETAP),
            3 => Some(KeyCode::BTN_TOOL_TRIPLETAP),
            4 => Some(KeyCode::BTN_TOOL_QUADTAP),
            _ => Some(KeyCode::BTN_TOOL_QUINTTAP),
        };
        if tool != self.touch_tool {
            if let Some(previous) = self.touch_tool.take() {
                events.push(InputEvent::new(EventType::KEY.0, previous.0, 0));
            }
            if let Some(next) = tool {
                self.touch_tool = Some(next);
                events.push(InputEvent::new(EventType::KEY.0, next.0, 1));
            }
        }
        let live = !self.touch_slots.is_empty();
        if live != self.touch_btn {
            self.touch_btn = live;
            events.push(InputEvent::new(EventType::KEY.0, KeyCode::BTN_TOUCH.0, i32::from(live)));
        }
        if events.is_empty() {
            return Ok(());
        }
        Self::emit(device, &events)
    }

    pub(crate) fn set_desktop(&mut self, desktop: Rect) {
        if desktop.w > 0.0 && desktop.h > 0.0 {
            self.desktop = desktop;
        }
    }

    fn emit(device: &mut VirtualDevice, events: &[InputEvent]) -> std::io::Result<()> {
        let mut batch = events.to_vec();
        batch.push(InputEvent::new(
            EventType::SYNCHRONIZATION.0,
            SynchronizationCode::SYN_REPORT.0,
            0,
        ));
        device.emit(&batch)
    }

    /// Absolute position normalized into the virtual desktop.
    fn normalize(&self, point: Point) -> (i32, i32) {
        let x = ((point.x - self.desktop.x) / self.desktop.w).clamp(0.0, 1.0);
        let y = ((point.y - self.desktop.y) / self.desktop.h).clamp(0.0, 1.0);
        (
            (x * f64::from(ABS_MAX)).round() as i32,
            (y * f64::from(ABS_MAX)).round() as i32,
        )
    }

    pub(crate) fn move_to(&mut self, point: Point) -> std::io::Result<()> {
        let (x, y) = self.normalize(point);
        Self::emit(
            &mut self.pointer,
            &[
                InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, x),
                InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, y),
            ],
        )
    }

    pub(crate) fn button(&mut self, code: u16, pressed: bool) -> std::io::Result<()> {
        if pressed {
            self.pressed_buttons.insert(code);
        } else {
            self.pressed_buttons.remove(&code);
        }
        Self::emit(
            &mut self.pointer,
            &[InputEvent::new(EventType::KEY.0, code, if pressed { 1 } else { 0 })],
        )
    }

    pub(crate) fn key(&mut self, code: u16, pressed: bool, repeat: bool) -> std::io::Result<()> {
        if pressed && !repeat {
            self.pressed_keys.insert(code);
        } else if !pressed {
            self.pressed_keys.remove(&code);
        }
        let value = if pressed { if repeat { 2 } else { 1 } } else { 0 };
        Self::emit(&mut self.keyboard, &[InputEvent::new(EventType::KEY.0, code, value)])
    }

    /// `dx`/`dy` follow the shared view-direction convention: positive `dy`
    /// moves the view toward the top of the document.
    pub(crate) fn scroll(&mut self, dx: f64, dy: f64, pixels: bool) -> std::io::Result<()> {
        // Linux high-resolution wheel units: 120 per notch.
        let scale = if pixels { 1.0 } else { 120.0 };
        self.wheel_y += dy * scale;
        self.wheel_x += dx * scale;
        let mut events = Vec::new();
        // Legacy wheels move in whole notches; emit them when a notch crosses.
        let legacy_y = (self.wheel_y / 120.0).trunc() as i32;
        if legacy_y != 0 {
            self.wheel_y -= f64::from(legacy_y) * 120.0;
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_WHEEL.0,
                legacy_y,
            ));
        }
        let legacy_x = (self.wheel_x / 120.0).trunc() as i32;
        if legacy_x != 0 {
            self.wheel_x -= f64::from(legacy_x) * 120.0;
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_HWHEEL.0,
                -legacy_x,
            ));
        }
        let hires_y = dy * scale;
        if hires_y.abs() >= 1.0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_WHEEL_HI_RES.0,
                hires_y.round() as i32,
            ));
        }
        let hires_x = dx * scale;
        if hires_x.abs() >= 1.0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_HWHEEL_HI_RES.0,
                -hires_x.round() as i32,
            ));
        }
        if events.is_empty() {
            return Ok(());
        }
        Self::emit(&mut self.pointer, &events)
    }

    /// Releases pointer buttons only, leaving held keys untouched. Used when
    /// the compositor-native pointer takes over: a press latched during the
    /// portal consent dialog must not survive on the virtual device.
    pub(crate) fn release_buttons(&mut self) -> std::io::Result<()> {
        let buttons: Vec<_> = self.pressed_buttons.iter().copied().collect();
        for code in buttons {
            self.button(code, false)?;
        }
        Ok(())
    }

    /// Releases every key and button still held by the virtual devices.
    pub(crate) fn release_all(&mut self) -> std::io::Result<()> {
        // Contacts outlive the capture session that created them; lift every
        // finger before releasing keys so the compositor never keeps a touch.
        if let Some(device) = self.touchpad.as_mut() {
            let mut events = Vec::new();
            for slot in std::mem::take(&mut self.touch_slots).into_values() {
                events.push(InputEvent::new(
                    EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_MT_SLOT.0,
                    slot,
                ));
                events.push(InputEvent::new(
                    EventType::ABSOLUTE.0,
                    AbsoluteAxisCode::ABS_MT_TRACKING_ID.0,
                    -1,
                ));
            }
            if let Some(tool) = self.touch_tool.take() {
                events.push(InputEvent::new(EventType::KEY.0, tool.0, 0));
            }
            if self.touch_btn {
                self.touch_btn = false;
                events.push(InputEvent::new(EventType::KEY.0, KeyCode::BTN_TOUCH.0, 0));
            }
            if !events.is_empty() {
                Self::emit(device, &events)?;
            }
        }
        let keys: Vec<_> = self.pressed_keys.iter().copied().collect();
        for code in keys {
            self.key(code, false, false)?;
        }
        let buttons: Vec<_> = self.pressed_buttons.iter().copied().collect();
        for code in buttons {
            self.button(code, false)?;
        }
        Ok(())
    }

    pub(crate) fn held_keys(&self) -> Vec<crate::KeyCode> {
        self.pressed_keys
            .iter()
            .filter_map(|code| keymap::to_hid(*code))
            .collect()
    }

    pub(crate) fn button_state(&self, button: crate::MouseButton) -> Option<bool> {
        Some(self.pressed_buttons.contains(&keymap::button_code(button)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contacts_scale_to_the_absolute_range() {
        let surface = Surface {
            width: 65_535,
            height: 65_535,
        };
        let contact = oink_foundation::contacts::Contact {
            id: 1,
            x: 32_767,
            y: 65_535,
        };
        assert_eq!(scaled(&contact, &surface), (32_767, 65_535));
        let half = Surface {
            width: 32_000,
            height: 32_000,
        };
        let contact = oink_foundation::contacts::Contact { id: 1, x: 16_000, y: 0 };
        assert_eq!(scaled(&contact, &half), (32_767, 0));
        // Out-of-surface coordinates clamp instead of wrapping.
        let contact = oink_foundation::contacts::Contact { id: 1, x: 99_999, y: 0 };
        assert_eq!(scaled(&contact, &half).0, ABS_MAX);
    }

    /// Manual hardware probe for the injected touchpad shape:
    ///   OINK_TOUCHPAD_SELFTEST=1 cargo test -p oink-input --lib touchpad_probe -- --nocapture
    /// The value may be a hold time in milliseconds, leaving the device visible
    /// to `libinput list-devices` and `udevadm info` while it is inspected.
    #[test]
    fn touchpad_probe() {
        let Some(hold) = std::env::var("OINK_TOUCHPAD_SELFTEST")
            .ok()
            .map(|value| value.parse().unwrap_or(500))
        else {
            return;
        };
        let mut injector = Injector::new(Rect::new(0.0, 0.0, 1920.0, 1080.0)).expect("uinput devices");
        assert!(injector.touchpad_available(), "touchpad device was not created");
        let mut frame = Frame {
            device: 1,
            time_us: 0,
            phase: Phase::Begin,
            surface: Surface {
                width: 65_535,
                height: 65_535,
            },
            ..Default::default()
        };
        frame.changes[0] = oink_foundation::contacts::Change {
            contact: oink_foundation::contacts::Contact {
                id: 1,
                x: 10_000,
                y: 10_000,
            },
            phase: Phase::Begin,
        };
        frame.changes[1] = oink_foundation::contacts::Change {
            contact: oink_foundation::contacts::Contact {
                id: 2,
                x: 20_000,
                y: 12_000,
            },
            phase: Phase::Begin,
        };
        frame.len = 2;
        injector.touchpad_frame(&frame).expect("replay a two-finger frame");
        if let Some(device) = injector.touchpad.as_mut() {
            let syspath = device.get_syspath().expect("syspath");
            println!("touchpad sysfs: {}", syspath.display());
            for name in ["properties", "capabilities/abs", "capabilities/key"] {
                if let Ok(text) = std::fs::read_to_string(syspath.join(name)) {
                    println!("{name}: {}", text.trim());
                }
            }
            // The sysfs bits alone do not prove libinput classifies the node as
            // a touchpad; ask the same tools the compositor uses. udev tags the
            // fresh node asynchronously, so give it a moment first.
            std::thread::sleep(std::time::Duration::from_millis(300));
            if let Ok(output) = std::process::Command::new("libinput").arg("list-devices").output() {
                let text = String::from_utf8_lossy(&output.stdout);
                for block in text.split("\n\n") {
                    if block.contains("Oink Virtual Touchpad") {
                        println!("libinput:\n{block}");
                    }
                }
            }
            if let Ok(output) = std::process::Command::new("udevadm")
                .args(["info", "--query=property", "--path"])
                .arg(&syspath)
                .output()
            {
                let text = String::from_utf8_lossy(&output.stdout);
                for line in text.lines().filter(|line| line.starts_with("ID_INPUT")) {
                    println!("udev: {line}");
                }
            }
        }
        // Optional end-to-end check: replay a two-finger pinch while libinput
        // itself prints the events. Set OINK_TOUCHPAD_GESTURE=1.
        if std::env::var_os("OINK_TOUCHPAD_GESTURE").is_some() {
            use std::io::BufRead;
            let syspath = injector
                .touchpad
                .as_mut()
                .expect("touchpad")
                .get_syspath()
                .expect("syspath");
            let event = std::fs::read_dir(&syspath)
                .expect("sysfs")
                .flatten()
                .find_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.starts_with("event").then(|| format!("/dev/input/{name}"))
                })
                .expect("event node");
            // Close the two contacts opened for the sysfs inspection; a stale
            // touch would make libinput reject the pinch as a tracking jump.
            injector
                .touchpad_frame(&Frame {
                    device: 2,
                    phase: Phase::End,
                    surface: Surface {
                        width: 65_535,
                        height: 65_535,
                    },
                    ..Default::default()
                })
                .expect("close the probe contacts");
            std::thread::sleep(std::time::Duration::from_millis(100));
            let mut child = std::process::Command::new("stdbuf")
                .args(["-oL", "libinput", "debug-events", "--device", &event])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("libinput debug-events");
            let stdout = child.stdout.take().expect("debug-events stdout");
            let stderr = child.stderr.take().expect("debug-events stderr");
            let (tx, rx) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                    let _ = tx.send(line);
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(700));
            let surface = Surface {
                width: 65_535,
                height: 65_535,
            };
            let contact = |id, x, y, phase| oink_foundation::contacts::Change {
                contact: oink_foundation::contacts::Contact { id, x, y },
                phase,
            };
            let mut frame = Frame {
                device: 2,
                time_us: 0,
                phase: Phase::Begin,
                surface,
                ..Default::default()
            };
            frame.changes[0] = contact(1, 30_000, 30_000, Phase::Begin);
            frame.changes[1] = contact(2, 35_000, 30_000, Phase::Begin);
            frame.len = 2;
            injector.touchpad_frame(&frame).expect("pinch begin");
            for step in 1..=8i32 {
                let mut frame = Frame {
                    device: 2,
                    time_us: 0,
                    phase: Phase::Move,
                    surface,
                    ..Default::default()
                };
                frame.changes[0] = contact(1, 30_000 - 1_500 * step, 30_000, Phase::Move);
                frame.changes[1] = contact(2, 35_000 + 1_500 * step, 30_000, Phase::Move);
                frame.len = 2;
                injector.touchpad_frame(&frame).expect("pinch move");
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            injector
                .touchpad_frame(&Frame {
                    device: 2,
                    phase: Phase::End,
                    surface,
                    ..Default::default()
                })
                .expect("pinch end");
            std::thread::sleep(std::time::Duration::from_millis(400));
            let status = child.try_wait().ok().flatten();
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            if status.is_some() {
                println!("libinput debug-events exited early: {status:?}");
            }
            let mut seen = 0usize;
            while let Ok(line) = rx.try_recv() {
                if seen < 40 {
                    println!("libinput: {line}");
                    seen += 1;
                }
            }
            let mut error = String::new();
            let mut stderr = stderr;
            let _ = std::io::Read::read_to_string(&mut stderr, &mut error);
            for line in error.lines().filter(|line| !line.trim().is_empty()).take(10) {
                println!("libinput stderr: {line}");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(hold));
        println!("touchpad probe complete");
    }

    #[test]
    fn slots_are_reused_only_after_they_are_freed() {
        let mut slots = BTreeMap::new();
        assert_eq!(Injector::free_slot(&slots), Some(0));
        for slot in 0..TOUCH_SLOTS {
            slots.insert(slot as u32 + 1, slot);
        }
        assert_eq!(Injector::free_slot(&slots), None);
        slots.remove(&3);
        assert_eq!(Injector::free_slot(&slots), Some(2));
    }

    /// Manual hardware probe, enabled only on a machine that wants its real
    /// pointer moved:
    ///   OINK_UINPUT_SELFTEST=1 cargo test -p oink-input --lib uinput_probe -- --nocapture
    #[test]
    fn uinput_probe() {
        if std::env::var_os("OINK_UINPUT_SELFTEST").is_none() {
            return;
        }
        let mut injector = Injector::new(Rect::new(0.0, 0.0, 2160.0, 1440.0)).expect("uinput devices");
        injector.move_to(Point::new(120.0, 120.0)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
        injector.move_to(Point::new(1500.0, 850.0)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
        injector.button(evdev::KeyCode::BTN_LEFT.0, true).unwrap();
        injector.button(evdev::KeyCode::BTN_LEFT.0, false).unwrap();
        injector.key(evdev::KeyCode::KEY_A.0, true, false).unwrap();
        injector.key(evdev::KeyCode::KEY_A.0, false, false).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        println!("uinput probe complete");
    }
}
