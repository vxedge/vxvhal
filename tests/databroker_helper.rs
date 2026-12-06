use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn run_helper(args: &[&str], label: &str) -> (std::process::Output, String) {
    run_helper_with_env(args, label, true, &[])
}

fn run_helper_with_env(
    args: &[&str],
    label: &str,
    exists: bool,
    envs: &[(&str, &str)],
) -> (std::process::Output, String) {
    let tmp = tempfile::tempdir().unwrap();
    let podman = tmp.path().join("podman");
    let log = tmp.path().join("calls");
    fs::write(
        &podman,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$MOCK_LOG"
case "$1 $2" in
  'container exists') [ "$MOCK_EXISTS" = true ]; exit $? ;;
  'inspect --format') printf '%s\n' "$MOCK_LABEL" ;;
  'rm -f') exit 0 ;;
  *) exit 3 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new("/bin/bash");
    command
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/databroker.sh"
        ))
        .args(args)
        .env("PATH", tmp.path())
        .env("MOCK_LOG", &log)
        .env("MOCK_EXISTS", exists.to_string())
        .env("MOCK_LABEL", label)
        .env_remove("KUKSA_ANDROID_VHAL_TEST_DATABROKER_IMAGE")
        .env_remove("VXVHAL_TEST_DATABROKER_IMAGE")
        .env_remove("KUKSA_ANDROID_VHAL_TEST_PORT")
        .env_remove("VXVHAL_TEST_PORT");
    for (name, value) in envs {
        command.env(name, value);
    }
    let output = command.output().unwrap();
    (output, fs::read_to_string(log).unwrap())
}

#[test]
fn image_and_port_prefer_new_names_and_fall_back_to_legacy() {
    let (_, calls) = run_helper_with_env(
        &[],
        "",
        false,
        &[
            ("VXVHAL_TEST_DATABROKER_IMAGE", "legacy-image"),
            ("VXVHAL_TEST_PORT", "1111"),
        ],
    );
    assert!(calls.contains("legacy-image --insecure"));
    assert!(calls.contains("127.0.0.1:1111:55555"));

    let (_, calls) = run_helper_with_env(
        &[],
        "",
        false,
        &[
            ("VXVHAL_TEST_DATABROKER_IMAGE", "legacy-image"),
            ("VXVHAL_TEST_PORT", "1111"),
            ("KUKSA_ANDROID_VHAL_TEST_DATABROKER_IMAGE", "new-image"),
            ("KUKSA_ANDROID_VHAL_TEST_PORT", "2222"),
        ],
    );
    assert!(calls.contains("new-image --insecure"));
    assert!(calls.contains("127.0.0.1:2222:55555"));
    assert!(!calls.contains("legacy-image"));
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
