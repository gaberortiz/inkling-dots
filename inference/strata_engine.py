#!/usr/bin/env python3
"""Strata engine for Inkling Dots' local brain: one OpenAI endpoint, tuned to this machine.

Replaces llama.cpp. On first use it installs Strata (no root, ~/.local), probes the hardware
(graphics cards and their memory, RAM, CPU), derives per-model Strata launch settings from it,
and lets Strata's own tuner measure the fastest engine settings once per machine. The tuning
result is stored by Strata and reused; it is measured again when the hardware changes.

    strata_engine.py serve        the endpoint on 127.0.0.1:8084 (what the systemd unit runs)
    strata_engine.py install      install Strata if missing and check it
    strata_engine.py plan         show the hardware and the settings each model would start with
    strata_engine.py tune [MODEL] start each model once with tuning, then stop (optional warm-up)

Clients send the usual model names (DUET_MODEL); a request for a model that is not running
stops the running one and starts it. Strata stops after STRATA_IDLE seconds without requests.

Settings (environment, all optional):
  ROUTER_HOST/ROUTER_PORT   listen address (127.0.0.1:8084)
  STRATA_PORT               Strata's own port behind the router (8090)
  STRATA_IDLE               idle seconds before the model is unloaded (300, 0 = never)
  STRATA_TUNE               quick | thorough | skip (quick)
  STRATA_CONTEXT            force a context size for every model (e.g. 128k)
  STRATA_PARALLEL           requests at once (1: Dots asks one thing at a time)
  STRATA_TURBO              auto | on | off: Inkling expert skipping when the model does not fit
                            on the card (auto). It changes answers very slightly.
  STRATA_EXTRA_ARGS         extra `strata launch` flags, appended as-is
  STRATA_MODELS_FILE        JSON with model definitions (default ~/.config/inkling-dots/strata-models.json)
  DUET_MODEL_DIR            where the GGUF files are (~/.local/share/llama-hermes/models)
"""
import glob
import hashlib
import http.client
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HOME = os.path.expanduser("~")
LISTEN = (os.environ.get("ROUTER_HOST", "127.0.0.1"), int(os.environ.get("ROUTER_PORT", "8084")))
STRATA_PORT = int(os.environ.get("STRATA_PORT", "8090"))
STRATA_IDLE = int(os.environ.get("STRATA_IDLE", "300"))
STRATA_BIN = os.path.expanduser(os.environ.get("STRATA_BIN", "~/.local/bin/strata"))
INSTALLER = "https://github.com/Niko1221/Strata/releases/latest/download/install.sh"
STATE_DIR = os.path.join(HOME, ".local/state/inkling-dots/strata")
OWN = os.path.join(HOME, ".local/share/strata/own")
MODEL_DIR = os.path.expanduser(os.environ.get("DUET_MODEL_DIR", "~/.local/share/llama-hermes/models"))
MODELS_FILE = os.path.expanduser(
    os.environ.get("STRATA_MODELS_FILE", "~/.config/inkling-dots/strata-models.json"))
GIB = 1024 ** 3

# Name clients use -> files and fixed Strata choices. "kind" selects the tuning rules below.
DEFAULT_MODELS = {
    "Inkling-2-Mini-Uncensored": {
        "kind": "inkling",
        "files": ["Inkling-2-Mini-Uncensored-AD-IQ3_S.gguf", "mmproj-Inkling-2-Mini-Uncensored-F16.gguf"],
        "args": ["--custom-label", "Inkling-2-Mini"],
    },
    "Qwen4-35B-A3B": {
        "kind": "qwen4",
        "files": ["Qwen4-35B-A3B-UD-IQ3_XXS-00001-of-00002.gguf",
                  "Qwen4-35B-A3B-UD-IQ3_XXS-00002-of-00002.gguf", "mmproj-Qwen4-35B-A3B-F16.gguf"],
        # Dots sends enable_thinking=false; start with thinking off to match.
        "args": ["--model", "ud-iq3_xxs", "--family", "qwen4-35b-a3b", "--effort", "off"],
    },
}


def log(*a):
    print("[strata-engine]", *a, flush=True)


# ---- models -------------------------------------------------------------------------------

def load_models():
    models = dict(DEFAULT_MODELS)
    if os.path.exists(MODELS_FILE):
        with open(MODELS_FILE) as f:
            models.update(json.load(f))
    wanted = [m.strip() for m in os.environ.get("DUET_MODEL", "").split(",") if m.strip()]
    if wanted:  # offer what Dots asks for, in its order (the first is the default)
        missing = [m for m in wanted if m not in models]
        if missing:
            log("no Strata definition for", ", ".join(missing), f"(add it to {MODELS_FILE})")
        models = {m: models[m] for m in wanted if m in models} or models
    return models


def model_folder(name, spec):
    """A folder of symlinks holding only this model's files: Strata takes any mmproj it finds
    beside the weights, so models must not share a folder."""
    files = [f if os.path.isabs(os.path.expanduser(f)) else os.path.join(MODEL_DIR, f)
             for f in spec["files"]]
    files = [os.path.expanduser(f) for f in files]
    folder = os.path.join(OWN, re.sub(r"[^A-Za-z0-9._-]", "_", name))
    os.makedirs(folder, exist_ok=True)
    for f in files:
        link = os.path.join(folder, os.path.basename(f))
        if not os.path.exists(f):
            continue
        if os.path.islink(link) and os.readlink(link) != f:
            os.unlink(link)
        if not os.path.lexists(link):
            os.symlink(f, link)
    weights = [f for f in files if "mmproj" not in os.path.basename(f).lower()]
    size = sum(os.path.getsize(f) for f in weights if os.path.exists(f))
    missing = [f for f in files if not os.path.exists(f)]
    return folder, size, missing


# ---- hardware -----------------------------------------------------------------------------

def _read(path):
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return ""


def probe_hardware():
    gpus = []
    if shutil.which("nvidia-smi"):
        try:
            out = subprocess.run(["nvidia-smi", "--query-gpu=name,memory.total",
                                  "--format=csv,noheader,nounits"],
                                 capture_output=True, text=True, timeout=15).stdout
            for line in out.splitlines():
                name, _, mib = line.rpartition(",")
                gpus.append({"vendor": "nvidia", "name": name.strip(),
                             "vram": int(float(mib)) * 1024 ** 2, "integrated": False})
        except (OSError, ValueError, subprocess.SubprocessError):
            pass
    for dev in sorted(glob.glob("/sys/class/drm/card[0-9]*/device")):
        vendor = {"0x1002": "amd", "0x8086": "intel"}.get(_read(f"{dev}/vendor"))
        if not vendor or re.search(r"card\d+-", dev):
            continue
        vram = int(_read(f"{dev}/mem_info_vram_total") or 0)
        gtt = int(_read(f"{dev}/mem_info_gtt_total") or 0)
        # An APU (Radeon 780M/880M...) has a small carve-out and works from shared RAM (GTT).
        integrated = vram < 4 * GIB
        gpus.append({"vendor": vendor, "name": os.path.basename(os.path.dirname(dev)),
                     "vram": vram, "gtt": gtt, "integrated": integrated})
    ram = 0
    for line in _read("/proc/meminfo").splitlines():
        if line.startswith("MemTotal:"):
            ram = int(line.split()[1]) * 1024
    cores = set()
    for cpu in glob.glob("/sys/devices/system/cpu/cpu[0-9]*/topology"):
        cores.add((_read(f"{cpu}/physical_package_id"), _read(f"{cpu}/core_id")))
    return {"gpus": gpus, "ram": ram, "cores": len(cores) or os.cpu_count() or 1,
            "threads": os.cpu_count() or 1}


def main_gpu(hw):
    discrete = [g for g in hw["gpus"] if not g["integrated"]]
    pool = discrete or hw["gpus"]
    return max(pool, key=lambda g: g["vram"], default=None)


def fingerprint(hw):
    key = json.dumps([[g["vendor"], g["vram"]] for g in hw["gpus"]] + [hw["ram"] // GIB, hw["threads"]])
    return hashlib.sha256(key.encode()).hexdigest()[:16]


def size_flag(tokens_k):
    return f"{tokens_k}k"


def plan_args(name, spec, hw, folder, size):
    """Strata launch flags for this model on this machine."""
    gpu = main_gpu(hw)
    vram = gpu["vram"] if gpu and not gpu["integrated"] else 0
    ram = hw["ram"]
    kind = spec.get("kind", "")
    args = ["--model-path", folder, *spec.get("args", [])]
    why = []

    # Several makes of card: use the one with the most memory.
    if gpu and len({g["vendor"] for g in hw["gpus"]}) > 1:
        args += ["--backend", gpu["vendor"]]
        why.append(f"backend {gpu['vendor']} (largest card)")

    # Context: what fits beside the weights. Qwen4 keeps its KV small and its PLE table in RAM.
    ctx = os.environ.get("STRATA_CONTEXT")
    if not ctx:
        if kind == "qwen4":
            ctx = size_flag(256 if (vram >= 24 * GIB or ram >= 60 * GIB) else 128 if ram >= 30 * GIB else 64)
        else:
            ctx = size_flag(128 if vram >= 24 * GIB else 64 if vram >= 8 * GIB or ram >= 30 * GIB else 32)
    args += ["--context", ctx]
    why.append(f"context {ctx}")

    # Conversation memory: smaller formats on smaller cards.
    if vram < 16 * GIB:
        kv = "fp8" if kind == "inkling" else "q4_0"
        args += ["--kv", kv]
        why.append(f"kv {kv} (card under 16 GB)")

    # Picture reader on the card only when there is room for it.
    vision = "gpu" if vram >= 24 * GIB else "cpu"
    args += ["--vision", vision]

    # The draft layer costs ~1 GB VRAM and RAM; drop it on small machines.
    if ram < 24 * GIB or (gpu and gpu["integrated"]):
        args += ["--mtp", "off"]
        why.append("no draft layer (little RAM / shared memory)")
    else:
        args += ["--drafting", "auto"]

    # Inkling reading experts from RAM: skip the least useful ones.
    turbo = os.environ.get("STRATA_TURBO", "auto")
    if kind == "inkling" and gpu and gpu["vendor"] in ("nvidia", "amd"):
        if turbo == "on" or (turbo == "auto" and size > vram * 0.9):
            args.append("--turbo")
            why.append("turbo (model larger than the card)")

    args += ["--parallel", os.environ.get("STRATA_PARALLEL", "1")]
    args += shlex.split(os.environ.get("STRATA_EXTRA_ARGS", ""))
    return args, why


def tune_args(hw):
    tune = os.environ.get("STRATA_TUNE", "quick")
    if tune == "skip":
        return ["--tune", "skip"]
    args = ["--tune", tune]
    stamp = os.path.join(STATE_DIR, "hardware")
    if _read(stamp) not in ("", fingerprint(hw)):
        args.append("--retune")  # new card or RAM: the stored tuning no longer applies
    return args


def remember_hardware(hw):
    os.makedirs(STATE_DIR, exist_ok=True)
    with open(os.path.join(STATE_DIR, "hardware"), "w") as f:
        f.write(fingerprint(hw))


# ---- Strata process -----------------------------------------------------------------------

def ensure_installed():
    if os.access(STRATA_BIN, os.X_OK):
        return
    if not shutil.which("curl"):
        sys.exit("Strata is not installed and curl is missing")
    log("installing Strata from", INSTALLER)
    script = os.path.join(STATE_DIR, "install.sh")
    os.makedirs(STATE_DIR, exist_ok=True)
    subprocess.run(["curl", "-fsSL", "--connect-timeout", "15", "--max-time", "120", INSTALLER,
                    "-o", script], check=True)
    subprocess.run(["sh", script], check=True)
    if not os.access(STRATA_BIN, os.X_OK):
        sys.exit(f"Strata installed, but {STRATA_BIN} is missing (set STRATA_BIN)")


def strata_get(path, timeout=3):
    try:
        c = http.client.HTTPConnection("127.0.0.1", STRATA_PORT, timeout=timeout)
        c.request("GET", path)
        r = c.getresponse()
        return r.status, r.read()
    except Exception:  # noqa: BLE001
        return 0, b""


def strata_up():
    return strata_get("/v1/models")[0] == 200


class Engine:
    def __init__(self):
        self.models = load_models()
        self.hw = probe_hardware()
        self.lock = threading.Lock()
        self.running = None    # client model name being served
        self.served_id = None  # the id Strata serves it under
        self.last = 0.0

    def stop(self):
        if self.running or strata_up():
            subprocess.run([STRATA_BIN, "launch", "--stop"], stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
            log("stopped", self.running)
        self.running = self.served_id = None

    def launch_cmd(self, name):
        spec = self.models[name]
        folder, size, missing = model_folder(name, spec)
        if missing:
            raise RuntimeError(f"{name}: missing model files: {', '.join(missing)}")
        args, why = plan_args(name, spec, self.hw, folder, size)
        cmd = [STRATA_BIN, "launch", *args, *tune_args(self.hw), "--access", "local",
               "--port", str(STRATA_PORT), "--yes", "--no-tui", "--restart"]
        return cmd, why

    def ensure(self, name):
        if self.running == name and strata_up():
            return
        self.stop()
        cmd, why = self.launch_cmd(name)
        log(f"starting {name}: {'; '.join(why) or 'Strata defaults'}")
        os.makedirs(STATE_DIR, exist_ok=True)
        log_path = os.path.join(STATE_DIR, "launch.log")
        # A file, not a pipe: the server `strata launch` leaves behind inherits this output, so a
        # pipe would never reach EOF.
        with open(log_path, "w") as out:
            out.write("$ " + shlex.join(cmd) + "\n")
            out.flush()
            r = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT,
                               timeout=3600)
        if r.returncode != 0 or not strata_up():
            with open(log_path) as f:
                raise RuntimeError("strata failed to start: " + f.read()[-600:])
        remember_hardware(self.hw)
        _, body = strata_get("/v1/models")
        ids = [m.get("id") for m in json.loads(body or b"{}").get("data", [])]
        self.running, self.served_id = name, (ids[0] if ids else name)
        log(f"serving {name} as {self.served_id}")

    def pick(self, requested):
        if requested in self.models:
            return requested
        if self.running:  # unknown or missing name: keep what is loaded
            return self.running
        return next(iter(self.models))

    def reaper(self):
        while STRATA_IDLE > 0:
            time.sleep(15)
            with self.lock:
                if self.running and time.time() - self.last > STRATA_IDLE:
                    self.stop()


ENGINE: Engine = None  # set in serve()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _reply(self, obj, status=200):
        msg = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(msg)))
        self.end_headers()
        self.wfile.write(msg)

    def _forward(self, body):
        c = http.client.HTTPConnection("127.0.0.1", STRATA_PORT, timeout=3600)
        headers = {k: v for k, v in self.headers.items()
                   if k.lower() not in ("host", "content-length", "connection")}
        c.request(self.command, self.path, body, headers)
        r = c.getresponse()
        self.send_response(r.status)
        chunked = r.getheader("Content-Length") is None
        for k, v in r.getheaders():
            if k.lower() not in ("transfer-encoding", "connection", "content-length"):
                self.send_header(k, v)
        self.send_header("Transfer-Encoding", "chunked") if chunked \
            else self.send_header("Content-Length", r.getheader("Content-Length"))
        self.end_headers()
        while True:
            chunk = r.read1(65536) if chunked else r.read(65536)
            if not chunk:
                break
            self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk) if chunked else chunk)
            self.wfile.flush()
        if chunked:
            self.wfile.write(b"0\r\n\r\n")

    def _models(self):
        now = int(time.time())
        return self._reply({"object": "list", "data": [
            {"id": m, "object": "model", "created": now, "owned_by": "strata",
             "status": {"value": "loaded" if ENGINE.running == m else "unloaded"}}
            for m in ENGINE.models]})

    def _handle(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else None
        path = self.path.partition("?")[0]
        try:
            if self.command == "GET" and path in ("/models", "/v1/models"):
                return self._models()
            if self.command == "GET" and path == "/health":
                # Never wakes the engine, so polling does not defeat the idle unload.
                return self._reply({"status": "ok", "running": ENGINE.running})
            payload = None
            if body:
                try:
                    payload = json.loads(body)
                except ValueError:
                    pass
            if not isinstance(payload, dict):  # other GETs (props, metrics): only when running
                if not ENGINE.running:
                    return self._reply({"error": {"message": "no model loaded"}}, 503)
                return self._forward(body)
            with ENGINE.lock:  # one engine, one request at a time
                name = ENGINE.pick(payload.get("model"))
                ENGINE.ensure(name)
                ENGINE.last = time.time()
                payload["model"] = ENGINE.served_id
                self._forward(json.dumps(payload).encode())
                ENGINE.last = time.time()
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as e:  # noqa: BLE001
            log("error:", e)
            try:
                self._reply({"error": {"message": f"strata-engine: {e}"}}, 502)
            except OSError:
                pass

    do_GET = do_POST = do_DELETE = do_PUT = _handle


# ---- commands -----------------------------------------------------------------------------

def describe(hw):
    lines = [f"RAM {hw['ram'] / GIB:.0f} GB, {hw['cores']} cores / {hw['threads']} threads"]
    for g in hw["gpus"]:
        kind = "integrated, shared memory" if g["integrated"] else f"{g['vram'] / GIB:.0f} GB"
        lines.append(f"GPU {g['vendor']} {g['name']} ({kind})")
    if not hw["gpus"]:
        lines.append("no graphics card found: Strata will say whether it can run here")
    return lines


def cmd_plan():
    ensure_installed()
    eng = Engine()
    for line in describe(eng.hw):
        print(line)
    for name in eng.models:
        try:
            cmd, why = eng.launch_cmd(name)
        except RuntimeError as e:
            print(f"\n{name}: {e}")
            continue
        print(f"\n{name}: {'; '.join(why) or 'Strata defaults'}")
        subprocess.run([*cmd, "--plan"], stdin=subprocess.DEVNULL)


def cmd_tune(only):
    ensure_installed()
    eng = Engine()
    for name in eng.models:
        if only and name != only:
            continue
        try:
            eng.ensure(name)
        except RuntimeError as e:
            log(e)
        eng.stop()


def cmd_serve():
    global ENGINE
    ensure_installed()
    ENGINE = Engine()
    for line in describe(ENGINE.hw):
        log(line)

    def shutdown(*_):
        ENGINE.stop()
        sys.exit(0)

    signal.signal(signal.SIGTERM, shutdown)
    signal.signal(signal.SIGINT, shutdown)
    ENGINE.stop()  # leftover from a previous run
    threading.Thread(target=ENGINE.reaper, daemon=True).start()
    log(f"listening on {LISTEN[0]}:{LISTEN[1]}, Strata on {STRATA_PORT}, models: {', '.join(ENGINE.models)}")
    ThreadingHTTPServer(LISTEN, Handler).serve_forever()


def main():
    cmd = sys.argv[1] if len(sys.argv) > 1 else "serve"
    if cmd == "serve":
        cmd_serve()
    elif cmd == "install":
        ensure_installed()
        subprocess.run([STRATA_BIN, "doctor"])
    elif cmd == "plan":
        cmd_plan()
    elif cmd == "tune":
        cmd_tune(sys.argv[2] if len(sys.argv) > 2 else None)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
