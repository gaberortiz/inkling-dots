#!/bin/bash
# Provision the agent's desktop on Ubuntu 24.04: Xfce on a private VNC display :20 that only
# listens on a unix socket, Google Chrome, and cua-driver (the mouse/keyboard/screenshot driver
# the Duet agent talks to over MCP).
#
#   guest-setup.sh install    packages, Chrome, cua-driver, the session script (Docker build + VM)
#   guest-setup.sh services   systemd units for the display and session (VM only; Docker uses entrypoint.sh)
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
USER_NAME=${DUET_GUEST_USER:-hermes}
HOME_DIR=/home/$USER_NAME
CUA_VERSION=${CUA_VERSION:-0.21.0}
CUA_BASE=https://github.com/trycua/cua/releases/download/cua-driver-rs-v$CUA_VERSION

install_all() {
  apt-get update -qq
  apt-get install -y --no-install-recommends \
    sudo openssh-server xfce4-session xfce4-panel xfwm4 xfdesktop4 xfce4-settings xfce4-terminal \
    thunar mousepad dbus-x11 tigervnc-standalone-server xauth x11-utils xdotool at-spi2-core \
    libatspi2.0-0t64 libxtst6 libxdo3 libxkbcommon0 libgtk-3-0t64 imagemagick curl gnupg openssl \
    ca-certificates fonts-dejavu-core fonts-noto-color-emoji fonts-noto-cjk gnome-keyring libsecret-1-0 libgl1 libegl1 python3

  id "$USER_NAME" >/dev/null 2>&1 || useradd -m -s /bin/bash -G sudo,audio,video "$USER_NAME"
  install -d -o "$USER_NAME" -g "$USER_NAME" -m 700 "$HOME_DIR/.agent-desktop" "$HOME_DIR/workspace" \
    "$HOME_DIR/outputs" "$HOME_DIR/.config/autostart"

  # Chrome from Google's signed apt repository.
  curl -fsSL https://dl.google.com/linux/linux_signing_key.pub | gpg --dearmor --yes -o /usr/share/keyrings/google-chrome.gpg
  echo 'deb [arch=amd64 signed-by=/usr/share/keyrings/google-chrome.gpg] https://dl.google.com/linux/chrome/deb/ stable main' \
    > /etc/apt/sources.list.d/google-chrome.list
  apt-get update -qq
  apt-get install -y --no-install-recommends google-chrome-stable
  # One Chrome entry point for the agent, the menu and autostart. --password-store=basic stops the
  # "choose password for new keyring" dialog on first run. Inside a container Chrome's own sandbox
  # cannot create its namespaces, so the container is the sandbox there.
  local extra=''
  if [ -f /.dockerenv ] || [ "${DUET_CONTAINER:-}" = 1 ]; then extra='--no-sandbox --disable-dev-shm-usage'; fi
  cat > /usr/local/bin/google-chrome <<SH
#!/bin/sh
exec /usr/bin/google-chrome-stable --password-store=basic $extra "\$@"
SH
  chmod 755 /usr/local/bin/google-chrome
  sed -i 's#^Exec=/usr/bin/google-chrome-stable#Exec=/usr/local/bin/google-chrome#' /usr/share/applications/google-chrome.desktop
  cat > "$HOME_DIR/.config/autostart/agent-browser.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=Web browser
Exec=google-chrome --no-first-run --no-default-browser-check
Terminal=false
DESKTOP
  chown -R "$USER_NAME:$USER_NAME" "$HOME_DIR/.config"

  # cua-driver, pinned and checked against the release's checksums.
  local tmp asset
  tmp=$(mktemp -d)
  asset=cua-driver-rs-$CUA_VERSION-linux-x86_64.tar.gz
  curl -fsSL -o "$tmp/$asset" "$CUA_BASE/$asset"
  curl -fsSL -o "$tmp/checksums.txt" "$CUA_BASE/checksums.txt"
  (cd "$tmp" && grep " $asset\$" checksums.txt | sha256sum -c -)
  mkdir -p "$tmp/x" /opt/agent-cua
  tar -xzf "$tmp/$asset" -C "$tmp/x"
  bin=$(find "$tmp/x" -type f -name cua-driver | head -1)
  cp -a "$(dirname "$bin")"/. /opt/agent-cua/
  chmod 755 /opt/agent-cua/cua-driver
  rm -rf "$tmp"

  cat > /usr/local/bin/agent-desktop-session <<SCRIPT
#!/bin/bash
set -eu
umask 077
printf '%s\n' "\$DBUS_SESSION_BUS_ADDRESS" > $HOME_DIR/.agent-desktop/dbus-address
exec /usr/bin/startxfce4
SCRIPT
  chmod 755 /usr/local/bin/agent-desktop-session
  install -d -m 0700 -o "$USER_NAME" -g "$USER_NAME" /run/agent-desktop || true
}

xauth_cookie() {
  local cookie
  cookie=$(openssl rand -hex 16)
  rm -f "$HOME_DIR/.agent-desktop/Xauthority"
  runuser -u "$USER_NAME" -- xauth -f "$HOME_DIR/.agent-desktop/Xauthority" add :20 . "$cookie"
  chmod 600 "$HOME_DIR/.agent-desktop/Xauthority"
}

services() {
  xauth_cookie
  cat > /etc/systemd/system/agent-desktop-screen.service <<UNIT
[Unit]
Description=Agent private desktop display
After=network.target
[Service]
User=$USER_NAME
Group=$USER_NAME
RuntimeDirectory=agent-desktop
RuntimeDirectoryMode=0700
Environment=HOME=$HOME_DIR
ExecStartPre=/usr/bin/rm -f $HOME_DIR/.agent-desktop/rfb.sock
ExecStart=/usr/bin/Xtigervnc :20 -geometry 1280x800 -depth 24 -SecurityTypes None -rfbport -1 -rfbunixpath $HOME_DIR/.agent-desktop/rfb.sock -rfbunixmode 0600 -AlwaysShared -AcceptSetDesktopSize=0 -AcceptCutText=0 -SendCutText=0 -nolisten tcp -auth $HOME_DIR/.agent-desktop/Xauthority
Restart=on-failure
RestartSec=3
UMask=0077
[Install]
WantedBy=multi-user.target
UNIT
  cat > /etc/systemd/system/agent-desktop-session.service <<UNIT
[Unit]
Description=Xfce session for the agent desktop
Requires=agent-desktop-screen.service
After=agent-desktop-screen.service
[Service]
User=$USER_NAME
Group=$USER_NAME
Environment=HOME=$HOME_DIR
Environment=DISPLAY=:20
Environment=XAUTHORITY=$HOME_DIR/.agent-desktop/Xauthority
Environment=XDG_RUNTIME_DIR=/run/agent-desktop
Environment=XDG_SESSION_TYPE=x11
ExecStart=/usr/bin/dbus-run-session -- /usr/local/bin/agent-desktop-session
Restart=on-failure
RestartSec=3
UMask=0077
[Install]
WantedBy=multi-user.target
UNIT
  systemctl daemon-reload
  systemctl enable --now qemu-guest-agent 2>/dev/null || true
  systemctl enable agent-desktop-screen agent-desktop-session
  systemctl restart agent-desktop-screen agent-desktop-session
  touch /var/lib/agent-desktop-ready
}

case "${1:-}" in
  install) install_all ;;
  services) services ;;
  xauth) xauth_cookie ;;
  *) echo "usage: $0 install|services|xauth" >&2; exit 2 ;;
esac
