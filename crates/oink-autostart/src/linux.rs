//! Linux: XDG autostart (`$XDG_CONFIG_HOME/autostart/oink.desktop`).
//!
//! 桌面的「会话和启动」设置读同一份文件，用户可以在那里关掉它；[`status`] 每次都读文件，
//! 不另存开关。AppImage 运行时 `current_exe()` 指向挂载内的临时路径，登录项必须指向
//! `$APPIMAGE` 这个文件的绝对路径，否则下次登录时挂载路径已不存在。

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::{AUTOSTART_ARG, LOGIN_LAUNCH_ENV, LaunchAtLoginProblem, LaunchAtLoginState, LaunchAtLoginStatus};

/// Linux 的登录启动走 `--background`：AppImage 的 `--autostart` 二次执行一旦让父进程
/// 退出，挂载随之卸载，子进程的可执行文件路径就失效了。
const BACKGROUND_ARG: &str = "--background";

pub(crate) fn status() -> LaunchAtLoginStatus {
    config_dir().map_or_else(
        || {
            LaunchAtLoginStatus::new(
                LaunchAtLoginState::Unavailable,
                Some(LaunchAtLoginProblem::SystemUnavailable),
            )
        },
        |config| status_at(&config, program_path().as_deref()),
    )
}

pub(crate) fn set_enabled(enabled: bool) -> Result<LaunchAtLoginStatus, String> {
    let Some(config) = config_dir() else {
        return Err("system_unavailable".into());
    };
    let program = program_path().ok_or_else(|| "installed_app_required".to_string())?;
    set_enabled_at(&config, enabled, &program)
}

fn status_at(config: &Path, program: Option<&Path>) -> LaunchAtLoginStatus {
    let path = entry_path(config);
    match fs::read_to_string(&path) {
        Ok(contents) => match exec_path(&contents) {
            Some(exec) if program.is_some_and(|program| program == exec) => {
                LaunchAtLoginStatus::new(LaunchAtLoginState::Enabled, None)
            }
            Some(_) => LaunchAtLoginStatus::new(
                LaunchAtLoginState::Disabled,
                Some(LaunchAtLoginProblem::DifferentInstallation),
            ),
            None => LaunchAtLoginStatus::new(
                LaunchAtLoginState::Unavailable,
                Some(LaunchAtLoginProblem::InvalidRunEntry),
            ),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            LaunchAtLoginStatus::new(LaunchAtLoginState::Disabled, None)
        }
        Err(_) => LaunchAtLoginStatus::new(
            LaunchAtLoginState::Unavailable,
            Some(LaunchAtLoginProblem::SystemUnavailable),
        ),
    }
}

fn set_enabled_at(config: &Path, enabled: bool, program: &Path) -> Result<LaunchAtLoginStatus, String> {
    let path = entry_path(config);
    let result = if enabled {
        write_entry(&path, program)
    } else {
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        }
    };
    crate::registration_result(enabled, result, status_at(config, Some(program)))
}

/// 登录项应当执行的程序。AppImage 内必须指向镜像文件本身。
fn program_path() -> Option<PathBuf> {
    std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::current_exe().ok())
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

fn entry_path(config: &Path) -> PathBuf {
    config.join("autostart").join("oink.desktop")
}

/// The `Exec=` line names an optionally quoted program followed by arguments.
fn exec_path(contents: &str) -> Option<PathBuf> {
    let line = contents.lines().find_map(|line| line.strip_prefix("Exec="))?.trim();
    let program = line
        .strip_prefix('"')
        .and_then(|rest| rest.split('"').next())
        .or_else(|| line.split_whitespace().next())?;
    (!program.is_empty()).then(|| PathBuf::from(program))
}

fn write_entry(path: &Path, program: &Path) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| "system_unavailable".to_string())?;
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let contents = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Oink\n\
         Comment=Share keyboard, mouse, clipboard and files between computers\n\
         Exec=\"{}\" {BACKGROUND_ARG}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        program.display()
    );
    // Write beside the entry and rename, so a reader never sees half a file.
    let temporary = dir.join(format!(".oink.desktop.{}.tmp", std::process::id()));
    fs::write(&temporary, contents).map_err(|error| error.to_string())?;
    fs::rename(&temporary, path).map_err(|error| error.to_string())
}

/// XDG autostart has no login marker environment; the entry carries `--background`
/// instead. Keep the shared environment marker working for manual `--autostart`.
pub(crate) fn launched_with_login_marker() -> bool {
    std::env::var_os(LOGIN_LAUNCH_ENV).is_some_and(|value| value == "1")
        || std::env::args().any(|arg| arg == BACKGROUND_ARG || arg == AUTOSTART_ARG)
}

/// KDE Plasma ships the autostart page as `kcm_autostart`; other desktops have
/// no standard page, so the switch inside Oink remains the entry point.
pub(crate) fn open_system_settings() -> Result<(), String> {
    std::process::Command::new("kcmshell6")
        .arg("kcm_autostart")
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary() -> tempfile::TempDir {
        tempfile::tempdir().expect("temporary directory")
    }

    #[test]
    fn a_missing_entry_is_disabled_and_writing_one_enables_it() {
        let root = temporary();
        let program = root.path().join("Oink.AppImage");
        assert_eq!(
            status_at(root.path(), Some(&program)).state,
            LaunchAtLoginState::Disabled
        );

        assert_eq!(
            set_enabled_at(root.path(), true, &program).unwrap().state,
            LaunchAtLoginState::Enabled
        );
        let entry = fs::read_to_string(entry_path(root.path())).unwrap();
        assert!(entry.contains(&format!("Exec=\"{}\" {BACKGROUND_ARG}", program.display())));
        assert_eq!(exec_path(&entry).as_deref(), Some(program.as_path()));

        assert_eq!(
            set_enabled_at(root.path(), false, &program).unwrap().state,
            LaunchAtLoginState::Disabled
        );
        assert!(!entry_path(root.path()).exists());
    }

    #[test]
    fn an_entry_for_another_installation_reports_a_different_location() {
        let root = temporary();
        let other = root.path().join("elsewhere");
        write_entry(&entry_path(root.path()), &other).unwrap();
        let program = root.path().join("Oink.AppImage");
        let status = status_at(root.path(), Some(&program));
        assert_eq!(status.state, LaunchAtLoginState::Disabled);
        assert_eq!(status.problem, Some(LaunchAtLoginProblem::DifferentInstallation));

        let updated = set_enabled_at(root.path(), true, &program).unwrap();
        assert_eq!(updated.state, LaunchAtLoginState::Enabled);
        assert_eq!(
            exec_path(&fs::read_to_string(entry_path(root.path())).unwrap()).as_deref(),
            Some(program.as_path())
        );
    }

    #[test]
    fn unquoted_and_quoted_exec_lines_both_yield_the_program() {
        assert_eq!(
            exec_path("[Desktop Entry]\nExec=/opt/Oink.AppImage --background\n"),
            Some(PathBuf::from("/opt/Oink.AppImage"))
        );
        assert_eq!(
            exec_path("Exec=\"/a b/Oink\" --background\n"),
            Some(PathBuf::from("/a b/Oink"))
        );
        assert_eq!(exec_path("Exec=\n"), None);
    }
}
