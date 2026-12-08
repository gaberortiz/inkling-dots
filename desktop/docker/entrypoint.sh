#!/bin/bash
# Run the display and the Xfce session as `hermes`, the same two services the VM runs under systemd.
set -euo pipefail
H=/home/hermes
install -d -m 0700 -o hermes -g hermes /run/agent-desktop "$H/.agent-desktop"
/usr/local/sbin/guest-setup.sh xauth
rm -f "$H/.agent-desktop/rfb.sock"
# A restarted container keeps /tmp, and a stale display lock would stop Xtigervnc from starting.
rm -f /tmp/.X20-lock /tmp/.X11-unix/X20
# No Chrome runs yet: a profile lock left by another container (or hostname) would block it.
rm -f "$H"/.config/google-chrome/Singleton{Lock,Cookie,Socket} "$H"/.config/chromium/Singleton{Lock,Cookie,Socket}
runuser -u hermes -- env HOME=$H /usr/bin/Xtigervnc :20 -geometry 1280x800 -depth 24 -SecurityTypes None \
  -rfbport -1 -rfbunixpath $H/.agent-desktop/rfb.sock -rfbunixmode 0600 -AlwaysShared -AcceptSetDesktopSize=0 \
  -AcceptCutText=0 -SendCutText=0 -nolisten tcp -auth $H/.agent-desktop/Xauthority &
for _ in $(seq 1 50); do [ -S "$H/.agent-desktop/rfb.sock" ] && break; sleep 0.2; done
while true; do
  runuser -u hermes -- env HOME=$H DISPLAY=:20 XAUTHORITY=$H/.agent-desktop/Xauthority \
    XDG_RUNTIME_DIR=/run/agent-desktop XDG_SESSION_TYPE=x11 \
    /usr/bin/dbus-run-session -- /usr/local/bin/agent-desktop-session || true
  sleep 3
done
