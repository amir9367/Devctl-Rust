//! `devctl jump` — fuzzy-pick a registered project and print its path.

use std::io::IsTerminal;

use anyhow::Result;
use inquire::Select;

use crate::db::{self, Project};
use crate::ui;

/// Return true if every character of `needle` appears in `haystack` in order.
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay = haystack.chars();
    for nc in needle.chars() {
        if !hay.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

/// Filter frecency-sorted projects against `query`:
/// 1. Exact case-insensitive name match wins immediately.
/// 2. Otherwise substring match.
/// 3. Otherwise fuzzy subsequence match (preserving frecency order).
fn filter_projects(projects: Vec<Project>, query: &str) -> Vec<Project> {
    let q_lower = query.to_lowercase();

    let exact: Vec<Project> = projects
        .iter()
        .filter(|p| p.name.to_lowercase() == q_lower)
        .cloned()
        .collect();
    if !exact.is_empty() {
        return exact;
    }

    let substr: Vec<Project> = projects
        .iter()
        .filter(|p| p.name.to_lowercase().contains(&q_lower))
        .cloned()
        .collect();
    if !substr.is_empty() {
        return substr;
    }

    projects
        .into_iter()
        .filter(|p| is_subsequence(&q_lower, &p.name.to_lowercase()))
        .collect()
}

pub fn jump(query: Option<String>, print_path: bool) -> Result<i32> {
    let mut projects = db::list_projects()?;
    if projects.is_empty() {
        println!(
            "{} Try `devctl env add <path>`.",
            ui::yellow("No projects registered.")
        );
        return Ok(1);
    }

    if let Some(q) = query.as_deref().filter(|s| !s.is_empty()) {
        projects = filter_projects(projects, q);
        if projects.is_empty() {
            println!("{}", ui::red(&format!("No project matches '{q}'.")));
            return Ok(1);
        }
    }

    let chosen = if projects.len() == 1 {
        projects.into_iter().next().unwrap()
    } else {
        match pick(&projects)? {
            Some(p) => p,
            None => return Ok(1),
        }
    };

    db::touch(&chosen.name)?;

    if print_path {
        // Plain stdout so a shell function can do: cd "$(devctl jump --print)"
        println!("{}", chosen.path);
    } else {
        println!("{} {}", ui::green("→"), chosen.path);
    }
    Ok(0)
}

/// Interactive picker (replaces the Python `questionary` menu).
fn pick(projects: &[Project]) -> Result<Option<Project>> {
    if !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    let labels: Vec<String> = projects
        .iter()
        .map(|p| format!("{} — {}", p.name, p.path))
        .collect();
    match Select::new("Jump to:", labels).raw_prompt() {
        Ok(choice) => Ok(Some(projects[choice.index].clone())),
        // Cancelled (Esc/Ctrl-C) or no TTY — treat as "no selection".
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(name: &str) -> Project {
        Project {
            name: name.into(),
            path: format!("/tmp/{name}"),
            lang: None,
            last_used: 0.0,
            seq: 1,
            use_count: 1,
        }
    }

    #[test]
    fn exact_match_beats_prefix_siblings() {
        let projects = vec![mk("app-backend"), mk("app"), mk("app-frontend")];
        let matched = filter_projects(projects, "app");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "app");
    }

    #[test]
    fn fuzzy_subsequence_fallback() {
        let projects = vec![mk("devctl-rust"), mk("other")];
        let matched = filter_projects(projects, "dcr");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "devctl-rust");
    }
}
