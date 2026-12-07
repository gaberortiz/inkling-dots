#!/usr/bin/env python3
"""LaMakina model router: one OpenAI endpoint on :8084, two engines behind it.

Models in STRATA_MODELS go to a Strata server (started on demand with `strata launch`);
everything else goes to the llama.cpp router, which this script starts as a child on
LLAMA_PORT. Only one engine holds the GPU at a time: before Strata starts, llama.cpp
unloads its model; before llama.cpp gets a request, Strata stops. Strata also stops after
STRATA_IDLE seconds without requests.

Usage: strata_router.py <llama-server argv...>   (its --port is replaced by LLAMA_PORT)
"""
import http.client
import json
import os
import signal
import subprocess
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LISTEN = ("127.0.0.1", int(os.environ.get("ROUTER_PORT", "8084")))
LLAMA_PORT = int(os.environ.get("LLAMA_PORT", "8086"))
STRATA_PORT = int(os.environ.get("STRATA_PORT", "8090"))
STRATA_BIN = os.path.expanduser(os.environ.get("STRATA_BIN", "~/.local/bin/strata"))
STRATA_IDLE = int(os.environ.get("STRATA_IDLE", "300"))
OWN = os.path.expanduser("~/.local/share/strata/own")
# name the clients use -> (strata launch args, model id Strata serves)
STRATA_MODELS = {
    "Qwen4-35B-A3B": (
        ["--model-path", f"{OWN}/qwen4/Qwen4-35B-A3B-UD-IQ3_XXS-00001-of-00002.gguf",
         "--model", "ud-iq3_xxs", "--family", "qwen4-35b-a3b", "--context", os.environ.get("STRATA_CONTEXT", "256k"),
         "--vision", "cpu", "--effort", "off"],
        "qwen4-35b-a3b-ud-iq3_xxs",
    ),
}

lock = threading.Lock()  # serialises engine switches and Strata requests
state = {"strata": None, "last": 0.0}


def log(*a):
    print("[router]", *a, flush=True)


def llama_unload_all():
    try:
        c = http.client.HTTPConnection("127.0.0.1", LLAMA_PORT, timeout=10)
        c.request("GET", "/models")
        data = json.loads(c.getresponse().read() or b"{}")
        for m in data.get("data", []):
            status = m.get("status", {})
            if (status.get("value") if isinstance(status, dict) else status) == "loaded":
                c = http.client.HTTPConnection("127.0.0.1", LLAMA_PORT, timeout=30)
                c.request("POST", "/models/unload", json.dumps({"model": m["id"]}),
                          {"Content-Type": "application/json"})
                c.getresponse().read()
                log("unloaded llama model", m["id"])
    except Exception as e:  # noqa: BLE001
        log("llama unload failed:", e)


def strata_up():
    try:
        c = http.client.HTTPConnection("127.0.0.1", STRATA_PORT, timeout=3)
        c.request("GET", "/v1/models")
        return c.getresponse().status == 200
    except Exception:  # noqa: BLE001
        return False


def strata_stop():
    if state["strata"] or strata_up():
        subprocess.run([STRATA_BIN, "launch", "--stop"], stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
        log("stopped strata", state["strata"])
    state["strata"] = None


def strata_ensure(name):
    if state["strata"] == name and strata_up():
        return
    strata_stop()
    llama_unload_all()
    args, _ = STRATA_MODELS[name]
    log("starting strata for", name)
    # Not a pipe: the server `strata launch` leaves running inherits its output, so a pipe would
    # never reach EOF and this call would hang after a successful start.
    log_path = os.path.expanduser("~/.local/state/strata/router-launch.log")
    with open(log_path, "w") as out:
        r = subprocess.run([STRATA_BIN, "launch", *args, "--tune", "skip", "--access", "local",
                            "--port", str(STRATA_PORT), "--no-api-key", "--yes", "--no-tui"],
                           stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT,
                           timeout=1800)
    if r.returncode != 0 or not strata_up():
        with open(log_path) as f:
            raise RuntimeError("strata failed to start: " + f.read()[-500:])
    state["strata"] = name


def idle_reaper():
    while True:
        time.sleep(15)
        with lock:
            if state["strata"] and time.time() - state["last"] > STRATA_IDLE:
                strata_stop()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _forward(self, port, body):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=3600)
        headers = {k: v for k, v in self.headers.items()
                   if k.lower() not in ("host", "content-length", "connection")}
        c.request(self.command, self.path, body, headers)
        r = c.getresponse()
        self.send_response(r.status)
        chunked = r.getheader("Content-Length") is None
        for k, v in r.getheaders():
            if k.lower() not in ("transfer-encoding", "connection", "content-length"):
                self.send_header(k, v)
        if chunked:
            self.send_header("Transfer-Encoding", "chunked")
        else:
            self.send_header("Content-Length", r.getheader("Content-Length"))
        self.end_headers()
        while True:
            chunk = r.read1(65536) if chunked else r.read(65536)
            if not chunk:
                break
            if chunked:
                self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
            else:
                self.wfile.write(chunk)
            self.wfile.flush()
        if chunked:
            self.wfile.write(b"0\r\n\r\n")

    def _reply(self, obj, status=200):
        msg = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(msg)))
        self.end_headers()
        self.wfile.write(msg)

    def _handle(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else None
        model = None
        payload = None
        if body:
            try:
                payload = json.loads(body)
                model = payload.get("model") if isinstance(payload, dict) else None
            except ValueError:
                payload = None
        path, _, query = self.path.partition("?")
        qmodel = urllib.parse.parse_qs(query).get("model", [None])[0]
        try:
            # llama.cpp web UI (router mode): load/unload and per-model GETs for a Strata model
            # are answered here so llama.cpp never loads that model itself.
            if path in ("/models/load", "/models/unload") and model in STRATA_MODELS:
                with lock:
                    if path.endswith("load") and not path.endswith("unload"):
                        strata_ensure(model)
                        state["last"] = time.time()
                    else:
                        strata_stop()
                return self._reply({"success": True})
            if qmodel in STRATA_MODELS and self.command == "GET":
                with lock:
                    strata_ensure(qmodel)
                    state["last"] = time.time()
                self.path = path
                return self._forward(STRATA_PORT, None)
            if path in ("/models", "/v1/models") and self.command == "GET":
                return self._models(path)
            if model in STRATA_MODELS:
                with lock:
                    strata_ensure(model)
                    state["last"] = time.time()
                    payload["model"] = STRATA_MODELS[model][1]
                    self._forward(STRATA_PORT, json.dumps(payload).encode())
                    state["last"] = time.time()
            else:
                if model and state["strata"]:
                    with lock:
                        strata_stop()
                self._forward(LLAMA_PORT, body)
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as e:  # noqa: BLE001
            msg = json.dumps({"error": {"message": f"router: {e}"}}).encode()
            try:
                self.send_response(502)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(msg)))
                self.end_headers()
                self.wfile.write(msg)
            except OSError:
                pass

    def _models(self, path):
        """llama.cpp's model list, with each Strata model's status set from Strata itself."""
        c = http.client.HTTPConnection("127.0.0.1", LLAMA_PORT, timeout=30)
        c.request("GET", path)
        data = json.loads(c.getresponse().read() or b"{}")
        for m in data.get("data", []):
            if m.get("id") in STRATA_MODELS and isinstance(m.get("status"), dict):
                up = state["strata"] == m["id"]
                m["status"] = {**m["status"], "value": "loaded" if up else "unloaded"}
        return self._reply(data)

    do_GET = do_POST = do_DELETE = do_PUT = _handle


def main():
    argv = sys.argv[1:]
    if "--port" in argv:
        argv[argv.index("--port") + 1] = str(LLAMA_PORT)
    else:
        argv += ["--port", str(LLAMA_PORT)]
    child = subprocess.Popen(argv)

    def shutdown(*_):
        strata_stop()
        child.terminate()
        sys.exit(0)

    signal.signal(signal.SIGTERM, shutdown)
    signal.signal(signal.SIGINT, shutdown)
    threading.Thread(target=idle_reaper, daemon=True).start()
    threading.Thread(target=lambda: (child.wait(), log("llama-server exited"), os._exit(1)),
                     daemon=True).start()
    strata_stop()  # leftover from a previous run
    log(f"listening on {LISTEN[0]}:{LISTEN[1]}, llama on {LLAMA_PORT}, strata on {STRATA_PORT}")
    ThreadingHTTPServer(LISTEN, Handler).serve_forever()


if __name__ == "__main__":
    main()
