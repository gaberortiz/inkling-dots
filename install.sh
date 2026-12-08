#!/bin/bash
# Inkling Dots installer for Ubuntu/Debian, native or inside WSL2.
#
#   ./install.sh                     everything, Docker desktop, Freebuff brain (the easy path)
#   ./install.sh --backend kvm       the desktop as a KVM VM instead of a container
#   ./install.sh --brains freebuff,local,agy,claude,jcode
#   ./install.sh --bind 0.0.0.0      listen beyond localhost (asks for a viewer password)
#   ./install.sh --code              also run remote coding sessions (Claude Code, Codex…) from the web UI
#   ./install.sh --set-password      (re)set the viewer password
#   ./install.sh --doctor            check an existing install
#   ./install.sh --uninstall         stop and remove the services (keeps your data)
#   ./install.sh --instance NAME [--port N]   add another instance: own desktop, data and port
#   ./install.sh --instances         list instances
#   ./install.sh --remove-instance NAME       stop and remove one instance (keeps its data)
set -euo pipefail
REPO=$(cd "$(dirname "$0")" && pwd)
CONF_DIR=$HOME/.config/inkling-dots
ENV_FILE=${DUET_ENV_FILE:-$CONF_DIR/duet.env}  # DUET_ENV_FILE: base settings kept elsewhere (e.g. /etc)
STATE=$HOME/.local/share/inkling-dots
BIN_DIR=$REPO/target/release

# Move an install made before the rename from Inkling Duet to Inkling Dots.
migrate_old_names() {
  local old_conf=$HOME/.config/inkling-duet old_state=$HOME/.local/share/inkling-duet
  [ -d "$old_conf" ] && [ ! -e "$CONF_DIR" ] && mv "$old_conf" "$CONF_DIR"
  [ -d "$old_state" ] && [ ! -e "$STATE" ] && mv "$old_state" "$STATE"
  if [ -f /etc/systemd/system/inkling-duet.service ]; then
    sudo systemctl disable --now inkling-duet 2>/dev/null || true
    sudo rm -f /etc/systemd/system/inkling-duet.service
    sudo systemctl daemon-reload
  fi
  docker rm -f inkling-duet-desktop 2>/dev/null || true
  return 0
}
BACKEND='' BRAINS='' BIND='' CODE='' ACTION=install INSTANCE='' PORT=''

say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m!!\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31mxx\033[0m %s\n' "$*" >&2; exit 1; }
is_wsl() { grep -qiE 'microsoft|wsl' /proc/version 2>/dev/null; }

while [ $# -gt 0 ]; do
  case $1 in
    --backend) BACKEND=$2; shift 2 ;;
    --brains) BRAINS=$2; shift 2 ;;
    --bind) BIND=$2; shift 2 ;;
    --code) CODE=1; shift ;;
    --set-password) ACTION=password; shift ;;
    --doctor) ACTION=doctor; shift ;;
    --uninstall) ACTION=uninstall; shift ;;
    --instance) ACTION=instance; INSTANCE=$2; shift 2 ;;
    --port) PORT=$2; shift 2 ;;
    --instances) ACTION=instances; shift ;;
    --remove-instance) ACTION=rm_instance; INSTANCE=$2; shift 2 ;;
    -h|--help) sed -n 2,15p "$0"; exit 0 ;;
    *) die "unknown option $1 (see --help)" ;;
  esac
done

env_get() { [ -f "$ENV_FILE" ] && sed -n "s/^$1=//p" "$ENV_FILE" | tail -1 || true; }
env_set() {
  mkdir -p "$CONF_DIR"; touch "$ENV_FILE"; chmod 600 "$ENV_FILE"
  if grep -q "^$1=" "$ENV_FILE"; then sed -i "s#^$1=.*#$1=$2#" "$ENV_FILE"; else echo "$1=$2" >> "$ENV_FILE"; fi
}

set_password() {
  say "Set the viewer login (username duet)"
  [ -x "$BIN_DIR/inkling-dots" ] || die "Build first with: cargo build --release"
  "$BIN_DIR/inkling-dots" --set-password "$STATE/viewer-auth.json" --user duet
}

need_systemd() {
  if [ "$(ps -p 1 -o comm= 2>/dev/null)" != systemd ]; then
    if is_wsl; then
      warn "systemd is off in this WSL distro. Turning it on in /etc/wsl.conf."
      sudo sh -c 'grep -q "^\[boot\]" /etc/wsl.conf 2>/dev/null || printf "\n[boot]\nsystemd=true\n" >> /etc/wsl.conf'
      sudo sed -i 's/^systemd=.*/systemd=true/' /etc/wsl.conf
      die "Run 'wsl --shutdown' in Windows, open Ubuntu again and rerun ./install.sh (windows/install.ps1 does this for you)."
    fi
    die "systemd is required to run the services."
  fi
}

doctor() {
  local ok=0
  check() { if eval "$2" >/dev/null 2>&1; then printf '  \033[32mready\033[0m  %s\n' "$1"; else printf '  \033[31mfix\033[0m    %s — %s\n' "$1" "$3"; ok=1; fi; }
  # shellcheck disable=SC1090
  set -a; [ -f "$ENV_FILE" ] && . "$ENV_FILE"; set +a
  local port=${DUET_BIND_PORT:-8815}
  echo "Inkling Dots doctor"
  check "config $ENV_FILE" "test -f $ENV_FILE" "run ./install.sh"
  check "inkling-dots binary" "test -x $BIN_DIR/inkling-dots" "run ./install.sh"
  check "noVNC" "test -f $REPO/app/static/novnc/core/rfb.js" "run ./install.sh"
  check "viewer service" "systemctl is-active inkling-dots" "sudo journalctl -u inkling-dots -n 50"
  check "viewer answers on :$port" "curl -fsS http://127.0.0.1:$port/health" "sudo journalctl -u inkling-dots -n 50"
  case ${DUET_TRANSPORT:-docker} in
    docker) check "desktop container" "docker exec inkling-dots-desktop test -S /home/hermes/.agent-desktop/rfb.sock" "cd desktop && docker compose -f docker/compose.yml up -d --build" ;;
    ssh) check "desktop VM over ssh" "ssh -F /dev/null -i $STATE/vm_access/guest_access -o BatchMode=yes -o UserKnownHostsFile=$STATE/vm_access/known_hosts ${DUET_SSH_TARGET:-x} test -S /home/hermes/.agent-desktop/rfb.sock" "desktop/kvm/create-vm.sh" ;;
  esac
  case ,${DUET_BRAINS:-freebuff}, in *,freebuff,*)
    check "freebuff bridge" "curl -fsS http://127.0.0.1:8827/health" "sudo systemctl restart duet-freebuff-bridge"
    check "freebuff signed in" "test -s $HOME/.config/manicode/credentials.json" "run: freebuff login" ;; esac
  case ,${DUET_BRAINS:-}, in *,local,*)
    check "local model at ${DUET_LLM_URL:-http://127.0.0.1:8084}" "curl -fsS ${DUET_LLM_URL%/chat/completions}/models" "sudo systemctl restart inkling-dots-strata (inference/README.md)" ;; esac
  if [ -n "${DUET_CODE_URL:-}" ]; then
    check "coding-session bridge" "curl -fsS ${DUET_CODE_URL%/}/health" "sudo systemctl restart duet-code-bridge"
  fi
  case ,${DUET_BRAINS:-}, in *,agy,*)
    check "antigravity bridge" "curl -fsS http://127.0.0.1:8816/health" "sudo systemctl restart duet-agy-bridge" ;; esac
  case ,${DUET_BRAINS:-}, in *,claude,*)
    check "claude plan bridge" "curl -fsS http://127.0.0.1:${CLAUDE_BRIDGE_PORT:-8819}/health" "sudo systemctl restart duet-claude-bridge"
    check "claude CLI" "command -v claude || test -x $HOME/.local/bin/claude" "install Claude Code and run: claude (sign in once)" ;; esac
  case ,${DUET_BRAINS:-}, in *,jcode,*)
    check "j-code bridge" "curl -fsS http://127.0.0.1:${JCODE_BRIDGE_PORT:-8818}/health" "sudo systemctl restart duet-jcode-bridge"
    check "jcode CLI" "command -v jcode || test -x $HOME/.local/bin/jcode" "install jcode onto PATH" ;; esac
  for kv in "OpenRouter:${OPENROUTER_API_KEY:-}" "Gemini:${GEMINI_API_KEY:-${GOOGLE_API_KEY:-}}" "Groq:${GROQ_API_KEY:-}" \
            "GitHub Models:${GITHUB_MODELS_TOKEN:-}" "Mistral:${MISTRAL_API_KEY:-}" "NVIDIA:${NVIDIA_API_KEY:-}" \
            "FreeLLMAPI:${FREELLMAPI_API_KEY:-}" "OmniRoute:${OMNIROUTE_API_KEY:-}"; do
    [ -n "${kv#*:}" ] && printf '  \033[32mon\033[0m     free brain %s (key set)\n' "${kv%%:*}"
  done
  [ -n "${FREELLMAPI_API_KEY:-}" ] && check "FreeLLMAPI on :3001" "curl -fsS http://127.0.0.1:3001/v1/models -H 'Authorization: Bearer $FREELLMAPI_API_KEY'" "start FreeLLMAPI (see README)"
  [ -n "${OMNIROUTE_API_KEY:-}" ] && check "OmniRoute on :20128" "curl -fsS http://127.0.0.1:20128/v1/models -H 'Authorization: Bearer $OMNIROUTE_API_KEY'" "run: omniroute"
  case ,${DUET_BRAINS:-}, in *,ollama,*)
    check "Ollama on :11434" "curl -fsS http://127.0.0.1:11434/api/tags" "install Ollama and run: ollama pull qwen3-vl:8b" ;; esac
  return $ok
}

write_unit() {  # name, description, exec, extra env lines
  sudo tee "/etc/systemd/system/$1.service" >/dev/null <<UNIT
[Unit]
Description=$2
After=network-online.target docker.service libvirtd.service
Wants=network-online.target

[Service]
User=$USER
Group=$(id -gn)
EnvironmentFile=$ENV_FILE
Environment=HOME=$HOME
Environment=PATH=$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin
WorkingDirectory=$REPO
ExecStart=$3
Restart=on-failure
RestartSec=3
UMask=0077

[Install]
WantedBy=multi-user.target
UNIT
}

undo_install() {
  for u in inkling-dots inkling-dots-strata duet-freebuff-bridge duet-agy-bridge duet-claude-bridge duet-jcode-bridge duet-code-bridge; do
    sudo systemctl disable --now "$u" 2>/dev/null || true
    sudo rm -f "/etc/systemd/system/$u.service"
  done
  for f in "$CONF_DIR"/instances/*.env; do
    [ -f "$f" ] || continue
    INSTANCE=$(basename "$f" .env) remove_instance
  done
  sudo systemctl daemon-reload
  docker rm -f inkling-dots-desktop 2>/dev/null || true
  say "Services removed. Your config ($CONF_DIR) and data ($STATE) are kept."
}

do_install() {
  need_systemd
  [ -n "$BACKEND" ] || BACKEND=$(env_get DUET_BACKEND); [ -n "$BACKEND" ] || BACKEND=docker
  [ -n "$BRAINS" ] || BRAINS=$(env_get DUET_BRAINS); [ -n "$BRAINS" ] || BRAINS=freebuff
  [ -n "$BIND" ] || BIND=$(env_get DUET_BIND_HOST); [ -n "$BIND" ] || BIND=127.0.0.1
  case $BACKEND in docker|kvm) ;; *) die "--backend must be docker or kvm" ;; esac
  is_wsl && say "Running inside WSL2: Windows reaches this at http://localhost:8815"

  say "Installing system packages"
  local pkgs=(curl ca-certificates tmux git openssh-client build-essential pkg-config)
  case ,$BRAINS, in *,freebuff,*) command -v npm >/dev/null || pkgs+=(nodejs npm) ;; esac
  if [ "$BACKEND" = docker ]; then
    command -v docker >/dev/null || pkgs+=(docker.io)
    docker compose version >/dev/null 2>&1 || pkgs+=(docker-compose-v2)
  else
    pkgs+=(qemu-system-x86 qemu-utils libvirt-daemon-system virtinst cloud-image-utils ovmf)
  fi
  if command -v apt-get >/dev/null; then
    sudo apt-get update -qq
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${pkgs[@]}"
  elif command -v pacman >/dev/null; then
    # Arch names for the same packages; skip the ones already on PATH.
    local apkgs=(curl ca-certificates tmux git openssh base-devel pkgconf)
    case " ${pkgs[*]} " in *" npm "*) apkgs+=(nodejs npm) ;; esac
    case " ${pkgs[*]} " in *" docker.io "*) apkgs+=(docker) ;; esac
    case " ${pkgs[*]} " in *" docker-compose-v2 "*) apkgs+=(docker-compose) ;; esac
    [ "$BACKEND" = docker ] || apkgs+=(qemu-base libvirt virt-install cloud-image-utils edk2-ovmf)
    sudo pacman -S --needed --noconfirm "${apkgs[@]}"
  else
    die "No apt-get or pacman found; install these yourself and rerun: ${pkgs[*]}"
  fi

  export PATH="$HOME/.cargo/bin:$PATH"
  if [ -x "$BIN_DIR/inkling-dots" ] && [ -x "$BIN_DIR/fetch-novnc" ]; then
    say "Using prebuilt Rust binaries in $BIN_DIR"
  else
    if ! command -v cargo >/dev/null; then
      say "Installing Rust toolchain"
      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
      export PATH="$HOME/.cargo/bin:$PATH"
    fi

    say "Building Rust binaries"
    cargo build --release --manifest-path "$REPO/Cargo.toml"
  fi
  [ -f "$REPO/app/static/novnc/core/rfb.js" ] || (cd "$REPO" && "$BIN_DIR/fetch-novnc")

  migrate_old_names
  mkdir -p "$STATE" "$CONF_DIR"; chmod 700 "$STATE"
  [ -f "$ENV_FILE" ] && sed -i "s/inkling-duet/inkling-dots/g" "$ENV_FILE"
  [ -f "$ENV_FILE" ] || install -m 600 "$REPO/.env.example" "$ENV_FILE"
  env_set DUET_BACKEND "$BACKEND"
  env_set DUET_BRAINS "$BRAINS"
  env_set DUET_BIND_HOST "$BIND"
  env_set DUET_STATE_DIR "$STATE"

  if [ "$BACKEND" = docker ]; then
    say "Building the desktop container (first build downloads ~1.5 GB)"
    sudo systemctl enable --now docker
    getent group docker | grep -qw "$USER" || sudo usermod -aG docker "$USER"
    sudo docker compose -f "$REPO/desktop/docker/compose.yml" up -d --build
    env_set DUET_TRANSPORT docker
  else
    say "Creating the desktop VM"
    sudo systemctl enable --now libvirtd
    sudo virsh -c qemu:///system net-autostart default >/dev/null 2>&1 || true
    sudo virsh -c qemu:///system net-start default >/dev/null 2>&1 || true
    getent group libvirt | grep -qw "$USER" || sudo usermod -aG libvirt,kvm "$USER"
    target=$(sudo -u "$USER" sg libvirt -c "DUET_STATE_DIR=$STATE $REPO/desktop/kvm/create-vm.sh" | tee /dev/stderr | sed -n 's/^DUET_SSH_TARGET=//p' | tail -1)
    [ -n "$target" ] || die "VM creation did not finish; rerun ./install.sh --backend kvm once it is up."
    env_set DUET_TRANSPORT ssh
    env_set DUET_SSH_TARGET "$target"
  fi

  case ,$BRAINS, in *,freebuff,*)
    if ! command -v freebuff >/dev/null && [ ! -x "$HOME/.local/bin/freebuff" ]; then
      say "Installing Freebuff"
      npm install -g --prefix "$HOME/.local" freebuff
    fi
    write_unit duet-freebuff-bridge "Freebuff (DeepSeek) brain bridge for Inkling Dots" "$BIN_DIR/duet-freebuff-bridge"
    ;; esac
  case ,$BRAINS, in *,local,*)
    say "Setting up Strata for the local brain (tuned to this machine on first use)"
    python3 "$REPO/inference/strata_engine.py" install || warn "Strata install failed; see inference/README.md"
    if lspci 2>/dev/null | grep -qiE 'vga.*(amd|ati)|display.*(amd|ati)'; then
      getent group render | grep -qw "$USER" || sudo usermod -aG render,video "$USER"
    fi
    write_unit inkling-dots-strata "Strata local brain for Inkling Dots" "/usr/bin/python3 $REPO/inference/strata_engine.py serve"
    ;; esac
  case ,$BRAINS, in *,agy,*)
    command -v agy >/dev/null || warn "agy (Antigravity CLI) is not on PATH; the agy brain will error until it is installed and signed in."
    write_unit duet-agy-bridge "Antigravity CLI brain bridge for Inkling Dots" "$BIN_DIR/duet-agy-bridge"
    ;; esac
  case ,$BRAINS, in *,claude,*)
    command -v claude >/dev/null || [ -x "$HOME/.local/bin/claude" ] \
      || warn "claude (Claude Code CLI) is not on PATH; the claude brain will error until it is installed and signed in."
    write_unit duet-claude-bridge "Claude Plan CLI bridge for Inkling Dots" "$BIN_DIR/duet-claude-bridge"
    ;; esac
  case ,$BRAINS, in *,jcode,*)
    command -v jcode >/dev/null || [ -x "$HOME/.local/bin/jcode" ] \
      || warn "jcode is not on PATH; the jcode brain will error until it is installed."
    write_unit duet-jcode-bridge "J-Code lightweight harness bridge for Inkling Dots" "$BIN_DIR/duet-jcode-bridge"
    ;; esac
  [ -n "$CODE" ] || CODE=$( [ -n "$(env_get DUET_CODE_URL)" ] && echo 1 || true )
  if [ -n "$CODE" ]; then
    env_set DUET_CODE_URL http://127.0.0.1:8829
    grep -q '^CODE_ROOTS=' "$ENV_FILE" || env_set CODE_ROOTS "$HOME/Projects"
    mkdir -p "$HOME/Projects"
    write_unit duet-code-bridge "Remote coding sessions for Inkling Dots" "$BIN_DIR/duet-code-bridge"
    warn "Coding sessions are on: anyone who can sign in to the viewer can run agent CLIs in $(env_get CODE_ROOTS)."
  fi
  if [ "$BIND" != 127.0.0.1 ] && [ "$BIND" != localhost ] && [ ! -f "$STATE/viewer-auth.json" ]; then
    set_password
  fi
  write_unit inkling-dots "Inkling Dots viewer and agent" "$BIN_DIR/inkling-dots"
  sudo systemctl daemon-reload
  for u in inkling-dots inkling-dots-strata duet-freebuff-bridge duet-agy-bridge duet-claude-bridge duet-jcode-bridge duet-code-bridge; do
    [ -f "/etc/systemd/system/$u.service" ] && sudo systemctl enable --now "$u" && sudo systemctl restart "$u"
  done

  case ,$BRAINS, in *,freebuff,*)
    if [ ! -s "$HOME/.config/manicode/credentials.json" ]; then
      warn "Freebuff needs a one-time sign-in."
      if [ -t 0 ]; then
        read -rp "Sign in to Freebuff now? [Y/n] " a
        [ "${a:-y}" = n ] || PATH=$HOME/.local/bin:$PATH freebuff login
      else
        warn "Run 'freebuff login' once, then it works headless."
      fi
    fi ;; esac

  sleep 2
  echo
  doctor || true
  echo
  say "Open http://localhost:$(env_get DUET_BIND_PORT | grep . || echo 8815) — settings live in $ENV_FILE"
}

# ---- Multiple instances -------------------------------------------------------------------
# Each named instance is its own inkling-dots-NAME service with its own Docker desktop, state dir
# and port. It reads the shared duet.env first (keys, brains), then instances/NAME.env on top.
# Brain bridges are shared.
INST_DIR=$CONF_DIR/instances
clean_name() { printf '%s' "$1" | tr 'A-Z' 'a-z' | tr -c 'a-z0-9\n' '-' | sed 's/^-*//;s/-*$//' | cut -c1-32; }

add_instance() {
  local name; name=$(clean_name "$INSTANCE")
  [ -n "$name" ] && [ "$name" != default ] || die "--instance needs a name like work or research"
  sudo test -f "$ENV_FILE" || die "Run ./install.sh once first (or point DUET_ENV_FILE at your settings); instances build on the main install."
  if [ ! -x "$BIN_DIR/inkling-dots" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
    cargo build --release --manifest-path "$REPO/Cargo.toml"
  fi
  [ -f "$REPO/app/static/novnc/core/rfb.js" ] || (cd "$REPO" && "$BIN_DIR/fetch-novnc")
  [ "$(sudo sed -n 's/^DUET_TRANSPORT=//p' "$ENV_FILE" | tail -1)" != ssh ] || say "The main instance uses a VM; extra instances use a Docker desktop."
  need_systemd
  local env=$INST_DIR/$name.env port=$PORT
  if [ -z "$port" ] && [ -f "$env" ]; then port=$(sed -n 's/^DUET_BIND_PORT=//p' "$env"); fi
  if [ -z "$port" ]; then
    port=8900
    while grep -qs "^DUET_BIND_PORT=$port$" "$INST_DIR"/*.env || ss -ltn 2>/dev/null | grep -q ":$port "; do port=$((port+1)); done
  fi
  [[ $port =~ ^[0-9]+$ ]] || die "--port must be a number"
  local state=$STATE/instances/$name docker=inkling-dots-desktop-$name unit=inkling-dots-$name
  mkdir -p "$INST_DIR" "$state"; chmod 700 "$state"
  install -m 600 /dev/null "$env"
  local bind=${BIND:-127.0.0.1} hosts="localhost:$port,127.0.0.1:$port"
  case $bind in 127.0.0.1|localhost) ;; *) hosts="$bind:$port,$hosts" ;; esac
  # Everything that is per instance, so the shared settings cannot leak one instance's port,
  # desktop, password file or Tailscale name into another.
  cat > "$env" <<ENV
DUET_INSTANCE=$name
DUET_BIND_HOST=$bind
DUET_BIND_PORT=$port
DUET_PUBLIC_HOSTS=$hosts
DUET_STATE_DIR=$state
DUET_AUTH_FILE=$state/viewer-auth.json
DUET_TAILSCALE_HOST=
DUET_TRANSPORT=docker
DUET_DOCKER_NAME=$docker
DUET_GUEST_HOME=/home/hermes
ENV
  case $bind in 127.0.0.1|localhost) ;; *)
    [ -s "$state/viewer-auth.json" ] || "$BIN_DIR/inkling-dots" --set-password "$state/viewer-auth.json" --user duet ;;
  esac
  say "Starting desktop container $docker"
  sudo systemctl enable --now docker
  sudo env DUET_DOCKER_NAME="$docker" docker compose -p "$unit" -f "$REPO/desktop/docker/compose.yml" up -d --build
  write_unit "$unit" "Inkling Dots instance $name" "$BIN_DIR/inkling-dots"
  sudo sed -i "s#^EnvironmentFile=.*#EnvironmentFile=$ENV_FILE\nEnvironmentFile=$env#" "/etc/systemd/system/$unit.service"
  sudo systemctl daemon-reload
  sudo systemctl enable --now "$unit" && sudo systemctl restart "$unit"
  say "Instance $name: http://$bind:$port  (settings: $env, service: $unit)"
}

list_instances() {
  printf '%-16s %-6s %-10s %s\n' NAME PORT SERVICE DESKTOP
  printf '%-16s %-6s %-10s %s\n' default "$(env_get DUET_BIND_PORT | grep . || echo 8815)" \
    "$(systemctl is-active inkling-dots 2>/dev/null)" "$(docker inspect -f '{{.State.Status}}' inkling-dots-desktop 2>/dev/null || echo -)"
  for f in "$INST_DIR"/*.env; do
    [ -f "$f" ] || continue
    local n; n=$(basename "$f" .env)
    printf '%-16s %-6s %-10s %s\n' "$n" "$(sed -n 's/^DUET_BIND_PORT=//p' "$f")" \
      "$(systemctl is-active "inkling-dots-$n" 2>/dev/null)" "$(docker inspect -f '{{.State.Status}}' "inkling-dots-desktop-$n" 2>/dev/null || echo -)"
  done
}

remove_instance() {
  local name; name=$(clean_name "$INSTANCE")
  [ -n "$name" ] && [ "$name" != default ] || die "name the instance to remove (see --instances)"
  sudo systemctl disable --now "inkling-dots-$name" 2>/dev/null || true
  sudo rm -f "/etc/systemd/system/inkling-dots-$name.service"
  sudo systemctl daemon-reload
  docker rm -f "inkling-dots-desktop-$name" 2>/dev/null || true
  rm -f "$INST_DIR/$name.env"
  say "Instance $name removed. Its data in $STATE/instances/$name and Docker volume inkling-dots-${name}_duet-home are kept."
}

case $ACTION in
  install) do_install ;;
  instance) add_instance ;;
  instances) list_instances ;;
  rm_instance) remove_instance ;;
  doctor) doctor ;;
  password) set_password; sudo systemctl restart inkling-dots 2>/dev/null || true ;;
  uninstall) undo_install ;;
esac
