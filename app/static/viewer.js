import RFB from './novnc/core/rfb.js';

const BASE = (location.pathname.match(/^\/w\/[^/]+(?=\/)/) || [''])[0];
let rfb, csrf = '', connected = false, isTeaching = false;
let stepCount = 0;

const status = document.querySelector('#status');
const statusPill = document.querySelector('#status-pill');
const setState = (name) => { if (statusPill) statusPill.dataset.state = name; };
const hint = document.querySelector('#hint');
const screenEl = document.querySelector('#screen');

// Teaching elements
const teachBtn = document.querySelector('#teach-btn');
const teachingBar = document.querySelector('#teaching-bar');
const teachingTitleDisplay = document.querySelector('#teaching-title-display');
const stepCounter = document.querySelector('#step-counter');
const stepNoteInput = document.querySelector('#step-note-input');
const addNoteBtn = document.querySelector('#add-note-btn');
const finishTeachBtn = document.querySelector('#finish-teach-btn');
const cancelTeachBtn = document.querySelector('#cancel-teach-btn');

// Modals
const teachModal = document.querySelector('#teach-modal');
const closeModalX = document.querySelector('#close-modal-x');
const closeTeachModalBtn = document.querySelector('#close-teach-modal-btn');
const startTeachConfirmBtn = document.querySelector('#start-teach-confirm-btn');
const teachTitleInput = document.querySelector('#teach-title');
const teachDescInput = document.querySelector('#teach-desc');

const successModal = document.querySelector('#success-modal');
const closeSuccessX = document.querySelector('#close-success-x');
const closeSuccessBtn = document.querySelector('#close-success-btn');
const successMessage = document.querySelector('#success-message');
const successSkillSlug = document.querySelector('#success-skill-slug');

function getSid() {
  return window.__HERMES_SID || new URLSearchParams(location.search).get('sid') || '';
}

async function refresh() {
  const sid = getSid();
  const response = await fetch(BASE + '/api/session' + (sid ? '?sid=' + encodeURIComponent(sid) : ''));
  if (!response.ok) throw new Error('Sign in to the viewer again.');
  const state = await response.json();
  csrf = state.csrf;
  window.__duet = { csrf, mine: state.mine, holder: state.lease.holder, connected, control: (a) => control(a).catch(showError) };
  if (state.sid) window.__HERMES_SID = state.sid;
  if (rfb) rfb.viewOnly = !state.mine;

  document.body.classList.toggle('controlling', state.mine && !isTeaching);
  document.querySelector('#take').disabled = state.mine || !connected;
  document.querySelector('#release').disabled = !state.mine;
  document.querySelector('#force').hidden = state.lease.holder !== 'human' || state.mine;

  // Handle teaching state
  const teaching = state.teaching || {};
  isTeaching = Boolean(teaching.active);
  document.body.classList.toggle('teaching-mode', isTeaching);

  if (isTeaching) {
    teachingBar.hidden = false;
    teachingTitleDisplay.innerHTML = 'Teaching: <strong>' + escapeHtml(teaching.title || 'Untitled') + '</strong>';
    stepCount = teaching.total_steps || 0;
    stepCounter.textContent = stepCount + (stepCount === 1 ? ' step recorded' : ' steps recorded');
    teachBtn.disabled = true;
    if (connected) {
      status.textContent = 'Recording your demonstration';
      setState('teaching');
    }
  } else {
    teachingBar.hidden = true;
    teachBtn.disabled = !connected;
    if (connected) {
      status.textContent = state.mine ? 'You are in control' : (state.lease.holder === 'human' ? 'Another viewer has control' : 'Agent in control · watching');
      setState(state.mine ? 'mine' : (state.lease.holder === 'human' ? 'other' : 'watching'));
    }
  }
}

async function connect() {
  if (rfb) {
    rfb.disconnect();
    rfb = null;
  }
  connected = false;
  await refresh();
  const sid = getSid();
  const wsUrl = (location.protocol === 'https:' ? 'wss' : 'ws') + '://' + location.host + BASE + '/ws' + (sid ? '?sid=' + encodeURIComponent(sid) : '');
  rfb = new RFB(screenEl, wsUrl);
  rfb.scaleViewport = true;
  rfb.background = getComputedStyle(document.documentElement).getPropertyValue('--screen').trim() || "#000";
  rfb.resizeSession = false;
  rfb.viewOnly = true;

  rfb.addEventListener('connect', () => {
    connected = true;
    hint.textContent = 'Take over to use the mouse and keyboard, or teach a task to save it as a skill.';
    refresh().catch(showError);
  });

  rfb.addEventListener('disconnect', () => {
    connected = false;
    status.textContent = 'Disconnected';
    setState('down');
    hint.textContent = 'The desktop is not reachable. Reconnect, or run ./install.sh --doctor on the host.';
    document.querySelector('#take').disabled = true;
    teachBtn.disabled = true;
  });
}

function showError(error) {
  status.textContent = 'Needs attention';
  setState('down');
  hint.textContent = error.message;
}

function escapeHtml(text) {
  const div = document.createElement('div');
  div.textContent = text;
  return div.innerHTML;
}

async function control(action) {
  const response = await fetch(BASE + '/api/control/' + action, {
    method: 'POST',
    headers: { 'X-CSRF-Token': csrf },
  });
  if (!response.ok) throw new Error('Control change failed. Refresh the page and try again.');
  await refresh();
  if (action === 'take' && rfb) rfb.focus();
}

async function recordStep(stepData) {
  if (!isTeaching) return;
  try {
    const response = await fetch(BASE + '/api/teaching/step', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        'X-CSRF-Token': csrf,
      },
      body: JSON.stringify(stepData),
    });
    if (response.ok) {
      const res = await response.json();
      stepCount = res.total_steps || (stepCount + 1);
      stepCounter.textContent = stepCount + (stepCount === 1 ? ' step recorded' : ' steps recorded');
    }
  } catch (e) {
    console.warn('Failed to record step:', e);
  }
}

// Capture user clicks on the VM screen during demonstration
screenEl.addEventListener('click', (e) => {
  if (!isTeaching) return;
  const canvas = screenEl.querySelector('canvas');
  if (!canvas) return;
  const rect = canvas.getBoundingClientRect();
  if (e.clientX < rect.left || e.clientX > rect.right || e.clientY < rect.top || e.clientY > rect.bottom) {
    return;
  }
  const scaleX = canvas.width / rect.width;
  const scaleY = canvas.height / rect.height;
  const x = Math.round((e.clientX - rect.left) * scaleX);
  const y = Math.round((e.clientY - rect.top) * scaleY);

  recordStep({
    type: 'click',
    x: Math.max(0, Math.min(canvas.width, x)),
    y: Math.max(0, Math.min(canvas.height, y)),
    button: e.button === 2 ? 'right' : (e.button === 1 ? 'middle' : 'left'),
    description: `Click at coordinates (${x}, ${y})`,
  });
}, true);

// Capture keypresses during demonstration
window.addEventListener('keydown', (e) => {
  if (!isTeaching) return;
  if (e.target.tagName === 'INPUT' || e.target.tagName === 'TEXTAREA') return;

  const relevantKeys = ['Enter', 'Tab', 'Escape', 'Backspace', 'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight'];
  if (relevantKeys.includes(e.key) || e.ctrlKey || e.altKey) {
    const parts = [];
    if (e.ctrlKey) parts.push('Ctrl');
    if (e.altKey) parts.push('Alt');
    if (e.shiftKey && e.key !== 'Shift') parts.push('Shift');
    parts.push(e.key);
    const combo = parts.join('+');

    recordStep({
      type: 'key',
      key: combo,
      description: `Press key combo: ${combo}`,
    });
  }
}, true);

// Note / Checkpoint submission
async function submitNote() {
  const val = stepNoteInput.value.trim();
  if (!val) return;
  await recordStep({
    type: 'checkpoint',
    note: val,
    description: val,
  });
  stepNoteInput.value = '';
}

addNoteBtn.onclick = submitNote;
stepNoteInput.onkeydown = (e) => {
  if (e.key === 'Enter') {
    e.preventDefault();
    submitNote();
  }
};

// Open teach modal
teachBtn.onclick = () => {
  teachTitleInput.value = '';
  teachDescInput.value = '';
  teachModal.hidden = false;
  setTimeout(() => teachTitleInput.focus(), 50);
};

closeModalX.onclick = () => { teachModal.hidden = true; };
closeTeachModalBtn.onclick = () => { teachModal.hidden = true; };

// Start demonstration
startTeachConfirmBtn.onclick = async () => {
  const title = teachTitleInput.value.trim();
  const desc = teachDescInput.value.trim();
  if (!title) {
    alert('Please enter a task title.');
    teachTitleInput.focus();
    return;
  }
  startTeachConfirmBtn.disabled = true;
  try {
    const response = await fetch(BASE + '/api/teaching/start', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        'X-CSRF-Token': csrf,
      },
      body: JSON.stringify({ title, description: desc }),
    });
    if (!response.ok) {
      const err = await response.text();
      throw new Error(err || 'Failed to start teaching session');
    }
    teachModal.hidden = true;
    await refresh();
    if (rfb) rfb.focus();
  } catch (error) {
    alert('Could not start teaching: ' + error.message);
  } finally {
    startTeachConfirmBtn.disabled = false;
  }
};

// Finish & Automate
finishTeachBtn.onclick = async () => {
  if (!confirm('Finish demonstration and generate autonomous task for the Desktop Operator?')) return;
  finishTeachBtn.disabled = true;
  finishTeachBtn.textContent = 'Saving…';

  try {
    const response = await fetch(BASE + '/api/teaching/finish', {
      method: 'POST',
      headers: { 'X-CSRF-Token': csrf },
    });
    if (!response.ok) {
      const err = await response.text();
      throw new Error(err || 'Failed to finish teaching session');
    }
    const result = await response.json();
    await refresh();

    successMessage.textContent = `Saved "${result.slug}" from ${result.total_steps} demonstrated steps. Ask Dots to follow it by name.`;
    successSkillSlug.textContent = `learned/${result.slug}`;

    successModal.hidden = false;
  } catch (error) {
    alert('Failed to save the lesson: ' + error.message);
  } finally {
    finishTeachBtn.disabled = false;
    finishTeachBtn.textContent = 'Finish';
  }
};

// Cancel teaching
cancelTeachBtn.onclick = async () => {
  if (!confirm('Cancel this demonstration without saving?')) return;
  try {
    await fetch(BASE + '/api/teaching/cancel', {
      method: 'POST',
      headers: { 'X-CSRF-Token': csrf },
    });
    await refresh();
  } catch (error) {
    showError(error);
  }
};

closeSuccessX.onclick = () => { successModal.hidden = true; };
closeSuccessBtn.onclick = () => { successModal.hidden = true; };

document.querySelector('#take').onclick = () => control('take').catch(showError);
document.querySelector('#release').onclick = () => control('release').catch(showError);
document.querySelector('#force').onclick = () => control('force-release').catch(showError);
document.querySelector('#reconnect').onclick = () => connect().catch(showError);

setInterval(() => refresh().catch(showError), 2000);
connect().catch(showError);


