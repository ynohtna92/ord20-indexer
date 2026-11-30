use std::process::Command;

#[test]
fn invalid_cookie_stops_before_opening_execution_or_index_databases() {
    let dir = tempfile::tempdir().unwrap();
    let cookie = dir.path().join("cookie");
    std::fs::write(&cookie, "private-cookie-without-separator").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ord-metaprotocols"))
        .arg("brc20-execution")
        .env("CORE_RPC_COOKIE_FILE", &cookie)
        .env("BRC20_PROG_DB_PATH", dir.path().join("execution"))
        .env("DATA_DIR", dir.path().join("index"))
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("cookie is incomplete or invalid"));
    assert!(!errors.contains("private-cookie"));
    assert!(!dir.path().join("execution").exists());
    assert!(!dir.path().join("index").exists());
}

#[test]
fn execution_command_cannot_launch_an_external_executable() {
    assert!(!Command::new(env!("CARGO_BIN_EXE_ord-metaprotocols"))
        .args(["brc20-execution", "--executable", "/unused"])
        .output()
        .unwrap()
        .status
        .success());
}
