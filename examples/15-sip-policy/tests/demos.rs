#![cfg(all(feature = "endpoint", feature = "registrar", feature = "proxy"))]

use std::process::Command;

#[test]
fn public_api_demos_run_to_completion() {
    for (app, binary) in [
        ("standalone", env!("CARGO_BIN_EXE_policy-standalone")),
        ("endpoint", env!("CARGO_BIN_EXE_policy-endpoint")),
        ("registrar", env!("CARGO_BIN_EXE_policy-registrar")),
        ("proxy", env!("CARGO_BIN_EXE_policy-proxy")),
    ] {
        let output = Command::new(binary).output().unwrap();
        assert!(
            output.status.success(),
            "{app} failed\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
