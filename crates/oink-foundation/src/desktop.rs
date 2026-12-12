//! Linux display-server session detection.
//!
//! A Wayland session normally also exports an XWayland `DISPLAY`, so the
//! Wayland marker wins whenever both are present. The platform backends use
//! this to choose between the Wayland-native protocols (`wlr-data-control`,
//! EIS/portal) and the X11 equivalents, instead of probing each protocol and
//! degrading after a failed connection.

/// Display server of the user's graphical session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxSession {
    Wayland,
    X11,
    Unknown,
}

/// Classifies a session from its environment markers. Split from
/// [`linux_session`] so the precedence is testable without mutating the
/// process environment.
pub fn classify<W: AsRef<std::ffi::OsStr>, D: AsRef<std::ffi::OsStr>>(
    wayland_display: Option<W>,
    session_type: Option<&str>,
    display: Option<D>,
) -> LinuxSession {
    if wayland_display.is_some() || session_type.is_some_and(|kind| kind.eq_ignore_ascii_case("wayland")) {
        LinuxSession::Wayland
    } else if display.is_some() {
        LinuxSession::X11
    } else {
        LinuxSession::Unknown
    }
}

/// The current process's Linux session. Only meaningful for the Linux
/// backends; other platforms do not compile this module.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn linux_session() -> LinuxSession {
    classify(
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var_os("DISPLAY"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_wins_over_xwayland_display() {
        assert_eq!(
            classify(Some("wayland-0"), Some("wayland"), Some(":0")),
            LinuxSession::Wayland
        );
        assert_eq!(classify(Some("wayland-0"), None, Some(":0")), LinuxSession::Wayland);
        assert_eq!(
            classify::<&str, &str>(None, Some("wayland"), Some(":0")),
            LinuxSession::Wayland
        );
    }

    #[test]
    fn x11_needs_a_display() {
        assert_eq!(classify::<&str, &str>(None, Some("x11"), Some(":0")), LinuxSession::X11);
        assert_eq!(classify::<&str, &str>(None, Some("x11"), None), LinuxSession::Unknown);
        assert_eq!(classify::<&str, &str>(None, None, None), LinuxSession::Unknown);
    }
}
