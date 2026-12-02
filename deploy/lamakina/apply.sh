#!/bin/bash
# Update an existing /opt/agent-hub/vm-viewer install (LaMakina) in place from this repository,
# add the Freebuff brain bridge, and restart. Backs up the current app first; roll back with
#   sudo rm -rf /opt/agent-hub/vm-viewer && sudo mv <backup> /opt/agent-hub/vm-viewer && sudo systemctl restart agent-hub-desktop-viewer
set -euo pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
DEST=/opt/agent-hub/vm-viewer
ENV=/etc/inkling-duet.env
[ -f "$ENV" ] || { echo "Create $ENV first (see deploy/lamakina/inkling-duet.env.example)" >&2; exit 1; }

backup=$DEST.bak-$(date +%Y%m%d-%H%M%S)
sudo cp -a "$DEST" "$backup"
echo "Backed up to $backup"
cd "$REPO/app"
sudo install -m 644 config.py server.py hermes_constants.py teaching.py desktop_viewer_auth.py lease.py rfb_filter.py "$DEST/"
sudo install -m 755 duet_agent.py "$DEST/"
sudo install -m 644 static/index.html static/style.css static/viewer.js static/duet-ui.js static/login.html static/login.css static/login.js "$DEST/static/"
sudo install -d /etc/systemd/system/agent-hub-desktop-viewer.service.d
printf '[Service]\nEnvironmentFile=%s\n' "$ENV" | sudo tee /etc/systemd/system/agent-hub-desktop-viewer.service.d/inkling-duet.conf >/dev/null

# Freebuff bridge as your user (it reads your Freebuff sign-in from ~/.config/manicode).
command -v tmux >/dev/null || sudo apt-get install -y tmux
[ -x "$HOME/.local/bin/freebuff" ] || command -v freebuff >/dev/null || npm install -g --prefix "$HOME/.local" freebuff
install -Dm 755 "$REPO/bridges/duet-freebuff-bridge.py" "$HOME/.local/bin/duet-freebuff-bridge"
install -Dm 755 "$REPO/bridges/duet-agy-bridge.py" "$HOME/.local/bin/duet-agy-bridge"
mkdir -p "$HOME/.config/systemd/user"
cat > "$HOME/.config/systemd/user/duet-freebuff-bridge.service" <<UNIT
[Unit]
Description=Freebuff (DeepSeek) brain bridge for Inkling Duet
After=network-online.target

[Service]
Environment=PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=/usr/bin/python3 $HOME/.local/bin/duet-freebuff-bridge
Restart=on-failure
RestartSec=3
KillMode=control-group

[Install]
WantedBy=default.target
UNIT
install -Dm 755 "$REPO/bridges/duet-code-bridge.py" "$HOME/.local/bin/duet-code-bridge"
cat > "$HOME/.config/systemd/user/duet-code-bridge.service" <<UNIT
[Unit]
Description=Remote coding sessions for Inkling Duet
After=network-online.target

[Service]
Environment=PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin
Environment=CODE_ROOTS=$HOME/Projects
ExecStart=/usr/bin/python3 $HOME/.local/bin/duet-code-bridge
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
UNIT
systemctl --user daemon-reload
systemctl --user enable --now duet-freebuff-bridge duet-code-bridge
systemctl --user restart duet-freebuff-bridge duet-code-bridge
systemctl --user restart duet-agy-bridge 2>/dev/null || true

sudo systemctl daemon-reload
sudo systemctl restart agent-hub-desktop-viewer
sleep 4
systemctl is-active agent-hub-desktop-viewer
curl -fsS http://127.0.0.1:8827/health && echo
[ -s "$HOME/.config/manicode/credentials.json" ] || echo "Next: run 'freebuff login' once so the DeepSeek brain can sign in."
