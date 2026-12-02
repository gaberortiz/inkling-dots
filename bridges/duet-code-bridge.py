#!/usr/bin/env python3
"""Remote control for coding agents (Claude Code, Codex, Freebuff, opencode…) on this machine.

Each session is a tmux session running one allow-listed agent CLI in a folder under an allowed
root. The Duet viewer (behind its login and CSRF checks) lists them, shows the live terminal
text, types into them and presses a fixed set of keys. Runs as your user, on 127.0.0.1 only.

Env:
  CODE_ROOTS   allowed project roots, comma separated (default ~/Projects). Empty disables starting sessions.
  CODE_AGENTS  name=command pairs, comma separated (default claude,codex,freebuff,opencode,gemini, each its own name)
  CODE_ALLOW_SHELL=1  also offer a plain bash session
"""
import asyncio
import os
import re
import secrets
import shlex
import shutil
import time
from pathlib import Path

from aiohttp import web

HOST = os.environ.get('CODE_BRIDGE_HOST', '127.0.0.1')
PORT = int(os.environ.get('CODE_BRIDGE_PORT', '8829'))
PREFIX = 'duet-code-'
ROOTS = [Path(os.path.expanduser(p.strip())).resolve()
         for p in os.environ.get('CODE_ROOTS', '~/Projects').split(',') if p.strip()]
DEFAULT_AGENTS = 'claude=claude,codex=codex,freebuff=freebuff,opencode=opencode,gemini=gemini'
AGENTS = {}
for pair in os.environ.get('CODE_AGENTS', DEFAULT_AGENTS).split(','):
    name, _, cmd = pair.partition('=')
    if name.strip():
        AGENTS[name.strip()] = (cmd or name).strip()
if os.environ.get('CODE_ALLOW_SHELL') == '1':
    AGENTS['shell'] = 'bash -l'
KEYS = {'enter': 'Enter', 'esc': 'Escape', 'ctrl-c': 'C-c', 'up': 'Up', 'down': 'Down', 'left': 'Left',
        'right': 'Right', 'tab': 'Tab', 'shift-tab': 'BTab', 'y': 'y', 'n': 'n', 'backspace': 'BSpace',
        '1': '1', '2': '2', '3': '3', '4': '4'}
MENU = re.compile(r'^\s*[❯›>▶]?\s*(\d)[.)]\s+(.{1,60}?)\s*$')


async def tmux(*args: str, check: bool = True) -> str:
    proc = await asyncio.create_subprocess_exec('tmux', *args, stdout=asyncio.subprocess.PIPE,
                                                stderr=asyncio.subprocess.PIPE)
    out, err = await proc.communicate()
    if check and proc.returncode != 0:
        raise web.HTTPBadRequest(text=f'tmux {args[0]}: {err.decode(errors="replace").strip()}')
    return out.decode(errors='replace')


def available_agents() -> list[dict]:
    out = []
    for name, cmd in AGENTS.items():
        exe = shlex.split(cmd)[0]
        if shutil.which(exe) or Path(os.path.expanduser(exe)).is_file():
            out.append({'id': name, 'command': cmd})
    return out


def allowed_dir(raw: str) -> Path:
    if not ROOTS:
        raise web.HTTPForbidden(text='No CODE_ROOTS configured; coding sessions are off.')
    path = Path(os.path.expanduser(raw or str(ROOTS[0]))).resolve()
    if not path.is_dir() or not any(path == r or r in path.parents for r in ROOTS):
        raise web.HTTPForbidden(text=f'{path} is not inside an allowed root ({", ".join(map(str, ROOTS))}).')
    return path


def session_name(request) -> str:
    sid = request.match_info['sid']
    if not re.fullmatch(r'[0-9a-f]{8}', sid):
        raise web.HTTPNotFound()
    return PREFIX + sid


async def list_sessions() -> list[dict]:
    fmt = '#{session_name}\t#{session_created}\t#{session_activity}\t#{@duet_agent}\t#{@duet_dir}\t#{pane_dead}'
    raw = await tmux('list-sessions', '-F', fmt, check=False) if shutil.which('tmux') else ''
    out = []
    for line in raw.splitlines():
        parts = line.split('\t')
        if len(parts) < 6 or not parts[0].startswith(PREFIX):
            continue
        out.append({'id': parts[0][len(PREFIX):], 'agent': parts[3], 'dir': parts[4],
                    'created': int(parts[1] or 0), 'activity': int(parts[2] or 0), 'exited': parts[5] == '1'})
    return sorted(out, key=lambda s: s['activity'], reverse=True)


def prompt_chips(text: str) -> list[dict]:
    """Quick replies for whatever the agent is asking right now (last screenful only)."""
    tail = [l for l in text.splitlines() if l.strip()][-14:]
    chips, seen = [], set()
    for line in tail:
        m = MENU.match(line)
        if m and m.group(1) not in seen:
            seen.add(m.group(1))
            chips.append({'label': f'{m.group(1)}. {m.group(2).strip()}', 'key': m.group(1)})
    joined = '\n'.join(tail).lower()
    if not chips and re.search(r'\(y/n\)|\[y/n\]|yes/no', joined):
        chips += [{'label': 'Yes', 'key': 'y'}, {'label': 'No', 'key': 'n'}]
    if 'esc to' in joined or 'esc to interrupt' in joined:
        chips.append({'label': 'Interrupt (Esc)', 'key': 'esc'})
    return chips[:6]


async def handle_meta(request):
    return web.json_response({'agents': available_agents(), 'roots': [str(r) for r in ROOTS],
                              'projects': projects(), 'keys': list(KEYS)})


def projects() -> list[str]:
    out = []
    for root in ROOTS:
        if root.is_dir():
            out.append(str(root))
            out += sorted(str(p) for p in root.iterdir() if p.is_dir() and not p.name.startswith('.'))[:200]
    return out


async def handle_list(request):
    return web.json_response({'sessions': await list_sessions()})


async def handle_create(request):
    data = await request.json()
    agent = str(data.get('agent') or '')
    if agent not in {a['id'] for a in available_agents()}:
        raise web.HTTPBadRequest(text=f'Unknown or missing agent {agent!r}.')
    folder = allowed_dir(str(data.get('dir') or ''))
    sid = secrets.token_hex(4)
    name = PREFIX + sid
    # remain-on-exit keeps the final screen readable after the agent quits.
    await tmux('new-session', '-d', '-s', name, '-x', '160', '-y', '48', '-c', str(folder), AGENTS[agent])
    await tmux('set-option', '-t', name, '@duet_agent', agent)
    await tmux('set-option', '-t', name, '@duet_dir', str(folder))
    await tmux('set-option', '-t', name, 'remain-on-exit', 'on')
    prompt = str(data.get('prompt') or '').strip()
    if prompt:
        asyncio.create_task(first_prompt(name, prompt))
    return web.json_response({'ok': True, 'id': sid})


async def first_prompt(name: str, prompt: str):
    """Wait for the agent's screen to settle, then type the opening request."""
    last, stable = '', 0
    for _ in range(60):
        await asyncio.sleep(1)
        text = await tmux('capture-pane', '-p', '-t', name, check=False)
        stable = stable + 1 if text == last and text.strip() else 0
        last = text
        if stable >= 2:
            break
    await tmux('send-keys', '-t', name, '-l', prompt, check=False)
    await asyncio.sleep(0.3)
    await tmux('send-keys', '-t', name, 'Enter', check=False)


async def handle_get(request):
    name = session_name(request)
    lines = max(40, min(2000, int(request.query.get('lines', '400'))))
    text = await tmux('capture-pane', '-p', '-J', '-t', name, '-S', f'-{lines}')
    text = text.rstrip('\n')
    return web.json_response({'id': name[len(PREFIX):], 'text': text, 'chips': prompt_chips(text), 'ts': time.time()})


async def handle_input(request):
    name = session_name(request)
    data = await request.json()
    text = str(data.get('text') or '')
    if len(text) > 20000:
        raise web.HTTPBadRequest(text='Message too long.')
    if text:
        await tmux('send-keys', '-t', name, '-l', text)
    if data.get('enter', True):
        await asyncio.sleep(0.15)
        await tmux('send-keys', '-t', name, 'Enter')
    return web.json_response({'ok': True})


async def handle_key(request):
    name = session_name(request)
    data = await request.json()
    key = KEYS.get(str(data.get('key') or ''))
    if not key:
        raise web.HTTPBadRequest(text='Key not allowed.')
    await tmux('send-keys', '-t', name, key)
    return web.json_response({'ok': True})


async def handle_kill(request):
    await tmux('kill-session', '-t', session_name(request), check=False)
    return web.json_response({'ok': True})


async def handle_health(request):
    return web.json_response({'ok': bool(shutil.which('tmux')), 'agents': [a['id'] for a in available_agents()],
                              'roots': [str(r) for r in ROOTS]})


def main():
    app = web.Application(client_max_size=1024 * 1024)
    app.router.add_get('/health', handle_health)
    app.router.add_get('/meta', handle_meta)
    app.router.add_get('/sessions', handle_list)
    app.router.add_post('/sessions', handle_create)
    app.router.add_get('/sessions/{sid}', handle_get)
    app.router.add_post('/sessions/{sid}/input', handle_input)
    app.router.add_post('/sessions/{sid}/key', handle_key)
    app.router.add_post('/sessions/{sid}/kill', handle_kill)
    web.run_app(app, host=HOST, port=PORT, access_log=None)


if __name__ == '__main__':
    main()
