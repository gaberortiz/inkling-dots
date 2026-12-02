#!/usr/bin/env python3
"""Persistent Duet-style browser/desktop agent for hermes-desktop KVM VM."""
import asyncio
import base64
import json
import os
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
- Use run_python for exact math or data processing. Be concise."""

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


class DuetState:
    def __init__(self):
        self.status = 'idle'  # idle | running | paused_human | error
        self.model = DEFAULT_MODEL
        self.messages = []
        self.events = []
        self.next_id = 1
        self.run_task = None
        self.cancel_requested = False
        self.agy_conversation_id = None
        self.agy_sent_count = 0

    def add_event(self, kind: str, text: str):
        self.events.append({
            'id': self.next_id,
            'ts': time.time(),
            'kind': kind,
            'text': text,
        })
        self.next_id += 1
        if len(self.events) > 200:
            self.events = self.events[-200:]


STATE = DuetState()


def prune_old_screenshots(messages: list, keep_last: int = 2):
    img_indices = [
        i for i, m in enumerate(messages)
        if isinstance(m.get('content'), list) and any(b.get('type') == 'image_url' for b in m['content'])
    ]
    for i in img_indices[:-keep_last]:
        new_content = []
        for b in messages[i]['content']:
            if b.get('type') == 'image_url':
                new_content.append({'type': 'text', 'text': '[earlier screenshot omitted]'})
            else:
                new_content.append(b)
        messages[i]['content'] = new_content


async def wait_if_human_holds():
    if not lease.human_holds():
        return False
    STATE.status = 'paused_human'
    STATE.add_event('system', 'Paused: human has control. Click "Hand back" when ready to resume.')
    while lease.human_holds():
        if STATE.cancel_requested:
            return True
        await asyncio.sleep(1.0)
    STATE.status = 'running'
    STATE.add_event('system', 'Control handed back — resuming.')
    return False


def _extract_b64(data_url: str):
    if not data_url.startswith('data:') or ',' not in data_url:
        return None
    return data_url.split(',', 1)[1]


def _format_tools_for_agy() -> str:
    lines = []
    for t in TOOLS:
        fn = t['function']
        params = fn.get('parameters', {}).get('properties', {})
        req = set(fn.get('parameters', {}).get('required', []))
        pdesc = ', '.join(
            f"{k}{'*' if k in req else ''}: {v.get('type', 'any')}"
            for k, v in params.items()
        )
        lines.append(f"- {fn['name']}({pdesc}): {fn['description']}")
    return '\n'.join(lines)


def _format_msgs_for_agy(msgs: list):
    parts = []
    latest_b64 = None
    for m in msgs:
        role = m.get('role', 'user')
        content = m.get('content')
        if role == 'tool':
            parts.append(f"Tool result ({m.get('tool_call_id', '')}): {content}")
        elif isinstance(content, list):
            txt_bits = []
            for b in content:
                if b.get('type') == 'text':
                    txt_bits.append(b.get('text', ''))
                elif b.get('type') == 'image_url':
                    url = (b.get('image_url') or {}).get('url', '')
                    b64 = _extract_b64(url)
                    if b64:
                        latest_b64 = b64
                        txt_bits.append(
                            "Screenshot saved to {SCREENSHOT_PATH} (1280x800). "
                            "Open that image file and look at it before deciding your next action."
                        )
            parts.append('\n'.join(txt_bits))
        elif role == 'assistant':
            if content:
                parts.append(f"Assistant: {content}")
        else:
            parts.append(f"User: {content}")
    return '\n\n'.join(p for p in parts if p), latest_b64


async def call_bridge(http: aiohttp.ClientSession, model: str, messages: list):
    """One turn through a CLI-agent bridge (Antigravity or Freebuff): plain-text prompt in, JSON tool calls out."""
    brain, _, agy_model = model.partition(':')
    url = BRIDGE_URLS[brain]
    is_new = STATE.agy_conversation_id is None
    new_msgs = messages if is_new else messages[STATE.agy_sent_count:]
    body_text, screenshot_b64 = _format_msgs_for_agy(new_msgs)

    if is_new:
        prompt = (
            f"{SYSTEM_PROMPT}\n\n"
            "Available Duet VM tools (return these in JSON `tool_calls`, NOT your built-in browser/shell tools):\n"
            f"{_format_tools_for_agy()}\n\n"
            "IMPORTANT:\n"
            "- Do NOT use your own browser, terminal, web search or file-editing tools to act on the VM; the VM is only reachable through the tool_calls you return.\n"
            "- Only open files when I give you a screenshot PNG path.\n"
            "- Return a JSON object with `thought` (brief reasoning), `tool_calls` (list of {name, arguments} to run next, or [] if done), and `content` (your final reply when tool_calls is empty).\n\n"
            f"{body_text}"
        )
    else:
        prompt = (
            f"{body_text}\n\n"
            "Return your next JSON object with `thought`, `tool_calls` (or [] if finished), and `content` (final reply if finished)."
        )

    payload = {
        'prompt': prompt,
        'model': agy_model,
        'conversation_id': STATE.agy_conversation_id,
        'json_schema': AGY_RESPONSE_SCHEMA,
    }
    if screenshot_b64:
        payload['screenshot_b64'] = screenshot_b64
    async with http.post(url, json=payload, timeout=aiohttp.ClientTimeout(total=600)) as resp:
        text = await resp.text()
        if resp.status != 200:
            raise RuntimeError(f'{brain} bridge HTTP {resp.status}: {text[:400]}')
        data = json.loads(text)

    if data.get('conversation_id'):
        STATE.agy_conversation_id = data['conversation_id']
    STATE.agy_sent_count = len(messages)

    out = data.get('structured_output')
    if not isinstance(out, dict):
        raw = (data.get('response') or '').strip()
        try:
            out = json.loads(raw)
        except json.JSONDecodeError:
            out = {'thought': '', 'content': raw, 'tool_calls': []}

    thought = str(out.get('thought') or '').strip()
    content = str(out.get('content') or '').strip()
    raw_tcs = out.get('tool_calls') or []

    tool_calls = []
    for i, tc in enumerate(raw_tcs):
        if not isinstance(tc, dict) or not tc.get('name'):
            continue
        args = tc.get('arguments')
        if not isinstance(args, dict):
            args = {}
        tool_calls.append({
            'id': f'{brain}_{int(time.time() * 1000)}_{i}',
            'type': 'function',
            'function': {
                'name': str(tc['name']),
                'arguments': json.dumps(args),
            },
        })

    msg = {
        'role': 'assistant',
        'content': thought if tool_calls else (content or thought or 'Done.'),
    }
    if tool_calls:
        msg['tool_calls'] = tool_calls
    return {'choices': [{'message': msg}]}


async def call_llm(http: aiohttp.ClientSession, model: str, messages: list):
    if model.split(':', 1)[0] in BRIDGE_URLS:
        return await call_bridge(http, model, messages)
    prune_old_screenshots(messages)
    payload = {
        'model': model,
        'messages': [{'role': 'system', 'content': SYSTEM_PROMPT}] + messages,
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


async def execute_mcp_tool(mcp_session: ClientSession, name: str, args: dict):
    if name == 'run_python':
        code = str(args.get('code') or '')
        if not code.strip():
            return [{'type': 'text', 'text': 'Error: empty code'}]
        proc = await asyncio.create_subprocess_exec(
            config.PYTHON, '-c', code,
            cwd=str(config.WORK_DIR),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        try:
            out_b, err_b = await asyncio.wait_for(proc.communicate(), timeout=15.0)
        except asyncio.TimeoutError:
            proc.kill()
            return [{'type': 'text', 'text': 'Error: Python execution timed out after 15s.'}]
        out = out_b.decode('utf-8', errors='replace')[:8000]
        err = err_b.decode('utf-8', errors='replace')[:4000]
        res_txt = out.strip()
        if err.strip():
            res_txt = (res_txt + '\nSTDERR:\n' + err.strip()).strip()
        return [{'type': 'text', 'text': res_txt or f'(exited {proc.returncode} with no output)'}]

    if name == 'wait':
        secs = max(0.5, min(10.0, float(args.get('seconds', 2))))
        await asyncio.sleep(secs)
        return [{'type': 'text', 'text': f'Waited {secs}s.'}]

    if name == 'ask_human':
        msg = str(args.get('message') or 'Please click "Take over" to complete this step, then click "Hand back".')
        STATE.status = 'paused_human'
        STATE.add_event('assistant', msg)
        if not lease.human_holds():
            while not lease.human_holds():
                if STATE.cancel_requested:
                    return [{'type': 'text', 'text': 'Cancelled by user.'}]
                await asyncio.sleep(0.5)
        while lease.human_holds():
            if STATE.cancel_requested:
                return [{'type': 'text', 'text': 'Cancelled by user.'}]
            await asyncio.sleep(0.5)
        STATE.status = 'running'
        STATE.add_event('system', 'Human handed back control — continuing.')
        return [{'type': 'text', 'text': 'Human completed the step and handed back control. Call get_desktop_state to see the updated screen.'}]

    if await wait_if_human_holds():
        return [{'type': 'text', 'text': 'Cancelled by user.'}]

    mcp_args = dict(args)
    if name in ('click', 'double_click', 'right_click', 'type_text', 'press_key', 'hotkey', 'scroll'):
        mcp_args.setdefault('delivery_mode', 'foreground')
        mcp_args.setdefault('scope', 'desktop')
    if name == 'type_text' and 'x' in mcp_args and 'y' in mcp_args:
        await mcp_session.call_tool('click', {
            'x': mcp_args.pop('x'),
            'y': mcp_args.pop('y'),
            'delivery_mode': 'foreground',
            'scope': 'desktop',
        })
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
    if not out:
        out.append({'type': 'text', 'text': 'ok'})
    return out


async def run_agent_loop():
    STATE.status = 'running'
    STATE.cancel_requested = False
    try:
        async with aiohttp.ClientSession() as http:
            cua = config.cua_command('mcp', '--direct')
            async with stdio_client(StdioServerParameters(command=cua[0], args=cua[1:], env=dict(os.environ))) as (r, w):
                async with ClientSession(r, w) as mcp_session:
                    await mcp_session.initialize()
                    first_user_msg = next((m for m in STATE.messages if m.get('role') == 'user' and isinstance(m.get('content'), str)), None)
                    turn_in_phase = 0
                    total_turns = 0
                    while turn_in_phase < MAX_TURNS and total_turns < MAX_TOTAL_TURNS:
                        turn_in_phase += 1
                        total_turns += 1
                        if STATE.cancel_requested:
                            STATE.add_event('system', 'Stopped by user.')
                            break
                        if await wait_if_human_holds():
                            STATE.add_event('system', 'Stopped by user.')
                            break

                        data = await call_llm(http, STATE.model, STATE.messages)
                        choice = (data.get('choices') or [{}])[0]
                        msg = choice.get('message') or {}
                        content = msg.get('content') or ''
                        tool_calls = msg.get('tool_calls') or []

                        assistant_msg = {'role': 'assistant', 'content': content}
                        if tool_calls:
                            assistant_msg['tool_calls'] = tool_calls
                        STATE.messages.append(assistant_msg)

                        if content and not tool_calls:
                            STATE.add_event('assistant', content)
                            break
                        if content and tool_calls:
                            STATE.add_event('thought', content)

                        if not tool_calls:
                            break

                        for tc in tool_calls:
                            if STATE.cancel_requested:
                                break
                            fn = tc.get('function') or {}
                            tname = fn.get('name', '')
                            try:
                                targs = json.loads(fn.get('arguments') or '{}')
                            except json.JSONDecodeError:
                                targs = {}
                            STATE.add_event('tool', f'{tname}({json.dumps(targs)})')
                            if tname == 'checkpoint':
                                summary = str(targs.get('summary') or 'Completed milestone.')
                                STATE.add_event('system', f'Checkpoint: {summary}')
                                turn_in_phase = 0
                                STATE.agy_conversation_id = None
                                STATE.agy_sent_count = 0
                                base_msgs = [first_user_msg] if first_user_msg else []
                                STATE.messages = base_msgs + [{
                                    'role': 'user',
                                    'content': f'Checkpoint completed: {summary} — Continue with the next part of the job until finished. Call get_desktop_state to see the current screen.',
                                }]
                                break
                            try:
                                result_blocks = await execute_mcp_tool(mcp_session, tname, targs)
                            except Exception as exc:
                                result_blocks = [{'type': 'text', 'text': f'Tool error: {exc}'}]
                                STATE.add_event('error', f'{tname} error: {exc}')

                            text_parts = [b['text'] for b in result_blocks if b.get('type') == 'text']
                            img_parts = [b for b in result_blocks if b.get('type') == 'image_url']
                            STATE.messages.append({
                                'role': 'tool',
                                'tool_call_id': tc.get('id', ''),
                                'content': '\n'.join(text_parts) or ('Screenshot captured.' if img_parts else 'ok'),
                            })
                            if img_parts:
                                STATE.messages.append({
                                    'role': 'user',
                                    'content': [{'type': 'text', 'text': 'Current VM screen (1280x800):'}] + img_parts,
                                })
                    else:
                        STATE.add_event('system', f'Reached {total_turns} steps ({MAX_TURNS} since last checkpoint); send a follow-up to continue.')
        STATE.status = 'idle'
    except asyncio.CancelledError:
        STATE.status = 'idle'
        STATE.add_event('system', 'Stopped.')
    except Exception as exc:
        STATE.status = 'error'
        sub = getattr(exc, 'exceptions', None)
        if sub:
            msg = '; '.join(f'{type(e).__name__}: {e}' for e in sub)
        else:
            msg = f'{type(exc).__name__}: {exc}'
        STATE.add_event('error', msg)


async def handle_state(request):
    return web.json_response({
        'status': STATE.status,
        'model': STATE.model,
        'models': AVAILABLE_MODELS,
        'human_holds': lease.human_holds(),
        'events': STATE.events,
    })


async def handle_send(request):
    data = await request.json()
    prompt = (data.get('prompt') or '').strip()
    if not prompt:
        return web.json_response({'error': 'prompt required'}, status=400)
    if STATE.run_task and not STATE.run_task.done():
        return web.json_response({'error': 'Agent is already running; stop it first.'}, status=409)
    new_model = str(data.get('model') or '').strip()
    if new_model and new_model != STATE.model:
        STATE.model = new_model
        STATE.agy_conversation_id = None
        STATE.agy_sent_count = 0
    STATE.messages.append({'role': 'user', 'content': prompt})
    STATE.add_event('user', prompt)
    STATE.run_task = asyncio.create_task(run_agent_loop())
    return web.json_response({'ok': True, 'status': 'running', 'model': STATE.model})


async def handle_stop(request):
    STATE.cancel_requested = True
    if STATE.run_task and not STATE.run_task.done():
        STATE.run_task.cancel()
    return web.json_response({'ok': True})


async def handle_clear(request):
    STATE.cancel_requested = True
    if STATE.run_task and not STATE.run_task.done():
        STATE.run_task.cancel()
    STATE.messages = []
    STATE.events = []
    STATE.agy_conversation_id = None
    STATE.agy_sent_count = 0
    STATE.status = 'idle'
    return web.json_response({'ok': True})


def main():
    if os.path.exists(SOCK_PATH):
        os.unlink(SOCK_PATH)
    app = web.Application()
    app.router.add_get('/state', handle_state)
    app.router.add_post('/send', handle_send)
    app.router.add_post('/stop', handle_stop)
    app.router.add_post('/clear', handle_clear)
    web.run_app(app, path=SOCK_PATH, access_log=None)


if __name__ == '__main__':
    main()
