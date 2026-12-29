# Installing and operating flanager

This guide is written for both human operators and AI agents deploying,
upgrading, or verifying flanager across a fleet. Follow only the sections that
match each machine's role.

## 1. Choose roles per machine

| Machine role | Binary | Service | Config path |
|---|---|---|---|
| Desktop viewer only | `flanager` | None | `%APPDATA%\flanager\flanager.toml` (Win) / `~/.config/flanager/flanager.toml` (Linux) |
| Windows desktop + local Ryzen sensors | `flanager` | `flanager-sensors` | Same as above (no `agent.toml`) |
| Linux monitored host | `flanager-agent` | `flanager-agent.service` | `/etc/flanager/agent.toml` |
| Windows monitored host | `flanager-agent.exe` | `flanager-agent` | `C:\ProgramData\flanager\agent.toml` |
| WSL2 or VM guest | `flanager-agent` | systemd or foreground | `/etc/flanager/agent.toml` |
| Multi-user desktop (agent + viewer) | `flanager` + `flanager-agent` | One system agent | Shared `/etc/flanager/agent.toml` + per-user `flanager.toml` and client cert |

**Mutual exclusion on Windows:** Do not install `flanager-sensors` on a machine
that already runs `flanager-agent`. Only one Ryzen reader may poll a host.

### Packages or plain binaries

Prefer the packages. They register and restart the service on their own, and
only packaged installations can be updated from the desktop app (section 7).

| Platform | Desktop | Agent |
|---|---|---|
| Windows | `flanager-v<version>-windows-x86_64.msi` | `flanager-agent-v<version>-windows-x86_64.msi` |
| Debian, Ubuntu | `flanager-v<version>-linux-x86_64.deb` | `flanager-agent-v<version>-linux-x86_64.deb` |
| Fedora, RHEL, openSUSE | `flanager-v<version>-linux-x86_64.rpm` | `flanager-agent-v<version>-linux-x86_64.rpm` |

All of them install unattended; sections 3 to 5 have the complete commands. To
download the newest one, with the GitHub CLI:

```sh
gh release download --repo Zi0MIX/flanager --pattern SHA256SUMS \
    --pattern 'flanager-agent-*-linux-x86_64.deb'    # or .rpm, or windows-x86_64.msi
sha256sum --check --ignore-missing SHA256SUMS         # Windows: Get-FileHash
```

- Programs go to `/usr/bin` or `C:\Program Files\flanager`.
- An agent package without a configuration only installs the program. The
  service starts with `flanager-agent agent install`, which can be repeated at
  any time, prints what is wrong and returns an exit code (section 8).
- Moving from a hand-copied binary: install the package over it. The service
  switches to the packaged program; then delete the old copy, on Linux usually
  `/usr/local/bin/flanager-agent`, which would otherwise shadow the new one.
- The packages carry no Authenticode or repository signature. Windows
  SmartScreen warns when someone opens a downloaded MSI, though not when
  `msiexec` runs it, and some `rpm`/`dnf` setups need
  `--nosignature`/`--no-gpgchecks`. Later updates are checked by flanager
  itself.
- Removing a package stops and unregisters the service but keeps the
  configuration and certificates.

## 2. Create certificates (PKI)

Run these commands once on a trusted machine. Keep `ca.key` on that machine
only; never copy `ca.key` to monitored hosts or shared folders.

```sh
# 1. Create the fleet CA (20-year lifetime)
flanager keygen init --out pki

# 2. Issue one server-only certificate per monitored host (10-year lifetime)
flanager keygen node --ca pki --name build-server --out pki/build-server

# 3. Issue one client certificate per desktop viewer (one per user on multi-user hosts)
flanager keygen node --ca pki --name my-desktop --out pki/my-desktop --client
```

Rules:
- `<name>` must be a lowercase DNS label (`a-z`, `0-9`, `-`, `.`) and must
  match `agent.toml` `host_id`, `flanager.toml` `id`, and the certificate SAN.
- Every client certificate signed by the CA can inspect every agent that trusts
  that CA, including process command lines, and can terminate processes where
  `allow_actions = true`.
- Delete temporary staged copies of private keys after deploying them.
- For rotation, prefer a fresh `--out` directory. With `--force`, keygen keeps
  `*.crt.previous` until the key is replaced; run only one keygen at a time.
  There is no per-certificate revocation, a compromised key requires a new CA
  and fresh leaves across the fleet.

## 3. Install a Linux agent

**Warnings:**
- `agent install` rejects config or certificate files writable or owned by any
  user other than `root`.
- `agent install` does not modify `firewalld` or `ufw`. Open TCP 9420 manually
  and restrict it to trusted viewer IPs when possible. TCP carries the
  authenticated connection. Open UDP 9420 for trusted local subnets as well, so
  that viewers find the host by its ID. Without it they can still use an
  address they remember or a DNS name equal to the ID; if there is neither, set
  `endpoints`. This also applies when upgrading from 0.2.2 or older.

With the package and the host's `pki/<host-id>` files in the current directory:

```sh
id=<host-id>
sudo apt-get install -y ./flanager-agent-v*-linux-x86_64.deb   # Debian, Ubuntu
sudo dnf install -y ./flanager-agent-v*-linux-x86_64.rpm       # Fedora, RHEL
sudo install -d -m 755 /etc/flanager
sudo install -m 644 pki/ca.crt pki/$id/node.crt /etc/flanager/
sudo install -m 600 pki/$id/node.key /etc/flanager/
sudo tee /etc/flanager/agent.toml >/dev/null <<EOF
[agent]
host_id = "$id"

[tls]
ca_cert = "ca.crt"
server_cert = "node.crt"
server_key = "node.key"
EOF
sudo flanager-agent agent install
```

`agent install --dry-run` shows what it would do. `examples/agent.toml`
describes every setting. A plain binary works the same way after `sudo install
-m 755 flanager-agent /usr/local/bin/`, but cannot be updated from the desktop
app. From a user-writable directory, `agent install` copies it to
`/usr/local/lib/flanager`.

Optional settings in `/etc/flanager/agent.toml` (they take effect with `sudo
flanager-agent restart`, see section 7):
- `listen = "127.0.0.1:9420"` - accept connections only from this computer, see
  "Agents for this computer only" in section 5.
- `docker_endpoint = "/var/run/docker.sock"` - opt-in Docker metrics. Adds the
  root-equivalent `docker` group to the systemd unit. Set `""` and restart to
  disable and remove the group grant.
- `discoverable = false` - do not answer viewers that look for this host by its
  ID. They then need an address they remember, a DNS name equal to the ID, or
  `endpoints`. Remove the setting before going back to 0.2.2 or older, which
  reject it.
- `full_process_visibility = true` - grants `CAP_DAC_READ_SEARCH` (allows
  reading any file) so other users' per-process disk I/O and GPU usage appear.
- `allow_actions = true` - grants `CAP_KILL` for remote process termination.
- `allow_updates = true` - lets viewers install newer signed releases (section
  7). Needs the deb or rpm package.

The installer creates a `flanager` system user, restricts `node.key` to
`root:flanager`, caps the service at 256 MiB RAM / 64 tasks / 50% CPU, and
waits for systemd readiness. Check startup failures with
`journalctl -u flanager-agent`.

Uninstall with `sudo flanager-agent agent uninstall`. If systemd cannot confirm
the service is inactive, the uninstaller keeps the unit and binary; inspect
`systemctl status flanager-agent` before retrying.

## 4. Install a Windows agent

**Warnings:**
- `agent install` rejects files and directories owned by or writable by
  non-administrators (owners must be `SYSTEM`, `Administrators`, or
  `TrustedInstaller`), including inherited ACLs. Do not run a plain binary from
  `Downloads` or `%TEMP%`.
- `msiexec` returns at once and prints nothing, also on failure. Wait for it and
  check its exit code as below: `0` is success, `3010` success after a restart.
- If running an automated PowerShell script remotely, invoke PowerShell with
  `-ExecutionPolicy Bypass`.

From an elevated PowerShell prompt or SSH session, with the package and the
host's `pki\<host-id>` files in the current directory:

```powershell
$id = "<host-id>"
$dir = "C:\ProgramData\flanager"
$msi = (Resolve-Path flanager-agent-v*-windows-x86_64.msi).Path
$log = "$env:TEMP\flanager-msi.log"
$p = Start-Process msiexec -Wait -PassThru -ArgumentList "/i `"$msi`" /qn /norestart /l*v `"$log`""
if ($p.ExitCode -notin 0, 3010) { throw "msiexec failed: $($p.ExitCode), see $log" }
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item pki\ca.crt, pki\$id\node.crt, pki\$id\node.key $dir
@"
[agent]
host_id = "$id"

[tls]
ca_cert = "ca.crt"
server_cert = "node.crt"
server_key = "node.key"
"@ | Set-Content -Encoding ascii "$dir\agent.toml"
& "C:\Program Files\flanager\flanager-agent.exe" agent install
```

A plain binary works the same way after copying it to
`C:\Program Files\flanager\flanager-agent.exe`, but cannot be updated from the
desktop app.

This registers the `flanager-agent` LocalSystem service (512 MiB / 50% CPU job
limit), restricts `node.key` and `C:\ProgramData\flanager`, adds the `flanager
agent` inbound firewall rules for the configured port (TCP, and UDP from the
local network; none if `listen` is a loopback address), and logs to
`C:\ProgramData\flanager\agent.log` (5 MiB + `.1`).

Uninstall from an elevated prompt with
`& "C:\Program Files\flanager\flanager-agent.exe" agent uninstall`. If deletion
is pending, close Services management tools (`services.msc`) and check Windows
Defender Firewall for any remaining `flanager agent` rule.

## 5. Install the desktop viewer

Install the desktop package as in sections 3 and 4 (`flanager-v*` instead of
`flanager-agent-v*`). It adds a Start menu or application menu entry. A plain
binary belongs in a stable directory, with a launcher you create yourself.

1. Create the config directory and `certs/` subdirectory:
   - Windows: `%APPDATA%\flanager\certs\`
   - Linux: `~/.config/flanager/certs/`
2. Copy `ca.crt`, `client.crt`, and `client.key` into `certs/`.
3. Copy `examples/flanager.toml` to the config directory and configure
   `[[hosts]]`. On the same IPv4 network the `id` is normally enough: the
   viewer asks for it by UDP broadcast, then tries `endpoints`, addresses the
   host reported earlier, and the `id` as a DNS name. Add `endpoints` for
   agents up to 0.2.2, for a first contact over a VPN or from another subnet,
   for a port other than 9420 or a forwarded one, and where UDP is blocked or
   `discoverable` is off.
   - If you maintain a `fleet.json` inventory, run:
     `flanager import-fleet --input fleet.json --output <path-to-flanager.toml>`
     Re-running it updates `[[hosts]]` while preserving `[ui]`, `[tls]`,
     comments, manual hosts, and `linked_guests`.
4. Launch `flanager`. Saving `flanager.toml` reloads hosts and TLS credentials
   while the app is running.

Special cases:
- **Multi-user desktops**: repeat steps 1-3 with a separate `--client`
  certificate for each user account.
- **WSL2 or VM guests**: run `flanager-agent agent --config agent.toml` (or
  systemd if enabled). Tag the guest entry `tags = ["wsl"]`, `["vm"]`, or
  `["docker"]` and list its ID in `linked_guests = [...]` on the parent host. A
  tagged guest whose first endpoint is loopback (`127.0.0.1` or `localhost`)
  automatically links under the local machine.
- **Agents for this computer only**: with `listen = "127.0.0.1:9420"` in
  `agent.toml`, other machines cannot connect to the agent or find it. Apply it
  with `flanager-agent restart` on that machine; on Windows that also removes
  the firewall rules. Viewers on the same machine need `endpoints =
  ["127.0.0.1:9420"]` and a client certificate as usual. A viewer elsewhere can
  still go through SSH: `ssh -N -L 9421:127.0.0.1:9420 <host>` and `endpoints =
  ["127.0.0.1:9421"]`.
- **NVIDIA cards**: flanager loads NVIDIA's library only in a second process of
  its own (`gpu-worker`, on Linux `flanager-gpu`), which comes and goes. Where
  that fails on Windows, all other GPU readings remain and a note says that load
  from CUDA programs may be missing. Compute cards in TCC mode are not shown on
  computers with a battery, which includes a UPS connected by USB.
- **Graphics backend / laptops**: set `WGPU_BACKEND=dx12`, `vulkan`, or `gl` to
  override the default graphics API. Set `max_fps = 30` in `[ui]` on laptops.

## 6. Optional CPU sensors

### Windows x64 Ryzen (PawnIO)

1. Install the signed standard edition of
   [PawnIO 2.2.0](https://github.com/namazso/PawnIO.Setup/releases/tag/2.2.0)
   into an administrator-protected directory.
2. Extract `AMDFamily17.bin` (and `RyzenSMU.bin` for Vermeer extended
   telemetry) from
   [PawnIO.Modules 0.2.12](https://github.com/namazso/PawnIO.Modules/releases/tag/0.2.12)
   into the PawnIO installation directory alongside `PawnIOLib.dll`. Flanager
   verifies pinned SHA-256 digests before loading them.
3. Restart `flanager-agent` or `flanager` so it detects PawnIO at startup.
4. **Desktop-only workstations (no `flanager-agent`)**: stage `flanager.exe` in
   an administrator-protected folder (such as `C:\Program Files\flanager\`) and
   run elevated `flanager.exe sensors install`. Start the desktop unelevated;
   **Local service** in **Hardware > CPU** confirms the source. Remove with
   elevated `flanager.exe sensors uninstall`.

### Linux restricted RAPL powercap counters

Only needed when `/sys/class/powercap` energy files are root-only. Requires
`flanager-agent` (or `flanager`) owned by root; set its path in
`flanager-sensors.service` (`/usr/bin/flanager-agent` when packaged).

```sh
sudo groupadd --system -f flanager-sensors
sudo usermod -aG flanager-sensors <viewer-or-agent-user>
sudo install -m 644 examples/flanager-sensors.socket examples/flanager-sensors.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now flanager-sensors.socket
```

Restart the agent or sign in again to pick up the group membership.

## 7. Change settings, update, upgrade and rollback

### Change agent settings

Edit `agent.toml`, then restart the agent in one of these ways. Each applies
every setting, including those that decide about the privileges of the service
or, on Windows, the firewall:

- On the machine, as root or from an elevated prompt: `flanager-agent restart`,
  or `flanager restart` where only the desktop app is on the `PATH`.
- From a viewer: **Agent > Restart agent** at the top right of the host's page,
  or `flanager restart --host <id>`. Every client certificate of the fleet may
  do this, also with `allow_actions = false`: it only applies what an
  administrator of that machine has written.

If the agent could not start with the new file, it says why and keeps running
with its old settings. From a viewer it also refuses changes after which that
viewer could not connect again (another `host_id`, port or CA, or a `listen`
address it cannot reach). Apply those on the machine itself.

Agents up to 0.2.2 cannot be restarted from a viewer. A plain `systemctl
restart` or reboot applies all settings as well; on Windows it does not adjust
the firewall rules after a change of `listen` or `discoverable`.

If a restart does not happen, look in `journalctl -u flanager-restart` (Linux)
or `C:\ProgramData\flanager\restart.log` (Windows).

### From the desktop app

The app looks for a release at startup and once a day, and never installs one
without a click. **Updates** in the top bar opens the dialog; `flanager update
check` and `flanager update agents [--host <id>]` do the same for agents from a
terminal.

- **This computer**: needs the desktop package. The system asks for
  administrator approval, then the window closes and reopens. An agent package
  on the same machine is updated along with it.
- **Agents**: need the agent package and `allow_updates = true` in
  `agent.toml`. The app sends the package over the existing mTLS connection, so
  agents need no internet access. Agents update one at a time and stop at the
  first failure. If the new version does not start, the machine returns to the
  previous one and reports why.
- Agents of version 0.1 cannot update themselves. Install the package on them
  once, and add `allow_updates` only afterwards: 0.1 rejects unknown settings.

Settings in `flanager.toml`:

```toml
[updates]
check = true      # false: only look when you press "Check now"
source = ""       # empty: the official GitHub releases
```

`source` may be an `https://` address or an absolute directory, such as a
network share, that holds the files of one release including `release.json` and
`release.json.sig`. It need not be trusted.

What protects an update:

- `release.json` lists the SHA-256 of every package and is signed with the
  project's Ed25519 key when a release is built. Viewers, agents and the privileged
  installer each verify it against the key built into the program. Changing a
  published release, a mirror, a viewer or the network traffic is not enough to
  install anything else. The signature vouches for the project's GitHub account:
  someone who can push to its `main` branch can release an update.
- Only versions newer than the installed one are accepted, so a genuine but
  old release cannot be used to bring back a fixed bug.
- `allow_updates` lets every client certificate of the fleet CA choose when to
  install a genuine newer release, not what to install.

Look for problems in `journalctl -u flanager-update` (Linux) or
`C:\Program Files\flanager\updates\install.log` (Windows).

### By hand

Install the newer package over the old one, or for plain binaries:

1. Back up the existing binary before replacing it.
2. Preserve existing `agent.toml`, `flanager.toml`, certificates,
   `allow_actions`, `docker_endpoint`, and firewall rules.
3. On Windows hosts using `flanager-sensors` without the MSI, run `flanager.exe sensors
   uninstall` before replacing the binary and running `sensors install`.
4. Upgrade one host at a time and run `flanager probe` from a viewer after each
   restart before moving to the next host.

## 8. Verify

```sh
# 1. Confirm binary version
flanager-agent --version

# 2. Confirm service state
systemctl is-active flanager-agent          # Linux
sc.exe query flanager-agent                 # Windows

# 3. End-to-end mTLS probe from a viewer host
flanager probe --host <host-id> --detail --count 2
flanager probe --host <host-id> --inspect-pid <pid>

# 4. Windows Ryzen sensor check (if PawnIO is installed)
flanager ryzen
```

Troubleshooting notes:
- `probe` prints the address it used. If a host on the same LAN is only reached
  with `--endpoint` or `endpoints`, nobody answered the search for its ID: check
  that UDP 9420 is open on the agent, that both machines are in the same IPv4
  subnet, and that the Wi-Fi does not isolate its clients. On a viewer whose own
  firewall drops answers to broadcasts (`ufw` does), allow UDP from port 9420 of
  the local subnet.
- If LAN probes succeed and Tailscale probes time out, check your tailnet ACL
  policy for TCP 9420.
- Windows GUI smoke tests fail inside non-interactive SSH sessions; verify the
  desktop window inside a signed-in desktop session.

Exit codes: `0` success, `1` runtime or network error, `2` invalid arguments or
configuration, `3` certificate or TLS failure.
