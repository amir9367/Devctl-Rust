//! Small cross-cutting helpers: PATH lookup, path resolution, atomic writes,
//! name validation, and interactive confirmation.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Result};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Return true if `path` is a regular executable file on the current platform.
fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locate an executable on `PATH`, mirroring `shutil.which`. On Windows we also
/// try `PATHEXT` (or standard executable extensions) so `which("git")` finds
/// `git.exe` and `which("code")` finds `code.cmd`.
pub fn which(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }

    // Direct path containing a separator: check as-is without walking PATH.
    let direct = Path::new(name);
    if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
        return is_executable(direct).then(|| direct.to_path_buf());
    }

    let exts: Vec<String> = if cfg!(windows) {
        let mut list = vec![String::new()];
        if let Ok(pathext) = env::var("PATHEXT") {
            for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let lower = ext.to_ascii_lowercase();
                if !list.contains(&lower) {
                    list.push(lower);
                }
            }
        } else {
            for ext in [".exe", ".cmd", ".bat", ".com"] {
                list.push(ext.to_string());
            }
        }
        list
    } else {
        vec![String::new()]
    };

    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        for ext in &exts {
            let candidate = if ext.is_empty() {
                dir.join(name)
            } else {
                dir.join(format!("{name}{ext}"))
            };
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Expand a leading `~` to the user's home directory.
fn expanduser(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if s == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    p.to_path_buf()
}

#[cfg(windows)]
fn strip_unc(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p
}

#[cfg(not(windows))]
fn strip_unc(p: PathBuf) -> PathBuf {
    p
}

/// Lexically collapse `.` and `..` components without touching the filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir | Component::Prefix(_) | Component::ParentDir)
                ) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Expand `~`, then make absolute and canonical — the Rust analogue of
/// `Path(path).expanduser().resolve()`. If the path doesn't exist yet (so
/// `canonicalize` would fail), canonicalize its longest existing ancestor and
/// normalize the remaining tail lexically.
pub fn resolve_path(p: &Path) -> PathBuf {
    let expanded = expanduser(p);
    if let Ok(c) = fs::canonicalize(&expanded) {
        return strip_unc(c);
    }

    let abs = if expanded.is_absolute() {
        expanded
    } else {
        env::current_dir()
            .map(|d| d.join(&expanded))
            .unwrap_or(expanded)
    };
    let normalized = normalize_lexical(&abs);

    // Canonicalize the deepest existing ancestor so symlinks (e.g. /var -> /private/var)
    // are resolved consistently even for not-yet-created paths.
    let mut tail = Vec::new();
    let mut cur = normalized.as_path();
    while !cur.exists() {
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return normalized,
        }
    }
    match fs::canonicalize(cur) {
        Ok(base) => {
            let mut result = strip_unc(base);
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            result
        }
        Err(_) => normalized,
    }
}

/// Atomically write `data` to `path` via a same-directory temp file + rename.
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_impl(path, data, false)
}

/// Atomically write sensitive `data` to `path` (mode `0o600` on Unix).
pub fn atomic_write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_impl(path, data, true)
}

fn atomic_write_impl(path: &Path, data: &[u8], private: bool) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| std::borrow::Cow::Borrowed("file"));
    let tmp = parent.join(format!(".{file_name}.tmp-{pid}-{seq}"));

    let write_result = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;

        let mut file = opts.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Validate a project/vault identifier so it cannot be empty or escape a
/// directory via path traversal or illegal filename characters.
pub fn validate_name(name: &str, kind: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        bail!(
            "Invalid {kind} name '{name}': must be non-empty without leading/trailing whitespace."
        );
    }
    if name == "." || name == ".." {
        bail!("Invalid {kind} name '{name}': cannot be '.' or '..'.");
    }
    if name.chars().any(|c| {
        matches!(
            c,
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
        )
    }) {
        bail!("Invalid {kind} name '{name}': contains disallowed path characters.");
    }
    Ok(())
}

/// Yes/no prompt; returns `default` when stdin isn't a terminal.
pub fn confirm(prompt: &str, default: bool) -> bool {
    if !io::stdin().is_terminal() {
        return default;
    }
    print!("{prompt} [{}] ", if default { "Y/n" } else { "y/N" });
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return default;
    }
    match line.trim().to_lowercase().as_str() {
        "" => default,
        "y" | "yes" => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_lexical_collapses_dots() {
        let p = Path::new("/a/b/../c/./d");
        assert_eq!(normalize_lexical(p), PathBuf::from("/a/c/d"));
    }

    #[test]
    fn validate_name_accepts_valid_and_rejects_traversal() {
        assert!(validate_name("my-app_1.0", "project").is_ok());
        assert!(validate_name("", "project").is_err());
        assert!(validate_name("  ", "project").is_err());
        assert!(validate_name("..", "project").is_err());
        assert!(validate_name("../evil", "project").is_err());
        assert!(validate_name(r"a\b", "project").is_err());
        assert!(validate_name("a:b", "project").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn strip_unc_handles_drive_and_network_shares() {
        assert_eq!(
            strip_unc(PathBuf::from(r"\\?\C:\Users\dev")),
            PathBuf::from(r"C:\Users\dev")
        );
        assert_eq!(
            strip_unc(PathBuf::from(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );
    }

    #[test]
    fn atomic_write_creates_and_replaces_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        atomic_write(&path, b"first").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        atomic_write(&path, b"second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        // No temp files left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
