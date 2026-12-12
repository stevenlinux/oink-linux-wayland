//! Linux session display enumeration and native origin writes.
//!
//! Wayland deliberately has no universal client-side monitor API. Each desktop
//! ships its own output-management surface, so this backend asks the installed
//! compositor tooling and normalizes the result:
//!
//! - KDE Plasma: `kscreen-doctor -j` (JSON).
//! - COSMIC: `cosmic-randr list --kdl` (KDL text).
//! - wlroots (sway, niri, ...): `wlr-randr --json` when installed.
//! - X11 (any desktop): `xrandr --query`.
//!
//! Change notification polls the same source. Explicit layout actions write
//! origins through the matching tool: KScreen on KDE, `xrandr --output --pos`
//! on X11, `cosmic-randr position` on COSMIC, and `wlr-randr --output --pos`
//! on wlroots compositors.

mod cosmic;
mod kde;
mod wlr;
mod xrandr;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use oink_foundation::display::DisplayInfo;

use crate::{
    ChangeHandler, DisplayBackend, DisplayError,
    arrangement::{ArrangementError, NativeConfiguration, NativeOrigin},
};

use oink_foundation::desktop::{LinuxSession, linux_session};

/// How often the watcher re-reads the compositor configuration.
const POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Receives the parsing result of one compositor tool.
type Enumerate = fn(&[u8]) -> Result<Vec<DisplayInfo>, String>;

struct Source {
    program: &'static str,
    args: &'static [&'static str],
    parse: Enumerate,
}

/// Preference order. The desktop hint only decides which tool is tried first;
/// every installed backend remains a fallback because a user may run a nested
/// compositor or a non-default shell.
fn sources() -> Vec<Source> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut sources = Vec::new();
    let mut push = |source: Source| {
        if !sources.iter().any(|s: &Source| s.program == source.program) {
            sources.push(source);
        }
    };
    let kde = Source {
        program: "kscreen-doctor",
        args: &["-j"],
        parse: kde::parse,
    };
    let cosmic = Source {
        program: "cosmic-randr",
        args: &["list", "--kdl"],
        parse: cosmic::parse,
    };
    let wlr = Source {
        program: "wlr-randr",
        args: &["--json"],
        parse: wlr::parse,
    };
    let xrandr = || Source {
        program: "xrandr",
        args: &["--query"],
        parse: xrandr::parse,
    };
    let x11 = matches!(
        oink_foundation::desktop::linux_session(),
        oink_foundation::desktop::LinuxSession::X11
    );
    if x11 {
        // On Xorg `xrandr` is the native, always-present source; desktop
        // tooling (KScreen) stays as a fallback for its richer model names.
        push(xrandr());
    }
    if desktop.contains("kde") || desktop.contains("plasma") {
        push(kde);
        push(cosmic);
        push(wlr);
    } else if desktop.contains("cosmic") {
        push(cosmic);
        push(kde);
        push(wlr);
    } else {
        push(kde);
        push(cosmic);
        push(wlr);
    }
    // XWayland also exposes DISPLAY, but only one fake screen; keep xrandr as
    // a last resort for nested or unusual sessions.
    push(xrandr());
    sources
}

fn query(source: &Source) -> Result<Vec<DisplayInfo>, String> {
    let output = std::process::Command::new(source.program)
        .args(source.args)
        .output()
        .map_err(|error| format!("{}: {error}", source.program))?;
    if !output.status.success() {
        return Err(format!(
            "{} exited {}: {}",
            source.program,
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    (source.parse)(&output.stdout)
}

/// Swaps dimensions for quarter-turn rotations so pixel and logical sizes
/// describe the output as the user sees it.
fn rotated(w: f64, h: f64, rotation_deg: u16) -> (f64, f64) {
    if rotation_deg == 90 || rotation_deg == 270 {
        (h, w)
    } else {
        (w, h)
    }
}

/// Physical extent in millimetres → reference units (metres / reference diagonal).
fn reference_extent(mm_w: f64, mm_h: f64, rotation_deg: u16) -> Option<oink_foundation::geom::Size> {
    if !(mm_w.is_finite() && mm_h.is_finite()) || mm_w <= 0.0 || mm_h <= 0.0 {
        return None;
    }
    let (w, h) = rotated(mm_w, mm_h, rotation_deg);
    let diagonal = oink_foundation::display::REFERENCE_DIAGONAL_METERS;
    Some(oink_foundation::geom::Size::new(
        w * 0.001 / diagonal,
        h * 0.001 / diagonal,
    ))
}

fn builtin_connector(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["edp", "lvds", "dsi"].iter().any(|prefix| lower.starts_with(prefix))
}

fn virtual_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("virtual") || lower.starts_with("wl-") || lower.contains("headless")
}

fn enumerate() -> Result<Vec<DisplayInfo>, DisplayError> {
    let mut errors = Vec::new();
    for source in sources() {
        match query(&source) {
            Ok(displays) if !displays.is_empty() => return Ok(displays),
            Ok(_) => errors.push(format!("{}: no outputs", source.program)),
            Err(error) => errors.push(error),
        }
    }
    Err(DisplayError::Platform(format!(
        "no display tool answered ({})",
        errors.join("; ")
    )))
}

pub(crate) struct Backend {
    handlers: Arc<Mutex<Vec<ChangeHandler>>>,
    watcher: Mutex<Option<Watch>>,
}

impl Backend {
    pub(crate) fn new() -> Result<Self, DisplayError> {
        // Surface a missing tool at startup instead of pretending a headless
        // session has no monitors.
        let _ = enumerate()?;
        Ok(Self {
            handlers: Arc::new(Mutex::new(Vec::new())),
            watcher: Mutex::new(None),
        })
    }
}

struct Watch {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl DisplayBackend for Backend {
    fn displays(&self) -> Result<Vec<DisplayInfo>, DisplayError> {
        enumerate()
    }

    fn native_configuration(&self) -> Result<NativeConfiguration, DisplayError> {
        session_native_configuration()
    }

    fn apply_native_origins(
        &self,
        expected: &NativeConfiguration,
        origins: &[NativeOrigin],
    ) -> Result<NativeConfiguration, DisplayError> {
        apply_session_origins(expected, origins)
    }

    fn watch(&self, on_change: ChangeHandler) -> Result<(), DisplayError> {
        self.handlers
            .lock()
            .map_err(|_| DisplayError::Platform("display callback lock poisoned".into()))?
            .push(on_change);
        let mut watcher = self
            .watcher
            .lock()
            .map_err(|_| DisplayError::Platform("display watcher lock poisoned".into()))?;
        if watcher.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            let handlers = Arc::clone(&self.handlers);
            let thread_stop = Arc::clone(&stop);
            let thread = std::thread::Builder::new()
                .name("oink-displays".into())
                .spawn(move || {
                    let mut previous = enumerate().ok();
                    while !thread_stop.load(Ordering::Relaxed) {
                        std::thread::sleep(POLL);
                        if thread_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok(current) = enumerate() else {
                            continue;
                        };
                        if previous.as_ref() != Some(&current) {
                            previous = Some(current);
                            let callbacks: Vec<_> = handlers.lock().unwrap_or_else(|error| error.into_inner()).clone();
                            for callback in callbacks {
                                callback();
                            }
                        }
                    }
                })
                .map_err(|error| DisplayError::Platform(format!("display watcher: {error}")))?;
            *watcher = Some(Watch {
                stop,
                thread: Some(thread),
            });
        }
        Ok(())
    }
}

/// KDE native layout baseline from `kscreen-doctor -j`. Missing tooling means
/// a non-KDE desktop; a present-but-failing tool is a real platform error.
fn kscreen_configuration() -> Result<NativeConfiguration, DisplayError> {
    let output = match std::process::Command::new("kscreen-doctor").args(["-j"]).output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(DisplayError::Unsupported);
        }
        Err(error) => return Err(DisplayError::Platform(format!("kscreen-doctor: {error}"))),
    };
    if !output.status.success() {
        return Err(DisplayError::Platform(format!(
            "kscreen-doctor exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    kde::native(&output.stdout).map_err(DisplayError::Platform)
}

fn x11_session() -> bool {
    matches!(linux_session(), LinuxSession::X11)
}

fn desktop_name() -> String {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn kde_desktop() -> bool {
    let desktop = desktop_name();
    desktop.contains("kde") || desktop.contains("plasma")
}

fn cosmic_desktop() -> bool {
    desktop_name().contains("cosmic")
}

fn run_native(
    program: &str,
    args: &[&str],
    parse: fn(&[u8]) -> Result<NativeConfiguration, String>,
    unsupported_on_failure: bool,
) -> Result<NativeConfiguration, DisplayError> {
    let output = match std::process::Command::new(program).args(args).output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(DisplayError::Unsupported);
        }
        Err(error) => return Err(DisplayError::Platform(format!("{program}: {error}"))),
    };
    if !output.status.success() {
        let detail = format!(
            "{program} exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Err(if unsupported_on_failure {
            DisplayError::Unsupported
        } else {
            DisplayError::Platform(detail)
        });
    }
    parse(&output.stdout).map_err(DisplayError::Platform)
}

/// KScreen with at least one output. `kscreen-doctor -j` exits successfully
/// with an empty output list when it can reach KScreen but no KWin session is
/// there (for example an Xvfb probe), so an empty report must not win over the
/// session's native tool.
fn kscreen_usable() -> Result<NativeConfiguration, DisplayError> {
    let configuration = kscreen_configuration()?;
    if configuration.displays.is_empty() {
        return Err(DisplayError::Unsupported);
    }
    Ok(configuration)
}

/// Native baseline from the tool that owns this session. KScreen wins whenever
/// it answers (its model carries clone groups); X11 otherwise uses xrandr and
/// non-KDE Wayland uses wlr-randr. Unknown compositors remain read-only.
fn session_native_configuration() -> Result<NativeConfiguration, DisplayError> {
    if x11_session() {
        return kscreen_usable().or_else(|_| run_native("xrandr", &["--query"], xrandr::native, false));
    }
    if kde_desktop() {
        return kscreen_configuration();
    }
    if cosmic_desktop() {
        return cosmic_configuration();
    }
    kscreen_usable()
        .or_else(|_| run_native("cosmic-randr", &["list", "--kdl"], cosmic::native, true))
        .or_else(|_| run_native("wlr-randr", &["--json"], wlr::native, true))
}

fn cosmic_configuration() -> Result<NativeConfiguration, DisplayError> {
    run_native("cosmic-randr", &["list", "--kdl"], cosmic::native, false)
}

fn apply_session_origins(
    expected: &NativeConfiguration,
    origins: &[NativeOrigin],
) -> Result<NativeConfiguration, DisplayError> {
    if x11_session() {
        if kscreen_usable().is_ok() {
            return apply_origins(expected, origins);
        }
        return apply_xrandr_origins(expected, origins);
    }
    if kde_desktop() || kscreen_usable().is_ok() {
        return apply_origins(expected, origins);
    }
    if cosmic_desktop() || cosmic_configuration().is_ok() {
        return apply_cosmic_origins(expected, origins);
    }
    apply_wlr_origins(expected, origins)
}

/// Revalidate the baseline, refuse mirror groups (a per-output position would
/// break the clone) and compute the requested layout. `None` means the request
/// is already the current geometry.
fn plan_origins(
    expected: &NativeConfiguration,
    origins: &[NativeOrigin],
    current: NativeConfiguration,
) -> Result<(NativeConfiguration, Option<NativeConfiguration>), DisplayError> {
    if current != *expected {
        return Err(ArrangementError::Changed.into());
    }
    if current.displays.iter().any(|display| display.mirror_of.is_some()) {
        return Err(DisplayError::Unsupported);
    }
    let target = current.with_origins(origins)?;
    if target == current {
        return Ok((current, None));
    }
    Ok((current, Some(target)))
}

/// Poll a compositor that applies asynchronously until it reports the target.
/// A structural change (a mode, primary or mirror edit raced the write) fails
/// with `Changed`; the actual observation is returned otherwise.
fn settle(
    read: impl Fn() -> Result<NativeConfiguration, DisplayError>,
    current: &NativeConfiguration,
    target: &NativeConfiguration,
) -> Result<NativeConfiguration, DisplayError> {
    let mut observed = read()?;
    for _ in 0..20 {
        if observed == *target {
            break;
        }
        if !structurally_same(current, &observed) {
            return Err(ArrangementError::Changed.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        observed = read()?;
    }
    if !structurally_same(current, &observed) {
        return Err(ArrangementError::Changed.into());
    }
    Ok(observed)
}

fn native_name(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('-')
        && key.len() <= 128
        && key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'))
}

fn xrandr_origin_arguments(target: &NativeConfiguration) -> Result<Vec<String>, DisplayError> {
    let mut arguments = Vec::new();
    for display in target.sources() {
        if !native_name(&display.key) {
            return Err(DisplayError::Platform(format!(
                "invalid X11 output name: {}",
                display.key
            )));
        }
        arguments.push("--output".into());
        arguments.push(display.key.clone());
        arguments.push("--pos".into());
        arguments.push(format!("{}x{}", display.bounds.x as i64, display.bounds.y as i64));
    }
    Ok(arguments)
}

fn wlr_origin_arguments(target: &NativeConfiguration) -> Result<Vec<String>, DisplayError> {
    let mut arguments = Vec::new();
    for display in target.sources() {
        if !native_name(&display.key) {
            return Err(DisplayError::Platform(format!(
                "invalid wlroots output name: {}",
                display.key
            )));
        }
        arguments.push("--output".into());
        arguments.push(display.key.clone());
        arguments.push("--pos".into());
        arguments.push(format!("{},{}", display.bounds.x as i64, display.bounds.y as i64));
    }
    Ok(arguments)
}

fn apply_xrandr_origins(
    expected: &NativeConfiguration,
    origins: &[NativeOrigin],
) -> Result<NativeConfiguration, DisplayError> {
    let read = || run_native("xrandr", &["--query"], xrandr::native, false);
    let (current, target) = plan_origins(expected, origins, read()?)?;
    let Some(target) = target else {
        return Ok(current);
    };
    let arguments = xrandr_origin_arguments(&target)?;
    let output = std::process::Command::new("xrandr")
        .args(&arguments)
        .output()
        .map_err(|error| DisplayError::Platform(format!("xrandr: {error}")))?;
    if !output.status.success() {
        return Err(DisplayError::Platform(format!(
            "xrandr failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    settle(read, &current, &target)
}

/// cosmic-randr renormalizes the whole layout to non-negative origins; a
/// negative origin would silently translate the desktop instead of applying
/// the requested arrangement.
fn cosmic_origins_supported(target: &NativeConfiguration) -> bool {
    !target
        .sources()
        .any(|display| display.bounds.x < 0.0 || display.bounds.y < 0.0)
}

fn cosmic_origin_arguments(target: &NativeConfiguration) -> Result<Vec<Vec<String>>, DisplayError> {
    target
        .sources()
        .map(|display| {
            if !native_name(&display.key) {
                return Err(DisplayError::Platform(format!(
                    "invalid COSMIC output name: {}",
                    display.key
                )));
            }
            Ok(vec![
                "position".to_string(),
                display.key.clone(),
                (display.bounds.x as i64).to_string(),
                (display.bounds.y as i64).to_string(),
            ])
        })
        .collect()
}

fn apply_cosmic_origins(
    expected: &NativeConfiguration,
    origins: &[NativeOrigin],
) -> Result<NativeConfiguration, DisplayError> {
    let read = cosmic_configuration;
    let (current, target) = plan_origins(expected, origins, read()?)?;
    let Some(target) = target else {
        return Ok(current);
    };
    if !cosmic_origins_supported(&target) {
        return Err(DisplayError::Platform(
            "cosmic-randr normalizes negative output positions".into(),
        ));
    }
    // cosmic-randr applies one output per invocation; every position is
    // applied before the result is re-read.
    for arguments in cosmic_origin_arguments(&target)? {
        let output = std::process::Command::new("cosmic-randr")
            .args(&arguments)
            .output()
            .map_err(|error| DisplayError::Platform(format!("cosmic-randr: {error}")))?;
        if !output.status.success() {
            return Err(DisplayError::Platform(format!(
                "cosmic-randr failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    let observed = settle(read, &current, &target)?;
    if observed != target {
        return Err(ArrangementError::Changed.into());
    }
    Ok(observed)
}

fn apply_wlr_origins(
    expected: &NativeConfiguration,
    origins: &[NativeOrigin],
) -> Result<NativeConfiguration, DisplayError> {
    let read = || run_native("wlr-randr", &["--json"], wlr::native, true);
    let (current, target) = plan_origins(expected, origins, read()?)?;
    let Some(target) = target else {
        return Ok(current);
    };
    let arguments = wlr_origin_arguments(&target)?;
    let output = std::process::Command::new("wlr-randr")
        .args(&arguments)
        .output()
        .map_err(|error| DisplayError::Platform(format!("wlr-randr: {error}")))?;
    if !output.status.success() {
        return Err(DisplayError::Platform(format!(
            "wlr-randr failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    settle(read, &current, &target)
}

/// One atomic `output.<name>.position.<x>,<y>` argument. Output names are
/// compositor-provided, so anything outside the plain connector alphabet is
/// rejected instead of becoming part of the kscreen-doctor expression.
fn position_argument(key: &str, x: f64, y: f64) -> Option<String> {
    let valid = !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    valid.then(|| format!("output.{key}.position.{},{}", x as i64, y as i64))
}

fn structurally_same(a: &NativeConfiguration, b: &NativeConfiguration) -> bool {
    a.displays.len() == b.displays.len()
        && a.displays
            .iter()
            .zip(&b.displays)
            .all(|(x, y)| x.key == y.key && x.mode == y.mode && x.primary == y.primary && x.mirror_of == y.mirror_of)
}

/// Origin-only KDE write through `kscreen-doctor`, which drives KScreen/KWin
/// over D-Bus and behaves the same inside a Plasma Wayland session. Mirrored
/// desktops are refused because a per-output position would break the clone
/// group (macOS does the same). The compositor's own report is what gets
/// published back to the caller.
fn apply_origins(
    expected: &NativeConfiguration,
    origins: &[NativeOrigin],
) -> Result<NativeConfiguration, DisplayError> {
    let current = kscreen_configuration()?;
    if &current != expected {
        return Err(ArrangementError::Changed.into());
    }
    if current.displays.iter().any(|display| display.mirror_of.is_some()) {
        return Err(DisplayError::Unsupported);
    }
    let target = current.with_origins(origins)?;
    if target == current {
        return Ok(current);
    }
    let args = target
        .sources()
        .map(|display| {
            position_argument(&display.key, display.bounds.x, display.bounds.y)
                .ok_or_else(|| DisplayError::Platform(format!("invalid KDE output name: {}", display.key)))
        })
        .collect::<Result<Vec<_>, DisplayError>>()?;
    let output = std::process::Command::new("kscreen-doctor")
        .args(&args)
        .output()
        .map_err(|error| DisplayError::Platform(format!("kscreen-doctor: {error}")))?;
    if !output.status.success() {
        return Err(DisplayError::Platform(format!(
            "kscreen-doctor failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    // KScreen applies the request through KWin; allow a short settle window
    // before publishing what the compositor actually reports.
    let mut observed = kscreen_configuration()?;
    for _ in 0..20 {
        if structurally_same(&observed, &current) && observed == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        observed = kscreen_configuration()?;
    }
    if !structurally_same(&observed, &current) {
        return Err(ArrangementError::Changed.into());
    }
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrangement::NativeDisplay;
    use oink_foundation::geom::{Point, Rect};

    fn layout() -> NativeConfiguration {
        NativeConfiguration {
            displays: vec![
                NativeDisplay {
                    key: "DP-1".into(),
                    bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                    primary: true,
                    mirror_of: None,
                    mode: "1920x1080@60".into(),
                },
                NativeDisplay {
                    key: "HDMI-1".into(),
                    bounds: Rect::new(1920.0, 0.0, 2560.0, 1440.0),
                    primary: false,
                    mirror_of: None,
                    mode: "2560x1440@60".into(),
                },
            ],
        }
    }

    #[test]
    fn origin_arguments_are_plain_and_position_only() {
        let xrandr = xrandr_origin_arguments(&layout()).unwrap();
        assert_eq!(
            xrandr,
            [
                "--output", "DP-1", "--pos", "0x0", "--output", "HDMI-1", "--pos", "1920x0"
            ]
        );
        let wlr = wlr_origin_arguments(&layout()).unwrap();
        assert_eq!(
            wlr,
            [
                "--output", "DP-1", "--pos", "0,0", "--output", "HDMI-1", "--pos", "1920,0"
            ]
        );
        let cosmic = cosmic_origin_arguments(&layout()).unwrap();
        assert_eq!(cosmic.len(), 2);
        assert_eq!(cosmic[0], ["position", "DP-1", "0", "0"]);
        assert_eq!(cosmic[1], ["position", "HDMI-1", "1920", "0"]);
        assert!(cosmic_origins_supported(&layout()));
        let mut negative = layout();
        negative.displays[1].bounds.x = -1920.0;
        assert!(!cosmic_origins_supported(&negative));
        let mut invalid = layout();
        invalid.displays[1].key = "--output".into();
        assert!(xrandr_origin_arguments(&invalid).is_err());
        assert!(wlr_origin_arguments(&invalid).is_err());
        assert!(cosmic_origin_arguments(&invalid).is_err());
    }

    #[test]
    fn plan_refuses_mirror_groups_and_stale_baselines() {
        let mut mirrored = layout();
        mirrored.displays[1].mirror_of = Some("DP-1".into());
        let origins = vec![NativeOrigin {
            key: "DP-1".into(),
            origin: Point::new(0.0, 0.0),
        }];
        assert!(matches!(
            plan_origins(&mirrored, &origins, mirrored.clone()),
            Err(DisplayError::Unsupported)
        ));
        let expected = layout();
        let mut changed = layout();
        changed.displays[1].mode = "1280x720@60".into();
        let origins: Vec<NativeOrigin> = expected
            .sources()
            .map(|display| NativeOrigin {
                key: display.key.clone(),
                origin: Point::new(display.bounds.x, display.bounds.y),
            })
            .collect();
        assert!(matches!(
            plan_origins(&expected, &origins, changed),
            Err(DisplayError::Arrangement(ArrangementError::Changed))
        ));
    }

    #[test]
    fn positions_outputs_with_only_plain_names() {
        assert_eq!(
            position_argument("HDMI-A-1", 0.0, 0.0).as_deref(),
            Some("output.HDMI-A-1.position.0,0")
        );
        assert_eq!(
            position_argument("DP-1", 1920.0, -120.0).as_deref(),
            Some("output.DP-1.position.1920,-120")
        );
        assert!(position_argument("bad name", 0.0, 0.0).is_none());
        assert!(position_argument("", 0.0, 0.0).is_none());
        assert!(position_argument("../evil", 0.0, 0.0).is_none());
    }
}
