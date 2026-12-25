//! `dictator capture …` hands over to `dictator-capture`.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Mutex, PoisonError};

/// A process started by one test while another still has a program open for
/// writing makes that program "busy", so the tests take turns.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn dictator(folder: &Path, path: &Path, args: &[&str]) -> Output {
    let program = folder.join("dictator");
    if !program.exists() {
        std::fs::copy(env!("CARGO_BIN_EXE_dictator"), &program).unwrap();
    }
    Command::new(program)
        .args(args)
        .env("PATH", path)
        .env("XDG_STATE_HOME", folder.join("state"))
        .output()
        .unwrap()
}

fn fake_capture(folder: &Path, name: &str) {
    let program = folder.join("dictator-capture");
    let body = format!("#!/bin/sh\nprintf '%s|' {name} \"$@\"\nexit 7\n");
    std::fs::write(&program, body).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn every_argument_reaches_the_capture_program() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let beside = tempfile::tempdir().unwrap();
    let in_path = tempfile::tempdir().unwrap();
    fake_capture(in_path.path(), "path");
    let args = [
        "capture",
        "start",
        "--log-level",
        "DEBUG",
        "--title",
        "a b",
        "--help",
    ];
    let output = dictator(beside.path(), in_path.path(), &args);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "path|start|--log-level|DEBUG|--title|a b|--help|"
    );
    assert_eq!(output.status.code(), Some(7));

    fake_capture(beside.path(), "beside");
    let output = dictator(beside.path(), in_path.path(), &["capture", "--help"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "beside|--help|");
}

#[test]
fn a_missing_capture_program_is_explained() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let folder = tempfile::tempdir().unwrap();
    let nowhere = folder.path().join("empty");
    let output = dictator(folder.path(), &nowhere, &["capture", "status"]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("not installed"), "{error}");
}
