# AGENTS.md

Development reference for coding agents working in this repository. For
installation and fleet operations, see [INSTALL.md](INSTALL.md). For product
scope and non-goals, see [README.md](README.md).

## Workspace layout

Rust edition 2024, MSRV `1.90` (enforced in CI). Six workspace crates under
`crates/`:

- `crates/flanager-proto` — wire protocol (`PROTOCOL_VERSION = 2`), postcard +
  zstd framing/extensions (`codec.rs`), mTLS 1.3 (`tls.rs`), finding agents by
  host ID (`find.rs`) and connecting to them (`client.rs`), Ed25519 keygen
  (`keygen.rs`), client config (`config.rs`), and shared metric types.
- `crates/flanager-collect` — OS metric collectors (`os/linux/`, `os/windows/`),
  threads for driver-backed readings (`device.rs`), NVML in a child process
  (`gpu/`), Docker client (`docker.rs`), process inspection (`inspect.rs`),
  termination (`kill.rs`), Windows ACL checks (`winsec.rs`), and Windows Ryzen
  PawnIO reader (`os/windows/ryzen/`).
- `crates/flanager-agent` — TLS agent server (`server.rs`), agent config
  (`config.rs`), restarts asked for by viewers (`restart.rs`), systemd and
  Windows service installers (`service/`), and
  end-to-end session integration tests (`tests/session.rs`).
- `crates/flanager-ui` — `eframe`/`egui` desktop UI, host/fleet state
  (`fleet.rs`, `model.rs`, `net.rs`), the window and its recovery from a lost
  graphics device (`window.rs`), views (`overview.rs`, `processes.rs`,
  `views.rs`, `views/ryzen.rs`), adaptive repaint (`repaint.rs`), and perf
  harness (`perf.rs`).
- `crates/flanager-update` — signed release manifests (`manifest.rs`), release
  sources (`fetch.rs`, feature `fetch`), viewer-to-agent push (`push.rs`), the
  privileged install step (`apply.rs`), and the `flanager-release` signing
  tool (feature `release-tool`).
- `crates/flanager-cli` — binary entry point (`flanager` with default `gui`
  feature; headless `flanager-agent` with `--no-default-features`), `probe`,
  `update`, and `import-fleet`.

Other key files:
- `.cargo/config.toml` — enables `+crt-static` on `x86_64-pc-windows-msvc`.
- `.github/workflows/release.yml` — authoritative CI checks and release build
  steps.
- `packaging/` — WiX sources for the MSIs, nfpm configuration for deb and rpm,
  the notices of third-party code (`licenses/`), and `smoke.sh`/`smoke.ps1`,
  which CI uses to install, probe and remove the agent. They follow INSTALL.md
  sections 3 and 4; change both together.
- `examples/` — shipped config and systemd templates (validated by unit tests).

## Build, lint, and test

Run the same checks CI enforces:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --features flanager-update/release-tool --all-targets --locked -- -D warnings
cargo test --workspace --features flanager-update/release-tool --locked
cargo clippy -p flanager-cli --no-default-features --all-targets --locked -- -D warnings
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

After changing dependencies, write the notices of third-party code again (needs
cargo-about 0.9.3). CI fails when they are out of date, or when a dependency has
a license that `packaging/licenses/about.toml` does not accept:

```sh
sh packaging/licenses/generate.sh
```

Constraints:
- Do not switch Linux releases to musl: NVML (`libnvidia-ml`) is loaded at
  runtime.
- Keep the headless Linux `flanager-agent` release binary under `15 MB` (checked
  in CI).
- `--no-default-features` on `flanager-cli` must not pull in `flanager-ui` or
  any graphics crate.

Packages (WiX 5.0.2 and nfpm 2.49.2, as in CI):

```sh
packaging/windows/build.ps1 -Version <v> -Desktop <exe> -Agent <exe> -Out dist
sh packaging/linux/build.sh <v> <agent|desktop> <program> dist
```

## Releasing

Every push to `main` is a release. CI tests it, builds the packages, signs
`release.json` and publishes a GitHub release that installations then offer.
Nothing else is needed, and there is no step to stop a bad build from going out,
so keep unfinished work on another branch. Other branches and pull requests are
only tested; a manual run of the workflow also builds the packages.

- **Duration**: a release should take under 10 minutes. Tests and builds run in
  parallel jobs with cached dependencies; keep new work out of the slowest one.
- **Version**: CI takes the version in `Cargo.toml` if it is newer than every
  release tag, otherwise the last release with the patch number raised. Edit it
  only to raise the minor or major version, always as plain `x.y.z`.
- **Signing key**: the Actions secret `FLANAGER_RELEASE_KEY`, read only by the
  `sign` job. Keep it in the environment `release`, limited to the branch
  `main`, and not in the repository's secrets, which workflows on every branch
  can read. That job has no write access to the repository; `publish` has, but
  never sees the key. Keep third-party actions pinned by commit, and do not use
  the secret anywhere else.
- **Trust**: whoever holds the key, controls the GitHub account or can push to
  `main` can install software as root on every machine that allows updates.
- **Key rotation**: `flanager-release keygen`, ship a release signed with the
  old key that lists both in `TRUSTED_KEYS`, replace the secret, then drop the
  old key. If the key leaked, releases cannot repair that: turn updates off and
  install the version with the new key by hand.
- **Testing without GitHub**: set `[updates] source` to a directory with a
  release made by `flanager-release manifest` and `sign`.

## Architecture and security invariants

- **Wire compatibility**: preserve `PROTOCOL_VERSION = 2` layout. Append
  optional data via codec extensions (see `PAWNIO_V1` in
  `crates/flanager-proto/src/codec.rs`) or gate new client requests behind
  `HostStaticInfo::supports_inspection()`. A viewer stops reading at the
  first extension it does not know, so a new one goes after all others.
- **Update trust**: only a signature by `TRUSTED_KEYS` over the manifest makes a
  package installable, and only for a newer version. The privileged step must
  verify again from bytes it holds in memory, never trust the viewer, the
  source, or a user-writable directory, and never take a path, URL or command
  from the network. `allow_updates` defaults to `false`; agents have no HTTP
  client. A failed update must leave the previous version running.
- **Restarts**: `flanager restart` has the registered program set its own
  service up again (`agent install`), so every setting can take effect. A setting
  that needs a privilege or another change outside the process belongs there.
  Nothing may be stopped before the new configuration has been checked. For a
  viewer, the agent also refuses what would keep that viewer from coming back.
  The request carries no data; on Linux a root helper (`flanager-restart.path`)
  acts on it.
- **Certificate roles**: agent certs are server-only; desktop certs require
  `--client`. Never weaken mTLS 1.3 or SAN/host-ID validation.
- **Addresses are hints**: a host is its certificate's host ID. Answers to a
  search, remembered addresses and `endpoints` only decide where to connect;
  never derive trust from them. Agents answer a search only for their own ID
  and with no more bytes than were asked.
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
- Do not wake powered-down laptop discrete GPUs during collection or UI startup,
  and do not keep idle ones awake. Nor may their load be misreported: ask the
  driver while a card is in use, and say so in a note when it is left alone
  (Windows: `os/windows/sleep.rs`, Linux: `os/linux/power.rs`).
- **A hardware driver must never interrupt flanager.** A device that stops
  answering keeps its last readings, with a note, for `device::HOLD`; after that
  it has none, and the note says so. All other readings go on.
  - Take readings from the operating system where it has them. On Windows that
    is everything about GPUs except NVIDIA's power limits and fan speed, the
    load of CUDA programs, which Windows' counters can miss entirely, and
    compute cards in TCC mode, which Windows does not list as graphics
    adapters.
  - Reads that end up in a driver go through a `DeviceThread` (`device.rs`), so
    that a call which never returns does not hold up the sampler. Each graphics
    card has its own for its readings; on Linux all temperature sensors share
    one, as do the listing of DRM cards and `fdinfo`.
  - Vendor libraries can crash the process they are loaded in, for example when
    their driver is updated. Load them only in a helper process, as NVML in
    `gpu-worker` (`gpu/worker.rs`) and PawnIO in `ryzen-worker`. A program that
    calls `enable_helpers()` must route both commands. The Windows service's job
    object limits its number of processes (`service/winsec.rs`); raise it by two
    for any new helper, so that a stuck one can be replaced.
  - NVML wakes every card it opens. `gpu-worker` is told which ones are awake
    and opens no others. If NVML counts other cards than the system, it cannot
    tell which is which and opens all.
  - Drivers and adapters may come, go and change while flanager runs.
- **A busy machine must not silence its agent, nor the agent slow it down.** Run
  the Windows service at normal priority (`service/winsec.rs`). Below it, Windows
  lets its threads wait for seconds while other programs keep every CPU busy;
  above it, the agent would go ahead of them. The CPU limit of its job object
  bounds what a bug can take.
- Keep **Hardware** view card and row heights stable when optional readings or
  status banners appear/disappear so scroll position does not jump (covered by
  `crates/flanager-ui/src/views/hardware_tests.rs`).
- Useful UI env vars for local testing and profiling:
  - `FLANAGER_PERF=1` (log FPS/frame CPU every 10 s), `hover`, or `scroll`
  - `FLANAGER_VIEW=overview|processes|hardware|containers|fleet|updates[@<host-id>]`
  - `WGPU_BACKEND=dx12|vulkan|gl`

## Repository hygiene

- Never commit machine-specific paths, real usernames, personal fleet
  hostnames, real LAN/Tailscale IPs, or PKI artifacts (`*.key`, `*.crt`,
  `*.pem`).
- Use RFC 5737 (`192.0.2.x`, `198.51.100.x`) and CGNAT (`100.64.0.x`) addresses
  in tests and examples.
- Keep the docs separated by purpose: `README.md` (orientation), `INSTALL.md`
  (install/ops playbook), `AGENTS.md` (development reference), `SECURITY.md`
  (reporting vulnerabilities).
