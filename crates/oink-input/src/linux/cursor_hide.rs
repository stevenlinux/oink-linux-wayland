//! 远控期间隐藏本机光标。
//!
//! X11 会话用 XFixes 在根窗口上隐藏光标；隐藏属于这个 X 连接，连接关闭
//! （包括进程崩溃）时服务器会自动恢复，因此不需要恢复日志。指针本身还会在
//! 移交时停到 `park`（见 `linux::LinuxInput::set_mode`）。
//!
//! Wayland 没有客户端可用的全局“隐藏光标”请求；KWin 的 hidecursor 效果只在
//! 空闲后隐藏，任何指针移动（包括注入的移动）都会让它重新出现，所以这里改用
//! 光标主题：按当前主题的光标名生成一套全透明的 Xcursor，远控时通过
//! `plasma-apply-cursortheme` 切换过去，回到本机时切回原主题。Wayland 下
//! 指针的停靠由 EIS/uinput 注入器完成，和隐藏走不同路径。
//!
//! 切换前的主题写进 `~/.cache/oink/cursor-theme`；进程崩溃后，下一次启动
//! （[`recover`] 在输入后端构造时调用，也在每次 [`HiddenCursor::hide`] 前调用）
//! 会把主题改回去。

use std::{
    env, fs,
    path::PathBuf,
    process::{Command, Stdio},
};

use oink_foundation::desktop::LinuxSession;
use x11rb::{
    connection::Connection as _,
    protocol::{xfixes::ConnectionExt as _, xproto::Window},
    rust_connection::RustConnection,
};

const THEME: &str = "oink-hidden";
const NOMINAL_SIZE: u32 = 24;
/// Used when the current theme's cursor directory cannot be listed.
const FALLBACK_NAMES: &[&str] = &[
    "default",
    "left_ptr",
    "left_ptr_watch",
    "arrow",
    "hand1",
    "hand2",
    "pointing_hand",
    "openhand",
    "closedhand",
    "grab",
    "grabbing",
    "cross",
    "crosshair",
    "watch",
    "wait",
    "xterm",
    "text",
    "ibeam",
    "fleur",
    "move",
    "size_all",
    "size_ver",
    "size_hor",
    "size_bdiag",
    "size_fdiag",
    "ns-resize",
    "ew-resize",
    "nesw-resize",
    "nwse-resize",
    "n-resize",
    "s-resize",
    "e-resize",
    "w-resize",
    "col-resize",
    "row-resize",
    "not-allowed",
    "forbidden",
    "crossed_circle",
    "question_arrow",
    "whats_this",
    "progress",
    "dnd-copy",
    "dnd-move",
    "dnd-link",
    "up_arrow",
    "split_v",
    "split_h",
];

pub(crate) enum HiddenCursor {
    X11(Box<X11Cursor>),
    Theme(ThemeCursor),
}

impl HiddenCursor {
    /// Hides the pointer with the mechanism the session actually supports.
    /// A run that died with the transparent theme applied is repaired first.
    pub(crate) fn hide() -> Result<Self, String> {
        if oink_foundation::desktop::linux_session() == LinuxSession::X11 {
            match X11Cursor::hide() {
                Ok(cursor) => return Ok(Self::X11(Box::new(cursor))),
                Err(error) => tracing::warn!(%error, "XFixes cursor hiding failed; trying a cursor theme"),
            }
        }
        ThemeCursor::hide().map(Self::Theme)
    }

    pub(crate) fn show(&mut self) {
        match self {
            Self::X11(cursor) => cursor.show(),
            Self::Theme(cursor) => cursor.show(),
        }
    }
}

impl Drop for HiddenCursor {
    fn drop(&mut self) {
        self.show();
    }
}

/// XFixes hide on the root window covers every window on the screen. The hide
/// is per (client, window) and is released when this connection closes, so a
/// crash cannot leave the user without a pointer.
pub(crate) struct X11Cursor {
    conn: RustConnection,
    root: Window,
    shown: bool,
}

impl X11Cursor {
    fn hide() -> Result<Self, String> {
        let (conn, screen_num) = x11rb::connect(None).map_err(|error| format!("connect X11: {error}"))?;
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or("X11 screen is missing from the connection setup")?
            .root;
        conn.xfixes_query_version(5, 0)
            .map_err(|error| format!("XFixes query: {error}"))?
            .reply()
            .map_err(|error| format!("XFixes unavailable: {error}"))?;
        conn.xfixes_hide_cursor(root)
            .map_err(|error| format!("XFixes hide: {error}"))?
            .check()
            .map_err(|error| format!("XFixes hide: {error}"))?;
        conn.flush().map_err(|error| format!("XFixes flush: {error}"))?;
        Ok(Self {
            conn,
            root,
            shown: false,
        })
    }

    fn show(&mut self) {
        if self.shown {
            return;
        }
        self.shown = true;
        // Best effort: dropping the connection also releases the hide.
        let _ = self.conn.xfixes_show_cursor(self.root).map(|cookie| cookie.check());
        let _ = self.conn.flush();
    }
}

impl Drop for X11Cursor {
    fn drop(&mut self) {
        self.show();
    }
}

pub(crate) struct ThemeCursor {
    previous: String,
    active: bool,
    journal: Option<PathBuf>,
}

impl ThemeCursor {
    /// Installs the invisible theme and switches to it. A run that died with
    /// the theme still applied is repaired first.
    fn hide() -> Result<Self, String> {
        recover();
        let previous = current_theme();
        if previous == THEME {
            return Ok(Self {
                previous,
                active: false,
                journal: None,
            });
        }
        install(&previous)?;
        let journal = journal_path();
        if let Some(path) = &journal {
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = fs::write(path, &previous);
        }
        if let Err(error) = apply(THEME) {
            if let Some(path) = &journal {
                let _ = fs::remove_file(path);
            }
            return Err(error);
        }
        Ok(Self {
            previous,
            active: true,
            journal,
        })
    }

    fn show(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if apply(&self.previous).is_ok()
            && let Some(path) = self.journal.take()
        {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for ThemeCursor {
    fn drop(&mut self) {
        self.show();
    }
}

/// Restores the theme a crashed run left hidden. Best effort; the journal is
/// kept when the restore fails so a later start can try again.
pub(crate) fn recover() {
    let Some(path) = journal_path() else { return };
    let Ok(previous) = fs::read_to_string(&path) else {
        return;
    };
    let previous = previous.trim();
    if previous.is_empty() {
        let _ = fs::remove_file(&path);
        return;
    }
    // If the hidden theme is no longer applied, the user already picked a new
    // one after the crash; the journal is stale and must not overwrite it.
    if current_theme() != THEME {
        let _ = fs::remove_file(&path);
        return;
    }
    if apply(previous).is_ok() {
        let _ = fs::remove_file(&path);
    }
}

fn journal_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(base.join("oink").join("cursor-theme"))
}

fn icon_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        roots.push(data.join("icons"));
    } else if let Some(home) = env::var_os("HOME") {
        roots.push(PathBuf::from(&home).join(".local/share/icons"));
    }
    if let Some(home) = env::var_os("HOME") {
        roots.push(PathBuf::from(&home).join(".icons"));
    }
    roots.push(PathBuf::from("/usr/share/icons"));
    roots
}

/// `plasma-apply-cursortheme` scans `~/.icons`, `/usr/share/icons`,
/// `/usr/share/pixmaps` and `/usr/X11R6/lib/X11/icons` — not the XDG data
/// directory — so the generated theme must live in the legacy home path.
fn writable_icon_root() -> Result<PathBuf, String> {
    let home = env::var_os("HOME").ok_or("HOME is not set")?;
    let root = PathBuf::from(home).join(".icons");
    fs::create_dir_all(&root).map_err(|error| format!("create {}: {error}", root.display()))?;
    Ok(root)
}

fn current_theme() -> String {
    Command::new("kreadconfig6")
        .args(["--file", "kcminputrc", "--group", "Mouse", "--key", "cursorTheme"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|theme| !theme.is_empty())
        .unwrap_or_else(|| "breeze_cursors".to_string())
}

fn apply(theme: &str) -> Result<(), String> {
    let output = Command::new("plasma-apply-cursortheme")
        .arg(theme)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("plasma-apply-cursortheme: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "plasma-apply-cursortheme {theme} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Every cursor name the current theme defines. Covering the whole set keeps
/// shapes like resize or drag cursors from falling back to a visible one.
fn cursor_names(theme: &str) -> Vec<String> {
    for root in icon_roots() {
        let directory = root.join(theme).join("cursors");
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with('.'))
            .collect();
        if !names.is_empty() {
            names.sort();
            return names;
        }
    }
    FALLBACK_NAMES.iter().map(|name| (*name).to_string()).collect()
}

fn install(previous: &str) -> Result<(), String> {
    let theme_dir = writable_icon_root()?.join(THEME);
    let cursors = theme_dir.join("cursors");
    fs::create_dir_all(&cursors).map_err(|error| format!("create {}: {error}", cursors.display()))?;
    let blob = transparent_cursor(NOMINAL_SIZE);
    for name in cursor_names(previous) {
        let path = cursors.join(&name);
        fs::write(&path, &blob).map_err(|error| format!("write {}: {error}", path.display()))?;
    }
    let index = "[Icon Theme]\nName=Oink Hidden\nComment=Invisible cursor while Oink forwards the pointer\nDirectories=cursors\n";
    fs::write(theme_dir.join("index.theme"), index).map_err(|error| format!("write index.theme: {error}"))?;
    Ok(())
}

/// Minimal one-image Xcursor file: a 24x24 fully transparent ARGB image with
/// the hotspot at the top-left corner.
fn transparent_cursor(size: u32) -> Vec<u8> {
    const HEADER: u32 = 16;
    const TOC_ENTRY: u32 = 12;
    const IMAGE_TYPE: u32 = 0xfffd_0002;
    const CHUNK_HEADER: u32 = 36;
    let mut out = Vec::with_capacity((CHUNK_HEADER + size * size * 4) as usize + 32);
    out.extend_from_slice(&0x7275_6358u32.to_le_bytes()); // "Xcur"
    out.extend_from_slice(&HEADER.to_le_bytes());
    out.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&IMAGE_TYPE.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(HEADER + TOC_ENTRY).to_le_bytes());
    out.extend_from_slice(&CHUNK_HEADER.to_le_bytes());
    out.extend_from_slice(&IMAGE_TYPE.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.resize(out.len() + (size * size * 4) as usize, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generated_cursor_is_a_valid_xcursor_header() {
        let blob = transparent_cursor(24);
        assert_eq!(&blob[..4], b"Xcur");
        assert_eq!(u32::from_le_bytes(blob[4..8].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(blob[8..12].try_into().unwrap()), 0x0001_0000);
        assert_eq!(u32::from_le_bytes(blob[12..16].try_into().unwrap()), 1);
        let position = u32::from_le_bytes(blob[24..28].try_into().unwrap());
        assert_eq!(position, 28);
        let chunk = &blob[position as usize..];
        assert_eq!(u32::from_le_bytes(chunk[0..4].try_into().unwrap()), 36);
        assert_eq!(u32::from_le_bytes(chunk[4..8].try_into().unwrap()), 0xfffd_0002);
        assert_eq!(u32::from_le_bytes(chunk[8..12].try_into().unwrap()), 24);
        assert_eq!(&chunk[36..], &[0u8; 24 * 24 * 4][..]);
        assert_eq!(blob.len(), 28 + 36 + 24 * 24 * 4);
    }

    #[test]
    fn cursor_names_fall_back_to_the_known_set() {
        // The lookup searches fixed icon roots, so a theme that exists nowhere
        // must still produce the built-in list.
        let names = cursor_names("oink-theme-that-does-not-exist");
        assert!(names.iter().all(|name| !name.is_empty()));
        assert!(names.contains(&"left_ptr".to_string()));
        let mut unique = names.clone();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
    }

    #[test]
    fn a_missing_journal_is_not_created_by_recovery() {
        // recover() targets the real cache directory; an absent journal there
        // must simply do nothing.
        recover();
    }

    #[test]
    fn icon_roots_are_absolute() {
        assert!(icon_roots().iter().all(|root| root.is_absolute()));
    }

    #[test]
    fn journal_path_is_under_the_cache_directory() {
        let path = journal_path().expect("cache directory");
        assert!(path.ends_with("oink/cursor-theme"));
    }

    /// Live probe, enabled only on a machine that wants its own pointer hidden:
    ///   OINK_CURSOR_SELFTEST=1 cargo test -p oink-input --lib cursor_selftest -- --nocapture
    #[test]
    fn cursor_selftest() {
        if std::env::var_os("OINK_CURSOR_SELFTEST").is_none() {
            return;
        }
        let mut cursor = ThemeCursor::hide().expect("hide the local cursor");
        println!("hidden, theme is now {}", current_theme());
        std::thread::sleep(std::time::Duration::from_secs(2));
        cursor.show();
        println!("restored, theme is now {}", current_theme());
        assert_eq!(current_theme(), cursor.previous);
    }

    /// Live X11 probe. Run under Xvfb or an Xorg session:
    ///   OINK_X11_CURSOR_SELFTEST=1 DISPLAY=:99 cargo test -p oink-input --lib x11_cursor_selftest -- --nocapture
    #[test]
    fn x11_cursor_selftest() {
        if std::env::var_os("OINK_X11_CURSOR_SELFTEST").is_none() {
            return;
        }
        let mut cursor = X11Cursor::hide().expect("hide the X11 pointer");
        // A separate client can still warp while the hide is held; XFixes
        // hiding changes visibility, not pointer motion.
        use x11rb::protocol::xproto::ConnectionExt as _;
        let (conn, screen_num) = x11rb::connect(None).expect("second X11 connection");
        let root = conn.setup().roots[screen_num].root;
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 40, 50)
            .expect("warp request")
            .check()
            .expect("warp reply");
        conn.flush().expect("flush warp");
        let position = conn
            .query_pointer(root)
            .expect("query pointer")
            .reply()
            .expect("pointer reply");
        assert_eq!((position.root_x, position.root_y), (40, 50));
        cursor.show();
    }
}
