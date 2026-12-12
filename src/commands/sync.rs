//! `devctl sync` — track dotfiles in a private Git repo.
//!
//! Tracked files are copied into `~/.devctl/dotfiles/`, which is a real Git
//! repo; push/pull operate on that repo. Git is invoked as a subprocess (the
//! Rust analogue of GitPython) so it inherits the user's git/SSH configuration.

use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Command;

use anyhow::{anyhow, Result};

use crate::config;
use crate::storage;
use crate::ui;
use crate::util;

// ── git helpers ─────────────────────────────────────────────────────────────

/// Run `git` in `dir`, returning Ok(stdout) on success or an error carrying
/// git's stderr on failure.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| anyhow!("failed to run git (is it installed?): {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(anyhow!("{detail}"))
    }
}

/// True if local `HEAD` exists and has commits not yet on `origin/main`.
fn has_unpushed_commits(dir: &Path) -> bool {
    if git(dir, &["rev-parse", "--verify", "HEAD"]).is_err() {
        return false;
    }
    match git(dir, &["rev-list", "--count", "origin/main..HEAD"]) {
        Ok(count) => count.trim().parse::<u64>().unwrap_or(1) > 0,
        // `origin/main` does not exist yet (e.g. initial push failed before).
        Err(_) => true,
    }
}

/// Map an absolute source path into the dotfiles mirror, preserving layout.
/// Paths under `$HOME` keep their relative layout; anything else is stored
/// under an `abs/` prefix (including Windows drive letters to avoid collisions).
fn mirror_path(src: &Path) -> PathBuf {
    let resolved = util::resolve_path(src);
    if let Some(home) = dirs::home_dir() {
        let resolved_home = util::resolve_path(&home);
        if let Ok(rel) = resolved.strip_prefix(&resolved_home) {
            return storage::dotfiles_dir().join(rel);
        }
    }
    let mut tail = PathBuf::new();
    for comp in resolved.components() {
        match comp {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    tail.push(char::from(drive).to_ascii_uppercase().to_string());
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    tail.push("unc");
                    tail.push(server);
                    tail.push(share);
                }
                _ => {}
            },
            Component::Normal(part) => tail.push(part),
            _ => {}
        }
    }
    storage::dotfiles_dir().join("abs").join(tail)
}

// ── commands ────────────────────────────────────────────────────────────────

pub fn init(repo_url: String) -> Result<i32> {
    storage::ensure_dirs()?;
    let dir = storage::dotfiles_dir();
    if dir.join(".git").exists() {
        // Keep the git `origin` remote consistent with the updated URL.
        if git(&dir, &["remote", "set-url", "origin", &repo_url]).is_err() {
            git(&dir, &["remote", "add", "origin", &repo_url])?;
        }
        println!(
            "{}",
            ui::yellow("Dotfiles repo already initialised; updated origin remote.")
        );
    } else {
        std::fs::create_dir_all(&dir)?;
        git(&dir, &["init"])?;
        git(&dir, &["remote", "add", "origin", &repo_url])?;
    }
    let mut cfg = config::load()?;
    cfg.sync.repo = repo_url.clone();
    config::save(&cfg)?;
    println!(
        "{} Tracking dotfiles in {} → {}",
        ui::green("✓"),
        dir.display(),
        repo_url
    );
    Ok(0)
}

pub fn add(paths: Vec<PathBuf>) -> Result<i32> {
    let mut cfg = config::load()?;
    let mut tracked: std::collections::BTreeSet<String> =
        cfg.sync.tracked.iter().cloned().collect();
    let mirror_root = util::resolve_path(&storage::dotfiles_dir());

    for p in &paths {
        let resolved = util::resolve_path(p);
        if resolved.starts_with(&mirror_root) || mirror_root.starts_with(&resolved) {
            println!(
                "{}",
                ui::red(&format!(
                    "Cannot track {} (overlaps with dotfiles mirror {}).",
                    resolved.display(),
                    mirror_root.display()
                ))
            );
            return Ok(1);
        }
        let absolute = resolved.to_string_lossy().to_string();
        println!("{} {}", ui::green("+"), absolute);
        tracked.insert(absolute);
    }
    cfg.sync.tracked = tracked.into_iter().collect(); // BTreeSet → sorted, deduped
    config::save(&cfg)?;
    Ok(0)
}

pub fn push(message: String) -> Result<i32> {
    let dir = storage::dotfiles_dir();
    if !dir.join(".git").exists() {
        println!(
            "{} Run {} first.",
            ui::red("Dotfiles repo is not initialised."),
            ui::bold("devctl sync init <repo-url>")
        );
        return Ok(1);
    }

    materialise(true)?;

    git(&dir, &["add", "-A"])?;
    let dirty = !git(&dir, &["status", "--porcelain"])?.trim().is_empty();
    if dirty {
        git(&dir, &["commit", "-m", &message])?;
    } else if !has_unpushed_commits(&dir) {
        println!("{}", ui::dim("Nothing to commit."));
        return Ok(0);
    }

    match git(&dir, &["push", "origin", "HEAD:main"]) {
        Ok(_) => {
            println!("{}", ui::green("✓ Pushed"));
            Ok(0)
        }
        Err(e) => {
            println!("{} {e}", ui::red("Push failed:"));
            Ok(1)
        }
    }
}

pub fn pull() -> Result<i32> {
    let dir = storage::dotfiles_dir();
    if !dir.join(".git").exists() {
        println!(
            "{} Run {} first.",
            ui::red("Dotfiles repo is not initialised."),
            ui::bold("devctl sync init <repo-url>")
        );
        return Ok(1);
    }

    if let Err(e) = git(&dir, &["pull", "origin", "main"]) {
        println!("{} {e}", ui::red("Pull failed:"));
        return Ok(1);
    }
    let cfg = config::load()?;
    for src in &cfg.sync.tracked {
        let src_path = PathBuf::from(src);
        let mirror = mirror_path(&src_path);
        if !mirror.exists() {
            continue;
        }
        if src_path.exists() && same(&src_path, &mirror) {
            continue;
        }
        if src_path.exists()
            && !util::confirm(&format!("Overwrite local {}?", src_path.display()), false)
        {
            continue;
        }
        if let Some(parent) = src_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        copy(&mirror, &src_path)?;
        println!("{} {}", ui::green("↓"), src_path.display());
    }
    Ok(0)
}

pub fn status() -> Result<i32> {
    use comfy_table::{presets::UTF8_FULL, Cell, Table};

    let cfg = config::load()?;
    let mut table = Table::new();
    table.load_preset(UTF8_FULL);
    table.set_header(vec!["Path", "State"]);
    for src in &cfg.sync.tracked {
        let src_path = PathBuf::from(src);
        let mirror = mirror_path(&src_path);
        let state = if !src_path.exists() {
            "missing locally"
        } else if !mirror.exists() {
            "not mirrored (run push)"
        } else if same(&src_path, &mirror) {
            "in sync"
        } else {
            "changed"
        };
        table.add_row(vec![Cell::new(src), Cell::new(state)]);
    }
    println!("Dotfile sync status");
    println!("{table}");
    Ok(0)
}

// ── helpers ─────────────────────────────────────────────────────────────────

/// Copy each tracked source into the dotfiles mirror.
fn materialise(verbose: bool) -> Result<()> {
    let cfg = config::load()?;
    for src in &cfg.sync.tracked {
        let src_path = PathBuf::from(src);
        if !src_path.exists() {
            if verbose {
                println!("{}", ui::dim(&format!("skip (missing): {src}")));
            }
            continue;
        }
        let dest = mirror_path(&src_path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        copy(&src_path, &dest)?;
        if verbose {
            println!("{} {src}", ui::green("↑"));
        }
    }
    Ok(())
}

fn copy(src: &Path, dst: &Path) -> Result<()> {
    if src.is_dir() {
        if dst.is_dir() {
            std::fs::remove_dir_all(dst)?;
        } else if dst.exists() {
            std::fs::remove_file(dst)?;
        }
        copy_dir_all(src, dst)?;
    } else {
        if dst.is_dir() {
            std::fs::remove_dir_all(dst)?;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let Ok(meta) = std::fs::metadata(&from) else {
            // Skip broken symlinks rather than aborting the whole sync.
            continue;
        };
        if meta.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if meta.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// True if `a` and `b` have identical content (recursively for directories).
fn same(a: &Path, b: &Path) -> bool {
    let (a_dir, b_dir) = (a.is_dir(), b.is_dir());
    if a_dir != b_dir {
        return false;
    }
    if a_dir {
        dirs_equal(a, b)
    } else {
        match (std::fs::read(a), std::fs::read(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        }
    }
}

fn dirs_equal(a: &Path, b: &Path) -> bool {
    let mut a_names = entry_names(a);
    let mut b_names = entry_names(b);
    a_names.sort();
    b_names.sort();
    if a_names != b_names {
        return false;
    }
    for name in a_names {
        if !same(&a.join(&name), &b.join(&name)) {
            return false;
        }
    }
    true
}

fn entry_names(dir: &Path) -> Vec<std::ffi::OsString> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name())
                .filter(|n| n != ".git")
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn mirror_path_separates_windows_drives() {
        let c = mirror_path(Path::new(r"C:\devctl-nonexistent-a\rc"));
        let d = mirror_path(Path::new(r"D:\devctl-nonexistent-a\rc"));
        assert_ne!(c, d);
    }

    #[test]
    fn copy_handles_file_and_dir_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src_dir");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("a.txt"), "hello").unwrap();
        std::fs::write(&dst, "was a file").unwrap();

        copy(&src_dir, &dst).unwrap();
        assert!(dst.is_dir());
        assert!(same(&src_dir, &dst));

        let src_file = dir.path().join("src_file");
        std::fs::write(&src_file, "now a file").unwrap();
        copy(&src_file, &dst).unwrap();
        assert!(dst.is_file());
        assert!(same(&src_file, &dst));
    }
}
