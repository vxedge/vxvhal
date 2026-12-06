use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn run_helper(args: &[&str], label: &str) -> (std::process::Output, String) {
    let tmp = tempfile::tempdir().unwrap();
    let podman = tmp.path().join("podman");
    let log = tmp.path().join("calls");
    fs::write(
        &podman,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$MOCK_LOG"
case "$1 $2" in
  'container exists') exit 0 ;;
  'inspect --format') printf '%s\n' "$MOCK_LABEL" ;;
  'rm -f') exit 0 ;;
  *) exit 3 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new("/bin/bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/databroker.sh"
        ))
        .args(args)
        .env("PATH", tmp.path())
        .env("MOCK_LOG", &log)
        .env("MOCK_LABEL", label)
        .output()
        .unwrap();
    (output, fs::read_to_string(log).unwrap())
}

#[test]
fn start_refuses_an_existing_container_without_removing_it() {
    let (output, calls) = run_helper(&[], "");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("already exists"));
    assert!(!calls.contains("rm -f"));
}

#[test]
fn stop_refuses_an_unlabelled_container() {
    let (output, calls) = run_helper(&["stop"], "");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Refusing"));
    assert!(!calls.contains("rm -f"));
}

#[test]
fn stop_removes_the_labelled_test_container() {
    let (output, calls) = run_helper(&["stop"], "true");
    assert!(output.status.success());
    assert!(calls.contains("rm -f vxvhal-test-databroker"));
}
