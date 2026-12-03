#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

const PRPR: &str = env!("CARGO_BIN_EXE_prpr");

/// Runs `prpr 42` through the zsh integration, with a stand-in for the binary on `PATH`, and prints
/// the shell's directory and the exit status afterwards.
fn through_zsh(root: &Path, stand_in: &str) -> Output {
    let bin = root.join("bin");
    let temporary = root.join("tmp");
    let start = root.join("start");
    for directory in [&bin, &temporary, &start, &root.join("workspace")] {
        fs::create_dir_all(directory).unwrap();
    }
    let program = bin.join("prpr");
    fs::write(&program, format!("#!/bin/sh\n{stand_in}\n")).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    Command::new("zsh")
        .args(["-f", "-c"])
        .arg(format!(
            "eval \"$({PRPR} init zsh)\"\nprpr 42\nprint -r -- \"$PWD $?\"",
        ))
        .current_dir(&start)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("TMPDIR", &temporary)
        .env("WORKSPACE", root.join("workspace"))
        .output()
        .expect("zsh is needed to test its integration")
}

fn leftovers(root: &Path) -> usize {
    fs::read_dir(root.join("tmp")).unwrap().count()
}

#[test]
fn zsh_integration_moves_the_shell_to_the_workspace_prpr_left_for() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let output = through_zsh(
        &root,
        "[ \"$1\" = --cwd-file ] && [ \"$3\" = 42 ] || exit 64\nprintf %s \"$WORKSPACE\" > \"$2\"\nexit 7",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("{} 7", root.join("workspace").display()),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(leftovers(&root), 0);
}

#[test]
fn zsh_integration_stays_put_when_prpr_quits_without_leaving_for_a_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let output = through_zsh(&root, "exit 3");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("{} 3", root.join("start").display()),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(leftovers(&root), 0);
}

#[test]
fn cwd_file_is_left_alone_when_prpr_does_not_leave_for_a_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("cwd");
    let output = Command::new(PRPR)
        .args(["--cwd-file"])
        .arg(&file)
        .arg("--config-path")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!file.exists());
}
