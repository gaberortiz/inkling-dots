// Worker tabs: each worker is its own Dots agent with its own desktop, running side by side.
// The strip sits above the app on the top-level page; a worker tab shows that worker's full app
// (served by this server under /w/{id}/) in a frame that stays loaded while you switch tabs.
const root = document.documentElement;
if (!root.classList.contains('worker') && !root.classList.contains('embedded')) init();

async function call(path, opts = {}) {
  const init = { method: opts.method || 'GET', headers: {} };
  if (init.method !== 'GET') {
    init.headers['X-CSRF-Token'] = (window.__duet || {}).csrf || '';
    init.headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(opts.body || {});
  }
  const r = await fetch(path, init);
  const d = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(d.error || `HTTP ${r.status}`);
  return d;
}

function init() {
  const app = document.querySelector('.app');
  const strip = document.createElement('nav');
  strip.className = 'worker-strip';
  strip.setAttribute('aria-label', 'Workers');
  strip.hidden = true;
  const frames = document.createElement('div');
  frames.className = 'worker-frames';
  app.before(strip);
  app.after(frames);

  let workers = [];
  let active = sessionStorage.getItem('dots-worker') || 'main';
  let busy = false;

  function show(id) {
    active = workers.some((w) => w.id === id && !w.closed) ? id : 'main';
    sessionStorage.setItem('dots-worker', active);
    root.classList.toggle('worker-open', active !== 'main');
    for (const f of frames.children) f.hidden = f.dataset.id !== active;
    if (active !== 'main' && !frames.querySelector(`[data-id="${active}"]`)) {
      const f = document.createElement('iframe');
      f.dataset.id = active;
      f.title = workers.find((w) => w.id === active)?.name || active;
      f.src = `/w/${active}/`;
      frames.append(f);
    }
    render();
  }

  function tab(id, label, extra) {
    const b = document.createElement('button');
    b.className = 'worker-tab';
    b.type = 'button';
    b.setAttribute('aria-pressed', String(id === active));
    b.onclick = () => show(id);
    const dot = document.createElement('span');
    dot.className = 'worker-dot';
    if (extra && !extra.running) dot.dataset.down = '1';
    b.append(dot, document.createTextNode(label));
    if (extra) {
      const x = document.createElement('span');
      x.className = 'worker-close';
      x.textContent = '×';
      x.title = `Close ${label}`;
      x.onclick = async (ev) => {
        ev.stopPropagation();
        if (!confirm(`Close ${label}? It stops now; reopen it any time from Closed with its chat and files.`)) return;
        await call(`/api/workers/${id}`, { method: 'DELETE' }).catch((e) => alert(e.message));
        frames.querySelector(`[data-id="${id}"]`)?.remove();
        await refresh();
        if (active === id) show('main');
      };
      b.append(x);
    }
    return b;
  }

  function closedMenu() {
    const closed = workers.filter((w) => w.closed);
    if (!closed.length) return [];
    const d = document.createElement('details');
    d.className = 'worker-closed';
    const sum = document.createElement('summary');
    sum.textContent = `Closed (${closed.length})`;
    d.append(sum);
    const list = document.createElement('div');
    list.className = 'worker-closed-list';
    for (const w of closed) {
      const b = document.createElement('button');
      b.type = 'button';
      b.textContent = `Reopen ${w.name}`;
      b.onclick = async () => {
        d.open = false; busy = true; render();
        try { await call(`/api/workers/${w.id}/reopen`, { method: 'POST' }); await refresh(); show(w.id); }
        catch (e) { alert(e.message); }
        busy = false; render();
      };
      list.append(b);
    }
    d.append(list);
    return [d];
  }

  function render() {
    const open = workers.filter((w) => !w.closed);
    strip.replaceChildren(tab('main', 'Main'), ...open.map((w) => tab(w.id, w.name, w)));
    const add = document.createElement('button');
    add.className = 'worker-add';
    add.type = 'button';
    add.textContent = busy ? 'Starting…' : '+ New worker';
    add.disabled = busy;
    add.onclick = async () => {
      busy = true; render();
      try {
        const d = await call('/api/workers', { method: 'POST', body: { name: '' } });
        await refresh();
        show(d.worker.id);
      } catch (e) { alert(e.message); }
      busy = false; render();
    };
    strip.append(add, ...closedMenu());
  }

  async function refresh() {
    let d;
    try { d = await call('/api/workers'); } catch { return; }
    if (!d.enabled) { strip.hidden = true; return; }
    strip.hidden = false;
    root.classList.add('has-workers');
    workers = d.workers || [];
    render();
  }

  refresh().then(() => show(active));
  setInterval(refresh, 15000);
}
