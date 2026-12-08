#!/bin/bash
# Update an existing /opt/agent-hub/vm-viewer install (LaMakina) in place from this repository,
# add the Freebuff brain bridge, and restart. Backs up the current app first; roll back with
#   sudo rm -rf /opt/agent-hub/vm-viewer && sudo mv <backup> /opt/agent-hub/vm-viewer && sudo systemctl restart agent-hub-desktop-viewer
set -euo pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
DEST=/opt/agent-hub/vm-viewer
ENV=/etc/inkling-dots.env
# Carry an install from before the rename (inkling-duet) over to the new env file name.
[ -f "$ENV" ] || ! sudo test -f /etc/inkling-duet.env || sudo cp -p /etc/inkling-duet.env "$ENV"
sudo test -f "$ENV" || { echo "Create $ENV first (see deploy/lamakina/inkling-dots.env.example)" >&2; exit 1; }

export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --manifest-path "$REPO/Cargo.toml"

backup=$DEST.bak-$(date +%Y%m%d-%H%M%S)
sudo cp -a "$DEST" "$backup"
echo "Backed up to $backup"
sudo install -m 755 "$REPO/target/release/inkling-dots" "$DEST/inkling-dots"
cd "$REPO/app"
sudo install -m 644 static/index.html static/style.css static/viewer.js static/duet-ui.js static/login.html static/login.css static/login.js static/workers.js "$DEST/static/"
sudo install -d /etc/systemd/system/agent-hub-desktop-viewer.service.d
# The pre-rename drop-in sorts after inkling-dots.conf and would keep starting the old binary.
sudo rm -f /etc/systemd/system/agent-hub-desktop-viewer.service.d/inkling-duet.conf
printf '[Service]\nEnvironmentFile=%s\nExecStart=\nExecStart=%s/inkling-dots\n' "$ENV" "$DEST" | sudo tee /etc/systemd/system/agent-hub-desktop-viewer.service.d/inkling-dots.conf >/dev/null

# Freebuff bridge as your user (it reads your Freebuff sign-in from ~/.config/manicode).
command -v tmux >/dev/null || sudo apt-get install -y tmux
[ -x "$HOME/.local/bin/freebuff" ] || command -v freebuff >/dev/null || npm install -g --prefix "$HOME/.local" freebuff
install -Dm 755 "$REPO/target/release/duet-freebuff-bridge" "$HOME/.local/bin/duet-freebuff-bridge"
install -Dm 755 "$REPO/target/release/duet-agy-bridge" "$HOME/.local/bin/duet-agy-bridge"
mkdir -p "$HOME/.config/systemd/user"
cat > "$HOME/.config/systemd/user/duet-freebuff-bridge.service" <<UNIT
[Unit]
Description=Freebuff (DeepSeek) brain bridge for Inkling Dots
After=network-online.target

[Service]
Environment=PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=$HOME/.local/bin/duet-freebuff-bridge
Restart=on-failure
RestartSec=3
KillMode=control-group

[Install]
WantedBy=default.target
UNIT
install -Dm 755 "$REPO/target/release/duet-code-bridge" "$HOME/.local/bin/duet-code-bridge"
install -Dm 755 "$REPO/target/release/duet-claude-bridge" "$HOME/.local/bin/duet-claude-bridge"
install -Dm 755 "$REPO/target/release/duet-jcode-bridge" "$HOME/.local/bin/duet-jcode-bridge"
cat > "$HOME/.config/systemd/user/duet-claude-bridge.service" <<UNIT
[Unit]
Description=Claude Plan CLI bridge for Inkling Dots
After=network-online.target

[Service]
Environment=PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=$HOME/.local/bin/duet-claude-bridge
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
UNIT
cat > "$HOME/.config/systemd/user/duet-jcode-bridge.service" <<UNIT
[Unit]
Description=J-Code lightweight harness bridge for Inkling Dots
After=network-online.target

[Service]
Environment=PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=$HOME/.local/bin/duet-jcode-bridge
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
UNIT
cat > "$HOME/.config/systemd/user/duet-code-bridge.service" <<UNIT
[Unit]
Description=Remote coding sessions for Inkling Dots
After=network-online.target

[Service]
Environment=PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin
Environment=CODE_ROOTS=$HOME/Projects
ExecStart=$HOME/.local/bin/duet-code-bridge
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
UNIT
systemctl --user daemon-reload
systemctl --user enable --now duet-freebuff-bridge duet-code-bridge duet-claude-bridge duet-jcode-bridge
systemctl --user restart duet-freebuff-bridge duet-code-bridge duet-claude-bridge duet-jcode-bridge
systemctl --user restart duet-agy-bridge 2>/dev/null || true

sudo systemctl daemon-reload
sudo systemctl restart agent-hub-desktop-viewer
sleep 4
systemctl is-active agent-hub-desktop-viewer
curl -fsS http://127.0.0.1:8827/health && echo
[ -s "$HOME/.config/manicode/credentials.json" ] || echo "Next: run 'freebuff login' once so the DeepSeek brain can sign in."

# Extra Docker instances (see README "Multiple instances"). On LaMakina they sit beside the VM one,
# bind the Tailscale IP, reuse the main viewer login, and get their own `tailscale serve` HTTPS port:
#   S=~/.local/share/inkling-dots/instances/work; mkdir -p $S
#   sudo install -m 600 -o $USER /etc/agent-hub/desktop-viewer-auth.json $S/viewer-auth.json
#   DUET_ENV_FILE=/etc/inkling-dots.env ./install.sh --instance work --bind 100.82.231.104
#   tailscale serve --bg --https=8450 http://100.82.231.104:8900
# then add DUET_TAILSCALE_HOST=<machine>.ts.net:8450 and that origin to DUET_ALLOWED_ORIGINS in
# ~/.config/inkling-dots/instances/work.env. Rebuilt binaries reach them on: sudo systemctl restart inkling-dots-work
