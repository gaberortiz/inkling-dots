"""Authenticated VM viewer with server-enforced Watch / Take over / Hand back and Teach a Task."""
import asyncio
import email.header
import hmac
import json
import re
from pathlib import Path
import secrets
import shlex
import time

import aiohttp
from aiohttp import web, WSMsgType
import lease
from rfb_filter import RfbClientFilter
from desktop_viewer_auth import HubDesktopAuth
from desktop_viewer_auth import AuthenticationError
from teaching import TeachingSession

import config

config.ensure_dirs()
ROOT = config.APP_DIR
ORIGINS = {host: ('https://' if host == config.TAILSCALE_HOST else 'http://') + host for host in config.PUBLIC_HOSTS}
if config.TAILSCALE_HOST:
    ORIGINS[config.TAILSCALE_HOST] = 'https://' + config.TAILSCALE_HOST
ALLOWED_ORIGINS = set(ORIGINS.values()) | set(config.EXTRA_ORIGINS)
LOOPBACK = config.BIND_HOST in {'127.0.0.1', 'localhost', '::1'}
AUTH = HubDesktopAuth(config.AUTH_FILE) if Path(config.AUTH_FILE).is_file() else None
if AUTH is None and not LOOPBACK:
    raise SystemExit(f'Refusing to listen on {config.BIND_HOST} without a password: run install.sh --set-password')
SESSIONS = {}
TEACHING_SESSIONS: dict[str, TeachingSession] = {}
COOKIE = 'duet_viewer'
RELAY = '''import os,socket,threading
s=socket.socket(socket.AF_UNIX);s.connect(os.path.expanduser('~/.agent-desktop/rfb.sock'))
def up():
 while True:
  data=os.read(0,65536)
  if not data:break
  s.sendall(data)
 try:s.shutdown(socket.SHUT_WR)
 except OSError:pass
threading.Thread(target=up,daemon=True).start()
while True:
 data=s.recv(65536)
 if not data:break
 os.write(1,data)
'''


def set_session_cookie(request, response, sid):
    secure = request.secure or request.headers.get('X-Forwarded-Proto') == 'https' or request.host == config.TAILSCALE_HOST
    response.set_cookie(COOKIE, sid, httponly=True, samesite='None' if secure else 'Lax', secure=secure, max_age=86400 * 30)


def is_tailscale_owner(request):
    """True only for the owner's own identity, added by `tailscale serve` on the HTTPS listener.

    Serve replaces any copy of this header sent by a client, and tailnet peers that connect to the
    viewer directly arrive from their own address, so they can't reach this with a forged header.
    """
    if not config.TAILSCALE_OWNER or request.remote not in config.TAILSCALE_SOURCES or request.host != config.TAILSCALE_HOST:
        return False
    values = request.headers.getall('Tailscale-User-Login', [])
    if len(values) != 1:
        return False
    try:
        login = str(email.header.make_header(email.header.decode_header(values[0])))
    except Exception:
        return False
    return hmac.compare_digest(login.encode(), config.TAILSCALE_OWNER.encode())


def make_session():
    sid = secrets.token_urlsafe(32)
    current = {'viewer_id': secrets.token_urlsafe(32), 'csrf': secrets.token_urlsafe(32), 'expires': time.time() + 86400 * 30, 'sid': sid}
    SESSIONS[sid] = current
    return sid, current


def session(request):
    sid = request.cookies.get(COOKIE, '') or request.query.get('sid', '')
    value = SESSIONS.get(sid)
    return value if value and value['expires'] > time.time() else None


@web.middleware
async def auth(request, handler):
    if request.host not in ORIGINS:
        raise web.HTTPForbidden(text='Host refused')
    current = session(request)
    if not current and is_tailscale_owner(request):
        sid, current = make_session()
        request['auto_sid'] = sid
    if not current and AUTH is not None and request.path not in {'/embed', '/static/login.js', '/static/login.css'}:
        try:
            AUTH.authenticate(request.headers, None, None)
        except AuthenticationError as error:
            if error.code == 401:
                raise web.HTTPUnauthorized(headers={'WWW-Authenticate': 'Basic realm="Agent Hub", charset="UTF-8"'}) from error
            raise web.HTTPForbidden(text='Authentication or origin refused') from error
    origin = request.headers.get('Origin')
    if origin and origin not in ALLOWED_ORIGINS and origin != ORIGINS[request.host]:
        raise web.HTTPForbidden(text='Origin refused')
    if request.path == '/ws' and origin and origin not in ALLOWED_ORIGINS and origin != ORIGINS[request.host]:
        raise web.HTTPForbidden(text='Origin required')
    if request.method == 'POST':
        if not current or not hmac.compare_digest(request.headers.get('X-CSRF-Token', ''), current['csrf']):
            raise web.HTTPForbidden(text='Session token required')
    response = await handler(request)
    if not isinstance(response, web.WebSocketResponse):
        response.headers['Cache-Control'] = 'no-store'
        response.headers['X-Content-Type-Options'] = 'nosniff'
        response.headers['Content-Security-Policy'] = ("default-src 'self'; script-src 'self' 'unsafe-inline'; "
            "style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; "
            "connect-src 'self' wss: ws:; img-src 'self' data: blob:; frame-ancestors " + config.FRAME_ANCESTORS)
        auto_sid = request.get('auto_sid')
        if auto_sid:
            set_session_cookie(request, response, auto_sid)
    return response


async def info(request):
    auto_sid = request.get('auto_sid')
    if auto_sid and auto_sid in SESSIONS:
        current = SESSIONS[auto_sid]
        sid = auto_sid
    else:
        current = session(request)
        sid = request.cookies.get(COOKIE, '') or request.query.get('sid', '')
    if not current:
        for key in [key for key, value in SESSIONS.items() if value['expires'] <= time.time()]:
            SESSIONS.pop(key, None)
        sid, current = make_session()
    state = lease.get()
    active_teaching = TEACHING_SESSIONS.get(current['viewer_id'])
    teaching_payload = {
        'active': bool(active_teaching),
        'title': active_teaching.title if active_teaching else None,
        'description': active_teaching.description if active_teaching else None,
        'slug': active_teaching.slug if active_teaching else None,
        'total_steps': len(active_teaching.steps) if active_teaching else 0,
    }
    response = web.json_response({
        'csrf': current['csrf'],
        'lease': lease.public_view(state),
        'mine': state.viewer_id == current['viewer_id'],
        'sid': sid,
        'teaching': teaching_payload,
    })
    set_session_cookie(request, response, sid)
    return response


async def control(request):
    current = session(request)
    action = request.match_info['action']
    if action == 'take':
        state = lease.acquire(current['viewer_id'], reason='Human takeover through the VM viewer')
    elif action == 'release':
        state = lease.release(current['viewer_id'])
    elif action == 'force-release':
        state = lease.release()
    else:
        raise web.HTTPNotFound()
    return web.json_response({'lease': lease.public_view(state), 'mine': state.viewer_id == current['viewer_id']})


async def teaching_start(request):
    current = session(request)
    if not current:
        raise web.HTTPUnauthorized(text='Sign in required')
    data = await request.json()
    title = data.get('title', '').strip()
    description = data.get('description', '').strip()
    if not title:
        raise web.HTTPBadRequest(text='Task title is required')

    viewer_id = current['viewer_id']
    state = lease.acquire(viewer_id, reason=f'Teaching task: {title}')
    sess = TeachingSession(viewer_id=viewer_id, title=title, description=description)
    TEACHING_SESSIONS[viewer_id] = sess

    return web.json_response({
        'ok': True,
        'title': sess.title,
        'description': sess.description,
        'slug': sess.slug,
        'lease': lease.public_view(state),
        'mine': state.viewer_id == viewer_id,
    })


async def teaching_step(request):
    current = session(request)
    if not current:
        raise web.HTTPUnauthorized(text='Sign in required')
    viewer_id = current['viewer_id']
    sess = TEACHING_SESSIONS.get(viewer_id)
    if not sess:
        raise web.HTTPBadRequest(text='No active teaching session')

    data = await request.json()
    step = sess.record_step(data)
    return web.json_response({
        'ok': True,
        'step': step,
        'total_steps': len(sess.steps),
    })


async def teaching_finish(request):
    current = session(request)
    if not current:
        raise web.HTTPUnauthorized(text='Sign in required')
    viewer_id = current['viewer_id']
    sess = TEACHING_SESSIONS.get(viewer_id)
    if not sess:
        raise web.HTTPBadRequest(text='No active teaching session')

    saved_paths = sess.save_skill()

    state = lease.release(viewer_id)
    TEACHING_SESSIONS.pop(viewer_id, None)

    return web.json_response({
        'ok': True,
        'title': sess.title,
        'slug': sess.slug,
        'saved_paths': saved_paths,
        'total_steps': len(sess.steps),
        'lease': lease.public_view(state),
        'mine': state.viewer_id == viewer_id,
    })


async def teaching_cancel(request):
    current = session(request)
    if not current:
        raise web.HTTPUnauthorized(text='Sign in required')
    viewer_id = current['viewer_id']
    TEACHING_SESSIONS.pop(viewer_id, None)
    state = lease.release(viewer_id)
    return web.json_response({
        'ok': True,
        'lease': lease.public_view(state),
        'mine': state.viewer_id == viewer_id,
    })


async def teaching_status(request):
    current = session(request)
    if not current:
        return web.json_response({'active': False})
    viewer_id = current['viewer_id']
    sess = TEACHING_SESSIONS.get(viewer_id)
    if not sess:
        return web.json_response({'active': False})
    return web.json_response({
        'active': True,
        'title': sess.title,
        'description': sess.description,
        'slug': sess.slug,
        'total_steps': len(sess.steps),
        'started_at': sess.started_at,
    })


async def display(request):
    current = session(request)
    if not current:
        raise web.HTTPUnauthorized(text='Open the viewer first')
    remote = shlex.join(['python3', '-c', RELAY])
    process = await asyncio.create_subprocess_exec(
        *config.guest_command(remote), stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
    ws = web.WebSocketResponse(max_msg_size=512 * 1024, heartbeat=30, protocols=['binary'])
    await ws.prepare(request)
    gate = RfbClientFilter(lambda: lease.viewer_may_send_input(current['viewer_id']) and current['expires'] > time.time())

    async def output():
        while True:
            data = await process.stdout.read(65536)
            if not data:
                return
            await ws.send_bytes(data)

    async def input_():
        async for message in ws:
            if current['expires'] <= time.time():
                return
            if message.type == WSMsgType.BINARY:
                data = gate.feed(message.data)
                if data:
                    process.stdin.write(data)
                    await process.stdin.drain()
            elif message.type == WSMsgType.ERROR:
                return
            else:
                raise ValueError('Binary RFB required')

    tasks = [asyncio.create_task(output()), asyncio.create_task(input_())]
    try:
        done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)
        for task in done:
            task.result()
    except (ConnectionError, ValueError, asyncio.CancelledError):
        pass
    finally:
        for task in tasks:
            if not task.done():
                task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        if process.returncode is None:
            process.kill()
        await process.wait()
        await ws.close()
    return ws


async def index(request):
    current = session(request) or SESSIONS.get(request.get('auto_sid', ''))
    if current:
        sid = current['sid']
        html = (ROOT / 'static' / 'index.html').read_text()
        html = html.replace('<head>', f'<head><script>window.__HERMES_SID="{sid}";</script>', 1)
        response = web.Response(text=html, content_type='text/html')
        set_session_cookie(request, response, sid)
        return response
    return web.FileResponse(ROOT / 'static/index.html')


async def old_bookmark(request):
    raise web.HTTPFound('/')


async def embed(request):
    current = session(request) or SESSIONS.get(request.get('auto_sid', ''))
    if current:
        sid = current['sid']
        html = (ROOT / 'static' / 'index.html').read_text()
        html = html.replace('<head>', f'<head><script>window.__HERMES_SID="{sid}";</script>', 1)
        response = web.Response(text=html, content_type='text/html')
        set_session_cookie(request, response, sid)
        return response
    return web.FileResponse(ROOT / 'static' / 'login.html')



DUET_SOCK = config.AGENT_SOCK
DUET_PROC = None


async def ensure_duet_agent():
    global DUET_PROC
    if DUET_PROC is not None and DUET_PROC.returncode is None and Path(DUET_SOCK).exists():
        return
    if DUET_PROC is None or DUET_PROC.returncode is not None:
        DUET_PROC = await asyncio.create_subprocess_exec(
            config.PYTHON,
            str(ROOT / 'duet_agent.py'),
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.DEVNULL,
        )
    for _ in range(50):
        if Path(DUET_SOCK).exists():
            return
        await asyncio.sleep(0.1)


async def on_startup(app):
    await ensure_duet_agent()


async def on_cleanup(app):
    if DUET_PROC is not None and DUET_PROC.returncode is None:
        DUET_PROC.terminate()
        try:
            await asyncio.wait_for(DUET_PROC.wait(), timeout=3)
        except Exception:
            DUET_PROC.kill()


DUET_GET = re.compile(r'state|tasks/t[0-9a-f]{8}')
DUET_POST = re.compile(r'send|stop|clear|tasks|tasks/t[0-9a-f]{8}/(reply|retry|stop|resolve|delete)')
CODE_GET = re.compile(r'meta|sessions|sessions/[0-9a-f]{8}')
CODE_POST = re.compile(r'sessions|sessions/[0-9a-f]{8}/(input|key|kill)')


async def _relay(resp):
    return web.Response(body=await resp.read(), status=resp.status,
                        content_type=resp.content_type or 'application/json')


async def duet_proxy(request):
    tail = request.match_info['tail']
    allowed = DUET_GET if request.method == 'GET' else DUET_POST
    if not allowed.fullmatch(tail):
        raise web.HTTPNotFound()
    await ensure_duet_agent()
    conn = aiohttp.UnixConnector(path=DUET_SOCK)
    async with aiohttp.ClientSession(connector=conn) as sess:
        if request.method == 'GET':
            async with sess.get(f'http://localhost/{tail}', timeout=aiohttp.ClientTimeout(total=10)) as resp:
                return await _relay(resp)
        async with sess.post(f'http://localhost/{tail}', data=await request.read(), headers={'Content-Type': 'application/json'},
                             timeout=aiohttp.ClientTimeout(total=15)) as resp:
            return await _relay(resp)


async def code_proxy(request):
    if not config.CODE_URL:
        return web.json_response({'enabled': False, 'error': 'Coding sessions are off (set DUET_CODE_URL).'}, status=404)
    tail = request.match_info['tail']
    allowed = CODE_GET if request.method == 'GET' else CODE_POST
    if not allowed.fullmatch(tail):
        raise web.HTTPNotFound()
    url = config.CODE_URL.rstrip('/') + '/' + tail
    try:
        async with aiohttp.ClientSession() as sess:
            if request.method == 'GET':
                async with sess.get(url, params=request.query, timeout=aiohttp.ClientTimeout(total=10)) as resp:
                    return await _relay(resp)
            async with sess.post(url, data=await request.read(), headers={'Content-Type': 'application/json'},
                                 timeout=aiohttp.ClientTimeout(total=15)) as resp:
                return await _relay(resp)
    except aiohttp.ClientConnectionError:
        return web.json_response({'error': 'The coding-session bridge is not running.'}, status=502)


async def health(request):
    return web.json_response({'ok': True, 'transport': config.TRANSPORT})


app = web.Application(middlewares=[auth], client_max_size=1024 * 1024)
app.router.add_get('/', index)
app.router.add_get('/embed', embed)
app.router.add_get('/vnc.html', old_bookmark)
app.router.add_get('/health', health)
app.router.add_get('/api/session', info)
app.router.add_post('/api/control/{action}', control)
app.router.add_post('/api/teaching/start', teaching_start)
app.router.add_post('/api/teaching/step', teaching_step)
app.router.add_post('/api/teaching/finish', teaching_finish)
app.router.add_post('/api/teaching/cancel', teaching_cancel)
app.router.add_get('/api/teaching/status', teaching_status)
app.on_startup.append(on_startup)
app.on_cleanup.append(on_cleanup)
app.router.add_route('*', '/api/duet/{tail:.+}', duet_proxy)
app.router.add_route('*', '/api/code/{tail:.+}', code_proxy)
app.router.add_get('/ws', display)
app.router.add_static('/static/', ROOT / 'static')
if __name__ == '__main__':
    web.run_app(app, host=config.BIND_HOST, port=config.BIND_PORT, access_log=None)
