#!/bin/sh
# Set up an agent the way INSTALL.md describes, connect to it, remove it.
# For disposable machines (CI): smoke.sh <flanager-agent program> <deb>
set -eu
program=$(realpath "$1") deb=$(realpath "$2")
cd "$(mktemp -d)"
"$program" keygen init --out pki
"$program" keygen node --ca pki --name smoke --out pki/smoke
"$program" keygen node --ca pki --name viewer --out pki/viewer --client
sudo apt-get install -y "$deb"
sudo install -d -m 755 /etc/flanager
sudo install -m 644 pki/ca.crt pki/smoke/node.crt /etc/flanager/
sudo install -m 600 pki/smoke/node.key /etc/flanager/
sudo tee /etc/flanager/agent.toml >/dev/null <<TOML
[agent]
host_id = "smoke"
allow_updates = true

[tls]
ca_cert = "ca.crt"
server_cert = "node.crt"
server_key = "node.key"
TOML
sudo flanager-agent agent install
systemctl is-active flanager-agent flanager-update.path flanager-restart.path
viewer="--host smoke --endpoint 127.0.0.1:9420 --ca pki/ca.crt \
    --cert pki/viewer/client.crt --key pki/viewer/client.key"
flanager-agent probe $viewer --count 2
# Restarts apply settings that change the service, from a viewer and by hand.
unit=/etc/systemd/system/flanager-agent.service
sudo sed -i 's/^allow_updates/allow_actions = true\n&/' /etc/flanager/agent.toml
flanager-agent restart $viewer
grep -q CAP_KILL $unit
sudo sed -i '/^allow_actions/d' /etc/flanager/agent.toml
sudo flanager-agent restart
if grep CAP_KILL $unit; then exit 1; fi
# A file the agent cannot start with changes nothing.
sudo sed -i 's/^allow_updates/nonsense = 1\n&/' /etc/flanager/agent.toml
if flanager-agent restart $viewer || sudo flanager-agent restart; then exit 1; fi
sudo sed -i '/^nonsense/d' /etc/flanager/agent.toml
flanager-agent probe $viewer --count 1
sudo apt-get remove -y flanager-agent
if systemctl is-active flanager-agent; then
    echo "the agent still runs after removal" >&2
    exit 1
fi
test ! -e $unit
test ! -e /etc/systemd/system/flanager-restart.path
