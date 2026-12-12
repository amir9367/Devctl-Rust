//! Integration tests driving the real `devctl` binary with `DEVCTL_HOME`
//! pointed at a throwaway temp dir (the Rust analogue of the Python suite's
//! conftest fixture).

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

/// A `devctl` command with an isolated `DEVCTL_HOME`.
fn devctl(home: &TempDir) -> Command {
    let mut cmd = Command::cargo_bin("devctl").unwrap();
    cmd.env("DEVCTL_HOME", home.path());
    cmd
}

#[test]
fn version_prints_name_and_number() {
    let home = TempDir::new().unwrap();
    devctl(&home)
        .arg("version")
        .assert()
        .success()
        .stdout(predicate::str::contains("devctl 1.0.0"));
}

#[test]
fn jump_with_no_projects_exits_nonzero() {
    let home = TempDir::new().unwrap();
    devctl(&home)
        .arg("jump")
        .assert()
        .failure()
        .stdout(predicate::str::contains("No projects registered"));
}

#[test]
fn env_add_then_ls_lists_project() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    // Make it look like a python project so lang auto-detect fires.
    std::fs::write(proj.path().join("pyproject.toml"), "[project]\n").unwrap();

    devctl(&home)
        .args([
            "env",
            "add",
            proj.path().to_str().unwrap(),
            "--name",
            "myproj",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Registered").and(predicate::str::contains("myproj")));

    devctl(&home)
        .args(["env", "ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("myproj").and(predicate::str::contains("python")));
}

#[test]
fn env_rm_unknown_warns_but_succeeds() {
    let home = TempDir::new().unwrap();
    devctl(&home)
        .args(["env", "rm", "ghost"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No project named 'ghost'"));
}

#[test]
fn jump_print_emits_bare_path_for_single_match() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    devctl(&home)
        .args([
            "env",
            "add",
            proj.path().to_str().unwrap(),
            "--name",
            "solo",
        ])
        .assert()
        .success();

    // Exactly one project → auto-picked, --print emits just the path.
    devctl(&home)
        .args(["jump", "solo", "--print"])
        .assert()
        .success()
        .stdout(predicate::str::contains("solo").not()) // bare path, not the label
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn jump_no_match_exits_nonzero() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    devctl(&home)
        .args([
            "env",
            "add",
            proj.path().to_str().unwrap(),
            "--name",
            "alpha",
        ])
        .assert()
        .success();

    devctl(&home)
        .args(["jump", "zzz"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("No project matches 'zzz'"));
}

#[test]
fn run_init_then_list_tasks() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();

    // Run from inside the project dir (no registered project) and scaffold.
    devctl(&home)
        .current_dir(proj.path())
        .args(["run", "--init"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Wrote starter"));

    assert!(proj.path().join("devctl.toml").exists());

    // No task arg → list the starter task.
    devctl(&home)
        .current_dir(proj.path())
        .arg("run")
        .assert()
        .success()
        .stdout(predicate::str::contains("test"));
}

#[test]
fn run_executes_task_and_propagates_output() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    std::fs::write(
        proj.path().join("devctl.toml"),
        "[tasks]\nhello = \"echo hello-from-task\"\n",
    )
    .unwrap();

    devctl(&home)
        .current_dir(proj.path())
        .args(["run", "", "hello"])
        .assert()
        .success()
        .stdout(predicate::str::contains("hello-from-task"));
}

#[test]
fn doctor_reports_and_succeeds_on_clean_home() {
    let home = TempDir::new().unwrap();
    devctl(&home)
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicate::str::contains("devctl").and(predicate::str::contains("registry")));
}

// ── Milestone 2 ──────────────────────────────────────────────────────────────

/// A `devctl` command with isolated `DEVCTL_HOME` and a fixed master password
/// (so the vault is non-interactive in tests).
fn devctl_secret(home: &TempDir) -> Command {
    let mut cmd = devctl(home);
    cmd.env("DEVCTL_MASTER_PASSWORD", "test-password");
    cmd
}

#[test]
fn secret_set_get_roundtrip() {
    let home = TempDir::new().unwrap();
    devctl_secret(&home)
        .args([
            "secret",
            "set",
            "DATABASE_URL",
            "postgres://x",
            "-p",
            "demo",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Saved"));

    devctl_secret(&home)
        .args(["secret", "get", "DATABASE_URL", "-p", "demo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("postgres://x"));
}

#[test]
fn secret_get_missing_key_exits_nonzero() {
    let home = TempDir::new().unwrap();
    devctl_secret(&home)
        .args(["secret", "set", "A", "1", "-p", "demo"])
        .assert()
        .success();
    devctl_secret(&home)
        .args(["secret", "get", "NOPE", "-p", "demo"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("No such key"));
}

#[test]
fn secret_wrong_password_fails_to_decrypt() {
    let home = TempDir::new().unwrap();
    devctl_secret(&home)
        .args(["secret", "set", "A", "1", "-p", "demo"])
        .assert()
        .success();
    // Different password → decryption must fail.
    devctl(&home)
        .env("DEVCTL_MASTER_PASSWORD", "wrong-password")
        .args(["secret", "get", "A", "-p", "demo"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Failed to decrypt"));
}

#[test]
fn secret_list_masks_values() {
    let home = TempDir::new().unwrap();
    devctl_secret(&home)
        .args(["secret", "set", "TOKEN", "supersecret", "-p", "demo"])
        .assert()
        .success();
    devctl_secret(&home)
        .args(["secret", "list", "-p", "demo"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("TOKEN").and(predicate::str::contains("supersecret").not()),
        );
}

#[test]
fn secret_rm_removes_key() {
    let home = TempDir::new().unwrap();
    devctl_secret(&home)
        .args(["secret", "set", "A", "1", "-p", "demo"])
        .assert()
        .success();
    devctl_secret(&home)
        .args(["secret", "rm", "A", "-p", "demo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed"));
    devctl_secret(&home)
        .args(["secret", "get", "A", "-p", "demo"])
        .assert()
        .failure();
}

#[test]
fn sync_status_empty_when_nothing_tracked() {
    let home = TempDir::new().unwrap();
    devctl(&home)
        .args(["sync", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Dotfile sync status"));
}

#[test]
fn sync_add_then_status_shows_tracked_file() {
    let home = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("rcfile");
    std::fs::write(&file, "hello").unwrap();

    devctl(&home)
        .args(["sync", "add", file.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("rcfile"));

    // Not pushed yet → "not mirrored".
    devctl(&home)
        .args(["sync", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("not mirrored"));
}

#[test]
fn restore_without_profile_exits_nonzero() {
    let home = TempDir::new().unwrap();
    devctl(&home)
        .args(["restore", "-y"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("No profile"));
}

// ── Regression tests for fixes ───────────────────────────────────────────────

#[test]
fn env_new_scaffolds_hyphenated_python_and_rust_projects() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();

    devctl(&home)
        .args([
            "env",
            "new",
            "my-app",
            "--lang",
            "python",
            "--root",
            root.path().to_str().unwrap(),
        ])
        .assert()
        .success();
    assert!(root.path().join("my-app/src/my_app/__init__.py").exists());

    devctl(&home)
        .args([
            "env",
            "new",
            "demo-rs",
            "--lang",
            "rust",
            "--root",
            root.path().to_str().unwrap(),
        ])
        .assert()
        .success();
    assert!(root.path().join("demo-rs/Cargo.toml").exists());
    assert!(root.path().join("demo-rs/src/main.rs").exists());
}

#[test]
fn env_new_rejects_path_traversal_name() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();

    devctl(&home)
        .args([
            "env",
            "new",
            "../escape",
            "--root",
            root.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Invalid project name"));
}

#[test]
fn jump_prefers_exact_match_and_supports_fuzzy_subsequence() {
    let home = TempDir::new().unwrap();
    let p1 = TempDir::new().unwrap();
    let p2 = TempDir::new().unwrap();

    devctl(&home)
        .args(["env", "add", p1.path().to_str().unwrap(), "--name", "app"])
        .assert()
        .success();
    devctl(&home)
        .args([
            "env",
            "add",
            p2.path().to_str().unwrap(),
            "--name",
            "app-backend",
        ])
        .assert()
        .success();

    // Exact match `app` wins immediately even when `app-backend` also exists.
    let out = devctl(&home)
        .args(["jump", "app", "--print"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let chosen = String::from_utf8(out).unwrap();
    assert_eq!(
        std::fs::canonicalize(chosen.trim()).unwrap(),
        std::fs::canonicalize(p1.path()).unwrap()
    );

    // Fuzzy subsequence `abkd` matches `app-backend`.
    let out = devctl(&home)
        .args(["jump", "abkd", "--print"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let chosen = String::from_utf8(out).unwrap();
    assert_eq!(
        std::fs::canonicalize(chosen.trim()).unwrap(),
        std::fs::canonicalize(p2.path()).unwrap()
    );
}

#[test]
fn run_executes_cwd_task_directly_without_empty_project_arg() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    std::fs::write(
        proj.path().join("devctl.toml"),
        "[tasks]\ngreet = \"echo hi\"\n",
    )
    .unwrap();

    devctl(&home)
        .current_dir(proj.path())
        .args(["run", "greet", "--", "hello world"])
        .assert()
        .success()
        .stdout(predicate::str::contains("hi").and(predicate::str::contains("hello world")));
}

#[test]
fn run_reports_stale_registered_project_dir() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    let proj_path = proj.path().to_path_buf();

    devctl(&home)
        .args(["env", "add", proj_path.to_str().unwrap(), "--name", "gone"])
        .assert()
        .success();
    drop(proj); // removes the directory

    devctl(&home)
        .args(["run", "gone", "test"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("does not exist"));
}

#[test]
fn secret_rejects_traversal_and_empty_key() {
    let home = TempDir::new().unwrap();

    devctl_secret(&home)
        .args(["secret", "set", "K", "V", "-p", "../escape"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Invalid project name"));

    devctl_secret(&home)
        .args(["secret", "set", "   ", "V", "-p", "demo"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("cannot be empty"));
}

#[test]
fn secret_multi_key_update_roundtrip() {
    let home = TempDir::new().unwrap();
    devctl_secret(&home)
        .args(["secret", "set", "K1", "V1", "-p", "demo"])
        .assert()
        .success();
    // Updating an existing vault reuses the derived key path.
    devctl_secret(&home)
        .args(["secret", "set", "K2", "V2", "-p", "demo"])
        .assert()
        .success();
    devctl_secret(&home)
        .args(["secret", "get", "K1", "-p", "demo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("V1"));
    devctl_secret(&home)
        .args(["secret", "get", "K2", "-p", "demo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("V2"));
}

#[test]
fn sync_push_and_pull_without_init_exit_nonzero() {
    let home = TempDir::new().unwrap();
    devctl(&home)
        .args(["sync", "push"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("not initialised"));
    devctl(&home)
        .args(["sync", "pull"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("not initialised"));
}

#[test]
fn sync_add_requires_paths_and_rejects_mirror_dir() {
    let home = TempDir::new().unwrap();
    devctl(&home).args(["sync", "add"]).assert().failure();

    let mirror = home.path().join("dotfiles");
    std::fs::create_dir_all(&mirror).unwrap();
    devctl(&home)
        .args(["sync", "add", mirror.to_str().unwrap()])
        .assert()
        .failure()
        .stdout(predicate::str::contains("overlaps with dotfiles mirror"));
}

#[test]
fn sync_push_fails_nonzero_on_bad_remote_then_retries_after_reinit() {
    let home = TempDir::new().unwrap();
    let tracked_dir = TempDir::new().unwrap();
    let dotfile = tracked_dir.path().join("myrc");
    std::fs::write(&dotfile, "export FOO=bar\n").unwrap();

    // Point at a non-existent remote first so `git push` fails.
    let missing_remote = home.path().join("does-not-exist.git");
    devctl(&home)
        .args(["sync", "init", missing_remote.to_str().unwrap()])
        .assert()
        .success();

    // Configure git identity inside the mirror repo so commits work in clean CI environments.
    let mirror = home.path().join("dotfiles");
    assert!(std::process::Command::new("git")
        .args([
            "-C",
            mirror.to_str().unwrap(),
            "config",
            "user.name",
            "Test"
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .args([
            "-C",
            mirror.to_str().unwrap(),
            "config",
            "user.email",
            "test@example.com"
        ])
        .status()
        .unwrap()
        .success());

    devctl(&home)
        .args(["sync", "add", dotfile.to_str().unwrap()])
        .assert()
        .success();

    // First push commits locally, then fails pushing to the invalid remote (must exit non-zero).
    devctl(&home)
        .args(["sync", "push"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Push failed"));

    // Create a real bare remote and re-run `sync init` to update `origin`.
    let bare = TempDir::new().unwrap();
    assert!(std::process::Command::new("git")
        .args(["init", "--bare", bare.path().to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    devctl(&home)
        .args(["sync", "init", bare.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("updated origin remote"));

    // Retry push with NO new file changes: must push the previously unpushed commit!
    devctl(&home)
        .args(["sync", "push"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Pushed"));
}

#[test]
fn doctor_detects_corrupt_profile_and_vault() {
    let home = TempDir::new().unwrap();
    std::fs::write(home.path().join("profile.toml"), "not = [valid toml").unwrap();
    std::fs::create_dir_all(home.path().join("vault")).unwrap();
    std::fs::write(home.path().join("vault/broken.enc"), b"too-short").unwrap();

    devctl(&home)
        .arg("doctor")
        .assert()
        .failure()
        .stdout(predicate::str::contains("corrupt").and(predicate::str::contains("broken")));
}
