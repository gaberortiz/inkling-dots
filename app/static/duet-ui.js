// Duet panel: chat with suggestion chips, background tasks, and remote coding sessions.
const $ = (s) => document.querySelector(s);
const el = (tag, cls, text) => { const n = document.createElement(tag); if (cls) n.className = cls; if (text != null) n.textContent = text; return n; };
const D = () => window.__duet || { csrf: '', mine: false, holder: 'agent', control: () => {} };

async function api(path, opts = {}) {
  const init = { method: opts.method || 'GET', headers: {} };
  if (init.method !== 'GET') {
    init.headers['X-CSRF-Token'] = D().csrf;
    init.headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(opts.body || {});
  }
  const resp = await fetch(path, init);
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

// ---------- Chat ----------
const feed = $('#duet-feed'), input = $('#duet-input'), sendBtn = $('#duet-send'), stopBtn = $('#duet-stop');
const clearBtn = $('#duet-clear'), model = $('#duet-model'), status = $('#duet-status'), chipsBox = $('#duet-chips');
const bgBtn = $('#duet-bg'), deskNote = $('#desk-note'), panel = $('#duet-panel'), toggle = $('#duet-toggle');
let chat = null, lastKey = '', modelsLoaded = false, modelDirty = false, background = false;

const STATUS_TEXT = { idle: 'idle', waiting: 'waiting for desktop', running: 'working', paused_human: 'waiting for you', error: 'error' };

function brainName() { const o = model.options[model.selectedIndex]; return o ? o.textContent.split(' · ')[0] : 'Duet'; }

async function sendChat(text) {
  const prompt = (text ?? input.value).trim();
  if (!prompt) return;
  sendBtn.disabled = true;
  try {
    if (background) {
      await api('/api/duet/tasks', { method: 'POST', body: { prompt, model: model.value } });
      toast('Queued as a background task.');
      background = false; bgBtn.setAttribute('aria-pressed', 'false');
      refreshTasks();
    } else {
      await api('/api/duet/send', { method: 'POST', body: { prompt, model: model.value } });
      modelDirty = false;
    }
    if (text == null) input.value = '';
    refreshChat();
  } catch (e) { toast(e.message); } finally { sendBtn.disabled = false; }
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
  const busy = st === 'running' || st === 'paused_human' || st === 'waiting';
  stopBtn.disabled = !busy;
  sendBtn.disabled = busy && !background;
  if (!modelsLoaded && data.models?.length) {
    model.innerHTML = '';
    for (const m of data.models) { const o = el('option', null, m.label || m.id); o.value = m.id; model.append(o); }
    model.value = data.model; modelsLoaded = true;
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
  input.placeholder = background ? 'Describe a task to run in the background…' : 'Book the 9:40 train, fill in the form, compare these three pages…';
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
  if (['failed', 'ready', 'needs_input'].includes(t.status)) chips.push({ label: 'Try again', run: () => taskAction('retry') });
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
  try { await api('/api/duet/tasks', { method: 'POST', body: { prompt, model: model.value } }); box.value = ''; refreshTasks(); }
  catch (err) { toast(err.message); }
};

const chatTabs = [[$('#tab-chat'), $('#chat-pane')], [$('#tab-tasks'), $('#tasks-pane')]];
$('#tab-chat').onclick = () => { setTabs(chatTabs, $('#tab-chat')); lastKey = ''; refreshChat(); };
$('#tab-tasks').onclick = () => { setTabs(chatTabs, $('#tab-tasks')); refreshTasks(); };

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

// Deep links: /#tasks opens the task list, /#code the coding sessions.
function fromHash() {
  if (location.hash === '#tasks') $('#tab-tasks').click();
  if (location.hash === '#code') $('#tab-code').click();
  if (location.hash === '#chat') $('#tab-chat').click();
}
window.addEventListener('hashchange', fromHash);
fromHash();
