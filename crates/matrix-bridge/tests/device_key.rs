use std::process::Command;

fn matrix_cli() -> Command {
    let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz-matrix")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz-matrix").into());
    Command::new(binary)
}

#[test]
fn device_key_rejects_maintenance_before_reading_config() {
    let dir = tempfile::tempdir().unwrap();
    let absent_config = dir.path().join("absent.yaml");
    for command in [["settings", "init"], ["keys", "status"], ["rooms", "list"]] {
        let output = matrix_cli()
            .arg("--config")
            .arg(&absent_config)
            .arg("--print-device-key")
            .args(command)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{command:?}");
        assert!(output.stdout.is_empty(), "{command:?}");
        assert!(
            stderr.contains("`--print-device-key` cannot be combined with a maintenance command"),
            "{command:?}: {stderr}"
        );
    }
}

#[test]
fn device_key_refuses_service_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("bridge.yaml");
    let state = dir.path().join("state");
    std::fs::write(
        &config,
        format!(
            "\
agent_config_dir: '{0}'
state_dir: '{0}'
execution: client
unlock_password: unused
eidetica:
  connection: 'unix://{1}'
  login:
    username: chaz
    password: unused
",
            state.display(),
            dir.path().join("absent.sock").display(),
        ),
    )
    .unwrap();
    let output = matrix_cli()
        .arg("--config")
        .arg(&config)
        .arg("--print-device-key")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr.contains("--print-device-key requires a direct owner with eidetica.sync"),
        "{stderr}"
    );
    assert!(!state.exists());
}
