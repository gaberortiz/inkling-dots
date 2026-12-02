"""Inkling Duet settings, read once from the environment (see .env.example).

Every value has a default that works for a single-machine install on 127.0.0.1, which is also
what WSL uses: Windows forwards localhost into the WSL VM, so the browser on Windows opens
http://localhost:8815 and reaches this server.
"""
import os
import shlex
from pathlib import Path


def _env(name: str, default: str) -> str:
    value = os.environ.get(name, '').strip()
    return value or default


def _list(name: str, default: str = '') -> list[str]:
    return [item.strip() for item in _env(name, default).split(',') if item.strip()]


APP_DIR = Path(__file__).resolve().parent

# Where Duet keeps its runtime state: the takeover lease, the agent socket, learned skills.
STATE_DIR = Path(_env('DUET_STATE_DIR', str(Path.home() / '.local/share/inkling-duet')))

# The viewer's HTTP listener.
BIND_HOST = _env('DUET_BIND_HOST', '127.0.0.1')
BIND_PORT = int(_env('DUET_BIND_PORT', '8815'))

# Hosts (host:port, exactly as the browser sends them) this server answers. Origins (scheme://host:port)
# that may post to it. A reverse proxy such as `tailscale serve` adds its own pair here.
PUBLIC_HOSTS = _list('DUET_PUBLIC_HOSTS', f'localhost:{BIND_PORT},127.0.0.1:{BIND_PORT}')
EXTRA_ORIGINS = _list('DUET_ALLOWED_ORIGINS')
FRAME_ANCESTORS = _env('DUET_FRAME_ANCESTORS', "'self'")

# Basic-auth file written by `install.sh` (scrypt hash, never the password). Empty = no password,
# allowed only when the server binds to loopback.
AUTH_FILE = _env('DUET_AUTH_FILE', str(STATE_DIR / 'viewer-auth.json'))

# Optional: trust `tailscale serve` identity headers for this one login on this one host.
TAILSCALE_OWNER = _env('DUET_TAILSCALE_OWNER', '')
TAILSCALE_HOST = _env('DUET_TAILSCALE_HOST', '')
TAILSCALE_SOURCES = set(_list('DUET_TAILSCALE_SOURCES', '127.0.0.1'))

# How the host reaches the desktop: `docker` (a container named DUET_DOCKER_NAME) or `ssh` (the KVM VM).
TRANSPORT = _env('DUET_TRANSPORT', 'docker')
DOCKER_NAME = _env('DUET_DOCKER_NAME', 'inkling-duet-desktop')
SSH_TARGET = _env('DUET_SSH_TARGET', 'hermes@192.168.122.50')
SSH_KEY = _env('DUET_SSH_KEY', str(STATE_DIR / 'vm_access/guest_access'))
SSH_KNOWN_HOSTS = _env('DUET_SSH_KNOWN_HOSTS', str(STATE_DIR / 'vm_access/known_hosts'))
GUEST_HOME = _env('DUET_GUEST_HOME', '/home/hermes')

# Brains.
LLM_URL = _env('DUET_LLM_URL', 'http://127.0.0.1:8084/v1/chat/completions')
LOCAL_MODEL = _env('DUET_MODEL', 'Inkling-2-Mini-Uncensored')
AGY_URL = _env('DUET_AGY_URL', 'http://127.0.0.1:8816/turn')
FREEBUFF_URL = _env('DUET_FREEBUFF_URL', 'http://127.0.0.1:8827/turn')
BRAINS = _list('DUET_BRAINS', 'local,freebuff,agy')
# Remote coding sessions (bridges/duet-code-bridge.py). Empty turns the Code tab off.
CODE_URL = _env('DUET_CODE_URL', '')
DEFAULT_BRAIN = _env('DUET_DEFAULT_BRAIN', '')

PYTHON = _env('DUET_PYTHON', str(Path(os.sys.executable)))
WORK_DIR = Path(_env('DUET_WORK_DIR', str(STATE_DIR / 'work')))
SKILLS_DIR = Path(_env('DUET_SKILLS_DIR', str(STATE_DIR / 'skills/learned')))
AGENT_SOCK = str(STATE_DIR / 'duet-agent.sock')


def guest_command(remote: str) -> list[str]:
    """argv that runs one shell command line inside the desktop, with stdin and stdout attached."""
    if TRANSPORT == 'ssh':
        return ['ssh', '-F', '/dev/null', '-i', SSH_KEY,
                '-o', 'BatchMode=yes', '-o', 'IdentitiesOnly=yes', '-o', 'StrictHostKeyChecking=yes',
                '-o', 'UserKnownHostsFile=' + SSH_KNOWN_HOSTS, '-o', 'ConnectTimeout=10',
                '-o', 'ServerAliveInterval=15', '-o', 'ServerAliveCountMax=2',
                SSH_TARGET, remote]
    if TRANSPORT == 'docker':
        return ['docker', 'exec', '-i', '-u', 'hermes', DOCKER_NAME, 'bash', '-lc', remote]
    raise SystemExit(f'DUET_TRANSPORT must be docker or ssh, not {TRANSPORT!r}')


def cua_command(*args: str) -> list[str]:
    """argv that starts cua-driver inside the desktop against its private display."""
    home = GUEST_HOME
    remote = (f'export DISPLAY=:20 XAUTHORITY={home}/.agent-desktop/Xauthority '
              'XDG_RUNTIME_DIR=/run/agent-desktop CUA_DRIVER_RS_TELEMETRY_ENABLED=0; '
              f'export DBUS_SESSION_BUS_ADDRESS="$(cat {home}/.agent-desktop/dbus-address)"; '
              'exec /opt/agent-cua/cua-driver ' + shlex.join(args))
    return guest_command(remote)


def ensure_dirs() -> None:
    """Create missing folders owner-only; never change the mode of one that already exists."""
    for path in (STATE_DIR, WORK_DIR, SKILLS_DIR):
        if not path.exists():
            path.mkdir(parents=True, mode=0o700)
