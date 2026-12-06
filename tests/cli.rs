use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_vxvhal"))
}

#[test]
fn version_help_and_usage_errors() {
    let version = cli().arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(
        String::from_utf8(version.stdout)
            .unwrap()
            .contains(env!("CARGO_PKG_VERSION"))
    );

    let help = cli().arg("--help").output().unwrap();
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("--json"));
    assert!(text.contains("completions"));
    assert!(text.contains("man"));

    let invalid = cli().arg("--not-an-option").output().unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
    assert!(!invalid.stderr.is_empty());
}

#[test]
fn runtime_failure_is_reported_on_stderr_with_exit_code_three() {
    let output = cli()
        .args(["--json", "--mapping", "/nonexistent/vxvhal-mapping.yaml"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[test]
fn generated_documentation_matches_cli() {
    let completion = cli().args(["completions", "bash"]).output().unwrap();
    assert!(completion.status.success());
    assert!(
        String::from_utf8(completion.stdout)
            .unwrap()
            .contains("--databroker")
    );
    let man = cli().arg("man").output().unwrap();
    assert!(man.status.success());
    assert!(String::from_utf8(man.stdout).unwrap().contains("VXVHAL"));
}

#[test]
fn json_readiness_reports_the_bound_address() {
    let mut child = cli()
        .args(["--json", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["event"], "listening");
    let address: std::net::SocketAddr = value["listen"].as_str().unwrap().parse().unwrap();
    assert!(address.ip().is_loopback());
    assert_ne!(address.port(), 0);
}
