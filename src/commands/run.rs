//! `devctl run` — per-project task runner.
//!
//! Tasks live in a `devctl.toml` at the project root:
//!
//! ```toml
//! [tasks]
//! test = "pytest -q"
//! dev  = "uvicorn app:main --reload"
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use comfy_table::{presets::UTF8_FULL, Cell, Table};

use crate::db;
use crate::ui;

const STARTER_TOML: &str = "\
# devctl tasks - run with `devctl run <project> <task>`
[tasks]
test = \"echo replace me with your test command\"
";

fn load_tasks(toml_path: &Path) -> Result<Option<toml::map::Map<String, toml::Value>>> {
    let text = std::fs::read_to_string(toml_path)
        .with_context(|| format!("failed to read {}", toml_path.display()))?;
    let value: toml::Value = toml::from_str(&text)
        .with_context(|| format!("failed to parse {}", toml_path.display()))?;
    Ok(value.get("tasks").and_then(|t| t.as_table()).cloned())
}

pub fn run(
    project: Option<String>,
    task: Option<String>,
    mut extra: Vec<String>,
    init: bool,
) -> Result<i32> {
    let project = project.filter(|s| !s.is_empty());
    let mut task = task.filter(|s| !s.is_empty());

    // ── Resolve the project directory ──────────────────────────────────────
    let mut registered_name: Option<String> = None;
    let (proj_name, proj_dir) = match &project {
        Some(name) => match db::get_project(name)? {
            Some(record) => {
                registered_name = Some(record.name.clone());
                (record.name, PathBuf::from(record.path))
            }
            None => {
                // Allow `devctl run <task> [extra...]` from inside a directory
                // that has a `devctl.toml` defining `<task>`.
                let cwd = std::env::current_dir()?;
                let cwd_toml = cwd.join("devctl.toml");
                let is_cwd_task = !init
                    && cwd_toml.exists()
                    && load_tasks(&cwd_toml)
                        .ok()
                        .flatten()
                        .is_some_and(|t| t.contains_key(name));
                if is_cwd_task {
                    if let Some(prev_task) = task.take() {
                        extra.insert(0, prev_task);
                    }
                    task = Some(name.clone());
                    let dir_name = cwd
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    (dir_name, cwd)
                } else {
                    println!(
                        "{} Run {} to see projects.",
                        ui::red(&format!("No registered project named '{name}'.")),
                        ui::bold("devctl env ls")
                    );
                    return Ok(1);
                }
            }
        },
        None => {
            let cwd = std::env::current_dir()?;
            let name = cwd
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            (name, cwd)
        }
    };

    let toml_path = proj_dir.join("devctl.toml");

    // ── --init: scaffold and stop ──────────────────────────────────────────
    if init {
        if toml_path.exists() {
            println!(
                "{}",
                ui::yellow(&format!("{} already exists.", toml_path.display()))
            );
            return Ok(1);
        }
        std::fs::create_dir_all(&proj_dir)?;
        std::fs::write(&toml_path, STARTER_TOML)?;
        println!(
            "{} Wrote starter {}",
            ui::green("✓"),
            ui::bold(&toml_path.display().to_string())
        );
        return Ok(0);
    }

    if !proj_dir.exists() {
        println!(
            "{}",
            ui::red(&format!(
                "Project directory {} does not exist (stale registry entry).",
                proj_dir.display()
            ))
        );
        return Ok(1);
    }

    // ── Load tasks ──────────────────────────────────────────────────────────
    if !toml_path.exists() {
        let hint = match &registered_name {
            Some(p) => format!("devctl run {p} --init"),
            None => "devctl run --init".to_string(),
        };
        println!(
            "{} Create one with {}.",
            ui::red(&format!("No devctl.toml in {}.", proj_dir.display())),
            ui::bold(&hint)
        );
        return Ok(1);
    }

    let tasks = match load_tasks(&toml_path)? {
        Some(t) if !t.is_empty() => t,
        _ => {
            println!(
                "{}",
                ui::yellow(&format!("No [tasks] defined in {}.", toml_path.display()))
            );
            return Ok(1);
        }
    };

    // ── No task → list ──────────────────────────────────────────────────────
    let Some(task) = task else {
        let mut table = Table::new();
        table.load_preset(UTF8_FULL);
        table.set_header(vec!["Task", "Command"]);
        for (name, cmd) in &tasks {
            table.add_row(vec![Cell::new(name), Cell::new(value_to_string(cmd))]);
        }
        println!("Tasks for {proj_name}");
        println!("{table}");
        return Ok(0);
    };

    // ── Run the task ────────────────────────────────────────────────────────
    let Some(cmd_value) = tasks.get(&task) else {
        let available: Vec<&str> = tasks.keys().map(|s| s.as_str()).collect();
        println!(
            "{} Available: {}",
            ui::red(&format!("No task '{task}' in {}.", toml_path.display())),
            available.join(", ")
        );
        return Ok(1);
    };

    if let Some(name) = &registered_name {
        let _ = db::touch(name);
    }

    let mut command = value_to_string(cmd_value);
    for arg in &extra {
        command.push(' ');
        command.push_str(&quote_arg(arg));
    }

    println!("{}", ui::dim(&format!("> {command}")));
    let status = if cfg!(windows) {
        Command::new("cmd")
            .arg("/C")
            .arg(&command)
            .current_dir(&proj_dir)
            .status()?
    } else {
        Command::new("sh")
            .arg("-c")
            .arg(&command)
            .current_dir(&proj_dir)
            .status()?
    };
    Ok(status.code().unwrap_or(1))
}

/// Shell-quote an extra argument so spaces/metacharacters survive shell
/// invocation intact.
fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return if cfg!(windows) {
            "\"\"".to_string()
        } else {
            "''".to_string()
        };
    }
    let is_safe = arg.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '@' | ',' | '+')
    });
    if is_safe {
        return arg.to_string();
    }
    if cfg!(windows) {
        let escaped = arg.replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        let escaped = arg.replace('\'', "'\\''");
        format!("'{escaped}'")
    }
}

/// Render a TOML scalar the way Python's `str(cmd)` would for display/exec.
fn value_to_string(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_arg_leaves_simple_flags_bare_and_quotes_spaces() {
        assert_eq!(quote_arg("--verbose"), "--verbose");
        assert_eq!(quote_arg("foo=bar"), "foo=bar");
        let quoted = quote_arg("hello world");
        assert!(quoted.contains("hello world"));
        assert_ne!(quoted, "hello world");
    }
}
