//! Linux/Wayland input backend.
//!
//! Wayland has no global input hook: a client cannot observe or synthesize
//! another client's keyboard and pointer. What a compositor does consume is
//! ordinary Linux input. This backend therefore:
//!
//! - opens `/dev/input/event*` and grabs keyboards/mice (`EVIOCGRAB`), so the
//!   compositor no longer sees the physical device while Oink is running;
//! - translates events to the shared HID model and asks the router what to do;
//! - re-injects `Pass` events through uinput virtual devices, and forwards
//!   `Swallow` events to the peer.
//!
//! The injector's pointer is absolute and spans the whole logical desktop, so
//! its position is exact (no compositor acceleration) and the capture ledger
//! doubles as the routing cursor position. Touchpads are only grabbed while
//! the pointer is remote: locally the compositor keeps owning gestures.
//!
//! Requirements: read access to `/dev/input/event*` (installed `input` group or
//! a udev `uaccess` rule) and write access to `/dev/uinput` (mode 0666 or
//! `uaccess`).

mod cursor_hide;
mod eis;
mod keymap;
mod uinput;

use std::{
    collections::BTreeMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};

use evdev::{AbsoluteAxisCode, Device, EventType, RelativeAxisCode, SynchronizationCode};
use oink_foundation::{
    Point, Rect,
    display::DisplayInfo,
    input::{
        CaptureMode, CapturedEvent, Disposition, EdgeResistanceRegion, FeelProfile, InjectEvent, InputPermissions,
        MouseButton, PermissionState, ScrollPhase, ScrollUnit, SourceKind,
    },
};
use tracing::{debug, info, warn};

use crate::{
    InputBackend, InputError,
    capture_loop::{self, CaptureLoop},
};

use self::uinput::Injector;

/// Longest poll timeout; also bounds hotplug detection latency.
const POLL_SLICE: Duration = Duration::from_millis(250);
const HOTPLUG_PERIOD: Duration = Duration::from_secs(2);
/// Touchpad raw units → logical pixels when acting as the pointer.
const TOUCHPAD_GAIN: f64 = 1.35;
const TAP_MAX: Duration = Duration::from_millis(230);
const TAP_SLOP: f64 = 28.0;

fn monotonic_us(origin: Instant) -> u64 {
    origin.elapsed().as_micros() as u64
}

fn union(rects: &[Rect]) -> Option<Rect> {
    let mut iter = rects.iter();
    let first = *iter.next()?;
    let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.right(), first.bottom());
    for rect in iter {
        x0 = x0.min(rect.x);
        y0 = y0.min(rect.y);
        x1 = x1.max(rect.right());
        y1 = y1.max(rect.bottom());
    }
    Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
}

fn clamp_to(rects: &[Rect], point: Point) -> Point {
    if rects.is_empty() || rects.iter().any(|rect| rect.contains(point)) {
        return point;
    }
    let mut best = point;
    let mut best_distance = f64::INFINITY;
    for rect in rects {
        let candidate = Point::new(
            point.x.clamp(rect.x, rect.right()),
            point.y.clamp(rect.y, rect.bottom()),
        );
        let distance = (candidate.x - point.x).powi(2) + (candidate.y - point.y).powi(2);
        if distance < best_distance {
            best = candidate;
            best_distance = distance;
        }
    }
    best
}

/// Best-effort initial pointer position.
///
/// KWin exposes `workspace.cursorPos` only to scripts. Reading it through a
/// one-shot script is the only exact Wayland cursor query on KDE; XWayland's
/// pointer can lag behind the Wayland cursor. Other desktops fall back to
/// `xdotool`, then to the desktop centre.
fn initial_cursor(desktop: Rect) -> Point {
    if let Some(point) = kwin_cursor() {
        return point;
    }
    if std::env::var_os("DISPLAY").is_some()
        && let Ok(output) = std::process::Command::new("xdotool")
            .args(["getmouselocation", "--shell"])
            .output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        let mut x = None;
        let mut y = None;
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("X=") {
                x = value.trim().parse::<f64>().ok();
            } else if let Some(value) = line.strip_prefix("Y=") {
                y = value.trim().parse::<f64>().ok();
            }
        }
        if let (Some(x), Some(y)) = (x, y) {
            return Point::new(x, y);
        }
    }
    desktop.center()
}

/// One-shot KWin script query of the compositor cursor.
fn kwin_cursor() -> Option<Point> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !desktop.contains("kde") && !desktop.contains("plasma") {
        return None;
    }
    let qdbus = ["qdbus6", "qdbus"]
        .into_iter()
        .find(|program| std::process::Command::new(program).arg("--help").output().is_ok())?;
    let token = format!(
        "OINK_CURSOR_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
    );
    let script = std::env::temp_dir().join(format!("{token}.js"));
    std::fs::write(
        &script,
        format!("print(\"{token}\", workspace.cursorPos.x, workspace.cursorPos.y);\n"),
    )
    .ok()?;
    let cleanup = std::path::PathBuf::from(&script);
    let result = (|| {
        let id = std::process::Command::new(qdbus)
            .args([
                "org.kde.KWin",
                "/Scripting",
                "org.kde.kwin.Scripting.loadScript",
                script.to_str()?,
            ])
            .output()
            .ok()?;
        if !id.status.success() {
            return None;
        }
        let id = String::from_utf8_lossy(&id.stdout).trim().to_string();
        let run = std::process::Command::new(qdbus)
            .args([
                "org.kde.KWin",
                &format!("/Scripting/Script{id}"),
                "org.kde.kwin.Script.run",
            ])
            .status()
            .ok()?;
        if !run.success() {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
        let journal = std::process::Command::new("journalctl")
            .args(["--user", "--since", "-3s", "--no-pager", "-o", "cat"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&journal.stdout);
        let line = text.lines().find(|line| line.contains(&token))?;
        let mut values = line
            .split_whitespace()
            .skip_while(|part| !part.starts_with("OINK_CURSOR_"))
            .skip(1)
            .filter_map(|part| part.parse::<f64>().ok());
        Some(Point::new(values.next()?, values.next()?))
    })();
    let _ = std::fs::remove_file(cleanup);
    result
}

struct Shared {
    mode: Mutex<CaptureMode>,
    ledger: Mutex<Point>,
    bounds: Mutex<Vec<Rect>>,
    desktop: Mutex<Rect>,
    injector: Mutex<Option<Injector>>,
    /// Compositor-native global pointer, used instead of uinput when granted.
    eis: Mutex<Option<Arc<eis::Injector>>>,
    /// Set once the EIS sender has taken over from uinput, so the uinput
    /// button state is handed back exactly once per session.
    eis_handover: AtomicBool,
    eis_buttons: Mutex<std::collections::BTreeSet<u16>>,
    /// Invisible cursor theme while the pointer belongs to another machine.
    hidden_cursor: Mutex<Option<cursor_hide::HiddenCursor>>,
    stop: AtomicBool,
    paused: AtomicBool,
    alive: AtomicBool,
    wake_fd: AtomicI32,
    origin: Instant,
}

impl Shared {
    fn wake(&self) {
        let fd = self.wake_fd.load(Ordering::Relaxed);
        if fd >= 0 {
            let value = 1u64.to_ne_bytes();
            // SAFETY: fd is a live eventfd owned by the capture session; a
            // failed or short write only loses a wakeup hint.
            unsafe {
                let _ = libc::write(fd, value.as_ptr().cast(), value.len());
            }
        }
    }

    fn set_bounds(&self, displays: &[DisplayInfo]) {
        let rects: Vec<Rect> = displays.iter().map(|display| display.bounds).collect();
        if let Some(union) = union(&rects) {
            *self.desktop.lock().unwrap_or_else(|error| error.into_inner()) = union;
            if let Some(injector) = self.injector.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
                injector.set_desktop(union);
            }
        }
        *self.bounds.lock().unwrap_or_else(|error| error.into_inner()) = rects;
    }

    fn clamp(&self, point: Point) -> Point {
        let bounds = self.bounds.lock().unwrap_or_else(|error| error.into_inner());
        clamp_to(&bounds, point)
    }

    fn cursor(&self) -> Point {
        *self.ledger.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn set_cursor(&self, point: Point) -> Point {
        let point = self.clamp(point);
        *self.ledger.lock().unwrap_or_else(|error| error.into_inner()) = point;
        point
    }

    fn eis(&self) -> Option<Arc<eis::Injector>> {
        self.eis.lock().unwrap_or_else(|error| error.into_inner()).clone()
    }

    /// The ready EIS sender, performing the one-time handover of any pointer
    /// button still latched on the uinput device.
    fn eis_ready(&self) -> Option<Arc<eis::Injector>> {
        let eis = self.eis()?;
        if !eis.ready() {
            self.eis_handover.store(false, Ordering::Release);
            return None;
        }
        if !self.eis_handover.swap(true, Ordering::AcqRel)
            && let Some(injector) = self.injector.lock().unwrap_or_else(|error| error.into_inner()).as_mut()
        {
            let _ = injector.release_buttons();
        }
        Some(eis)
    }

    fn pointer_move(&self, point: Point) {
        if let Some(eis) = self.eis_ready()
            && eis.send(eis::Command::MoveTo { x: point.x, y: point.y })
        {
            return;
        }
        if let Some(injector) = self.injector.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
            let _ = injector.move_to(point);
        }
    }

    fn pointer_button(&self, code: u16, pressed: bool) {
        if let Some(eis) = self.eis_ready()
            && eis.send(eis::Command::Button { code, pressed })
        {
            let mut buttons = self.eis_buttons.lock().unwrap_or_else(|error| error.into_inner());
            if pressed {
                buttons.insert(code);
            } else {
                buttons.remove(&code);
            }
            return;
        }
        if let Some(injector) = self.injector.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
            let _ = injector.button(code, pressed);
        }
    }

    fn pointer_scroll(&self, dx: f64, dy: f64, pixels: bool) {
        if let Some(eis) = self.eis_ready()
            && eis.send(eis::Command::Scroll { dx, dy, pixels })
        {
            return;
        }
        if let Some(injector) = self.injector.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
            let _ = injector.scroll(dx, dy, pixels);
        }
    }

    fn release_pointer_buttons(&self) {
        let codes: Vec<u16> = std::mem::take(&mut *self.eis_buttons.lock().unwrap_or_else(|error| error.into_inner()))
            .into_iter()
            .collect();
        if let Some(eis) = self.eis() {
            for code in codes {
                let _ = eis.send(eis::Command::Button { code, pressed: false });
            }
        }
    }
}

pub(crate) fn backend() -> Result<Box<dyn InputBackend>, InputError> {
    // A crash while the pointer was hidden leaves the transparent theme
    // applied; heal it even when this run never enters remote mode.
    cursor_hide::recover();
    let injects = injection_permission();
    let desktop = oink_display::platform_backend()
        .ok()
        .and_then(|backend| backend.displays().ok())
        .and_then(|displays| union(&displays.iter().map(|display| display.bounds).collect::<Vec<_>>()))
        .unwrap_or_else(|| Rect::new(0.0, 0.0, 1920.0, 1080.0));
    // A missing uinput device is reported through permissions instead of
    // preventing the whole service from starting: the UI can then guide the
    // user through installing the udev rule.
    let injector = if injects {
        match Injector::new(desktop) {
            Ok(injector) => Some(injector),
            Err(error) => {
                warn!(%error, "uinput virtual devices unavailable");
                None
            }
        }
    } else {
        warn!("cannot write /dev/uinput; injection unavailable");
        None
    };
    let ledger = initial_cursor(desktop);
    info!(x = ledger.x, y = ledger.y, "initial pointer position");
    Ok(Box::new(LinuxInput {
        shared: Arc::new(Shared {
            mode: Mutex::new(CaptureMode::Local),
            ledger: Mutex::new(ledger),
            bounds: Mutex::new(Vec::new()),
            desktop: Mutex::new(desktop),
            injector: Mutex::new(injector),
            eis: Mutex::new(None),
            eis_handover: AtomicBool::new(false),
            eis_buttons: Mutex::new(std::collections::BTreeSet::new()),
            hidden_cursor: Mutex::new(None),
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            alive: AtomicBool::new(false),
            wake_fd: AtomicI32::new(-1),
            origin: Instant::now(),
        }),
        thread: Mutex::new(None),
    }))
}

fn capture_permission() -> bool {
    let entries = match std::fs::read_dir("/dev/input") {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("event") {
            continue;
        }
        if Device::open(entry.path()).is_ok() {
            return true;
        }
    }
    false
}

fn injection_permission() -> bool {
    std::fs::OpenOptions::new().write(true).open("/dev/uinput").is_ok()
}

pub(crate) struct LinuxInput {
    shared: Arc<Shared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

thread_local! {
    static ON_CAPTURE_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl InputBackend for LinuxInput {
    fn start(&self, _handler: crate::EventHandler) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }

    fn start_loop(&self, owner: Box<dyn CaptureLoop>) -> Result<(), InputError> {
        let mut slot = self.thread.lock().unwrap_or_else(|error| error.into_inner());
        if slot.is_some() {
            return Err(InputError::Platform("capture already started".into()));
        }
        // SAFETY: fresh eventfd owned by this session; both ends stay alive
        // until the capture thread exits.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(InputError::Platform(format!(
                "eventfd: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: fd is a fresh descriptor returned by eventfd.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        self.shared.wake_fd.store(owned.as_raw_fd(), Ordering::Relaxed);
        self.shared.stop.store(false, Ordering::Relaxed);
        self.shared.alive.store(true, Ordering::Relaxed);
        // The portal consent dialog is tied to starting sharing. Until it is
        // granted, pointer injection keeps using uinput. EIS is a Wayland
        // surface: an Xorg session keeps the uinput pointer instead of
        // prompting for a remote-desktop session it cannot use.
        if matches!(
            oink_foundation::desktop::linux_session(),
            oink_foundation::desktop::LinuxSession::Wayland
        ) {
            match eis::Injector::start() {
                Ok(eis) => {
                    self.shared.eis_handover.store(false, Ordering::Release);
                    *self.shared.eis.lock().unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(eis));
                }
                Err(error) => warn!(%error, "could not start the EIS injector"),
            }
        }
        let shared = Arc::clone(&self.shared);
        let read_fd = owned.as_raw_fd();
        let thread = std::thread::Builder::new()
            .name("oink-linux-input".into())
            .spawn(move || {
                ON_CAPTURE_THREAD.with(|flag| flag.set(true));
                let _keep_alive = owned;
                capture_thread(shared.clone(), read_fd, owner);
                shared.alive.store(false, Ordering::Relaxed);
                shared.wake_fd.store(-1, Ordering::Relaxed);
                capture_loop::clear();
            })
            .map_err(|error| InputError::Platform(format!("capture thread: {error}")))?;
        *slot = Some(thread);
        Ok(())
    }

    fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.wake();
        self.shared.release_pointer_buttons();
        if let Some(mut cursor) = self
            .shared
            .hidden_cursor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            cursor.show();
        }
        let eis = self.shared.eis.lock().unwrap_or_else(|error| error.into_inner()).take();
        drop(eis);
        self.shared.eis_handover.store(false, Ordering::Release);
        let on_thread = ON_CAPTURE_THREAD.with(|flag| flag.get());
        if on_thread {
            return;
        }
        if let Some(thread) = self.thread.lock().unwrap_or_else(|error| error.into_inner()).take() {
            let _ = thread.join();
        }
        if let Some(injector) = self
            .shared
            .injector
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
        {
            let _ = injector.release_all();
        }
    }

    fn capture_active(&self) -> Option<bool> {
        Some(self.shared.alive.load(Ordering::Relaxed))
    }

    fn set_mode(&self, mode: CaptureMode) -> Result<(), InputError> {
        let park = match mode {
            CaptureMode::Remote { park } => Some(park),
            CaptureMode::Local => None,
        };
        {
            let mut hidden = self
                .shared
                .hidden_cursor
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match mode {
                CaptureMode::Remote { .. } => {
                    if hidden.is_none() {
                        match cursor_hide::HiddenCursor::hide() {
                            Ok(cursor) => *hidden = Some(cursor),
                            Err(error) => tracing::warn!(%error, "could not hide the local cursor"),
                        }
                    }
                }
                CaptureMode::Local => {
                    if let Some(mut cursor) = hidden.take() {
                        cursor.show();
                    }
                }
            }
        }
        *self.shared.mode.lock().unwrap_or_else(|error| error.into_inner()) = mode;
        // The capture contract says the local pointer stops at `park`. Park it
        // with the same injector that moved it during local control: EIS when
        // the compositor granted it, uinput otherwise. One absolute motion is
        // enough; afterwards the grabbed devices feed the remote machine, so
        // nothing moves the local pointer again.
        if let Some(park) = park {
            let park = self.shared.clamp(park);
            self.shared.set_cursor(park);
            self.shared.pointer_move(park);
        }
        self.shared.wake();
        Ok(())
    }

    fn set_input_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
        self.shared.wake();
    }

    fn set_keyboard_remote(&self, _remote: bool) -> Result<(), InputError> {
        Ok(())
    }

    fn inject(&self, event: &InjectEvent) -> Result<(), InputError> {
        match event {
            InjectEvent::MoveTo { pos } | InjectEvent::MoveToWithDelta { pos, .. } => {
                let pos = self.shared.set_cursor(*pos);
                self.shared.pointer_move(pos);
            }
            InjectEvent::MoveRelative { dx, dy } => {
                let current = self.shared.cursor();
                let pos = self.shared.set_cursor(Point::new(current.x + dx, current.y + dy));
                self.shared.pointer_move(pos);
            }
            InjectEvent::Button { button, pressed } => {
                self.shared.pointer_button(keymap::button_code(*button), *pressed);
            }
            InjectEvent::Scroll { dx, dy, unit, .. } => {
                self.shared.pointer_scroll(*dx, *dy, matches!(unit, ScrollUnit::Pixel));
            }
            InjectEvent::TouchpadScroll { dx, dy, .. } => {
                self.shared.pointer_scroll(*dx, *dy, true);
            }
            InjectEvent::Key { code, pressed } | InjectEvent::KeyWithoutLock { code, pressed } => {
                if let Some(linux) = keymap::to_linux(*code)
                    && let Some(injector) = self
                        .shared
                        .injector
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .as_mut()
                {
                    injector.key(linux, *pressed, false).map_err(platform_error)?;
                }
            }
            InjectEvent::Volume {
                code, pressed, repeat, ..
            } => {
                if let Some(linux) = keymap::to_linux(*code)
                    && let Some(injector) = self
                        .shared
                        .injector
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .as_mut()
                {
                    injector.key(linux, *pressed, *repeat).map_err(platform_error)?;
                }
            }
            InjectEvent::TouchpadContacts(frame) => {
                if let Some(injector) = self
                    .shared
                    .injector
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_mut()
                {
                    injector.touchpad_frame(frame).map_err(platform_error)?;
                }
            }
            InjectEvent::Gesture(_) => {}
        }
        Ok(())
    }

    fn touchpad_contacts(&self) -> Option<u8> {
        let injector = self.shared.injector.lock().unwrap_or_else(|error| error.into_inner());
        injector
            .as_ref()
            .filter(|injector| injector.touchpad_available())
            .map(|_| oink_foundation::contacts::MAX_CONTACTS as u8)
    }

    fn cursor_position(&self) -> Result<Point, InputError> {
        Ok(self.shared.cursor())
    }

    fn system_button_state(&self, button: MouseButton) -> Option<bool> {
        let code = keymap::button_code(button);
        let eis_buttons = self
            .shared
            .eis_buttons
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if self.shared.eis().is_some_and(|eis| eis.ready()) {
            return Some(eis_buttons.contains(&code));
        }
        self.shared
            .injector
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .and_then(|injector| injector.button_state(button))
    }

    fn held_session_keys(&self) -> Vec<crate::KeyCode> {
        self.shared
            .injector
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(uinput::Injector::held_keys)
            .unwrap_or_default()
    }

    fn injection_available(&self) -> Option<bool> {
        Some(
            self.shared
                .injector
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_some(),
        )
    }

    fn caps_lock_switches_input_source(&self) -> Option<bool> {
        Some(false)
    }

    fn session_locked(&self) -> Option<bool> {
        None
    }

    fn feel_profile(&self) -> FeelProfile {
        FeelProfile {
            natural_scroll_touchpad: true,
            ..FeelProfile::default()
        }
    }

    fn edge_resistance_regions(&self, displays: &[DisplayInfo]) -> Vec<EdgeResistanceRegion> {
        self.shared.set_bounds(displays);
        Vec::new()
    }

    fn permissions(&self) -> InputPermissions {
        // Recomputed per observation so a just-installed udev rule becomes
        // effective without restarting the backend.
        InputPermissions {
            accessibility: if injection_permission() {
                PermissionState::Granted
            } else {
                PermissionState::Denied
            },
            input_monitoring: if capture_permission() {
                PermissionState::Granted
            } else {
                PermissionState::Denied
            },
            secure_input_active: false,
        }
    }

    fn display_power_observation(&self) -> Result<Box<dyn crate::display_power::Observation>, InputError> {
        Ok(Box::new(crate::display_power::Monitor::new()?))
    }
}

fn platform_error(error: std::io::Error) -> InputError {
    InputError::Platform(error.to_string())
}

struct SourceDevice {
    path: PathBuf,
    device: Device,
    name: String,
    keyboard: bool,
    mouse: bool,
    touchpad: bool,
    /// Stable nonzero identifier for contact samples from this device.
    touch_id: u32,
    grabbed: bool,
    /// Pending relative motion since the last SYN_REPORT.
    motion: Point,
    /// Pending wheel motion in notches.
    wheel: Point,
    wheel_hi: Point,
    /// The kernel emits a legacy notch plus a `*_HI_RES` delta when a device
    /// reports high-resolution wheels. Count only one of the two.
    hi_res_wheel: bool,
    hi_res_hwheel: bool,
    touch: Touchpad,
}

#[derive(Default)]
struct Touchpad {
    slots: BTreeMap<i32, (f64, f64)>,
    /// Slot → kernel tracking id. Tracking ids distinguish a new touch from a
    /// continuation when the kernel reuses the same slot.
    tracking: BTreeMap<i32, u32>,
    slot: i32,
    last_x: Option<f64>,
    last_y: Option<f64>,
    last_average_y: Option<f64>,
    scale_x: f64,
    scale_y: f64,
    tap_start: Option<Instant>,
    tap_origin: (f64, f64),
    tap_moved: f64,
    /// Raw axis window, used to normalize contact samples onto the wire.
    min_x: f64,
    min_y: f64,
    span_x: f64,
    span_y: f64,
    /// Contacts in the last frame sent to the wire (0 = no frame open).
    sent: usize,
}

impl Touchpad {
    /// Whether this flush must emit a contact frame: multi-finger motion, the
    /// transition from several fingers down to one (the target must end the
    /// finger that lifted), or the final lift that closes the open frame.
    /// Steady single-finger motion stays on the pointer path.
    fn should_forward(&self) -> bool {
        let contacts = self.slots.len();
        contacts >= 2 || (self.sent > 0 && contacts < self.sent)
    }

    fn reset_motion(&mut self) {
        self.last_x = None;
        self.last_y = None;
        self.last_average_y = None;
    }

    fn average(&self) -> Option<(f64, f64)> {
        if self.slots.is_empty() {
            return None;
        }
        let (mut x, mut y) = (0.0, 0.0);
        for (sx, sy) in self.slots.values() {
            x += sx;
            y += sy;
        }
        let n = self.slots.len() as f64;
        Some((x / n, y / n))
    }

    fn primary(&self) -> Option<(f64, f64)> {
        self.slots.values().next().copied()
    }

    /// Snapshot of touching contacts, normalized to the wire's integer
    /// reference surface. Contact ids are slot-based, so they stay stable for
    /// the lifetime of a touch and never collide with the zero id.
    fn sample(&self, device: u32, time_us: u64) -> oink_foundation::contacts::Sample {
        use oink_foundation::contacts::{Contact, MAX_CONTACTS, Sample, Surface};
        const EXTENT: u32 = 65_535;
        let span_x = if self.span_x > 0.0 { self.span_x } else { 1.0 };
        let span_y = if self.span_y > 0.0 { self.span_y } else { 1.0 };
        let surface = Surface {
            width: EXTENT,
            height: EXTENT,
        };
        let mut sample = Sample {
            device,
            time_us,
            surface,
            ..Default::default()
        };
        for (slot, (x, y)) in self.slots.iter().take(MAX_CONTACTS) {
            let px = ((x - self.min_x) / span_x * f64::from(EXTENT)).clamp(0.0, f64::from(EXTENT)) as i32;
            let py = ((y - self.min_y) / span_y * f64::from(EXTENT)).clamp(0.0, f64::from(EXTENT)) as i32;
            let id = self
                .tracking
                .get(slot)
                // Zero is not a valid contact id; wrap-around must not create it.
                .map(|tracking| tracking.wrapping_add(1).max(1))
                .unwrap_or_else(|| u32::try_from(*slot).unwrap_or(0) + 1);
            sample.contacts[usize::from(sample.len)] = Contact { id, x: px, y: py };
            sample.len += 1;
        }
        sample
    }
}

impl SourceDevice {
    fn open(path: PathBuf) -> Option<Self> {
        let device = match Device::open(&path) {
            Ok(device) => device,
            Err(error) => {
                debug!(path = %path.display(), %error, "input device not readable");
                return None;
            }
        };
        let name = device.name().unwrap_or("").to_string();
        if name.starts_with("Oink Virtual") || name.contains("ydotoold") {
            return None;
        }
        let keys = device.supported_keys();
        let keyboard = keys.is_some_and(|keys| keymap::looks_like_keyboard(keys) || keymap::looks_like_media(keys));
        let relative = device.supported_relative_axes();
        let mouse = relative
            .is_some_and(|axes| axes.contains(RelativeAxisCode::REL_X) && axes.contains(RelativeAxisCode::REL_Y));
        let hi_res_wheel = relative.is_some_and(|axes| axes.contains(RelativeAxisCode::REL_WHEEL_HI_RES));
        let hi_res_hwheel = relative.is_some_and(|axes| axes.contains(RelativeAxisCode::REL_HWHEEL_HI_RES));
        let touchpad = device.supported_absolute_axes().is_some_and(|axes| {
            axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_X) && axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_Y)
        });
        if !keyboard && !mouse && !touchpad {
            return None;
        }
        let mut touch = Touchpad::default();
        if let Ok(absinfo) = device.get_absinfo() {
            for (axis, info) in absinfo {
                let span = f64::from(info.maximum() - info.minimum());
                if span <= 0.0 {
                    continue;
                }
                if axis == AbsoluteAxisCode::ABS_MT_POSITION_X {
                    touch.scale_x = 1920.0 / span;
                    touch.min_x = f64::from(info.minimum());
                    touch.span_x = span;
                } else if axis == AbsoluteAxisCode::ABS_MT_POSITION_Y {
                    touch.scale_y = 1080.0 / span;
                    touch.min_y = f64::from(info.minimum());
                    touch.span_y = span;
                }
            }
        }
        if touch.scale_x <= 0.0 {
            touch.scale_x = 0.2;
        }
        if touch.scale_y <= 0.0 {
            touch.scale_y = 0.2;
        }
        let touch_id = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hasher);
            (hasher.finish() as u32) | 1
        };
        Some(Self {
            path,
            device,
            name,
            keyboard,
            mouse,
            touchpad,
            touch_id,
            grabbed: false,
            motion: Point::default(),
            wheel: Point::default(),
            wheel_hi: Point::default(),
            hi_res_wheel,
            hi_res_hwheel,
            touch,
        })
    }

    fn grab(&mut self, want: bool) {
        if self.grabbed == want {
            return;
        }
        let result = if want { self.device.grab() } else { self.device.ungrab() };
        match result {
            Ok(()) => self.grabbed = want,
            Err(error) => {
                if want {
                    warn!(path = %self.path.display(), name = %self.name, %error, "could not grab input device");
                }
            }
        }
    }
}

fn capture_thread(shared: Arc<Shared>, wake_fd: RawFd, owner: Box<dyn CaptureLoop>) {
    let wake: capture_loop::Wake = {
        let shared = Arc::clone(&shared);
        Arc::new(move || shared.wake())
    };
    capture_loop::install(owner, wake);

    let mut sources: Vec<SourceDevice> = Vec::new();
    let mut known: BTreeMap<PathBuf, ()> = BTreeMap::new();
    rescan(&mut sources, &mut known, &shared);
    apply_grabs(&mut sources, &shared);
    capture_loop::capture_available(!sources.is_empty());

    let mut last_scan = Instant::now();
    let mut fds: Vec<libc::pollfd> = Vec::new();
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        apply_grabs(&mut sources, &shared);
        if last_scan.elapsed() >= HOTPLUG_PERIOD {
            rescan(&mut sources, &mut known, &shared);
            apply_grabs(&mut sources, &shared);
            last_scan = Instant::now();
        }

        let (deadline, stopped) = capture_loop::poll(Instant::now());
        if stopped {
            break;
        }
        let mut timeout = POLL_SLICE;
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            timeout = timeout.min(remaining.max(Duration::from_millis(1)));
        }

        fds.clear();
        fds.push(libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        for source in &sources {
            fds.push(libc::pollfd {
                fd: source.device.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // SAFETY: the array is valid for `fds.len()` entries for the duration
        // of the call; timeout is bounded by POLL_SLICE.
        let ready = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                timeout.as_millis().max(1) as libc::c_int,
            )
        };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            warn!(%error, "input poll failed");
            break;
        }
        if ready == 0 {
            continue;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            drain_eventfd(wake_fd);
        }
        let mut remove = Vec::new();
        for (index, source) in sources.iter_mut().enumerate() {
            let revents = fds[index + 1].revents;
            if revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                remove.push(source.path.clone());
                continue;
            }
            if revents & libc::POLLIN == 0 {
                continue;
            }
            let events = match source.device.fetch_events() {
                Ok(events) => events.collect::<Vec<_>>(),
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        remove.push(source.path.clone());
                    }
                    continue;
                }
            };
            for event in events {
                handle_event(source, &event, &shared);
            }
        }
        for path in remove {
            info!(path = %path.display(), "input device removed");
            sources.retain(|source| source.path != path);
            known.remove(&path);
            capture_loop::capture_available(!sources.is_empty());
        }
    }

    for source in &mut sources {
        source.grab(false);
    }
    if let Some(injector) = shared
        .injector
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_mut()
    {
        let _ = injector.release_all();
    }
    capture_loop::capture_available(false);
}

fn drain_eventfd(fd: RawFd) {
    let mut value = 0u64;
    // SAFETY: eventfd counter is an 8-byte value owned by this session.
    unsafe {
        let _ = libc::read(fd, (&raw mut value).cast(), std::mem::size_of::<u64>());
    }
}

fn rescan(sources: &mut Vec<SourceDevice>, known: &mut BTreeMap<PathBuf, ()>, shared: &Shared) {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("event") {
            continue;
        }
        let path = entry.path();
        if known.contains_key(&path) || sources.iter().any(|source| source.path == path) {
            continue;
        }
        known.insert(path.clone(), ());
        if let Some(source) = SourceDevice::open(path) {
            info!(name = %source.name, keyboard = source.keyboard, mouse = source.mouse, touchpad = source.touchpad, "input device attached");
            sources.push(source);
        }
    }
    // Drop cached paths for devices that disappeared so a replug is reopened.
    known.retain(|path, _| path.exists() || sources.iter().any(|source| source.path == *path));
    let _ = shared;
}

fn apply_grabs(sources: &mut [SourceDevice], shared: &Shared) {
    let remote = matches!(
        *shared.mode.lock().unwrap_or_else(|error| error.into_inner()),
        CaptureMode::Remote { .. }
    );
    for source in sources {
        // Keyboards and mice are always ours while sharing runs; touchpads keep
        // compositor gestures until their input is actually remote.
        let want = source.keyboard || source.mouse || (source.touchpad && remote);
        source.grab(want);
    }
}

fn dispatch(shared: &Shared, event: CapturedEvent, inject_locally: bool) {
    let disposition = capture_loop::event(&event);
    if disposition != Disposition::Pass || !inject_locally {
        return;
    }
    match &event.event {
        oink_foundation::input::InputEvent::PointerDelta { .. } => {
            shared.pointer_move(shared.cursor());
        }
        oink_foundation::input::InputEvent::Button { button, pressed } => {
            shared.pointer_button(keymap::button_code(*button), *pressed);
        }
        oink_foundation::input::InputEvent::Scroll { dx, dy, unit, .. } => {
            shared.pointer_scroll(*dx, *dy, matches!(unit, ScrollUnit::Pixel));
        }
        oink_foundation::input::InputEvent::Key { code, pressed } => {
            if let Some(linux) = keymap::to_linux(*code)
                && let Some(injector) = shared
                    .injector
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_mut()
                && let Err(error) = injector.key(linux, *pressed, false)
            {
                debug!(%error, "local key re-injection failed");
            }
        }
        _ => {}
    }
}

fn handle_event(source: &mut SourceDevice, event: &evdev::InputEvent, shared: &Shared) {
    let origin = shared.origin;
    match event.event_type() {
        EventType::KEY => {
            let code = event.code();
            let value = event.value();
            if let Some(button) = keymap::button(code) {
                // Touchpad clickpads report BTN_LEFT; keep the same source kind.
                let kind = if source.touchpad && !source.mouse {
                    SourceKind::Touchpad
                } else {
                    SourceKind::Mouse
                };
                let captured = CapturedEvent {
                    physical: true,
                    event: oink_foundation::input::InputEvent::Button {
                        button,
                        pressed: value != 0,
                    },
                    source: kind,
                    time_us: monotonic_us(origin),
                    cursor: Some(shared.cursor()),
                };
                dispatch(shared, captured, source.grabbed);
                return;
            }
            if !source.keyboard || value == 2 {
                return;
            }
            let Some(code) = keymap::to_hid(code) else { return };
            let captured = CapturedEvent {
                physical: true,
                event: oink_foundation::input::InputEvent::Key {
                    code,
                    pressed: value != 0,
                },
                source: SourceKind::Keyboard,
                time_us: monotonic_us(origin),
                cursor: None,
            };
            dispatch(shared, captured, source.grabbed);
        }
        EventType::RELATIVE => {
            if !source.mouse {
                return;
            }
            let value = f64::from(event.value());
            match event.code() {
                code if code == RelativeAxisCode::REL_X.0 => source.motion.x += value,
                code if code == RelativeAxisCode::REL_Y.0 => source.motion.y += value,
                // High-resolution devices report the same movement twice: the
                // kernel synthesizes a legacy notch next to the fine delta.
                code if code == RelativeAxisCode::REL_WHEEL.0 && !source.hi_res_wheel => source.wheel.y += value,
                code if code == RelativeAxisCode::REL_HWHEEL.0 && !source.hi_res_hwheel => source.wheel.x -= value,
                code if code == RelativeAxisCode::REL_WHEEL_HI_RES.0 => source.wheel_hi.y += value / 120.0,
                code if code == RelativeAxisCode::REL_HWHEEL_HI_RES.0 => source.wheel_hi.x -= value / 120.0,
                _ => {}
            }
        }
        EventType::ABSOLUTE => {
            if !source.touchpad {
                return;
            }
            let value = f64::from(event.value());
            match event.code() {
                code if code == AbsoluteAxisCode::ABS_MT_SLOT.0 => {
                    source.touch.slot = value as i32;
                }
                code if code == AbsoluteAxisCode::ABS_MT_TRACKING_ID.0 => {
                    if value < 0.0 {
                        source.touch.slots.remove(&source.touch.slot);
                        source.touch.tracking.remove(&source.touch.slot);
                    } else {
                        source.touch.slots.entry(source.touch.slot).or_insert((0.0, 0.0));
                        source.touch.tracking.insert(source.touch.slot, value as u32);
                    }
                }
                code if code == AbsoluteAxisCode::ABS_MT_POSITION_X.0 => {
                    source.touch.slots.entry(source.touch.slot).or_insert((0.0, 0.0)).0 = value;
                }
                code if code == AbsoluteAxisCode::ABS_MT_POSITION_Y.0 => {
                    source.touch.slots.entry(source.touch.slot).or_insert((0.0, 0.0)).1 = value;
                }
                _ => {}
            }
        }
        EventType::SYNCHRONIZATION if event.code() == SynchronizationCode::SYN_REPORT.0 => {
            flush(source, shared);
        }
        _ => {}
    }
}

fn flush(source: &mut SourceDevice, shared: &Shared) {
    if source.mouse {
        let motion = (source.motion.x, source.motion.y);
        let wheel = (source.wheel.x + source.wheel_hi.x, source.wheel.y + source.wheel_hi.y);
        source.motion = Point::default();
        source.wheel = Point::default();
        source.wheel_hi = Point::default();
        if motion.0 != 0.0 || motion.1 != 0.0 {
            let current = shared.cursor();
            let next = shared.set_cursor(Point::new(current.x + motion.0, current.y + motion.1));
            let captured = CapturedEvent {
                physical: true,
                event: oink_foundation::input::InputEvent::PointerDelta {
                    dx: motion.0,
                    dy: motion.1,
                },
                source: SourceKind::Mouse,
                time_us: monotonic_us(shared.origin),
                cursor: Some(next),
            };
            dispatch(shared, captured, source.grabbed);
            let raw = CapturedEvent {
                physical: true,
                event: oink_foundation::input::InputEvent::RawPointerDelta {
                    dx: motion.0,
                    dy: motion.1,
                },
                source: SourceKind::Mouse,
                time_us: monotonic_us(shared.origin),
                cursor: Some(next),
            };
            let _ = capture_loop::event(&raw);
        }
        if wheel.0 != 0.0 || wheel.1 != 0.0 {
            let captured = CapturedEvent {
                physical: true,
                event: oink_foundation::input::InputEvent::Scroll {
                    dx: wheel.0,
                    dy: wheel.1,
                    unit: ScrollUnit::Line,
                    phase: ScrollPhase::None,
                    wheel_steps: Some(Point::new(wheel.0, wheel.1)),
                },
                source: SourceKind::Mouse,
                time_us: monotonic_us(shared.origin),
                cursor: Some(shared.cursor()),
            };
            dispatch(shared, captured, source.grabbed);
        }
    }

    if source.touchpad {
        touchpad_flush(source, shared);
    }
}

fn touchpad_flush(source: &mut SourceDevice, shared: &Shared) {
    let remote = matches!(
        *shared.mode.lock().unwrap_or_else(|error| error.into_inner()),
        CaptureMode::Remote { .. }
    );
    let contacts = source.touch.slots.len();
    let now = Instant::now();
    // Multi-finger touches are forwarded as raw contacts so the target runs
    // its own recognizers (scroll, pinch, rotate, swipes). Single-finger moves
    // stay on the pointer path. The transition to one finger and the final
    // lift still emit a frame so the target never keeps a released contact.
    if source.touch.should_forward() {
        let time_us = monotonic_us(shared.origin);
        let sample = source.touch.sample(source.touch_id, time_us);
        source.touch.sent = usize::from(sample.len);
        let captured = CapturedEvent {
            physical: true,
            event: oink_foundation::input::InputEvent::TouchpadSample(sample),
            source: SourceKind::Touchpad,
            time_us,
            cursor: Some(shared.cursor()),
        };
        dispatch(shared, captured, source.grabbed);
    }
    if contacts == 0 {
        // Finger lift: complete a tap only while the touchpad is grabbed, since
        // the compositor otherwise owns tap-to-click locally.
        if let Some(start) = source.touch.tap_start.take()
            && remote
            && source.grabbed
            && now.saturating_duration_since(start) <= TAP_MAX
            && source.touch.tap_moved <= TAP_SLOP
        {
            for pressed in [true, false] {
                let captured = CapturedEvent {
                    physical: true,
                    event: oink_foundation::input::InputEvent::Button {
                        button: MouseButton::Left,
                        pressed,
                    },
                    source: SourceKind::Touchpad,
                    time_us: monotonic_us(shared.origin),
                    cursor: Some(shared.cursor()),
                };
                dispatch(shared, captured, source.grabbed);
            }
        }
        source.touch.reset_motion();
        return;
    }
    if source.touch.tap_start.is_none()
        && let Some((x, y)) = source.touch.primary()
    {
        source.touch.tap_start = Some(now);
        source.touch.tap_origin = (x, y);
        source.touch.tap_moved = 0.0;
    }
    let gain = TOUCHPAD_GAIN;
    if contacts == 1
        && let Some((x, y)) = source.touch.primary()
    {
        if let (Some(lx), Some(ly)) = (source.touch.last_x, source.touch.last_y) {
            let dx = (x - lx) * source.touch.scale_x * gain;
            let dy = (y - ly) * source.touch.scale_y * gain;
            source.touch.tap_moved += (x - source.touch.tap_origin.0).hypot(y - source.touch.tap_origin.1);
            if dx != 0.0 || dy != 0.0 {
                let current = shared.cursor();
                let next = shared.set_cursor(Point::new(current.x + dx, current.y + dy));
                let captured = CapturedEvent {
                    physical: true,
                    event: oink_foundation::input::InputEvent::PointerDelta { dx, dy },
                    source: SourceKind::Touchpad,
                    time_us: monotonic_us(shared.origin),
                    cursor: Some(next),
                };
                dispatch(shared, captured, source.grabbed);
            }
        }
        source.touch.last_x = Some(x);
        source.touch.last_y = Some(y);
        source.touch.last_average_y = None;
    } else {
        if let Some((x, y)) = source.touch.average() {
            if let Some(last) = source.touch.last_average_y {
                let dx = (x - source.touch.last_x.unwrap_or(x)) * source.touch.scale_x * gain;
                let dy = (y - last) * source.touch.scale_y * gain;
                if dx != 0.0 || dy != 0.0 {
                    let captured = CapturedEvent {
                        physical: true,
                        event: oink_foundation::input::InputEvent::Scroll {
                            dx,
                            dy,
                            unit: ScrollUnit::Pixel,
                            phase: ScrollPhase::None,
                            wheel_steps: None,
                        },
                        source: SourceKind::Touchpad,
                        time_us: monotonic_us(shared.origin),
                        cursor: Some(shared.cursor()),
                    };
                    dispatch(shared, captured, source.grabbed);
                }
            }
            source.touch.last_average_y = Some(y);
            source.touch.last_x = Some(x);
        }
        source.touch.last_x = source.touch.last_x.or(Some(0.0));
        source.touch.last_y = None;
    }
}

/// Whether HID usage `code` has a Linux key code the injector can emit.
pub(crate) fn native_key_supported(code: crate::KeyCode) -> bool {
    keymap::to_linux(code).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_samples_normalize_the_raw_axis_window() {
        let mut touch = Touchpad {
            min_x: 100.0,
            span_x: 1000.0,
            min_y: 200.0,
            span_y: 500.0,
            ..Default::default()
        };
        touch.slots.insert(0, (600.0, 200.0));
        touch.slots.insert(2, (100.0, 700.0));
        let sample = touch.sample(9, 5);
        assert!(sample.valid());
        assert_eq!(sample.len, 2);
        assert_eq!(sample.points()[0].id, 1);
        assert_eq!(sample.points()[0].x, 32_767);
        assert_eq!(sample.points()[0].y, 0);
        assert_eq!(sample.points()[1].id, 3);
        assert_eq!(sample.points()[1].x, 0);
        assert_eq!(sample.points()[1].y, 65_535);
    }

    #[test]
    fn tracking_ids_distinguish_a_reused_slot_contact() {
        let mut touch = Touchpad {
            span_x: 65_535.0,
            span_y: 65_535.0,
            ..Default::default()
        };
        touch.slots.insert(0, (100.0, 100.0));
        touch.tracking.insert(0, 7);
        assert_eq!(touch.sample(1, 0).points()[0].id, 8);
        touch.tracking.insert(0, 9);
        assert_eq!(touch.sample(1, 0).points()[0].id, 10);
        // A kernel tracking id at the top of the range must not yield id 0.
        touch.tracking.insert(0, u32::MAX);
        assert_eq!(touch.sample(1, 0).points()[0].id, 1);
    }

    #[test]
    fn a_lifted_touchpad_still_produces_a_valid_empty_sample() {
        let touch = Touchpad::default();
        let sample = touch.sample(1, 0);
        assert!(sample.valid());
        assert_eq!(sample.len, 0);
        assert_eq!(sample.surface.width, 65_535);
    }

    #[test]
    fn contact_frames_open_and_close_across_finger_count_changes() {
        let mut touch = Touchpad::default();
        // One finger is the pointer path, never contact frames.
        touch.slots.insert(0, (0.0, 0.0));
        assert!(!touch.should_forward());
        // Two fingers start forwarding raw contacts.
        touch.slots.insert(1, (1.0, 1.0));
        assert!(touch.should_forward());
        touch.sent = 2;
        // Dropping to one finger must end the lifted contact exactly once.
        touch.slots.remove(&1);
        assert!(touch.should_forward());
        touch.sent = 1;
        // Steady single-finger motion stays off the contact path.
        assert!(!touch.should_forward());
        // Lifting the last finger must close the frame the target saw.
        touch.slots.clear();
        assert!(touch.should_forward());
        touch.sent = 0;
        assert!(!touch.should_forward());
    }

    #[test]
    fn clamps_to_nearest_display() {
        let displays = [
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
            Rect::new(1920.0, 0.0, 2560.0, 1440.0),
        ];
        assert_eq!(clamp_to(&displays, Point::new(-40.0, 500.0)), Point::new(0.0, 500.0));
        assert_eq!(
            clamp_to(&displays, Point::new(2000.0, 300.0)),
            Point::new(2000.0, 300.0)
        );
        assert_eq!(
            clamp_to(&displays, Point::new(5000.0, 5000.0)),
            Point::new(4480.0, 1440.0)
        );
    }
}
