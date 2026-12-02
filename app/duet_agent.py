#!/usr/bin/env python3
"""Inkling Duet agent: the chat and background tasks, each a run of the same tool loop.

There is one desktop, so runs take turns on it (DESKTOP lock): the chat and every queued task
wait for the run ahead of them. A human takeover (the lease) pauses whichever run holds it.
"""
import asyncio
import json
import os
import re
import secrets
import sys
import time

import aiohttp
from aiohttp import web
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import config  # noqa: E402
import lease  # noqa: E402

config.ensure_dirs()
SOCK_PATH = config.AGENT_SOCK
LLM_URL = config.LLM_URL
MAX_TURNS = 100
MAX_TOTAL_TURNS = 500
MAX_TASKS = 50

# Each brain: where its turns go and the models it offers in the Brain menu.
BRAIN_MODELS = {
    'local': [
        {'id': config.LOCAL_MODEL, 'label': f'{config.LOCAL_MODEL} · local'},
    ],
    'freebuff': [
        {'id': 'freebuff:deepseek', 'label': 'DeepSeek V4.1 Flash · Freebuff'},
    ],
    'agy': [
        {'id': 'agy:gemini-4-hydrogen-medium', 'label': 'Gemini 4 Hydrogen · Antigravity'},
        {'id': 'agy:claude-sonnet-5-5-medium', 'label': 'Claude Sonnet 5.5 · Antigravity'},
        {'id': 'agy:claude-opus-5-5-medium', 'label': 'Claude Opus 5.5 · Antigravity'},
    ],
}
BRIDGE_URLS = {'agy': config.AGY_URL, 'freebuff': config.FREEBUFF_URL}
AVAILABLE_MODELS = [m for brain in config.BRAINS for m in BRAIN_MODELS.get(brain, [])]
DEFAULT_MODEL = config.DEFAULT_BRAIN or (AVAILABLE_MODELS[0]['id'] if AVAILABLE_MODELS else config.LOCAL_MODEL)

SYSTEM_PROMPT = """You are Inkling Duet, an assistant controlling Chrome and desktop apps in an Ubuntu VM (1280x800).
- For casual chat or questions that don't need the browser/VM, reply directly without calling tools.
- For browser/VM tasks: call get_desktop_state first to see the screen. Coordinates are raw screen pixels (x 0..1280, y 0..800), never normalized 0..1000; use delivery_mode='foreground' for clicks/typing, or launch_app(name='google-chrome', urls=[...]) to open URLs.
- Keep working until the entire job is finished. Whenever you finish a question or subtask, call checkpoint(summary) to save progress, compact context, and reset your step counter before moving on to the next one.
- If login/2FA/CAPTCHA is needed, call ask_human so the user can click Take over and Hand back.
- Use run_python for exact math or data processing. Be concise.
- When you reply without tool calls, you may end with one last line `Suggestions: first | second | third`: two or three short replies the user is likely to send next, written as the user would say them."""

TASK_PROMPT = """This is a background task: nobody is watching the chat. Work it through to the end on your own.
Only stop early for something only the person can do (a login, a payment, a choice between options); then say exactly what you need in one or two sentences."""

TOOLS = [
    {"type": "function", "function": {"name": "get_desktop_state", "description": "Screenshot 1280x800 VM", "parameters": {"type": "object", "properties": {}}}},
    {"type": "function", "function": {"name": "click", "description": "Click (x,y)", "parameters": {"type": "object", "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}, "button": {"type": "string", "enum": ["left", "right", "middle"]}, "count": {"type": "integer"}}, "required": ["x", "y"]}}},
    {"type": "function", "function": {"name": "type_text", "description": "Type text", "parameters": {"type": "object", "properties": {"text": {"type": "string"}, "x": {"type": "integer"}, "y": {"type": "integer"}}, "required": ["text"]}}},
    {"type": "function", "function": {"name": "press_key", "description": "Press key", "parameters": {"type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]}}},
    {"type": "function", "function": {"name": "hotkey", "description": "Key combo", "parameters": {"type": "object", "properties": {"keys": {"type": "array", "items": {"type": "string"}}}, "required": ["keys"]}}},
    {"type": "function", "function": {"name": "scroll", "description": "Scroll", "parameters": {"type": "object", "properties": {"direction": {"type": "string", "enum": ["up", "down", "left", "right"]}, "amount": {"type": "integer"}, "x": {"type": "integer"}, "y": {"type": "integer"}}, "required": ["direction"]}}},
    {"type": "function", "function": {"name": "launch_app", "description": "Open app or URLs", "parameters": {"type": "object", "properties": {"name": {"type": "string"}, "urls": {"type": "array", "items": {"type": "string"}}}, "required": ["name"]}}},
    {"type": "function", "function": {"name": "wait", "description": "Wait seconds", "parameters": {"type": "object", "properties": {"seconds": {"type": "number"}}}}},
    {"type": "function", "function": {"name": "run_python", "description": "Run Python 3 for math", "parameters": {"type": "object", "properties": {"code": {"type": "string"}}, "required": ["code"]}}},
    {"type": "function", "function": {"name": "checkpoint", "description": "Save completed milestone/question and reset step counter", "parameters": {"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]}}},
    {"type": "function", "function": {"name": "ask_human", "description": "Pause for human Take over", "parameters": {"type": "object", "properties": {"message": {"type": "string"}}, "required": ["message"]}}},
]

AGY_RESPONSE_SCHEMA = {
    "type": "object",
    "properties": {
        "thought": {"type": "string"},
        "content": {"type": "string"},
        "suggestions": {"type": "array", "items": {"type": "string"}},
        "tool_calls": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "arguments": {"type": "object"},
                },
                "required": ["name", "arguments"],
            },
        },
    },
    "required": ["tool_calls"],
}

# Run statuses. Chat: idle | waiting | running | paused_human | error.
# Task: queued | running | paused_human | needs_input | ready | failed | resolved.
ACTIVE = {'waiting', 'queued', 'running', 'paused_human'}


class Run:
    def __init__(self, kind: str, title: str = '', model: str = DEFAULT_MODEL):
        self.id = 'chat' if kind == 'chat' else 't' + secrets.token_hex(4)
        self.kind = kind
        self.title = title
        self.status = 'idle' if kind == 'chat' else 'queued'
        self.model = model
        self.messages: list = []
        self.events: list = []
        self.next_id = 1
        self.task = None
        self.cancel_requested = False
        self.bridge_conversation_id = None
        self.bridge_sent_count = 0
        self.suggestions: list[str] = []
        self.result = ''
        self.created = time.time()
        self.updated = self.created

    def add_event(self, kind: str, text: str):
        self.events.append({'id': self.next_id, 'ts': time.time(), 'kind': kind, 'text': text})
        self.next_id += 1
        self.updated = time.time()
        if len(self.events) > 300:
            self.events = self.events[-300:]

    def reset_bridge(self):
        self.bridge_conversation_id = None
        self.bridge_sent_count = 0

    def summary(self) -> dict:
        return {'id': self.id, 'title': self.title, 'status': self.status, 'model': self.model,
                'created': self.created, 'updated': self.updated, 'result': self.result[:280],
                'steps': sum(1 for e in self.events if e['kind'] == 'tool')}

    def detail(self) -> dict:
        return {**self.summary(), 'events': self.events, 'suggestions': self.suggestions}


CHAT = Run('chat')
TASKS: dict[str, Run] = {}
DESKTOP = asyncio.Lock()
HOLDER: dict = {'run': None}


def split_suggestions(text: str):
    """Pull a trailing 'Suggestions: a | b | c' line off a reply."""
    m = re.search(r'(?:^|\n)\s*\**suggestions\**\s*:\s*(.+?)\s*$', text, flags=re.I)
    if not m:
        return text, []
    items = [s.strip(' "\'`*-') for s in re.split(r'\s*\|\s*', m.group(1))]
    items = [s for s in items if 0 < len(s) <= 80][:3]
    return text[:m.start()].rstrip(), items


def prune_old_screenshots(messages: list, keep_last: int = 2):
    img_indices = [
        i for i, m in enumerate(messages)
        if isinstance(m.get('content'), list) and any(b.get('type') == 'image_url' for b in m['content'])
    ]
    for i in img_indices[:-keep_last]:
        messages[i]['content'] = [
            {'type': 'text', 'text': '[earlier screenshot omitted]'} if b.get('type') == 'image_url' else b
            for b in messages[i]['content']
        ]


async def wait_if_human_holds(run: Run):
    if not lease.human_holds():
        return False
    run.status = 'paused_human'
    run.add_event('system', 'Paused: you have control. Hand back when you are ready.')
    while lease.human_holds():
        if run.cancel_requested:
            return True
        await asyncio.sleep(1.0)
    run.status = 'running'
    run.add_event('system', 'Control handed back. Resuming.')
    return False


def _extract_b64(data_url: str):
    if not data_url.startswith('data:') or ',' not in data_url:
        return None
    return data_url.split(',', 1)[1]


def _format_tools_for_bridge() -> str:
    lines = []
    for t in TOOLS:
        fn = t['function']
        params = fn.get('parameters', {}).get('properties', {})
        req = set(fn.get('parameters', {}).get('required', []))
        pdesc = ', '.join(f"{k}{'*' if k in req else ''}: {v.get('type', 'any')}" for k, v in params.items())
        lines.append(f"- {fn['name']}({pdesc}): {fn['description']}")
    return '\n'.join(lines)


def _format_msgs_for_bridge(msgs: list):
    parts = []
    latest_b64 = None
    for m in msgs:
        role = m.get('role', 'user')
        content = m.get('content')
        if role == 'tool':
            parts.append(f"Tool result ({m.get('tool_call_id', '')}): {content}")
        elif isinstance(content, list):
            bits = []
            for b in content:
                if b.get('type') == 'text':
                    bits.append(b.get('text', ''))
                elif b.get('type') == 'image_url':
                    b64 = _extract_b64((b.get('image_url') or {}).get('url', ''))
                    if b64:
                        latest_b64 = b64
                        bits.append("Screenshot saved to {SCREENSHOT_PATH} (1280x800). "
                                    "Open that image file and look at it before deciding your next action.")
            parts.append('\n'.join(bits))
        elif role == 'assistant':
            if content:
                parts.append(f"Assistant: {content}")
        else:
            parts.append(f"User: {content}")
    return '\n\n'.join(p for p in parts if p), latest_b64


def system_prompt(run: Run) -> str:
    return SYSTEM_PROMPT + ('\n\n' + TASK_PROMPT if run.kind == 'task' else '')


async def call_bridge(http: aiohttp.ClientSession, run: Run, messages: list):
    """One turn through a CLI-agent bridge (Antigravity or Freebuff): plain-text prompt in, JSON tool calls out."""
    brain, _, sub_model = run.model.partition(':')
    url = BRIDGE_URLS[brain]
    is_new = run.bridge_conversation_id is None
    new_msgs = messages if is_new else messages[run.bridge_sent_count:]
    body_text, screenshot_b64 = _format_msgs_for_bridge(new_msgs)
    shape = ("Return a JSON object with `thought` (brief reasoning), `tool_calls` (list of {name, arguments} to run next, "
             "or [] if done), `content` (your final reply when tool_calls is empty) and `suggestions` (when finished: "
             "two or three short replies the user is likely to send next, else []).")
    if is_new:
        prompt = (
            f"{system_prompt(run)}\n\n"
            "Available Duet VM tools (return these in JSON `tool_calls`, NOT your built-in browser/shell tools):\n"
            f"{_format_tools_for_bridge()}\n\n"
            "IMPORTANT:\n"
            "- Do NOT use your own browser, terminal, web search or file-editing tools to act on the VM; the VM is only reachable through the tool_calls you return.\n"
            "- Only open files when I give you a screenshot PNG path.\n"
            f"- {shape}\n\n{body_text}"
        )
    else:
        prompt = f"{body_text}\n\n{shape}"

    payload = {'prompt': prompt, 'model': sub_model, 'conversation_id': run.bridge_conversation_id,
               'json_schema': AGY_RESPONSE_SCHEMA}
    if screenshot_b64:
        payload['screenshot_b64'] = screenshot_b64
    async with http.post(url, json=payload, timeout=aiohttp.ClientTimeout(total=600)) as resp:
        text = await resp.text()
        if resp.status != 200:
            raise RuntimeError(f'{brain} bridge HTTP {resp.status}: {text[:400]}')
        data = json.loads(text)
    if data.get('conversation_id'):
        run.bridge_conversation_id = data['conversation_id']
    run.bridge_sent_count = len(messages)

    out = data.get('structured_output')
    if not isinstance(out, dict):
        raw = (data.get('response') or '').strip()
        try:
            out = json.loads(raw)
        except json.JSONDecodeError:
            out = {'thought': '', 'content': raw, 'tool_calls': []}

    thought = str(out.get('thought') or '').strip()
    content = str(out.get('content') or '').strip()
    tool_calls = []
    for i, tc in enumerate(out.get('tool_calls') or []):
        if not isinstance(tc, dict) or not tc.get('name'):
            continue
        args = tc.get('arguments') if isinstance(tc.get('arguments'), dict) else {}
        tool_calls.append({'id': f'{brain}_{int(time.time() * 1000)}_{i}', 'type': 'function',
                           'function': {'name': str(tc['name']), 'arguments': json.dumps(args)}})
    msg = {'role': 'assistant', 'content': thought if tool_calls else (content or thought or 'Done.')}
    if tool_calls:
        msg['tool_calls'] = tool_calls
    sugg = [str(s).strip() for s in (out.get('suggestions') or []) if str(s).strip()][:3]
    return {'choices': [{'message': msg}], 'suggestions': sugg}


async def call_llm(http: aiohttp.ClientSession, run: Run, messages: list):
    if run.model.split(':', 1)[0] in BRIDGE_URLS:
        return await call_bridge(http, run, messages)
    prune_old_screenshots(messages)
    payload = {
        'model': run.model,
        'messages': [{'role': 'system', 'content': system_prompt(run)}] + messages,
        'tools': TOOLS,
        'tool_choice': 'auto',
        'max_tokens': 1024,
        'temperature': 0.2,
        'chat_template_kwargs': {'enable_thinking': False},
    }
    async with http.post(LLM_URL, json=payload, timeout=aiohttp.ClientTimeout(total=300)) as resp:
        text = await resp.text()
        if resp.status != 200:
            raise RuntimeError(f'LLM HTTP {resp.status}: {text[:400]}')
        return json.loads(text)


async def execute_mcp_tool(run: Run, mcp_session: ClientSession, name: str, args: dict):
    if name == 'run_python':
        code = str(args.get('code') or '')
        if not code.strip():
            return [{'type': 'text', 'text': 'Error: empty code'}]
        proc = await asyncio.create_subprocess_exec(
            config.PYTHON, '-c', code, cwd=str(config.WORK_DIR),
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        try:
            out_b, err_b = await asyncio.wait_for(proc.communicate(), timeout=15.0)
        except asyncio.TimeoutError:
            proc.kill()
            return [{'type': 'text', 'text': 'Error: Python execution timed out after 15s.'}]
        out = out_b.decode('utf-8', errors='replace')[:8000].strip()
        err = err_b.decode('utf-8', errors='replace')[:4000].strip()
        res_txt = (out + ('\nSTDERR:\n' + err if err else '')).strip()
        return [{'type': 'text', 'text': res_txt or f'(exited {proc.returncode} with no output)'}]

    if name == 'wait':
        secs = max(0.5, min(10.0, float(args.get('seconds', 2))))
        await asyncio.sleep(secs)
        return [{'type': 'text', 'text': f'Waited {secs}s.'}]

    if name == 'ask_human':
        msg = str(args.get('message') or 'Please take over to finish this step, then hand back.')
        run.status = 'paused_human'
        run.add_event('ask', msg)
        while not lease.human_holds():
            if run.cancel_requested:
                return [{'type': 'text', 'text': 'Cancelled by user.'}]
            await asyncio.sleep(0.5)
        while lease.human_holds():
            if run.cancel_requested:
                return [{'type': 'text', 'text': 'Cancelled by user.'}]
            await asyncio.sleep(0.5)
        run.status = 'running'
        run.add_event('system', 'Control handed back. Continuing.')
        return [{'type': 'text', 'text': 'The person finished the step and handed back control. Call get_desktop_state to see the updated screen.'}]

    if await wait_if_human_holds(run):
        return [{'type': 'text', 'text': 'Cancelled by user.'}]

    mcp_args = dict(args)
    if name in ('click', 'double_click', 'right_click', 'type_text', 'press_key', 'hotkey', 'scroll'):
        mcp_args.setdefault('delivery_mode', 'foreground')
        mcp_args.setdefault('scope', 'desktop')
    if name == 'type_text' and 'x' in mcp_args and 'y' in mcp_args:
        await mcp_session.call_tool('click', {'x': mcp_args.pop('x'), 'y': mcp_args.pop('y'),
                                              'delivery_mode': 'foreground', 'scope': 'desktop'})
    if name == 'get_desktop_state':
        mcp_args = {}

    res = await mcp_session.call_tool(name, mcp_args)
    out = []
    for item in res.content:
        if getattr(item, 'type', None) == 'image':
            mime = getattr(item, 'mimeType', 'image/png') or 'image/png'
            out.append({'type': 'image_url', 'image_url': {'url': f'data:{mime};base64,{item.data}'}})
        elif hasattr(item, 'text'):
            out.append({'type': 'text', 'text': item.text})
    return out or [{'type': 'text', 'text': 'ok'}]


async def run_agent_loop(run: Run):
    run.cancel_requested = False
    run.suggestions = []
    if DESKTOP.locked():
        run.status = 'waiting' if run.kind == 'chat' else 'queued'
        holder = HOLDER['run']
        run.add_event('system', f'Waiting for the desktop ({holder.title or "the chat"} is using it).' if holder else 'Waiting for the desktop.')
    last_reply = ''
    asked = False
    try:
        async with DESKTOP:
            HOLDER['run'] = run
            run.status = 'running'
            async with aiohttp.ClientSession() as http:
                cua = config.cua_command('mcp', '--direct')
                async with stdio_client(StdioServerParameters(command=cua[0], args=cua[1:], env=dict(os.environ))) as (r, w):
                    async with ClientSession(r, w) as mcp_session:
                        await mcp_session.initialize()
                        first_user_msg = next((m for m in run.messages if m.get('role') == 'user' and isinstance(m.get('content'), str)), None)
                        turn_in_phase = total_turns = 0
                        while turn_in_phase < MAX_TURNS and total_turns < MAX_TOTAL_TURNS:
                            turn_in_phase += 1
                            total_turns += 1
                            if run.cancel_requested or await wait_if_human_holds(run):
                                run.add_event('system', 'Stopped.')
                                break

                            data = await call_llm(http, run, run.messages)
                            msg = ((data.get('choices') or [{}])[0]).get('message') or {}
                            content = msg.get('content') or ''
                            tool_calls = msg.get('tool_calls') or []
                            sugg = data.get('suggestions') or []
                            if content and not tool_calls:
                                content, parsed = split_suggestions(content)
                                sugg = sugg or parsed

                            assistant_msg = {'role': 'assistant', 'content': content}
                            if tool_calls:
                                assistant_msg['tool_calls'] = tool_calls
                            run.messages.append(assistant_msg)

                            if not tool_calls:
                                if content:
                                    run.add_event('assistant', content)
                                    last_reply = content
                                run.suggestions = sugg
                                break
                            if content:
                                run.add_event('thought', content)

                            for tc in tool_calls:
                                if run.cancel_requested:
                                    break
                                fn = tc.get('function') or {}
                                tname = fn.get('name', '')
                                try:
                                    targs = json.loads(fn.get('arguments') or '{}')
                                except json.JSONDecodeError:
                                    targs = {}
                                run.add_event('tool', f'{tname}({json.dumps(targs)})')
                                if tname == 'ask_human':
                                    asked = True
                                if tname == 'checkpoint':
                                    summary = str(targs.get('summary') or 'Completed milestone.')
                                    run.add_event('system', f'Checkpoint: {summary}')
                                    turn_in_phase = 0
                                    run.reset_bridge()
                                    run.messages = ([first_user_msg] if first_user_msg else []) + [{
                                        'role': 'user',
                                        'content': f'Checkpoint completed: {summary} — Continue with the next part of the job until finished. Call get_desktop_state to see the current screen.',
                                    }]
                                    break
                                try:
                                    result_blocks = await execute_mcp_tool(run, mcp_session, tname, targs)
                                except Exception as exc:
                                    result_blocks = [{'type': 'text', 'text': f'Tool error: {exc}'}]
                                    run.add_event('error', f'{tname} error: {exc}')
                                text_parts = [b['text'] for b in result_blocks if b.get('type') == 'text']
                                img_parts = [b for b in result_blocks if b.get('type') == 'image_url']
                                run.messages.append({'role': 'tool', 'tool_call_id': tc.get('id', ''),
                                                     'content': '\n'.join(text_parts) or ('Screenshot captured.' if img_parts else 'ok')})
                                if img_parts:
                                    run.messages.append({'role': 'user', 'content': [{'type': 'text', 'text': 'Current VM screen (1280x800):'}] + img_parts})
                        else:
                            run.add_event('system', f'Reached {total_turns} steps ({MAX_TURNS} since last checkpoint); send a follow-up to continue.')
        if run.kind == 'chat':
            run.status = 'idle'
        elif run.cancel_requested:
            run.status = 'failed'
            run.result = 'Stopped.'
        else:
            run.result = last_reply or run.result
            needs = last_reply.rstrip().endswith('?') or (asked and not last_reply)
            run.status = 'needs_input' if needs else 'ready'
    except asyncio.CancelledError:
        run.status = 'idle' if run.kind == 'chat' else 'failed'
        run.result = run.result or 'Stopped.'
        run.add_event('system', 'Stopped.')
    except Exception as exc:
        sub = getattr(exc, 'exceptions', None)
        msg = '; '.join(f'{type(e).__name__}: {e}' for e in sub) if sub else f'{type(exc).__name__}: {exc}'
        run.status = 'error' if run.kind == 'chat' else 'failed'
        run.result = msg
        run.add_event('error', msg)
    finally:
        if HOLDER['run'] is run:
            HOLDER['run'] = None
        run.updated = time.time()


def start(run: Run):
    run.task = asyncio.create_task(run_agent_loop(run))


def busy(run: Run) -> bool:
    return bool(run.task and not run.task.done())


def stop(run: Run):
    run.cancel_requested = True
    if busy(run):
        run.task.cancel()


def set_model(run: Run, model: str):
    if model and model != run.model and any(m['id'] == model for m in AVAILABLE_MODELS):
        run.model = model
        run.reset_bridge()


# ---- HTTP API (unix socket; server.py proxies /api/duet/*) ----

def task_or_404(request) -> Run:
    run = TASKS.get(request.match_info['tid'])
    if not run:
        raise web.HTTPNotFound(text='No such task')
    return run


async def body(request) -> dict:
    try:
        data = await request.json()
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


async def handle_state(request):
    holder = HOLDER['run']
    tasks = sorted(TASKS.values(), key=lambda r: r.updated, reverse=True)
    return web.json_response({
        'status': CHAT.status,
        'model': CHAT.model,
        'models': AVAILABLE_MODELS,
        'human_holds': lease.human_holds(),
        'events': CHAT.events,
        'suggestions': CHAT.suggestions,
        'desktop': {'busy': DESKTOP.locked(), 'run': holder.id if holder else None,
                    'title': (holder.title if holder and holder.kind == 'task' else 'Chat') if holder else None},
        'tasks': [t.summary() for t in tasks],
    })


async def handle_send(request):
    data = await body(request)
    prompt = (data.get('prompt') or '').strip()
    if not prompt:
        return web.json_response({'error': 'prompt required'}, status=400)
    if busy(CHAT):
        return web.json_response({'error': 'Duet is still working on the last message; stop it first.'}, status=409)
    set_model(CHAT, str(data.get('model') or '').strip())
    CHAT.messages.append({'role': 'user', 'content': prompt})
    CHAT.add_event('user', prompt)
    start(CHAT)
    return web.json_response({'ok': True, 'status': CHAT.status, 'model': CHAT.model})


async def handle_stop(request):
    stop(CHAT)
    return web.json_response({'ok': True})


async def handle_clear(request):
    stop(CHAT)
    CHAT.messages, CHAT.events, CHAT.suggestions = [], [], []
    CHAT.reset_bridge()
    CHAT.status = 'idle'
    return web.json_response({'ok': True})


async def handle_task_create(request):
    data = await body(request)
    prompt = (data.get('prompt') or '').strip()
    if not prompt:
        return web.json_response({'error': 'prompt required'}, status=400)
    if sum(1 for t in TASKS.values() if t.status != 'resolved') >= MAX_TASKS:
        return web.json_response({'error': f'{MAX_TASKS} open tasks already; resolve some first.'}, status=409)
    title = (data.get('title') or '').strip() or (prompt if len(prompt) <= 60 else prompt[:57].rstrip() + '…')
    run = Run('task', title=title, model=CHAT.model)
    set_model(run, str(data.get('model') or '').strip())
    run.messages.append({'role': 'user', 'content': prompt})
    run.add_event('user', prompt)
    TASKS[run.id] = run
    start(run)
    return web.json_response({'ok': True, 'task': run.summary()})


async def handle_task_get(request):
    return web.json_response(task_or_404(request).detail())


async def handle_task_action(request):
    run = task_or_404(request)
    action = request.match_info['action']
    data = await body(request)
    if action == 'reply':
        prompt = (data.get('prompt') or '').strip()
        if not prompt:
            return web.json_response({'error': 'prompt required'}, status=400)
        if busy(run):
            return web.json_response({'error': 'The task is still working.'}, status=409)
        run.messages.append({'role': 'user', 'content': prompt})
        run.add_event('user', prompt)
        start(run)
    elif action == 'retry':
        if busy(run):
            return web.json_response({'error': 'The task is still working.'}, status=409)
        first = next((m for m in run.messages if m.get('role') == 'user' and isinstance(m.get('content'), str)), None)
        run.messages = [first] if first else []
        run.reset_bridge()
        run.add_event('system', 'Trying again from the start.')
        start(run)
    elif action == 'stop':
        stop(run)
    elif action == 'resolve':
        stop(run)
        run.status = 'resolved'
        run.updated = time.time()
    elif action == 'delete':
        stop(run)
        TASKS.pop(run.id, None)
        return web.json_response({'ok': True})
    else:
        raise web.HTTPNotFound()
    return web.json_response({'ok': True, 'task': run.summary()})


def main():
    if os.path.exists(SOCK_PATH):
        os.unlink(SOCK_PATH)
    app = web.Application()
    app.router.add_get('/state', handle_state)
    app.router.add_post('/send', handle_send)
    app.router.add_post('/stop', handle_stop)
    app.router.add_post('/clear', handle_clear)
    app.router.add_post('/tasks', handle_task_create)
    app.router.add_get('/tasks/{tid}', handle_task_get)
    app.router.add_post('/tasks/{tid}/{action}', handle_task_action)
    web.run_app(app, path=SOCK_PATH, access_log=None)


if __name__ == '__main__':
    main()
