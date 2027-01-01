use std::process::Command;

#[test]
#[ignore = "requires Go and the wireguard-go test dependencies"]
fn wireguard_over_https() {
    let status = Command::new("go")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/interop"))
        .args(["test", "-mod=readonly", "-count=1", "-v", "."])
        .env("WG_HTTP_BIN", env!("CARGO_BIN_EXE_wg-http"))
        .status()
        .expect("running the WireGuard interoperability harness requires Go");
    assert!(status.success(), "WireGuard interoperability test failed");
}
