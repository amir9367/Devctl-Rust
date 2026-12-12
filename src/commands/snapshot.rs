//! `devctl snapshot` and `devctl restore` — portable machine profile.
//!
//! Cross-platform: captures packages from Homebrew, apt, pip and the Windows
//! managers scoop / Chocolatey / winget, plus VS Code extensions, shell aliases
//! (bash/zsh and PowerShell) and env-var *names* (never values).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::storage;
use crate::ui;
use crate::util;

#[derive(Serialize, Deserialize, Default)]
struct Profile {
    // Arrays first, then the `packages` table — TOML requires tables last.
    #[serde(default)]
    vscode_extensions: Vec<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    powershell_aliases: Vec<String>,
    #[serde(default)]
    env_keys: Vec<String>,
    #[serde(default)]
    packages: BTreeMap<String, Vec<String>>,
}

/// Resolve an executable via `util::which` so `.cmd`/`.bat` shims (such as
/// `code.cmd` and `scoop.cmd` on Windows) spawn reliably.
fn resolve_exe(program: &str) -> PathBuf {
    util::which(program).unwrap_or_else(|| PathBuf::from(program))
}

/// Run a command and return its stdout only if it exited successfully.
fn run_checked(cmd: &[&str]) -> Option<String> {
    let exe = resolve_exe(cmd[0]);
    let out = Command::new(exe).args(&cmd[1..]).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

/// Run a command and return its stdout, or `""` if missing or failed.
fn run(cmd: &[&str]) -> String {
    run_checked(cmd).unwrap_or_default()
}

fn lines(s: &str) -> Vec<String> {
    s.lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect()
}

// ── Package parsers (pure, unit-testable) ───────────────────────────────────

fn parse_scoop_output(raw: &str) -> Vec<String> {
    let raw = raw.trim().trim_start_matches('\u{feff}');
    if raw.is_empty() {
        return Vec::new();
    }
    // Newer scoop emits JSON from `export`; older emits plain lines.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        let apps = if value.is_object() {
            value
                .get("apps")
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        } else {
            value
        };
        if let Some(arr) = apps.as_array() {
            return arr
                .iter()
                .filter_map(|a| {
                    if let Some(name) = a.get("Name").and_then(|n| n.as_str()) {
                        Some(name.to_string())
                    } else {
                        a.as_str().map(|s| s.to_string())
                    }
                })
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    raw.lines()
        .filter_map(|l| l.split_whitespace().next().map(|s| s.to_string()))
        .collect()
}

fn parse_choco_output(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|l| l.contains('|'))
        .filter_map(|l| l.split('|').next().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_winget_json(raw: &str) -> Vec<String> {
    let text = raw.trim_start_matches('\u{feff}');
    let Ok(data) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    if let Some(sources) = data.get("Sources").and_then(|s| s.as_array()) {
        for source in sources {
            if let Some(pkgs) = source.get("Packages").and_then(|p| p.as_array()) {
                for pkg in pkgs {
                    if let Some(id) = pkg.get("PackageIdentifier").and_then(|i| i.as_str()) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    ids
}

fn parse_dpkg_selections(raw: &str) -> Vec<String> {
    raw.lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let name = parts.next()?;
            let status = parts.next()?;
            // Skip `deinstall` / `purge` entries for removed packages.
            (status == "install").then(|| name.to_string())
        })
        .collect()
}

fn parse_pip_freeze(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with('#')
                && !l.starts_with("-e ")
                && !l.contains(" @ file://")
        })
        .map(|l| l.to_string())
        .collect()
}

// ── Package capture (per manager) ───────────────────────────────────────────

fn capture_scoop() -> Vec<String> {
    parse_scoop_output(&run(&["scoop", "export"]))
}

fn capture_choco() -> Vec<String> {
    // Chocolatey v1 requires `--local-only` (without it, v1 queries the remote
    // community feed); Chocolatey v2 removed `--local-only` because `list` is
    // local-only by default. Try v1 first, then fall back to v2 on error.
    let raw = run_checked(&["choco", "list", "--local-only", "--limit-output"])
        .or_else(|| run_checked(&["choco", "list", "--limit-output"]))
        .unwrap_or_default();
    parse_choco_output(&raw)
}

fn capture_winget() -> Vec<String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "devctl-winget-export-{}-{nanos}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    let tmp_str = tmp.to_string_lossy().to_string();
    let _ = run_checked(&[
        "winget",
        "export",
        "-o",
        &tmp_str,
        "--accept-source-agreements",
    ]);
    if !tmp.exists() {
        return Vec::new();
    }
    let text = std::fs::read_to_string(&tmp).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    parse_winget_json(&text)
}

fn capture_packages() -> BTreeMap<String, Vec<String>> {
    let has_brew = util::which("brew").is_some();
    let has_apt = util::which("apt").is_some();
    let has_scoop = util::which("scoop").is_some();
    let has_choco = util::which("choco").is_some();
    let has_winget = util::which("winget").is_some();
    let pip_cmd = if util::which("pip").is_some() {
        Some("pip")
    } else if util::which("pip3").is_some() {
        Some("pip3")
    } else {
        None
    };

    // Run independent package-manager probes in parallel so slow tools
    // (winget, pip, brew) don't add up sequentially.
    std::thread::scope(|s| {
        let brew = has_brew.then(|| s.spawn(|| lines(&run(&["brew", "leaves"]))));
        let apt =
            has_apt.then(|| s.spawn(|| parse_dpkg_selections(&run(&["dpkg", "--get-selections"]))));
        let scoop = has_scoop.then(|| s.spawn(capture_scoop));
        let choco = has_choco.then(|| s.spawn(capture_choco));
        let winget = has_winget.then(|| s.spawn(capture_winget));
        let pip = pip_cmd.map(|bin| s.spawn(move || parse_pip_freeze(&run(&[bin, "freeze"]))));

        let mut pkgs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, handle) in [
            ("brew", brew),
            ("apt", apt),
            ("scoop", scoop),
            ("choco", choco),
            ("winget", winget),
            ("pip", pip),
        ] {
            if let Some(h) = handle {
                if let Ok(items) = h.join() {
                    if !items.is_empty() {
                        pkgs.insert(name.into(), items);
                    }
                }
            }
        }
        pkgs
    })
}

fn capture_vscode() -> Vec<String> {
    if util::which("code").is_none() {
        return Vec::new();
    }
    lines(&run(&["code", "--list-extensions"]))
}

fn capture_aliases() -> Vec<String> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.is_empty() {
        return Vec::new();
    }
    let base = Path::new(&shell)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let rc = match base.as_str() {
        "zsh" => "~/.zshrc",
        "bash" => "~/.bashrc",
        _ => return Vec::new(),
    };
    let expanded = util::resolve_path(Path::new(rc));
    if !expanded.exists() {
        return Vec::new();
    }
    let rc_str = expanded.to_string_lossy().to_string();
    // Pass the rc path as `$1` to avoid shell injection or space splitting, and
    // avoid `-i` which can hang or emit job-control noise when non-interactive.
    run(&[
        &shell,
        "-c",
        "source \"$1\" 2>/dev/null; alias",
        "_",
        &rc_str,
    ])
    .lines()
    .filter(|l| l.starts_with("alias ") || l.contains('='))
    .map(|l| l.to_string())
    .collect()
}

fn capture_powershell_aliases() -> Vec<String> {
    let shell = if util::which("pwsh").is_some() {
        "pwsh"
    } else if util::which("powershell").is_some() {
        "powershell"
    } else {
        return Vec::new();
    };
    let script = "Get-Alias | ForEach-Object { \"$($_.Name)=$($_.Definition)\" }";
    run(&[shell, "-NoLogo", "-NonInteractive", "-Command", script])
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| l.contains('='))
        .collect()
}

fn capture_env_keys() -> Vec<String> {
    let mut keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
    keys.sort();
    keys
}

pub fn snapshot() -> Result<i32> {
    storage::ensure_dirs()?;
    eprintln!("{}", ui::dim("Capturing machine profile…"));

    let profile = std::thread::scope(|s| {
        let vscode = s.spawn(capture_vscode);
        let aliases = s.spawn(capture_aliases);
        let ps_aliases = s.spawn(capture_powershell_aliases);
        let packages = s.spawn(capture_packages);
        let env_keys = capture_env_keys();

        Profile {
            vscode_extensions: vscode.join().unwrap_or_default(),
            aliases: aliases.join().unwrap_or_default(),
            powershell_aliases: ps_aliases.join().unwrap_or_default(),
            env_keys,
            packages: packages.join().unwrap_or_default(),
        }
    });

    let text = toml::to_string(&profile)?;
    util::atomic_write(&storage::profile_file(), text.as_bytes())?;
    println!(
        "{} Wrote profile → {}",
        ui::green("✓"),
        storage::profile_file().display()
    );
    Ok(0)
}

/// Turn a captured profile into an ordered list of (label, command) steps,
/// skipping managers/tools that aren't present on the current machine.
fn build_plan(profile: &Profile) -> Vec<(String, Vec<String>)> {
    let mut plan: Vec<(String, Vec<String>)> = Vec::new();
    let p = &profile.packages;

    let has = |name: &str| util::which(name).is_some();
    let get = |name: &str| p.get(name).filter(|v| !v.is_empty());

    if let Some(items) = get("brew") {
        if has("brew") {
            let mut cmd = vec!["brew".into(), "install".into()];
            cmd.extend(items.iter().cloned());
            plan.push(("brew".into(), cmd));
        }
    }
    if let Some(items) = get("apt") {
        if has("apt") {
            let mut cmd = vec!["sudo".into(), "apt".into(), "install".into(), "-y".into()];
            cmd.extend(items.iter().cloned());
            plan.push(("apt".into(), cmd));
        }
    }
    if let Some(items) = get("scoop") {
        if has("scoop") {
            let mut cmd = vec!["scoop".into(), "install".into()];
            cmd.extend(items.iter().cloned());
            plan.push(("scoop".into(), cmd));
        }
    }
    if let Some(items) = get("choco") {
        if has("choco") {
            let mut cmd = vec!["choco".into(), "install".into(), "-y".into()];
            cmd.extend(items.iter().cloned());
            plan.push(("choco".into(), cmd));
        }
    }
    if let Some(items) = get("winget") {
        if has("winget") {
            for pid in items {
                plan.push((
                    format!("winget:{pid}"),
                    vec![
                        "winget".into(),
                        "install".into(),
                        "--id".into(),
                        pid.clone(),
                        "-e".into(),
                        "--accept-package-agreements".into(),
                        "--accept-source-agreements".into(),
                    ],
                ));
            }
        }
    }
    if let Some(items) = get("pip") {
        let pip_bin = if has("pip") {
            Some("pip")
        } else if has("pip3") {
            Some("pip3")
        } else {
            None
        };
        if let Some(bin) = pip_bin {
            let mut cmd = vec![bin.into(), "install".into()];
            cmd.extend(items.iter().cloned());
            plan.push(("pip".into(), cmd));
        }
    }
    if !profile.vscode_extensions.is_empty() && has("code") {
        for ext in &profile.vscode_extensions {
            plan.push((
                format!("vscode:{ext}"),
                vec!["code".into(), "--install-extension".into(), ext.clone()],
            ));
        }
    }
    plan
}

pub fn restore(yes: bool) -> Result<i32> {
    let path = storage::profile_file();
    if !path.exists() {
        println!(
            "{} Run snapshot first.",
            ui::red(&format!("No profile at {}.", path.display()))
        );
        return Ok(1);
    }
    let text = std::fs::read_to_string(&path)?;
    let profile: Profile = toml::from_str(&text).map_err(|e| anyhow!("bad profile: {e}"))?;

    let plan = build_plan(&profile);
    if plan.is_empty() {
        println!("{}", ui::yellow("Nothing to install on this machine."));
        return Ok(0);
    }

    println!("{} {} step(s)", ui::bold("Plan:"), plan.len());
    if !yes && !util::confirm("Proceed?", true) {
        return Ok(0);
    }

    let mut failed: Vec<&str> = Vec::new();
    for (label, cmd) in &plan {
        println!("{}", ui::cyan(&format!("→ {label}")));
        let exe = resolve_exe(&cmd[0]);
        match Command::new(exe).args(&cmd[1..]).status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                println!(
                    "{}",
                    ui::red(&format!(
                        "✗ {label} failed (exit {})",
                        status.code().unwrap_or(1)
                    ))
                );
                failed.push(label);
            }
            Err(e) => {
                println!("{}", ui::red(&format!("✗ {label} could not start: {e}")));
                failed.push(label);
            }
        }
    }

    if !profile.env_keys.is_empty() {
        let shown: Vec<&str> = profile
            .env_keys
            .iter()
            .take(10)
            .map(|s| s.as_str())
            .collect();
        let ellipsis = if profile.env_keys.len() > 10 {
            " …"
        } else {
            ""
        };
        println!(
            "\n{} {}{}",
            ui::dim("Env keys captured (values not stored):"),
            shown.join(", "),
            ellipsis
        );
    }

    if !failed.is_empty() {
        println!(
            "{}",
            ui::red(&format!(
                "✗ Restore finished with {} failed step(s): {}",
                failed.len(),
                failed.join(", ")
            ))
        );
        return Ok(1);
    }

    println!("{}", ui::green("✓ Restore complete."));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dpkg_skips_deinstalled_packages() {
        let raw = "git\t\t\tinstall\noldpkg\t\t\tdeinstall\nvim\t\t\tinstall\n";
        assert_eq!(parse_dpkg_selections(raw), vec!["git", "vim"]);
    }

    #[test]
    fn parse_winget_handles_utf8_bom() {
        let raw = "\u{feff}{\"Sources\":[{\"Packages\":[{\"PackageIdentifier\":\"Git.Git\"}]}]}";
        assert_eq!(parse_winget_json(raw), vec!["Git.Git"]);
    }

    #[test]
    fn parse_scoop_handles_json_and_lines() {
        let json = r#"{"apps":[{"Name":"ripgrep"},{"Name":"fd"}]}"#;
        assert_eq!(parse_scoop_output(json), vec!["ripgrep", "fd"]);
        assert_eq!(
            parse_scoop_output("git 2.45\ncurl 8.0\n"),
            vec!["git", "curl"]
        );
    }

    #[test]
    fn parse_choco_extracts_names() {
        let raw = "git|2.45.0\nripgrep|14.1.0\n2 packages installed.\n";
        assert_eq!(parse_choco_output(raw), vec!["git", "ripgrep"]);
    }

    #[test]
    fn parse_pip_skips_editable_comments_and_local_files() {
        let raw =
            "# header\nrequests==2.32.0\n-e /local/pkg\nfoo @ file:///tmp/foo.whl\nclick==8.1.7\n";
        assert_eq!(
            parse_pip_freeze(raw),
            vec!["requests==2.32.0", "click==8.1.7"]
        );
    }
}
