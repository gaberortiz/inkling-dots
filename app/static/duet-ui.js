// Duet panel: chat with suggestion chips, background tasks, and remote coding sessions.
const $ = (s) => document.querySelector(s);
const el = (tag, cls, text) => { const n = document.createElement(tag); if (cls) n.className = cls; if (text != null) n.textContent = text; return n; };
// Served under /w/{id}/ when this page is a worker tab; every API call goes through that prefix.
const BASE = (location.pathname.match(/^\/w\/[^/]+(?=\/)/) || [''])[0];
const D = () => window.__duet || { csrf: '', mine: false, holder: 'agent', control: () => {} };

async function api(path, opts = {}) {
  const init = { method: opts.method || 'GET', headers: {} };
  if (init.method !== 'GET') {
    init.headers['X-CSRF-Token'] = D().csrf;
    init.headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(opts.body || {});
  }
  const resp = await fetch(BASE + path, init);
  const text = await resp.text();
  let data = {};
  try { data = text ? JSON.parse(text) : {}; } catch { data = { error: text }; }
  if (!resp.ok) throw new Error(data.error || text || `HTTP ${resp.status}`);
  return data;
}

function toast(msg) {
  let t = $('#toast');
  if (!t) { t = el('div', 'toast'); t.id = 'toast'; t.setAttribute('role', 'status'); document.body.append(t); }
  t.textContent = msg; t.classList.add('show');
  clearTimeout(t._h); t._h = setTimeout(() => t.classList.remove('show'), 3500);
}

function renderEvents(feed, events, emptyText) {
  feed.innerHTML = '';
  if (!events.length) { feed.append(el('div', 'duet-empty', emptyText)); return; }
  for (const ev of events) {
    const kind = ev.kind === 'ask' ? 'ask' : (ev.kind || 'system');
    const div = el('div', 'duet-msg ' + kind);
    const text = ev.text || '';
    const paren = text.indexOf('(');
    if (kind === 'tool' && paren > 0) { div.append(el('b', null, text.slice(0, paren)), text.slice(paren)); }
    else div.textContent = text;
    feed.append(div);
  }
  feed.scrollTop = feed.scrollHeight;
}

function renderChips(box, chips) {
  box.innerHTML = '';
  for (const c of chips) {
    const b = el('button', 'chip' + (c.tone ? ' ' + c.tone : ''), c.label);
    b.type = 'button';
    b.onclick = c.run;
    box.append(b);
  }
  box.hidden = !chips.length;
}

function setTabs(tabs, active) {
  for (const [btn, pane] of tabs) {
    const on = btn === active;
    btn.setAttribute('aria-selected', String(on));
    pane.hidden = !on;
  }
}

// ---------- Theme: auto (system), light, dark ----------
const themeBtn = $('#theme-btn');
const THEME_LABEL = { auto: 'Theme: follows your system', light: 'Theme: light', dark: 'Theme: dark' };
function applyTheme(mode) {
  if (mode === 'light' || mode === 'dark') document.documentElement.dataset.theme = mode;
  else delete document.documentElement.dataset.theme;
  themeBtn.dataset.mode = mode;
  themeBtn.title = THEME_LABEL[mode]; themeBtn.setAttribute('aria-label', THEME_LABEL[mode]);
}
let themeMode = 'auto';
try { themeMode = localStorage.getItem('duet-theme') || 'auto'; } catch {}
applyTheme(themeMode);
themeBtn.onclick = () => {
  themeMode = { auto: 'light', light: 'dark', dark: 'auto' }[themeMode] || 'auto';
  try { localStorage.setItem('duet-theme', themeMode); } catch {}
  applyTheme(themeMode);
  toast(THEME_LABEL[themeMode]);
};

// ---------- Chat ----------
const feed = $('#duet-feed'), input = $('#duet-input'), sendBtn = $('#duet-send'), stopBtn = $('#duet-stop');
const clearBtn = $('#duet-clear'), model = $('#duet-model'), status = $('#duet-status'), chipsBox = $('#duet-chips');
const bgBtn = $('#duet-bg'), deskNote = $('#desk-note'), panel = $('#duet-panel'), toggle = $('#duet-toggle');
let chat = null, lastKey = '', modelsLoaded = false, modelDirty = false, background = false;
// Focus mode: per-item context resets. Remembered per browser; sent with every message and task.
const focusBtn = $('#duet-focus');
let focus = false;
try { focus = localStorage.getItem('duet-focus') === '1'; } catch {}
focusBtn.setAttribute('aria-pressed', String(focus));
focusBtn.onclick = () => {
  focus = !focus;
  focusBtn.setAttribute('aria-pressed', String(focus));
  try { localStorage.setItem('duet-focus', focus ? '1' : '0'); } catch {}
  toast(focus ? 'Focus on: memory resets after each item.' : 'Focus off.');
};

const STATUS_TEXT = { idle: 'idle', waiting: 'waiting for desktop', running: 'working', paused_human: 'waiting for you', error: 'error' };

function brainName() { const o = model.options[model.selectedIndex]; return o ? o.textContent.split(' · ')[0] : 'Dots'; }

// ---------- Message queue ----------
// Messages sent while the agent is busy wait here and go out one by one when it is idle.
const queueBox = $('#duet-queue');
let msgQueue = [], dispatching = false, lastStatus = 'idle';
try { msgQueue = JSON.parse(localStorage.getItem('duet-queue') || '[]'); } catch {}
function saveQueue() { try { localStorage.setItem('duet-queue', JSON.stringify(msgQueue)); } catch {} }
function renderQueue() {
  queueBox.innerHTML = '';
  queueBox.hidden = !msgQueue.length;
  msgQueue.forEach((m, i) => {
    const li = el('li');
    li.append(el('small', null, `Queued ${i + 1}`), el('span', null, m));
    li.title = m;
    const x = el('button', null, '\u00d7');
    x.type = 'button'; x.setAttribute('aria-label', 'Remove queued message');
    x.onclick = () => { msgQueue.splice(i, 1); saveQueue(); renderQueue(); };
    li.append(x);
    queueBox.append(li);
  });
}
function isBusy(st) { return st === 'running' || st === 'paused_human' || st === 'waiting'; }
async function drainQueue(st) {
  if (dispatching || !msgQueue.length || st !== 'idle') return;
  dispatching = true;
  const next = msgQueue.shift(); saveQueue(); renderQueue();
  try { await sendChat(next, true); } finally { dispatching = false; }
}
renderQueue();

async function sendChat(text, fromQueue = false) {
  const prompt = (text ?? input.value).trim();
  if (!prompt) return;
  if (!background && !fromQueue && (isBusy(lastStatus) || msgQueue.length)) {
    msgQueue.push(prompt); saveQueue(); renderQueue();
    if (text == null) input.value = '';
    toast('Queued. It will be sent when the current step finishes.');
    return;
  }
  sendBtn.disabled = true;
  try {
    if (background) {
      await api('/api/duet/tasks', { method: 'POST', body: { prompt, model: model.value, focus } });
      toast('Queued as a background task.');
      background = false; bgBtn.setAttribute('aria-pressed', 'false');
      refreshTasks();
    } else {
      await api('/api/duet/send', { method: 'POST', body: { prompt, model: model.value, focus } });
      modelDirty = false;
    }
    if (text == null) input.value = '';
    refreshChat();
  } catch (e) {
    if (fromQueue) { msgQueue.unshift(prompt); saveQueue(); renderQueue(); }
    toast(e.message);
  } finally { sendBtn.disabled = false; }
}

function chatChips(st) {
  const d = D(), chips = [];
  const holdsMine = d.mine, humanHolds = d.holder === 'human';
  if (st === 'paused_human' && !holdsMine) chips.push({ label: 'Take over', tone: 'primary', run: () => d.control('take') });
  if (holdsMine) chips.push({ label: 'Done, hand back', tone: 'primary', run: () => d.control('release') });
  if (st === 'running' || st === 'waiting') {
    if (!humanHolds) chips.push({ label: 'Take over', run: () => d.control('take') });
    chips.push({ label: 'Stop', tone: 'danger', run: () => api('/api/duet/stop', { method: 'POST' }).then(refreshChat) });
  }
  if (st === 'idle' || st === 'error') {
    for (const s of (chat && chat.suggestions) || []) chips.push({ label: s, run: () => sendChat(s) });
    if (chat && chat.events.length) {
      if (!(chat.suggestions || []).length) {
        chips.push({ label: 'Keep going', run: () => sendChat('Keep going.') });
        chips.push({ label: 'Show me the screen', run: () => sendChat('Take a screenshot and tell me what is on screen.') });
      }
      chips.push({ label: 'Run in background', run: () => { if (!background) bgBtn.click(); } });
    }
  }
  return chips;
}

async function refreshChat() {
  if (panel.hidden) return;
  let data;
  try { data = await api('/api/duet/state'); } catch { return; }
  chat = data;
  const st = data.status || 'idle';
  status.textContent = STATUS_TEXT[st] || st;
  status.className = 'duet-badge' + (st === 'running' ? ' running' : (st === 'paused_human' || st === 'waiting' ? ' paused' : ''));
  const busy = isBusy(st);
  lastStatus = st;
  stopBtn.disabled = !busy;
  sendBtn.disabled = false;
  drainQueue(st);
  const modelsKey = (data.models || []).map(m => `${m.id}:${m.available !== false}:${m.reason || ''}`).join('|');
  if (data.models?.length && modelsKey !== modelsLoaded) {
    const keep = modelDirty ? model.value : data.model;
    model.innerHTML = '';
    for (const m of data.models) {
      const off = m.available === false;
      const o = el('option', null, (m.label || m.id) + (off ? ` · offline: ${m.reason || 'unavailable'}` : ''));
      o.value = m.id; o.disabled = off; model.append(o);
    }
    const ok = id => data.models.some(m => m.id === id && m.available !== false);
    // Keep the current pick if usable; never auto-select an offline brain.
    model.value = ok(keep) ? keep : (data.models.find(m => m.available !== false)?.id || keep);
    if (model.value !== data.model) modelDirty = true;
    modelsLoaded = modelsKey;
  } else if (!modelDirty && data.model && model.value !== data.model) model.value = data.model;
  model.disabled = busy;

  const desk = data.desktop || {};
  deskNote.hidden = !(desk.busy && desk.run && desk.run !== 'chat');
  if (!deskNote.hidden) deskNote.textContent = `Desktop busy: background task "${desk.title}" is running. Chat messages wait their turn.`;

  const events = data.events || [];
  const key = [st, brainName(), events.length, events.at(-1)?.id, (data.suggestions || []).join('|'), D().mine, D().holder].join(':');
  if (key !== lastKey) {
    lastKey = key;
    renderEvents(feed, events, `Tell ${brainName()} what to do in the desktop. Take over at any point to sign in or pass a code, then hand back.`);
    renderChips(chipsBox, chatChips(st));
  }
  updateTaskCount(data.tasks || []);
  if (!$('#tasks-pane').hidden && !openTask) renderTaskList(data.tasks || []);
}

$('#duet-form').onsubmit = (e) => { e.preventDefault(); sendChat(); };
input.onkeydown = (e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendChat(); } };
stopBtn.onclick = () => api('/api/duet/stop', { method: 'POST' }).then(refreshChat);
clearBtn.onclick = () => api('/api/duet/clear', { method: 'POST' }).then(() => { lastKey = ''; refreshChat(); });
model.onchange = () => { modelDirty = true; lastKey = ''; refreshChat(); };
bgBtn.onclick = () => {
  background = !background;
  bgBtn.setAttribute('aria-pressed', String(background));
  input.placeholder = background ? 'New background task' : 'New message';
  sendBtn.disabled = false;
  input.focus();
};
toggle.setAttribute('aria-expanded', 'true');
toggle.onclick = () => { panel.hidden = !panel.hidden; toggle.setAttribute('aria-expanded', String(!panel.hidden)); };

// ---------- Tasks ----------
const TASK_STATUS = { queued: 'Queued', running: 'Working', paused_human: 'Needs you', needs_input: 'Needs input', ready: 'Ready for review', failed: 'Failed', resolved: 'Resolved' };
const taskList = $('#task-list'), taskEmpty = $('#task-empty'), taskDetail = $('#task-detail'), listWrap = $('#task-list-wrap');
let openTask = null, taskKey = '';

function ago(ts) { const s = Math.max(0, Date.now() / 1000 - ts); return s < 60 ? 'just now' : s < 3600 ? `${Math.round(s / 60)} min ago` : `${Math.round(s / 3600)} h ago`; }

function updateTaskCount(tasks) {
  const n = tasks.filter((t) => ['needs_input', 'paused_human', 'ready'].includes(t.status)).length;
  const badge = $('#task-count');
  badge.hidden = !n; badge.textContent = n;
}

function renderTaskList(tasks) {
  const open = tasks.filter((t) => t.status !== 'resolved'), done = tasks.filter((t) => t.status === 'resolved');
  taskList.innerHTML = '';
  taskEmpty.hidden = tasks.length > 0;
  for (const t of [...open, ...done]) {
    const li = el('li');
    const b = el('button', 'task-card s-' + t.status);
    b.type = 'button';
    b.append(el('span', 'task-card-title', t.title));
    const meta = el('span', 'task-card-meta');
    meta.append(el('span', 'status-tag s-' + t.status, TASK_STATUS[t.status] || t.status), el('span', null, `${t.steps} ${t.steps === 1 ? 'step' : 'steps'} · ${ago(t.updated)}`));
    b.append(meta);
    if (t.result && t.status !== 'running') b.append(el('span', 'task-card-result', t.result.replace(/\*\*(.+?)\*\*/g, '$1')));
    b.onclick = () => openTaskDetail(t.id);
    li.append(b);
    taskList.append(li);
  }
}

async function refreshTasks() {
  if ($('#tasks-pane').hidden) return;
  if (openTask) return refreshTaskDetail();
  try { const d = await api('/api/duet/state'); renderTaskList(d.tasks || []); updateTaskCount(d.tasks || []); } catch {}
}

function taskAction(action) { return api(`/api/duet/tasks/${openTask}/${action}`, { method: 'POST' }).then(refreshTaskDetail).catch((e) => toast(e.message)); }

async function refreshTaskDetail() {
  let t;
  try { t = await api(`/api/duet/tasks/${openTask}`); } catch { closeTaskDetail(); return; }
  $('#task-title').textContent = t.title;
  const tag = $('#task-status'); tag.textContent = TASK_STATUS[t.status] || t.status; tag.className = 'status-tag s-' + t.status;
  const key = [t.status, t.events.length, t.events.at(-1)?.id, D().mine].join(':');
  if (key === taskKey) return;
  taskKey = key;
  renderEvents($('#task-feed'), t.events, 'No activity yet.');
  const d = D(), chips = [];
  const working = ['queued', 'running', 'paused_human'].includes(t.status);
  if (t.status === 'paused_human' && !d.mine) chips.push({ label: 'Take over', tone: 'primary', run: () => d.control('take') });
  if (d.mine) chips.push({ label: 'Done, hand back', tone: 'primary', run: () => d.control('release') });
  if (working) chips.push({ label: 'Stop', tone: 'danger', run: () => taskAction('stop') });
  for (const s of t.suggestions || []) chips.push({ label: s, run: () => replyTask(s) });
  if (['failed', 'error', 'needs_input'].includes(t.status)) chips.push({ label: 'Resume', tone: 'primary', run: () => taskAction('resume') });
  if (['failed', 'error', 'ready', 'needs_input'].includes(t.status)) chips.push({ label: 'Try again', run: () => taskAction('retry') });
  if (!working && t.status !== 'resolved') chips.push({ label: 'Check it off', run: () => taskAction('resolve') });
  if (!working) chips.push({ label: 'Delete', tone: 'danger', run: () => api(`/api/duet/tasks/${openTask}/delete`, { method: 'POST' }).then(closeTaskDetail) });
  renderChips($('#task-chips'), chips);
  $('#task-reply-input').disabled = working;
}

function openTaskDetail(id) { openTask = id; taskKey = ''; listWrap.hidden = true; taskDetail.hidden = false; refreshTaskDetail(); }
function closeTaskDetail() { openTask = null; taskDetail.hidden = true; listWrap.hidden = false; refreshTasks(); }

async function replyTask(text) {
  const box = $('#task-reply-input');
  const prompt = (text ?? box.value).trim();
  if (!prompt) return;
  try { await api(`/api/duet/tasks/${openTask}/reply`, { method: 'POST', body: { prompt } }); if (text == null) box.value = ''; refreshTaskDetail(); }
  catch (e) { toast(e.message); }
}

$('#task-back').onclick = closeTaskDetail;
$('#task-reply').onsubmit = (e) => { e.preventDefault(); replyTask(); };
$('#task-reply-input').onkeydown = (e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); replyTask(); } };
$('#task-new').onsubmit = async (e) => {
  e.preventDefault();
  const box = $('#task-input'), prompt = box.value.trim();
  if (!prompt) return;
  try { await api('/api/duet/tasks', { method: 'POST', body: { prompt, model: model.value, focus } }); box.value = ''; refreshTasks(); }
  catch (err) { toast(err.message); }
};

const chatTabs = [[$('#tab-chat'), $('#chat-pane')], [$('#tab-tasks'), $('#tasks-pane')], [$('#tab-vault'), $('#vault-pane')], [$('#tab-memory'), $('#memory-pane')], [$('#tab-connections'), $('#connections-pane')], [$('#tab-setup'), $('#setup-pane')]];
// The rail stays visible when the chat panel is hidden; picking a view brings the panel back.
for (const [btn] of chatTabs) btn.addEventListener('click', () => { if (panel.hidden) { panel.hidden = false; toggle.setAttribute('aria-expanded', 'true'); } });
$('#tab-chat').onclick = () => { setTabs(chatTabs, $('#tab-chat')); lastKey = ''; refreshChat(); };
$('#tab-tasks').onclick = () => { setTabs(chatTabs, $('#tab-tasks')); refreshTasks(); };
$('#tab-vault').onclick = () => { setTabs(chatTabs, $('#tab-vault')); refreshVault(); };
$('#tab-memory').onclick = () => { setTabs(chatTabs, $('#tab-memory')); refreshMemory(); };
$('#tab-connections').onclick = () => { setTabs(chatTabs, $('#tab-connections')); refreshConnections(); };
$('#tab-setup').onclick = () => { setTabs(chatTabs, $('#tab-setup')); refreshSetup(); refreshUsage(); };

// ---------- Setup Wizard ----------
const setupChecks = $('#setup-checks'), setupLoginOut = $('#setup-login-out');
async function refreshSetup() {
  let d;
  try { d = await api('/api/setup/status'); } catch { return; }
  setupChecks.innerHTML = '';
  const rows = [
    { id: 'desktop', name: `Desktop (${d.transport})`, ok: d.novnc_ready, detail: d.novnc_ready ? 'noVNC ready' : 'noVNC missing' },
    { id: 'freebuff', name: 'Freebuff (DeepSeek)', ok: d.checks.freebuff.ok, detail: d.checks.freebuff.detail, login: true },
    { id: 'claude', name: 'Claude Plan', ok: d.checks.claude.ok, detail: d.checks.claude.detail, login: true },
    { id: 'agy', name: 'Antigravity (agy)', ok: d.checks.agy.ok, detail: d.checks.agy.detail },
    { id: 'jcode', name: 'J-Code Harness', ok: d.checks.jcode.ok, detail: d.checks.jcode.detail, login: true },
    { id: 'local', name: 'Local (Strata)', ok: d.checks.local.ok, detail: d.checks.local.detail },
    { id: 'code', name: 'Coding Sessions', ok: d.checks.code.ok, detail: d.checks.code.detail },
  ];
  // Free cloud and router brains: on once their key is in duet.env.
  for (const p of (d.providers || [])) {
    if (p.id === 'custom' && !p.enabled) continue;
    const detail = p.enabled ? 'on' : (p.needs_key ? 'add its key to duet.env' : 'add to DUET_BRAINS');
    rows.push({ id: p.id, name: `${p.label} (free)`, ok: p.enabled, detail, link: p.signup });
  }
  for (const r of rows) {
    const card = el('div', 'setup-card');
    const left = el('div', 'setup-card-info');
    left.append(
      el('div', 'setup-card-name', r.name),
      el('div', 'setup-card-detail', r.detail),
    );
    const right = el('div', 'setup-card-actions');
    const badge = el('span', 'status-tag ' + (r.ok ? 'ok' : 'off'), r.ok ? 'ready' : r.detail);
    right.append(badge);
    if (r.link && !r.ok) {
      const a = el('a', 'btn ghost small', r.link.includes('github.com/') && !r.link.includes('/settings/') ? 'Project page' : 'Get a free key');
      a.href = r.link; a.target = '_blank'; a.rel = 'noopener noreferrer';
      right.append(a);
    }
    if (r.login) {
      const btn = el('button', 'btn ghost small', 'Sign in');
      btn.type = 'button';
      btn.onclick = async () => {
        setupLoginOut.hidden = false;
        setupLoginOut.textContent = `Starting ${r.id} login…`;
        try {
          const res = await api('/api/setup/login', { method: 'POST', body: { provider: r.id } });
          setupLoginOut.innerHTML = '';
          if (res.url) {
            const a = el('a', '', `Open ${r.id} sign-in page`);
            a.href = res.url; a.target = '_blank'; a.rel = 'noopener noreferrer';
            setupLoginOut.append(a, '\n');
          }
          setupLoginOut.append(res.output || 'Login started.');
        } catch (err) { setupLoginOut.textContent = err.message; }
      };
      right.append(btn);
    }
    card.append(left, right);
    setupChecks.append(card);
  }
}

$('#setup-pass-form').onsubmit = async (e) => {
  e.preventDefault();
  const username = $('#setup-user').value.trim() || 'admin';
  const password = $('#setup-pass').value;
  try {
    const r = await api('/api/setup/password', { method: 'POST', body: { username, password } });
    $('#setup-pass').value = '';
    toast(r.message || 'Password saved.');
  } catch (err) { toast(err.message); }
};

// ---------- Connections & MCPs ----------
const connKind = $('#conn-kind'), connTransport = $('#conn-transport'), connList = $('#conn-list'), connEmpty = $('#conn-empty'), connPresets = $('#conn-presets');
const CONN_ICONS = {
  filesystem: '<svg viewBox="0 0 20 20"><path d="M3 5.5A1.5 1.5 0 0 1 4.5 4h3.4l1.5 1.7H15.5A1.5 1.5 0 0 1 17 7.2v7.3a1.5 1.5 0 0 1-1.5 1.5h-11A1.5 1.5 0 0 1 3 14.5z"/></svg>',
  fetch: '<svg viewBox="0 0 20 20"><circle cx="10" cy="10" r="7"/><path d="M3.5 10h13M10 3a11 11 0 0 1 0 14M10 3a11 11 0 0 0 0 14"/></svg>',
  playwright: '<svg viewBox="0 0 20 20"><rect x="3" y="4" width="14" height="12" rx="2"/><path d="M3 7.5h14M7 11l2 2 4-4"/></svg>',
  memory: '<svg viewBox="0 0 20 20"><circle cx="6" cy="6" r="2"/><circle cx="14" cy="6" r="2"/><circle cx="10" cy="14" r="2"/><path d="M7.6 7.2 9.2 12.2M12.4 7.2 10.8 12.2M8 6h4"/></svg>',
  github: '<svg viewBox="0 0 20 20"><path d="M10 2.5a7.5 7.5 0 0 0-2.37 14.62c.38.07.52-.16.52-.36v-1.3c-2.1.46-2.54-.9-2.54-.9-.34-.87-.84-1.1-.84-1.1-.68-.47.05-.46.05-.46.76.05 1.16.78 1.16.78.67 1.15 1.76.82 2.19.63.07-.49.26-.82.48-1.01-1.68-.19-3.44-.84-3.44-3.73 0-.82.3-1.5.78-2.03-.08-.19-.34-.96.07-2 0 0 .64-.2 2.08.78a7.2 7.2 0 0 1 3.78 0c1.44-.98 2.08-.78 2.08-.78.41 1.04.15 1.81.07 2 .49.53.78 1.21.78 2.03 0 2.9-1.77 3.54-3.45 3.73.27.23.51.69.51 1.39v2.06c0 .2.14.43.52.36A7.5 7.5 0 0 0 10 2.5z"/></svg>',
  slack: '<svg viewBox="0 0 20 20"><path d="M7 3.5a1.5 1.5 0 0 1 3 0V7H7a1.5 1.5 0 0 1 0-3.5zM13 3.5a1.5 1.5 0 0 1 0 3H10V3.5a1.5 1.5 0 0 1 3 0zM16.5 10a1.5 1.5 0 0 1-1.5 1.5H11.5V8.5H15A1.5 1.5 0 0 1 16.5 10zM10 16.5a1.5 1.5 0 0 1-1.5-1.5V11.5h3V15a1.5 1.5 0 0 1-1.5 1.5zM3.5 10A1.5 1.5 0 0 1 5 8.5h3.5v3H5A1.5 1.5 0 0 1 3.5 10z"/></svg>',
  linear: '<svg viewBox="0 0 20 20"><circle cx="10" cy="10" r="7"/><path d="M5.5 12.5 12.5 5.5M7 14.5 14.5 7"/></svg>',
  notion: '<svg viewBox="0 0 20 20"><rect x="4" y="3.5" width="12" height="13" rx="1.5"/><path d="M7.5 13V7l5 6V7"/></svg>',
  drive: '<svg viewBox="0 0 20 20"><path d="M7 4h6l4 7-3 5H6l-3-5z"/><path d="M7 4l6 12M3 11h14"/></svg>',
  gmail: '<svg viewBox="0 0 20 20"><rect x="3" y="5" width="14" height="10" rx="1.5"/><path d="M3.5 6 10 11l6.5-5"/></svg>',
};
const CONN_PRESETS = [
  { name: 'Filesystem', icon: 'filesystem', kind: 'mcp', transport: 'stdio', command: 'npx', args: ['-y', '@modelcontextprotocol/server-filesystem', '/tmp'], desc: 'Read & write local files', repo: 'modelcontextprotocol/servers', url: 'https://github.com/modelcontextprotocol/servers/tree/main/src/filesystem' },
  { name: 'Fetch', icon: 'fetch', kind: 'mcp', transport: 'stdio', command: 'uvx', args: ['mcp-server-fetch'], desc: 'Fetch & parse web pages', repo: 'modelcontextprotocol/servers', url: 'https://github.com/modelcontextprotocol/servers/tree/main/src/fetch' },
  { name: 'Playwright', icon: 'playwright', kind: 'mcp', transport: 'stdio', command: 'npx', args: ['-y', '@playwright/mcp@latest'], desc: 'Headless browser automation', repo: 'microsoft/playwright-mcp', url: 'https://github.com/microsoft/playwright-mcp' },
  { name: 'Memory', icon: 'memory', kind: 'mcp', transport: 'stdio', command: 'npx', args: ['-y', '@modelcontextprotocol/server-memory'], desc: 'Knowledge graph memory', repo: 'modelcontextprotocol/servers', url: 'https://github.com/modelcontextprotocol/servers/tree/main/src/memory' },
  { name: 'GitHub', icon: 'github', kind: 'connector', service: 'github', desc: 'Repos, PRs & issues', repo: 'github/github-mcp-server', url: 'https://github.com/github/github-mcp-server', needsToken: true },
  { name: 'Slack', icon: 'slack', kind: 'connector', service: 'slack', desc: 'Channels & messages', repo: 'slack.com/apps', url: 'https://api.slack.com/apps', needsToken: true },
  { name: 'Linear', icon: 'linear', kind: 'connector', service: 'linear', desc: 'Issues & projects', repo: 'linear.app/settings/api', url: 'https://linear.app/settings/api', needsToken: true },
  { name: 'Notion', icon: 'notion', kind: 'connector', service: 'notion', desc: 'Pages & databases', repo: 'makenotion/notion-mcp-server', url: 'https://github.com/makenotion/notion-mcp-server', needsToken: true },
  { name: 'Google Drive', icon: 'drive', kind: 'connector', service: 'google-drive', desc: 'Docs & files', repo: 'workspace.google.com', url: 'https://console.cloud.google.com/apis/library/drive.googleapis.com', needsToken: true },
  { name: 'Gmail', icon: 'gmail', kind: 'connector', service: 'gmail', desc: 'Email & drafts', repo: 'workspace.google.com', url: 'https://console.cloud.google.com/apis/library/gmail.googleapis.com', needsToken: true },
];

function renderConnPresets(existingItems) {
  const existing = new Set((existingItems || []).map((x) => x.name.toLowerCase()));
  connPresets.innerHTML = '';
  for (const p of CONN_PRESETS) {
    const added = existing.has(p.name.toLowerCase());
    const card = el('div', 'conn-tile' + (added ? ' added' : ''));
    const top = el('div', 'conn-tile-top');
    const iconWrap = el('span', 'conn-tile-icon');
    iconWrap.innerHTML = CONN_ICONS[p.icon] || CONN_ICONS.fetch;
    const titleWrap = el('div', 'conn-tile-title');
    titleWrap.append(
      el('div', 'conn-tile-name', p.name),
      el('div', 'conn-tile-desc', p.desc),
    );
    const actionBtn = el('button', 'btn small ' + (added ? 'ghost' : 'primary'), added ? 'Connected' : (p.needsToken ? 'Configure' : 'Connect'));
    actionBtn.type = 'button';
    actionBtn.disabled = added;
    actionBtn.onclick = async () => {
      if (p.needsToken) {
        connKind.value = 'connector';
        syncConnFields();
        $('#conn-name').value = p.name;
        $('#conn-service').value = p.service;
        $('#conn-token').focus();
        return;
      }
      try {
        await api('/api/connections', {
          method: 'POST',
          body: { kind: p.kind, name: p.name, description: p.desc, enabled: true, transport: p.transport, command: p.command, args: p.args },
        });
        refreshConnections();
      } catch (err) { toast(err.message); }
    };
    top.append(iconWrap, titleWrap, actionBtn);
    const foot = el('div', 'conn-tile-foot');
    const tag = el('span', 'conn-tile-tag', p.kind === 'mcp' ? 'MCP' : 'App');
    const repoLink = el('a', 'conn-tile-repo mono', p.repo);
    repoLink.href = p.url;
    repoLink.target = '_blank';
    repoLink.rel = 'noopener noreferrer';
    foot.append(tag, repoLink);
    card.append(top, foot);
    connPresets.append(card);
  }
}

function syncConnFields() {
  const isMcp = connKind.value === 'mcp';
  $('#conn-fields-mcp').hidden = !isMcp;
  $('#conn-fields-connector').hidden = isMcp;
  $('#conn-command').hidden = connTransport.value !== 'stdio';
  $('#conn-url').hidden = connTransport.value !== 'http';
}
connKind.onchange = syncConnFields;
connTransport.onchange = syncConnFields;
syncConnFields();

async function refreshConnections() {
  let data;
  try { data = await api('/api/connections'); } catch { renderConnPresets([]); return; }
  const items = data.items || [];
  renderConnPresets(items);
  connList.innerHTML = '';
  connEmpty.hidden = items.length > 0;
  for (const item of items) {
    const li = el('li', 'vault-item');
    const head = el('div', 'vault-item-head');
    head.append(
      el('span', 'vault-kind-tag', item.kind === 'mcp' ? `mcp · ${item.transport}` : (item.service || 'connector')),
      el('strong', 'vault-item-label', item.name),
      el('span', 'status-tag', item.enabled ? 'on' : 'off'),
    );
    const meta = el('div', 'vault-item-meta mono');
    if (item.kind === 'mcp') {
      meta.textContent = item.transport === 'stdio' ? `${item.command} ${(item.args || []).join(' ')}`.trim() : item.url;
    } else {
      meta.textContent = [item.account, item.has_token ? 'token saved' : ''].filter(Boolean).join(' · ');
    }
    const statusLine = el('div', 'vault-item-meta');
    const actions = el('div', 'vault-item-actions');
    const togBtn = el('button', 'btn ghost small', item.enabled ? 'Disable' : 'Enable');
    togBtn.type = 'button';
    togBtn.onclick = async () => {
      try { await api(`/api/connections/${item.id}/toggle`, { method: 'POST' }); refreshConnections(); }
      catch (err) { toast(err.message); }
    };
    const testBtn = el('button', 'btn ghost small', 'Test');
    testBtn.type = 'button';
    testBtn.onclick = async () => {
      statusLine.textContent = 'Testing…';
      try {
        const r = await api(`/api/connections/${item.id}/test`, { method: 'POST' });
        statusLine.textContent = r.ok ? `✓ ${r.message}` : `✗ ${r.error}`;
      } catch (err) { statusLine.textContent = `✗ ${err.message}`; }
    };
    const delBtn = el('button', 'btn danger small', 'Delete');
    delBtn.type = 'button';
    delBtn.onclick = async () => {
      try { await api(`/api/connections/${item.id}`, { method: 'DELETE' }); refreshConnections(); }
      catch (err) { toast(err.message); }
    };
    actions.append(togBtn, testBtn, delBtn);
    li.append(head, meta, statusLine, actions);
    connList.append(li);
  }
}

$('#conn-form').onsubmit = async (e) => {
  e.preventDefault();
  const kind = connKind.value;
  const name = $('#conn-name').value.trim();
  if (!name) return;
  const body = { kind, name, enabled: true };
  if (kind === 'mcp') {
    body.transport = connTransport.value;
    if (body.transport === 'stdio') {
      const parts = $('#conn-command').value.trim().split(/\s+/).filter(Boolean);
      body.command = parts[0] || '';
      body.args = parts.slice(1);
    } else {
      body.url = $('#conn-url').value.trim();
    }
  } else {
    body.service = $('#conn-service').value.trim();
    body.account = $('#conn-account').value.trim();
    body.token = $('#conn-token').value;
  }
  try {
    await api('/api/connections', { method: 'POST', body });
    $('#conn-form').reset();
    syncConnFields();
    refreshConnections();
  } catch (err) { toast(err.message); }
};

// ---------- Vault ----------
const vaultKind = $('#vault-kind'), vaultList = $('#vault-list'), vaultEmpty = $('#vault-empty');
function syncVaultFields() {
  const k = vaultKind.value;
  $('#vault-fields-login').hidden = k !== 'login';
  $('#vault-fields-card').hidden = k !== 'card';
  $('#vault-fields-context').hidden = k !== 'context';
}
vaultKind.onchange = syncVaultFields;
syncVaultFields();

async function refreshVault() {
  let data;
  try { data = await api('/api/vault'); } catch { return; }
  const items = data.items || [];
  vaultList.innerHTML = '';
  vaultEmpty.hidden = items.length > 0;
  for (const item of items) {
    const li = el('li', 'vault-item');
    const head = el('div', 'vault-item-head');
    head.append(el('span', 'vault-kind-tag', item.kind), el('strong', 'vault-item-label', item.label));
    const meta = el('div', 'vault-item-meta');
    if (item.kind === 'login') {
      meta.textContent = [item.site, item.username, item.has_password ? '••••••' : ''].filter(Boolean).join(' · ');
    } else if (item.kind === 'card') {
      meta.textContent = [item.cardholder, item.card_last4 ? `•••• ${item.card_last4}` : '', item.exp].filter(Boolean).join(' · ');
    } else {
      meta.textContent = item.content_preview || '';
    }
    const revealed = el('pre', 'vault-revealed mono');
    revealed.hidden = true;
    const actions = el('div', 'vault-item-actions');
    const revBtn = el('button', 'btn ghost small', 'Reveal');
    revBtn.type = 'button';
    revBtn.onclick = async () => {
      if (!revealed.hidden) { revealed.hidden = true; revBtn.textContent = 'Reveal'; return; }
      try {
        const d = await api(`/api/vault/${item.id}/reveal`);
        const it = d.item;
        if (it.kind === 'login') revealed.textContent = `user: ${it.username}\npass: ${it.password}${it.site ? `\nsite: ${it.site}` : ''}`;
        else if (it.kind === 'card') revealed.textContent = `holder: ${it.cardholder}\nnumber: ${it.card_number}\nexp: ${it.exp}  cvv: ${it.cvv}`;
        else revealed.textContent = it.content;
        revealed.hidden = false; revBtn.textContent = 'Hide';
      } catch (err) { toast(err.message); }
    };
    const delBtn = el('button', 'btn danger small', 'Delete');
    delBtn.type = 'button';
    delBtn.onclick = async () => {
      try { await api(`/api/vault/${item.id}`, { method: 'DELETE' }); refreshVault(); }
      catch (err) { toast(err.message); }
    };
    actions.append(revBtn, delBtn);
    li.append(head, meta, revealed, actions);
    vaultList.append(li);
  }
}

$('#vault-form').onsubmit = async (e) => {
  e.preventDefault();
  const kind = vaultKind.value;
  const label = $('#vault-label').value.trim();
  if (!label) return;
  const body = { kind, label };
  if (kind === 'login') {
    body.site = $('#vault-site').value.trim();
    body.username = $('#vault-username').value.trim();
    body.password = $('#vault-password').value;
  } else if (kind === 'card') {
    body.cardholder = $('#vault-cardholder').value.trim();
    body.card_number = $('#vault-card-number').value.trim();
    body.exp = $('#vault-exp').value.trim();
    body.cvv = $('#vault-cvv').value.trim();
  } else {
    body.content = $('#vault-content').value;
    body.secret = $('#vault-secret').checked;
  }
  try {
    await api('/api/vault', { method: 'POST', body });
    $('#vault-form').reset();
    syncVaultFields();
    refreshVault();
  } catch (err) { toast(err.message); }
};

// ---------- Memory ----------
const memoryList = $('#memory-list'), memoryEmpty = $('#memory-empty'), memoryFilter = $('#memory-filter');
const MEMORY_LABELS = { preference: 'preference', site_quirk: 'site quirk', workflow: 'workflow', mistake: 'mistake' };
let memoryItems = [];

function renderMemory() {
  const q = memoryFilter.value.trim().toLowerCase();
  const shown = q
    ? memoryItems.filter((m) => [m.category, m.subject, m.lesson].join(' ').toLowerCase().includes(q))
    : memoryItems;
  memoryList.innerHTML = '';
  memoryEmpty.hidden = shown.length > 0;
  memoryEmpty.textContent = memoryItems.length && !shown.length
    ? 'No lessons match that filter.'
    : 'Nothing learned yet. Dots saves preferences, site quirks and workflows here as it works, and reads them back on later runs.';
  for (const item of shown) {
    const li = el('li', 'vault-item');
    const head = el('div', 'vault-item-head');
    head.append(el('span', 'vault-kind-tag', MEMORY_LABELS[item.category] || item.category));
    if (item.subject) head.append(el('strong', 'vault-item-label', item.subject));
    const body = el('div', 'memory-lesson', item.lesson);
    const when = item.updated_at ? new Date(item.updated_at * 1000).toLocaleDateString() : '';
    const meta = el('div', 'vault-item-meta', [`used ${item.uses}×`, when && `last ${when}`].filter(Boolean).join(' · '));
    const actions = el('div', 'vault-item-actions');
    const delBtn = el('button', 'btn danger small', 'Forget');
    delBtn.type = 'button';
    delBtn.onclick = async () => {
      try { await api(`/api/memory/${encodeURIComponent(item.id)}`, { method: 'DELETE' }); refreshMemory(); }
      catch (err) { toast(err.message); }
    };
    actions.append(delBtn);
    li.append(head, body, meta, actions);
    memoryList.append(li);
  }
}

async function refreshMemory() {
  let data;
  try { data = await api('/api/memory'); } catch (err) { toast(err.message); return; }
  memoryItems = data.items || [];
  const badge = $('#memory-count');
  badge.textContent = String(memoryItems.length);
  badge.hidden = !memoryItems.length;
  renderMemory();
}
memoryFilter.oninput = renderMemory;

$('#memory-form').onsubmit = async (e) => {
  e.preventDefault();
  const lesson = $('#memory-lesson').value.trim();
  if (!lesson) return;
  const body = { category: $('#memory-category').value, subject: $('#memory-subject').value.trim(), lesson };
  try {
    await api('/api/memory', { method: 'POST', body });
    $('#memory-subject').value = ''; $('#memory-lesson').value = '';
    refreshMemory();
  } catch (err) { toast(err.message); }
};

// ---------- Code sessions ----------
const codeView = $('#code-view'), term = $('#code-term'), codeInput = $('#code-input'), codeSend = $('#code-send');
const codeKill = $('#code-kill'), codeList = $('#code-list'), codeChips = $('#code-chips');
let codeOpen = null, codeMetaLoaded = false, codeText = '';

async function loadCodeMeta() {
  try {
    const meta = await api('/api/code/meta');
    const agent = $('#code-agent'), dir = $('#code-dir');
    agent.innerHTML = ''; dir.innerHTML = '';
    for (const a of meta.agents) { const o = el('option', null, a.id); o.value = a.id; agent.append(o); }
    for (const p of meta.projects) { const o = el('option', null, p.replace(/^\/home\/[^/]+/, '~')); o.value = p; dir.append(o); }
    if (!meta.agents.length) agent.append(el('option', null, 'No agent CLIs found'));
    codeMetaLoaded = true;
  } catch (e) {
    term.textContent = e.message.includes('off') || e.message.includes('404')
      ? 'Coding sessions are off on this install.\n\nTurn them on with: ./install.sh --code\n(it starts the session bridge and sets DUET_CODE_URL)'
      : e.message;
  }
}

async function refreshCodeList() {
  let data;
  try { data = await api('/api/code/sessions'); } catch { return; }
  codeList.innerHTML = '';
  if (!data.sessions.length) codeList.append(el('li', 'code-empty', 'No sessions yet.'));
  if (!codeOpen && data.sessions.length) { const s = data.sessions[0]; openCode(s.id, s); return; }
  for (const s of data.sessions) {
    const li = el('li');
    const b = el('button', 'code-item' + (s.id === codeOpen ? ' active' : ''));
    b.type = 'button';
    b.append(el('span', 'code-item-agent', s.agent + (s.exited ? ' (ended)' : '')), el('span', 'code-item-dir mono', s.dir.replace(/^\/home\/[^/]+/, '~')));
    b.onclick = () => openCode(s.id, s);
    li.append(b);
    codeList.append(li);
  }
}

function openCode(id, s) {
  codeOpen = id; codeText = '';
  $('#code-title').textContent = s ? `${s.agent} · ${s.dir.replace(/^\/home\/[^/]+/, '~')}` : id;
  codeKill.disabled = codeInput.disabled = codeSend.disabled = false;
  refreshCodeList(); refreshCodeTerm(); codeInput.focus();
}

async function refreshCodeTerm() {
  if (!codeOpen || codeView.hidden) return;
  let d;
  try { d = await api(`/api/code/sessions/${codeOpen}?lines=600`); } catch { return; }
  if (d.text !== codeText) {
    const atBottom = term.scrollHeight - term.scrollTop - term.clientHeight < 40;
    term.textContent = d.text; codeText = d.text;
    if (atBottom) term.scrollTop = term.scrollHeight;
  }
  renderChips(codeChips, d.chips.map((c) => ({ label: c.label, tone: c.key === 'esc' ? 'danger' : '', run: () => codeKey(c.key) })));
}

function codeKey(key) { return api(`/api/code/sessions/${codeOpen}/key`, { method: 'POST', body: { key } }).then(() => setTimeout(refreshCodeTerm, 250)).catch((e) => toast(e.message)); }

async function codeSendText() {
  const text = codeInput.value;
  if (!codeOpen || !text.trim()) return;
  try { await api(`/api/code/sessions/${codeOpen}/input`, { method: 'POST', body: { text, enter: true } }); codeInput.value = ''; setTimeout(refreshCodeTerm, 300); }
  catch (e) { toast(e.message); }
}

$('#code-new').onsubmit = async (e) => {
  e.preventDefault();
  const body = { agent: $('#code-agent').value, dir: $('#code-dir').value, prompt: $('#code-prompt').value.trim() };
  try {
    const r = await api('/api/code/sessions', { method: 'POST', body });
    $('#code-prompt').value = '';
    openCode(r.id, { agent: body.agent, dir: body.dir });
  } catch (err) { toast(err.message); }
};
$('#code-form').onsubmit = (e) => { e.preventDefault(); codeSendText(); };
codeInput.onkeydown = (e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); codeSendText(); } };
for (const k of document.querySelectorAll('.keys .key')) k.onclick = () => codeOpen && codeKey(k.dataset.key);
codeKill.onclick = async () => {
  await api(`/api/code/sessions/${codeOpen}/kill`, { method: 'POST' }).catch(() => {});
  codeOpen = null; term.textContent = ''; $('#code-title').textContent = 'No session open';
  codeKill.disabled = codeInput.disabled = codeSend.disabled = true; codeChips.hidden = true;
  refreshCodeList();
};

const stageTabs = [[$('#tab-desktop'), $('#screen-wrap')], [$('#tab-code'), codeView]];
$('#tab-desktop').onclick = () => { setTabs(stageTabs, $('#tab-desktop')); $('#stage-meta').textContent = '1280 × 800'; };
$('#tab-code').onclick = () => {
  setTabs(stageTabs, $('#tab-code'));
  $('#stage-meta').textContent = 'coding agents on this machine';
  if (!codeMetaLoaded) loadCodeMeta();
  refreshCodeList(); refreshCodeTerm();
};

// ---------- Poll ----------
setInterval(refreshChat, 1500);
setInterval(refreshTasks, 2000);
setInterval(refreshCodeTerm, 1000);
setInterval(() => { if (!codeView.hidden) refreshCodeList(); }, 5000);
refreshChat();

// ---------- Usage: plan limits and limit warnings per brain ----------
const usageStrip = $('#usage-strip'), usageList = $('#usage-list');
let usageData = null;
const brainOf = (id) => (id && id.includes(':')) ? id.split(':')[0] : 'local';
function sinceText(ts) {
  const m = Math.max(0, Math.round((Date.now() / 1000 - ts) / 60));
  return m < 60 ? `${m}m ago` : `${Math.round(m / 60)}h ago`;
}
function resetText(iso) {
  if (!iso) return '';
  const d = new Date(iso); if (isNaN(d)) return '';
  const sameDay = d.toDateString() === new Date().toDateString();
  return 'resets ' + (sameDay ? d.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }) : d.toLocaleDateString([], { weekday: 'short', hour: 'numeric' }));
}
function usageBar(b) {
  const pct = Math.round(b.used_pct);
  const row = el('div', 'ubar' + (pct >= 90 ? ' full' : pct >= 70 ? ' warn' : ''));
  row.title = `${b.label}: ${pct}% used${b.resets_at ? ', ' + resetText(b.resets_at) : ''}`;
  const track = el('div', 'ubar-track'); const fill = el('div', 'ubar-fill'); fill.style.width = pct + '%'; track.append(fill);
  track.setAttribute('role', 'meter'); track.setAttribute('aria-valuemin', '0'); track.setAttribute('aria-valuemax', '100'); track.setAttribute('aria-valuenow', String(pct)); track.setAttribute('aria-label', b.label + ' usage');
  row.append(el('span', 'ubar-label', b.label), track, el('span', 'ubar-val', `${pct}%${b.resets_at ? ' · ' + resetText(b.resets_at) : ''}`));
  return row;
}
const recentLimit = (u) => u.last_limit_at && (Date.now() / 1000 - u.last_limit_at) < 6 * 3600;
function renderUsage() {
  if (!usageData) return;
  const brains = usageData.brains || [];
  // Strip: the selected brain only.
  const cur = brains.find((u) => u.brain === brainOf(model.value));
  usageStrip.innerHTML = '';
  if (cur) {
    if (recentLimit(cur)) usageStrip.append(el('span', 'limit-pill', `Limit hit ${sinceText(cur.last_limit_at)}`));
    for (const b of (cur.bars || []).slice(0, 2)) usageStrip.append(usageBar(b));
    if (!(cur.bars || []).length && cur.brain !== 'local') usageStrip.append(el('span', null, `${cur.turns_today} turns today`));
  }
  usageStrip.hidden = !usageStrip.childElementCount;
  // Setup: every brain.
  usageList.innerHTML = '';
  for (const u of brains) {
    const card = el('div', 'usage-card');
    const head = el('div', 'usage-head');
    head.append(el('span', 'usage-name', u.label + (u.plan ? ` · ${u.plan}` : '')), el('span', 'usage-meta', `${u.turns_today} turns today`));
    card.append(head);
    if (recentLimit(u)) card.append(el('span', 'limit-pill', `Limit hit ${sinceText(u.last_limit_at)}: ${u.last_limit || ''}`.slice(0, 160)));
    for (const b of u.bars || []) card.append(usageBar(b));
    if (u.note) card.append(el('p', 'usage-note', u.note));
    usageList.append(card);
  }
}
async function refreshUsage() {
  try { usageData = await api('/api/duet/usage'); renderUsage(); } catch {}
}
model.addEventListener('change', renderUsage);
refreshUsage();
setInterval(refreshUsage, 60000);

// ---------- Visual Walkthrough & First-Run Onboarding ----------
const tourOverlay = $('#tour-overlay'), tourSpot = $('#tour-spotlight'), tourCard = $('#tour-card');
const TOUR_STEPS = [
  { sel: '#screen-wrap', title: '1. Live Desktop', body: 'Watch Dots work in Chrome and Ubuntu apps in real time. Click "Take over" in the top bar anytime to type or click yourself, then "Hand back".' },
  { sel: '#duet-model', title: '2. Choose a Brain', body: 'Switch between Freebuff (DeepSeek), free cloud models (OpenRouter, Gemini, Groq, GitHub Models and more), Claude Plan, J-Code, Antigravity, or your local Inkling-2-Mini model. Free · auto-switch moves to the next provider when one hits a limit.' },
  { sel: '#chat-pane', title: '3. Desktop-First Chat', body: 'Dots always checks the desktop screen first before acting or replying, verifies every step, and saves reusable lessons across runs.' },
  { sel: '#tab-vault', title: '4. Vault (Passwords & Cards)', body: 'Save logins, credit cards, and personal context. Dots sees a masked index and looks them up only when needed.', pre: () => $('#tab-vault').click() },
  { sel: '#tab-connections', title: '5. Connections & MCPs', body: 'One-click connect MCP servers (Filesystem, Fetch, Playwright, Memory) and app integrations (GitHub, Slack, Linear, Notion).', pre: () => $('#tab-connections').click() },
  { sel: '#tab-setup', title: '6. Setup & Coding Sessions', body: 'Use Setup anytime to check bridge health, sign into Freebuff/Claude/J-Code, or set a viewer password. Use the Code tab for live terminal sessions.', pre: () => $('#tab-setup').click() },
];
let tourIdx = 0;

function positionTour() {
  const step = TOUR_STEPS[tourIdx];
  if (!step) return;
  if (step.pre) step.pre();
  const target = $(step.sel);
  $('#tour-step').textContent = `Step ${tourIdx + 1} of ${TOUR_STEPS.length}`;
  $('#tour-title').textContent = step.title;
  $('#tour-body').textContent = step.body;
  $('#tour-prev').disabled = tourIdx === 0;
  $('#tour-next').textContent = tourIdx === TOUR_STEPS.length - 1 ? 'Done' : 'Next';

  if (target) {
    const r = target.getBoundingClientRect();
    const pad = 6;
    tourSpot.style.left = `${Math.max(4, r.left - pad)}px`;
    tourSpot.style.top = `${Math.max(4, r.top - pad)}px`;
    tourSpot.style.width = `${Math.min(window.innerWidth - 8, r.width + pad * 2)}px`;
    tourSpot.style.height = `${Math.min(window.innerHeight - 8, r.height + pad * 2)}px`;
    const cw = 320, ch = 190;
    let cx = r.left;
    let cy = r.bottom + 14;
    if (cy + ch > window.innerHeight - 12) cy = Math.max(12, r.top - ch - 14);
    if (cx + cw > window.innerWidth - 12) cx = Math.max(12, window.innerWidth - cw - 12);
    tourCard.style.left = `${Math.max(12, cx)}px`;
    tourCard.style.top = `${cy}px`;
  }
}

function startTour() {
  tourIdx = 0;
  tourOverlay.hidden = false;
  positionTour();
}

function endTour() {
  tourOverlay.hidden = true;
  localStorage.setItem('duet_onboarded', '1');
  $('#tab-chat').click();
}

$('#tour-btn').onclick = startTour;
$('#tour-skip').onclick = endTour;
$('#tour-prev').onclick = () => { if (tourIdx > 0) { tourIdx--; positionTour(); } };
$('#tour-next').onclick = () => {
  if (tourIdx < TOUR_STEPS.length - 1) { tourIdx++; positionTour(); }
  else endTour();
};
$('#setup-finish-btn').onclick = () => {
  localStorage.setItem('duet_onboarded', '1');
  startTour();
};
window.addEventListener('resize', () => { if (!tourOverlay.hidden) positionTour(); });

// Deep links: /#tasks, /#vault, /#connections, /#setup, /#code, or first-run onboarding.
function fromHash() {
  if (location.hash === '#tasks') $('#tab-tasks').click();
  else if (location.hash === '#vault') $('#tab-vault').click();
  else if (location.hash === '#connections') $('#tab-connections').click();
  else if (location.hash === '#setup') $('#tab-setup').click();
  else if (location.hash === '#code') $('#tab-code').click();
  else if (location.hash === '#chat') $('#tab-chat').click();
}
window.addEventListener('hashchange', fromHash);
fromHash();
if (!location.hash && !localStorage.getItem('duet_onboarded')) {
  $('#tab-setup').click();
}
