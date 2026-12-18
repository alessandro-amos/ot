//! What differs between Unix and Windows, in one place: the home directory and the config, cache
//! and state directories under it, canonical paths, paths as agents see them, and finding a
//! program in `PATH`.
//!
//! The directories are the same on every system: `$XDG_CONFIG_HOME` else `~/.config`,
//! `$XDG_CACHE_HOME` else `~/.cache`, `$XDG_STATE_HOME` else `~/.local/state`, where `~` is
//! `$HOME`, else (Windows) `%USERPROFILE%`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// `$HOME`, else `%USERPROFILE%` on Windows; `None` when neither is set.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let home = var("HOME");
    #[cfg(windows)]
    let home = home.or_else(|| var("USERPROFILE"));
    home.map(PathBuf::from)
}

/// `$<xdg>` when set, else `~/<fallback>`.
fn xdg(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(fallback)))
}

/// `$XDG_CONFIG_HOME`, else `~/.config`.
#[must_use]
pub fn config_dir() -> Option<PathBuf> {
    xdg("XDG_CONFIG_HOME", ".config")
}

/// `$XDG_CACHE_HOME`, else `~/.cache`.
#[must_use]
pub fn cache_dir() -> Option<PathBuf> {
    xdg("XDG_CACHE_HOME", ".cache")
}

/// `$XDG_STATE_HOME`, else `~/.local/state`.
#[must_use]
pub fn state_dir() -> Option<PathBuf> {
    xdg("XDG_STATE_HOME", ".local/state")
}

/// `~/x` (or `~\x` on Windows) → the home directory joined with `x`; anything else as given.
#[must_use]
pub fn expand_home(path: &str) -> PathBuf {
    let rest = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix("~\\").filter(|_| cfg!(windows)));
    match (rest, home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

/// [`std::fs::canonicalize`], without the `\\?\` prefix Windows adds when the path does not
/// need it, so canonical paths compare equal to the ones tools and language servers print.
///
/// # Errors
/// Same as [`std::fs::canonicalize`].
pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// A path as text with `/` between components on every system.
#[must_use]
pub fn slash(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

/// Whether `path` is absolute on any system this runs on: `/x`, `\x`, `C:...`, `\\server` or
/// `\\?\`. Tool arguments that must stay relative are checked with this, not with
/// [`Path::is_absolute`], which on Unix accepts `C:\x` as relative.
#[must_use]
pub fn looks_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with(['/', '\\']) || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
}

/// Whether file names differ only in case on this system's usual file system: Windows (NTFS).
pub const CASE_INSENSITIVE: bool = cfg!(windows);

/// `path` without the leading `root`, components compared ignoring ASCII case on Windows
/// (`c:\users\x` from a language server is under `C:\Users`).
#[must_use]
pub fn strip_root<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    strip_root_with(path, root, CASE_INSENSITIVE)
}

/// [`strip_root`] as a test.
#[must_use]
pub fn under_root(path: &Path, root: &Path) -> bool {
    strip_root(path, root).is_some()
}

fn strip_root_with<'a>(path: &'a Path, root: &Path, fold: bool) -> Option<&'a Path> {
    if !fold {
        return path.strip_prefix(root).ok();
    }
    let mut rest = path.components();
    for want in root.components() {
        let got = rest.next()?;
        let (a, b) = (
            got.as_os_str().to_string_lossy(),
            want.as_os_str().to_string_lossy(),
        );
        if !a.eq_ignore_ascii_case(&b) {
            return None;
        }
    }
    Some(rest.as_path())
}

/// Whether `name` is `.git`, in any case on Windows.
#[must_use]
pub fn is_git_dir(name: &OsStr) -> bool {
    same_name(name, ".git", CASE_INSENSITIVE)
}

fn same_name(name: &OsStr, want: &str, fold: bool) -> bool {
    if fold {
        name.to_string_lossy().eq_ignore_ascii_case(want)
    } else {
        name == want
    }
}

/// `name` found in `PATH` (with `PATHEXT` on Windows): the file that would run. A name with a
/// directory part is returned as given.
#[must_use]
pub fn find_program(name: impl AsRef<OsStr>) -> Option<PathBuf> {
    let name = Path::new(name.as_ref());
    if name.components().count() > 1 {
        return Some(name.to_path_buf());
    }
    #[cfg(windows)]
    {
        which::which(name).ok()
    }
    #[cfg(not(windows))]
    {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
    }
}

/// `program` as the OS should start it. On Windows, a bare name is looked up in `PATH` with
/// `PATHEXT`, so npm's `.cmd` shims (`typescript-language-server.cmd`) are found; `Command::new`
/// alone only tries `.exe`. A name that is not found, or anything with a directory part, is
/// returned unchanged so the spawn reports it. Elsewhere `program` is returned as is.
#[must_use]
pub fn program(program: impl AsRef<OsStr>) -> PathBuf {
    let program = Path::new(program.as_ref());
    if cfg!(windows)
        && let Some(found) = find_program(program)
    {
        return found;
    }
    program.to_path_buf()
}

/// `CREATE_NO_WINDOW` from the Win32 process creation flags: a console program started by a
/// server that has no console (a GUI client's) would otherwise open a window of its own.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// [`tokio::process::Command::new`] with [`program`], without a console window on Windows.
#[must_use]
pub fn command(name: impl AsRef<OsStr>) -> tokio::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = tokio::process::Command::new(program(name));
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// [`std::process::Command::new`] with [`program`], without a console window on Windows.
#[must_use]
pub fn std_command(name: impl AsRef<OsStr>) -> std::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = std::process::Command::new(program(name));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_in_any_syntax() {
        for p in [
            "/etc",
            "\\x",
            "C:\\x",
            "c:x",
            "\\\\?\\C:\\x",
            "\\\\srv\\share",
        ] {
            assert!(looks_absolute(p), "{p}");
        }
        for p in ["a/b", "a\\b", ".", "", "1:x"] {
            assert!(!looks_absolute(p), "{p}");
        }
    }

    #[test]
    fn unknown_programs_pass_through() {
        assert_eq!(
            program("ot-no-such-program"),
            Path::new("ot-no-such-program")
        );
        assert_eq!(program("dir/x"), Path::new("dir/x"));
    }

    #[cfg(windows)]
    #[test]
    fn finds_cmd_shims() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ot-shim-test.cmd"),
            "@echo off\r\necho %1\r\n",
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(dir.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let found = which::which_in("ot-shim-test", Some(path), ".").unwrap();
        assert!(
            found
                .to_string_lossy()
                .to_lowercase()
                .ends_with("ot-shim-test.cmd")
        );
        // Rust escapes .cmd arguments for cmd.exe (CVE-2024-24576) or refuses them.
        let out = std::process::Command::new(&found)
            .arg("a&echo injected")
            .output();
        if let Ok(out) = out {
            assert!(!String::from_utf8_lossy(&out.stdout).contains("\r\ninjected"));
        }
    }

    #[test]
    fn roots_compare_ignoring_case_when_asked() {
        let root = Path::new("/Users/Dev/Repo");
        let p = Path::new("/users/dev/REPO/src/a.rs");
        assert_eq!(strip_root_with(p, root, true), Some(Path::new("src/a.rs")));
        assert_eq!(strip_root_with(p, root, false), None);
        assert_eq!(
            strip_root_with(Path::new("/Users/Dev/Repo2/a"), root, true),
            None
        );
        assert_eq!(strip_root_with(Path::new("/Users"), root, true), None);
        assert!(same_name(".GIT".as_ref(), ".git", true));
        assert!(!same_name(".GIT".as_ref(), ".git", false));
        assert!(!same_name(".gitx".as_ref(), ".git", true));
        #[cfg(windows)]
        {
            let p = Path::new(r"c:\users\dev\repo\src\a.rs");
            assert_eq!(
                strip_root(p, Path::new(r"C:\Users\Dev\Repo")),
                Some(Path::new(r"src\a.rs"))
            );
            assert!(is_git_dir(".Git".as_ref()));
        }
    }

    #[test]
    fn finds_programs_in_path() {
        let found = find_program(if cfg!(windows) { "cmd" } else { "sh" }).unwrap();
        assert!(
            found.is_absolute() && found.is_file(),
            "{}",
            found.display()
        );
        assert_eq!(find_program("ot-no-such-program"), None);
    }

    #[test]
    fn slashes() {
        assert_eq!(slash(Path::new("a/b")), "a/b");
        #[cfg(windows)]
        assert_eq!(slash(Path::new("a\\b")), "a/b");
    }
}
