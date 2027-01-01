# Working on wireguard-over-http

- Keep the Rust adapter in `adapter/` and the design and operating notes in `docs/`.
- Treat WireGuard datagrams as opaque bytes. Never log tokens or packet contents.
- Run `cargo fmt --all -- --check` and `cargo test --workspace` from the workspace root.
- Before **every** commit, run `cargo clippy --workspace --all-targets -- -D warnings` and fix any warnings.
- Never open a pull request on your own.
