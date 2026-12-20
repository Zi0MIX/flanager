# AGENTS.md

Development reference for coding agents working in this repository. For
installation and fleet operations, see [INSTALL.md](INSTALL.md). For product
scope and non-goals, see [README.md](README.md).

## Workspace layout

Rust edition 2024, MSRV `1.90` (enforced in CI). Five workspace crates under
`crates/`:

- `crates/flanager-proto` — wire protocol (`PROTOCOL_VERSION = 2`), postcard +
  zstd framing/extensions (`codec.rs`), mTLS 1.3 (`tls.rs`), Ed25519 keygen
  (`keygen.rs`), client config (`config.rs`), and shared metric types.
- `crates/flanager-collect` — OS metric collectors (`os/linux/`, `os/windows/`),
  GPU/NVML (`gpu/`), Docker client (`docker.rs`), process inspection
  (`inspect.rs`), termination (`kill.rs`), Windows ACL checks (`winsec.rs`),
  and Windows Ryzen PawnIO reader (`os/windows/ryzen/`).
- `crates/flanager-agent` — TLS agent server (`server.rs`), agent config
  (`config.rs`), systemd and Windows service installers (`service/`), and
  end-to-end session integration tests (`tests/session.rs`).
- `crates/flanager-ui` — `eframe`/`egui` desktop UI, host/fleet state
  (`fleet.rs`, `model.rs`, `net.rs`), views (`overview.rs`, `processes.rs`,
  `views.rs`, `views/ryzen.rs`), adaptive repaint (`repaint.rs`), and perf
  harness (`perf.rs`).
- `crates/flanager-cli` — binary entry point (`flanager` with default `gui`
  feature; headless `flanager-agent` with `--no-default-features`), `probe`,
  and `import-fleet`.

Other key files:
- `.cargo/config.toml` — enables `+crt-static` on `x86_64-pc-windows-msvc`.
- `.github/workflows/release.yml` — authoritative CI checks and release build
  steps.
- `examples/` — shipped config and systemd templates (validated by unit tests).

## Build, lint, and test

Run the same checks CI enforces:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo clippy -p flanager-cli --no-default-features --all-targets --locked -- -D warnings
cargo test -p flanager-cli --no-default-features --locked
```

Release binaries:

```sh
cargo build --release --locked -p flanager-cli
cargo build --release --locked -p flanager-cli --no-default-features
```

Linux release builds target glibc 2.28 with `cargo-zigbuild`:

```sh
cargo zigbuild --release --locked -p flanager-cli --target x86_64-unknown-linux-gnu.2.28
cargo zigbuild --release --locked -p flanager-cli --no-default-features --target x86_64-unknown-linux-gnu.2.28
```

Constraints:
- Do not switch Linux releases to musl: NVML (`libnvidia-ml`) is loaded at
  runtime.
- Keep the headless Linux `flanager-agent` release binary under `15 MB` (checked
  in CI).
- `--no-default-features` on `flanager-cli` must not pull in `flanager-ui` or
  any graphics crate.

## Architecture and security invariants

- **Wire compatibility**: preserve `PROTOCOL_VERSION = 2` layout. Append
  optional data via codec extensions (see `PAWNIO_V1` in
  `crates/flanager-proto/src/codec.rs`) or gate new client requests behind
  `HostStaticInfo::supports_inspection()`.
- **Certificate roles**: agent certs are server-only; desktop certs require
  `--client`. Never weaken mTLS 1.3 or SAN/host-ID validation.
- **Least privilege by default**: `allow_actions` and `full_process_visibility`
  default to `false`. On Linux, adding the `docker` group is opt-in via
  explicit `docker_endpoint`.
- **Service install/uninstall safety**: keep strict ownership and ACL checks in
  `crates/flanager-collect/src/winsec.rs` and `crates/flanager-agent/src/service/`.
  Both uninstallers must confirm service shutdown before deleting files.
- **No driver installation**: never install kernel drivers or load kernel
  modules. PawnIO binaries (`PawnIOLib.dll`, `AMDFamily17.bin`, `RyzenSMU.bin`)
  must pass pinned SHA-256 verification in
  `crates/flanager-collect/src/os/windows/ryzen/pawnio/api.rs`.

## UI and performance invariants

- Redraw only on incoming data or user input; preserve adaptive repaint
  throttling under local CPU load (`crates/flanager-ui/src/repaint.rs`).
- Do not wake powered-down laptop discrete GPUs during collection or UI startup.
- Keep **Hardware** view card and row heights stable when optional readings or
  status banners appear/disappear so scroll position does not jump (covered by
  `crates/flanager-ui/src/views/hardware_tests.rs`).
- Useful UI env vars for local testing and profiling:
  - `FLANAGER_PERF=1` (log FPS/frame CPU every 10 s), `hover`, or `scroll`
  - `FLANAGER_VIEW=overview|processes|hardware|containers|fleet[@<host-id>]`
  - `WGPU_BACKEND=dx12|vulkan|gl`

## Repository hygiene

- Never commit machine-specific paths, real usernames, personal fleet
  hostnames, real LAN/Tailscale IPs, or PKI artifacts (`*.key`, `*.crt`,
  `*.pem`).
- Use RFC 5737 (`192.0.2.x`, `198.51.100.x`) and CGNAT (`100.64.0.x`) addresses
  in tests and examples.
- Keep the three docs separated by purpose: `README.md` (orientation),
  `INSTALL.md` (install/ops playbook), `AGENTS.md` (development reference).
