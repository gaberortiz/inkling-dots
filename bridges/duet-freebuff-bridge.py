#!/usr/bin/env python3
"""Local HTTP bridge that runs Duet turns through Freebuff (DeepSeek) in a hidden tmux pane.

Freebuff is an interactive terminal app with no headless mode, so each Duet conversation gets
one Freebuff session in tmux. A turn writes the prompt (and the VM screenshot) into that
session's folder, types one line asking Freebuff to answer into reply-N.json, and waits for the
file. Freebuff's ads still show in the pane; nothing here hides or strips them.

POST /turn {prompt, conversation_id?, screenshot_b64?} -> {conversation_id, structured_output, response}
POST /reset {conversation_id}    GET /health
"""
import asyncio
import base64
import json
import os
import re
import secrets
import shutil
import time
from pathlib import Path

from aiohttp import web

HOST = os.environ.get('FREEBUFF_BRIDGE_HOST', '127.0.0.1')
PORT = int(os.environ.get('FREEBUFF_BRIDGE_PORT', '8817'))
FREEBUFF_BIN = os.environ.get('FREEBUFF_BIN') or shutil.which('freebuff') or 'freebuff'
WORK_ROOT = Path(os.environ.get('FREEBUFF_WORK_DIR', '/tmp/duet-freebuff'))
# The picker entry to select, matched as a prefix of the line; the trailing bullet keeps
# 'DeepSeek V4.1 Flash' from matching the Fast and Efficient variants.
MODEL = os.environ.get('FREEBUFF_MODEL', 'DeepSeek V4.1 Flash •')
TURN_TIMEOUT = float(os.environ.get('FREEBUFF_TURN_TIMEOUT', '420'))
IDLE_SECONDS = float(os.environ.get('FREEBUFF_IDLE_SECONDS', '1800'))
READY_MARKERS = ('Enter a coding task', 'Add to the current task', '/ for commands')
SESSIONS: dict[str, dict] = {}
LOCK = asyncio.Lock()


async def tmux(*args: str, check: bool = True) -> str:
    proc = await asyncio.create_subprocess_exec('tmux', *args, stdout=asyncio.subprocess.PIPE,
                                                stderr=asyncio.subprocess.PIPE)
    out, err = await proc.communicate()
    if check and proc.returncode != 0:
        raise RuntimeError(f'tmux {args[0]} failed: {err.decode(errors="replace").strip()}')
    return out.decode(errors='replace')


async def pane(name: str) -> str:
    return await tmux('capture-pane', '-p', '-J', '-t', name, check=False)


async def alive(name: str) -> bool:
    proc = await asyncio.create_subprocess_exec('tmux', 'has-session', '-t', name,
                                                stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)
    return await proc.wait() == 0


async def start_session() -> dict:
    conv = 'fb-' + secrets.token_hex(6)
    work = WORK_ROOT / conv
    work.mkdir(parents=True, exist_ok=True)
    (work / 'README.md').write_text('Inkling Duet turn folder. Each turn-N.md is one request; answer only into reply-N.json.\n')
    await tmux('new-session', '-d', '-s', conv, '-x', '200', '-y', '60', '-c', str(work),
               f'{FREEBUFF_BIN} --cwd {work}')
    deadline = time.monotonic() + 90
    text = ''
    while time.monotonic() < deadline:
        text = await pane(conv)
        if any(m in text for m in READY_MARKERS):
            break
        if 'login' in text.lower() and 'freebuff login' in text.lower():
            raise RuntimeError('Freebuff is not signed in on this machine: run `freebuff login` once.')
        await asyncio.sleep(1)
    else:
        await tmux('kill-session', '-t', conv, check=False)
        raise RuntimeError('Freebuff did not become ready in 90s. Last screen:\n' + text[-1500:])
    model = await select_model(conv) if MODEL else status_model(text)
    session = {'id': conv, 'work': work, 'turn': 0, 'last': time.time(), 'model': model}
    SESSIONS[conv] = session
    return session


def status_model(text: str) -> str:
    line = next((l.strip() for l in text.splitlines() if '/model to change' in l), '')
    return line.split('·')[0].strip()


async def select_model(conv: str) -> str:
    """Open /model and walk the cursor to MODEL. The picker marks the current row with '›'."""
    await tmux('send-keys', '-t', conv, '-l', '/model')
    await tmux('send-keys', '-t', conv, 'Enter')
    want = MODEL.strip().lower()
    for _ in range(40):
        await asyncio.sleep(0.4)
        text = await pane(conv)
        cursor = next((l for l in text.splitlines() if '›' in l), '')
        label = cursor.split('›', 1)[1].strip(' │').strip() if cursor else ''
        if label.lower().startswith(want):
            await tmux('send-keys', '-t', conv, 'Enter')
            await asyncio.sleep(1.5)
            return status_model(await pane(conv)) or label
        if cursor:
            await tmux('send-keys', '-t', conv, 'Down')
    await tmux('send-keys', '-t', conv, 'Escape')
    raise RuntimeError(f'Could not find {MODEL!r} in the Freebuff /model picker.')


def parse_reply(raw: str):
    raw = raw.strip()
    if raw.startswith('```'):
        raw = re.sub(r'^```[a-zA-Z]*\n?|```$', '', raw).strip()
    return json.loads(raw)


async def run_turn(session: dict, prompt: str, screenshot_b64: str | None) -> dict:
    session['turn'] += 1
    n = session['turn']
    work: Path = session['work']
    if screenshot_b64:
        shot = work / f'screen-{n}.png'
        shot.write_bytes(base64.b64decode(screenshot_b64))
        prompt = prompt.replace('{SCREENSHOT_PATH}', shot.name)
    (work / f'turn-{n}.md').write_text(prompt)
    reply = work / f'reply-{n}.json'
    line = (f'Read turn-{n}.md and do what it asks. Do not run commands, browse, or edit any other file. '
            f'Write ONLY the JSON object it asks for to reply-{n}.json, then stop.')
    await tmux('send-keys', '-t', session['id'], '-l', line)
    await tmux('send-keys', '-t', session['id'], 'Enter')

    deadline = time.monotonic() + TURN_TIMEOUT
    last_error = ''
    while time.monotonic() < deadline:
        await asyncio.sleep(1.0)
        if not await alive(session['id']):
            raise RuntimeError('Freebuff exited during the turn.')
        if reply.exists() and reply.stat().st_size:
            try:
                data = parse_reply(reply.read_text())
            except (json.JSONDecodeError, UnicodeDecodeError) as exc:
                last_error = str(exc)  # still being written
                continue
            if isinstance(data, dict):
                session['last'] = time.time()
                return data
    raise RuntimeError(f'No reply from Freebuff within {int(TURN_TIMEOUT)}s ({last_error or "no file"}). '
                       'Last screen:\n' + (await pane(session['id']))[-1500:])


async def handle_turn(request):
    data = await request.json()
    prompt = (data.get('prompt') or '').strip()
    if not prompt:
        return web.json_response({'error': 'prompt required'}, status=400)
    conv = (data.get('conversation_id') or '').strip()
    async with LOCK:
        try:
            session = SESSIONS.get(conv)
            if session and not await alive(session['id']):
                SESSIONS.pop(conv, None)
                session = None
            if session is None:
                session = await start_session()
            out = await run_turn(session, prompt, data.get('screenshot_b64'))
        except RuntimeError as exc:
            return web.json_response({'error': str(exc), 'conversation_id': conv or None}, status=502)
    return web.json_response({'conversation_id': session['id'], 'structured_output': out,
                              'response': json.dumps(out), 'model': session['model']})


async def handle_reset(request):
    data = await request.json()
    conv = data.get('conversation_id') or ''
    if conv in SESSIONS:
        await tmux('kill-session', '-t', conv, check=False)
        shutil.rmtree(SESSIONS.pop(conv)['work'], ignore_errors=True)
    return web.json_response({'ok': True})


async def handle_health(request):
    ok = bool(shutil.which('tmux')) and (Path(FREEBUFF_BIN).exists() or bool(shutil.which(FREEBUFF_BIN)))
    return web.json_response({'ok': ok, 'sessions': len(SESSIONS), 'freebuff': FREEBUFF_BIN})


async def reaper(app):
    async def loop():
        while True:
            await asyncio.sleep(60)
            now = time.time()
            for conv, s in list(SESSIONS.items()):
                if now - s['last'] > IDLE_SECONDS and not LOCK.locked():
                    await tmux('kill-session', '-t', conv, check=False)
                    shutil.rmtree(s['work'], ignore_errors=True)
                    SESSIONS.pop(conv, None)
    task = asyncio.create_task(loop())
    yield
    task.cancel()
    for conv in list(SESSIONS):
        await tmux('kill-session', '-t', conv, check=False)


def main():
    WORK_ROOT.mkdir(parents=True, exist_ok=True)
    app = web.Application(client_max_size=16 * 1024 * 1024)
    app.cleanup_ctx.append(reaper)
    app.router.add_get('/health', handle_health)
    app.router.add_post('/turn', handle_turn)
    app.router.add_post('/reset', handle_reset)
    web.run_app(app, host=HOST, port=PORT, access_log=None)


if __name__ == '__main__':
    main()
