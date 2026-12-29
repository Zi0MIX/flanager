# flanager

A native, single-window resource manager for a small fleet of Windows and Linux
machines.

![flanager overview showing a five-host fleet and live telemetry](docs/screenshots/overview.png)

## Highlights

- **One window for your fleet** - live CPU, RAM, GPU, VRAM, disks, mounts,
  network, Docker containers, and processes across Windows and Linux. Guest
  agents tagged `wsl`, `vm`, or `docker` nest under their parent host.
- **Context-aware processes** - labels every process by where it runs (`host`,
  `docker:<name>`, `wsl`, `vm`), surfaces unattributed GPU load (such as WSL2
  or VM CUDA jobs), and runs on-demand blocker checks (**Find blockers**) for
  wait chains, open handles, file locks, and tracers.
- **Direct mTLS, no central server** - viewers connect straight to lightweight
  per-host agents over mutually authenticated TLS 1.3. Agents are discovered on
  your LAN by host ID and remember VPN addresses, so DHCP changes need no
  config edits.
- **Opt-in control & signed updates** - remote process termination
  (`allow_actions`) and viewer-pushed updates (`allow_updates`) are off by
  default. Updates only install releases signed by the project key.
- **Lightweight & hardware-aware** - redraws only on incoming data or input,
  leaves idle laptop GPUs asleep, and optionally reads Linux hwmon/powercap or
  Windows AMD Ryzen telemetry (via user-installed PawnIO).

## Views

### Processes

Hold `Ctrl` or click **Freeze** to pause updates while sorting or filtering.
Right-click any row for **Find blockers** (read-only) or **Terminate** /
**Force kill** (when `allow_actions = true`).

![flanager processes view with Docker, VM, and host context badges](docs/screenshots/processes.png)

### Fleet table & alerts

Press `F1` to open the sortable Fleet table across every host. High RAM/VRAM
usage, nearly full mounts, and stalled streams are flagged directly on the
affected host and counted in the sidebar.

![flanager fleet table showing five hosts and a high-RAM warning](docs/screenshots/fleet.png)

**Shortcuts:** `/` search · `Space` pause host · `F1` fleet table · `Esc` close
details · `?` all shortcuts.

## Installation

| Binary | Includes | For |
|---|---|---|
| `flanager` | Desktop UI + agent | Workstations |
| `flanager-agent` | Headless agent (no GUI deps) | Servers, VMs, WSL2 distros |

Prebuilt installers (MSI, deb, rpm - required for in-app updates) and plain
binaries are published for Windows x64 and Linux x86_64 (glibc 2.28+).

Read [INSTALL.md](INSTALL.md) - or hand it straight to your AI agent - for
step-by-step setup covering PKI generation, Windows/Linux services, WSL2/VM
guests, optional CPU sensors, and updates. Configuration templates live in
[`examples/`](examples/).

## Scope & non-goals

- **No database or external alerting** - history lives in an in-memory ring
  buffer per agent (30 min default, configurable from 60 s to 24 h).
- **No remote shell** - flanager observes hosts and optionally terminates
  processes; it does not run arbitrary commands.
- **Single-trust fleet** - all agents and viewers share one fleet CA; any
  client certificate from that CA can inspect every agent that trusts it.
- **No bundled drivers** - flanager never installs kernel drivers. Windows
  Ryzen sensors require installing PawnIO separately.

## Known limitations

- Windows CPU temperature and power require PawnIO and a supported desktop AMD
  Ryzen CPU (Summit Ridge 17h/01h or Vermeer 19h/21h).
- WSL2 workloads appear on the Windows host as `vmmemWSL` with *unattributed*
  GPU load; run `flanager-agent` inside the distro to see guest processes.
- Linux AMD and Intel GPUs have not been tested on real hardware (NVIDIA, and
  Intel on Windows, have). On Windows, GPU power in watts is NVIDIA-only.
- System-tray minimization is not implemented (minimizing the window slows
  redraws to save power).

## Building

Requires Rust 1.90 or newer:

```sh
cargo build --release -p flanager-cli                         # flanager
cargo build --release -p flanager-cli --no-default-features   # headless agent
```

See [AGENTS.md](AGENTS.md) for workspace layout, CI checks, and Linux release
builds.

## Security & license

Please report vulnerabilities privately - see [SECURITY.md](SECURITY.md).

Licensed under AGPL-3.0-only ([LICENSE](LICENSE)). Packages include notices for
bundled third-party code and fonts in
[THIRD-PARTY-LICENSES.txt](packaging/licenses/THIRD-PARTY-LICENSES.txt).
