#!/usr/bin/env python3
"""Local HTTP bridge for running Antigravity CLI (agy) turns from duet_agent."""
import asyncio
import base64
import json
import os
from aiohttp import web

import shutil

AGY_BIN = os.environ.get('AGY_BIN') or shutil.which('agy') or os.path.expanduser('~/.local/bin/agy')
WORK_DIR = os.environ.get('AGY_WORK_DIR', '/tmp/duet-agy-work')
SCREEN_PATH = os.path.join(WORK_DIR, 'screen.png')
HOST = os.environ.get('AGY_BRIDGE_HOST', '127.0.0.1')
PORT = int(os.environ.get('AGY_BRIDGE_PORT', '8816'))


def _clean_env():
    env = dict(os.environ)
    for k in ('SSH_CLIENT', 'SSH_TTY', 'SSH_CONNECTION'):
        env.pop(k, None)
    env.setdefault('XDG_RUNTIME_DIR', f'/run/user/{os.getuid()}')
    env.setdefault('DBUS_SESSION_BUS_ADDRESS', f'unix:path=/run/user/{os.getuid()}/bus')
    return env


async def handle_health(request):
    return web.json_response({'ok': True})


async def handle_turn(request):
    data = await request.json()
    prompt = (data.get('prompt') or '').strip()
    model = (data.get('model') or 'gemini-4-hydrogen-medium').strip()
    conv_id = (data.get('conversation_id') or '').strip() or None
    json_schema = data.get('json_schema')
    screenshot_b64 = data.get('screenshot_b64')

    if not prompt:
        return web.json_response({'error': 'prompt required'}, status=400)

    os.makedirs(WORK_DIR, exist_ok=True)
    if screenshot_b64:
        raw = base64.b64decode(screenshot_b64)
        tmp = SCREEN_PATH + '.tmp'
        with open(tmp, 'wb') as f:
            f.write(raw)
        os.replace(tmp, SCREEN_PATH)
        prompt = prompt.replace('{SCREENSHOT_PATH}', SCREEN_PATH)

    cmd = [
        AGY_BIN,
        '-p', prompt,
        '--model', model,
        '--output-format', 'stream-json',
        '--dangerously-skip-permissions',
        '--disable-slash-commands',
    ]
    if conv_id:
        cmd.extend(['--conversation', conv_id])
    if json_schema:
        cmd.extend(['--json-schema', json.dumps(json_schema)])

    proc = await asyncio.create_subprocess_exec(
        *cmd,
        cwd=WORK_DIR,
        env=_clean_env(),
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )

    out_conv_id = conv_id
    structured_output = None
    response_text = ''
    status = None
    error_msg = None

    try:
        while True:
            line = await proc.stdout.readline()
            if not line:
                break
            s = line.decode('utf-8', errors='replace').strip()
            if not s or not s.startswith('{'):
                continue
            try:
                ev = json.loads(s)
            except json.JSONDecodeError:
                continue
            if ev.get('conversation_id') and not out_conv_id:
                out_conv_id = ev['conversation_id']
            if ev.get('event') == 'result':
                res = ev.get('result') or {}
                out_conv_id = res.get('conversation_id') or out_conv_id
                status = res.get('status')
                structured_output = res.get('structured_output')
                response_text = res.get('response') or ''
                if status != 'SUCCESS':
                    error_msg = res.get('error') or response_text or f'agy status={status}'

        stderr_b = await proc.stderr.read()
        rc = await proc.wait()
        if rc != 0 and not error_msg:
            err_s = stderr_b.decode('utf-8', errors='replace').strip()
            error_msg = err_s or f'agy exited with code {rc}'
    except asyncio.CancelledError:
        if proc.returncode is None:
            proc.terminate()
            try:
                await asyncio.wait_for(proc.wait(), timeout=2.0)
            except Exception:
                proc.kill()
        raise

    if error_msg:
        return web.json_response({'error': error_msg, 'conversation_id': out_conv_id}, status=502)

    if structured_output is None and response_text.strip():
        try:
            structured_output = json.loads(response_text.strip())
        except json.JSONDecodeError:
            pass

    return web.json_response({
        'conversation_id': out_conv_id,
        'structured_output': structured_output,
        'response': response_text,
    })


def main():
    app = web.Application(client_max_size=16 * 1024 * 1024)
    app.router.add_get('/health', handle_health)
    app.router.add_post('/turn', handle_turn)
    web.run_app(app, host=HOST, port=PORT, access_log=None)


if __name__ == '__main__':
    main()
