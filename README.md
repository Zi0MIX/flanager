# flanager

A native, single-window resource manager for a small fleet of Windows and Linux
machines.

## What flanager is

- **Live fleet overview and per-host detail** in one native desktop window, such as:
  CPU, memory, GPU, GPU memory, disks, mounts, network, Docker containers, and
  processes.
- **Context-aware process inspection**: tags processes as `host`,
  `docker:<name>`, `wsl`, or `vm`; surfaces GPU load not accounted for by host
  processes (such as WSL2 or VM CUDA jobs) as *unattributed*; and runs
  on-demand blocker inspection (**Find blockers**) to show wait chains, open
  handles, file locks, tracers, and pidfds.
- **Authenticated peer-to-peer monitoring**: mutually authenticated TLS 1.3
  between viewers and small per-host agents, with opt-in remote process
  termination (`allow_actions`).
- **Hosts are known by ID, not by address**: viewers find each agent on the
  local network by its host ID and remember its VPN addresses, so a new DHCP
  address needs no change. Fixed addresses are optional.
- **Signed updates**: the desktop app updates itself and, where an agent allows
  it, the agents it monitors. Releases are accepted only with the project's
  signature, whatever server they come from.
- **Optional CPU hardware telemetry**: Linux hwmon/powercap (with an optional
  socket-activated helper for restricted RAPL counters) and Windows x64 AMD
  Ryzen telemetry through user-installed PawnIO.

## What flanager is not

- **Not a time-series or alerting stack**: history lives in an in-memory ring
  buffer per agent (default 30 minutes, configurable from 60 s to 24 h). There
  is no database, Prometheus exporter, or external alerting.
- **Not a remote shell or orchestrator**: flanager observes hosts and
  optionally terminates processes. It does not execute arbitrary commands or
  deploy anything other than its own signed releases.
- **Not multi-tenant**: all agents and viewers share one fleet CA. Any desktop
  with a valid client certificate can inspect every agent that trusts that CA
  (including process command lines) and terminate processes where
  `allow_actions = true`.
- **Not a driver installer**: flanager never installs kernel drivers or loads
  kernel modules. Windows Ryzen sensors require you to install PawnIO
  separately.
- **Not a system-tray daemon**: minimizing to the tray is not implemented.
  Minimizing the window slows redraws to save power.

## Binaries

| Binary | Contents | Use on |
|---|---|---|
| `flanager` | Desktop UI and agent in one executable | Workstations |
| `flanager-agent` | Headless agent without UI or graphics libraries | Servers, VMs, WSL2 distros |

Release binaries target Windows x64 (statically linked CRT, no VC++ runtime
needed) and Linux x86_64 (glibc 2.28 or newer). Each is available as an
installer (MSI, deb, rpm), which is what updates need, and as a plain binary.

## Installation and setup

Read [INSTALL.md](INSTALL.md) or hand it directly to your AI agent for
step-by-step instructions covering PKI generation, Linux and Windows service
installation, multi-user desktops, WSL2/VM guests, optional CPU sensors,
updates, and verification.

Configuration templates live in [`examples/`](examples/):

- [`examples/agent.toml`](examples/agent.toml): agent settings (`allow_actions`,
  `full_process_visibility`, `allow_updates`, `docker_endpoint`, ring buffer
  length).
- [`examples/flanager.toml`](examples/flanager.toml): desktop UI settings,
  client TLS paths, host list, and `linked_guests`.
- [`examples/flanager-sensors.socket`](examples/flanager-sensors.socket) and
  [`examples/flanager-sensors.service`](examples/flanager-sensors.service):
  optional Linux systemd units for restricted RAPL powercap counters.

## Using the desktop app

- **Hosts & Fleet**: the sidebar shows CPU, RAM, GPU, and CPU temperature for
  every host, over the totals of the fleet. Point at a host for its GPU memory,
  network, disk, and uptime. GPU load adds up over a host's cards, so two
  saturated cards read 200%. Press `F1` to open the sortable Fleet table. Guest
  agents tagged `wsl`, `vm`, or `docker` nest under their parent when listed in
  `linked_guests` (or automatically under the local host when their first
  endpoint is loopback).
- **What needs attention** is marked on the part it is about: RAM >= 90% (97%
  critical) or GPU memory >= 90% for 30 s, mounts >= 90% full (97% critical), and
  stopped data streams. CPU or GPU load >= 90% for 30 s is noted, but not
  counted as a problem. Beside the number of live hosts, the sidebar counts the
  hosts with a problem; click the count to list them.
- **Overview**: plots CPU, RAM, GPU, GPU memory, network, and disk on one time
  axis (1 min, 5 min, or full history) beside the readings of the CPU with its
  cores, the GPUs, and the fullest mounts. Below are the top processes, the
  containers, and all alerts of the host.
- **Processes**: hold `Ctrl` or click **Freeze** to pause table updates while
  sorting, filtering, or inspecting. Right-click or select a row for **Find
  blockers** (read-only) or **Terminate** / **Force kill** (requires
  `allow_actions = true` on remote agents).
- **Hardware**: **Hardware > Network** blurs IP addresses until clicked for the
  current visit. **Hardware > CPU** displays Linux topology/clocks/hwmon/powercap
  or Windows Ryzen PawnIO telemetry when available. While a graphics driver is
  updated or restarted, its cards show their last readings with a note, for up
  to 30 s; the desktop window reopens by itself if it was drawn by that card. An
  idle laptop GPU is only checked now and then, so that it can power down.
- **Agent settings**: after editing an agent's `agent.toml`, apply it with
  **Agent > Restart agent** on the host's page. The agent refuses a file it could
  not start with, or that would lock this viewer out.
- **Updates**: the top bar shows when a newer release can be installed. The
  dialog updates this computer and the agents, one agent at a time.
- **Shortcuts**: `/` search, `Space` pause selected host, `Up`/`Down` switch
  hosts after a click on the list, `Esc` close details, `F1` fleet table. The `?`
  button lists them.
- **Adaptive redraw**: redraws only when data arrives or you interact (capped
  by `max_fps`, default 60). Under sustained local CPU load (>= 90% for 3 s),
  background updates slow to 1 s until load drops below 80% for 5 s.

## Known limitations

- Windows CPU temperature and power require PawnIO and a supported desktop AMD
  Ryzen CPU (Summit Ridge 17h/01h or Vermeer 19h/21h).
- WSL2 workloads appear on the Windows host as `vmmemWSL`, with their GPU load
  marked *unattributed*. Run `flanager-agent` inside the distro to see guest
  processes.
- AMD GPUs and Intel GPUs on Linux have not been tested on real hardware.
  NVIDIA, and Intel on Windows, have.
- On Windows, GPU power in watts is shown for NVIDIA cards only; Windows itself
  reports it as a percentage of a limit it does not name.
- System-tray minimization is not implemented.

## Security

Please report vulnerabilities privately, see [SECURITY.md](SECURITY.md).

## Building and development

Requires Rust 1.90 or newer:

```sh
cargo build --release -p flanager-cli                         # flanager
cargo build --release -p flanager-cli --no-default-features   # headless (rename to flanager-agent)
```

See [AGENTS.md](AGENTS.md) for the workspace layout, CI checks, cross-compiling
Linux releases with `cargo-zigbuild`, and architecture invariants.

## License

AGPL-3.0-only. See [LICENSE](LICENSE). The programs contain third-party code and
fonts under their own licenses, see
[THIRD-PARTY-LICENSES.txt](packaging/licenses/THIRD-PARTY-LICENSES.txt).
