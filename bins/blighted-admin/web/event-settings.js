// SPDX-License-Identifier: AGPL-3.0-or-later
const field = id => document.getElementById(id);
const URL = '/api/staff/events';
const HEADERS = { 'Content-Type': 'application/json', 'X-Blighted-Admin': '1' };
const controls = ['event-id', 'event-start', 'event-end', 'event-hours', 'event-reason',
  'event-save', 'event-start-now', 'event-stop', 'event-default'];
let expected = null, snapshot = null, dirty = false, busy = false;

function enabled(value) {
  controls.forEach(id => field(id).disabled = !value);
}
function say(text) {
  field('event-message').textContent = text;
}
function row(values) {
  const tr = document.createElement('tr');
  for (const value of values) {
    const td = document.createElement('td');
    td.textContent = value;
    tr.append(td);
  }
  return tr;
}
function localInput(ms) {
  if (ms == null) return '';
  const date = new Date(ms);
  const local = new Date(ms - date.getTimezoneOffset() * 60000);
  return local.toISOString().slice(0, 16);
}
function dateText(ms) {
  return new Date(ms).toLocaleString();
}
function state(event) {
  if (event.override?.mode === 'disabled') return 'Stopped';
  if (event.open === true) return 'Open';
  if (event.open === false) return 'Closed';
  return 'Game-data default';
}
function sameSettings(a, b) {
  const aa = a?.events ?? {}, bb = b?.events ?? {};
  const ids = Object.keys(aa);
  return ids.length === Object.keys(bb).length && ids.every(id => {
    const x = aa[id], y = bb[id];
    return y && x.mode === y.mode &&
      x.start_ms === y.start_ms && x.end_ms === y.end_ms;
  });
}
function selected() {
  return snapshot?.events.find(event => event.id === field('event-id').value);
}
function renderForm() {
  const event = selected();
  if (!event) return;
  field('event-state').textContent = state(event) + (event.override ? ' · override' : ' · base');
  field('event-start').value = localInput(event.effective?.start_ms);
  field('event-end').value = localInput(event.effective?.end_ms);
}
function render(data, replaceForm = false) {
  const first = snapshot === null;
  snapshot = data;
  if (first) {
    field('event-id').replaceChildren(...data.events.map(event => {
      const option = document.createElement('option');
      option.value = event.id;
      option.textContent = event.id === 'EventWinter' ? 'Winter event (EventWinter)' : event.id;
      return option;
    }));
  }
  if (first || replaceForm || !dirty) {
    expected = data.settings;
    dirty = false;
    renderForm();
  }
  const active = data.events.filter(event => event.open === true).length;
  field('events-summary').textContent = active + ' scheduled open';
  field('events-list').replaceChildren(...data.events.map(event => {
    const window = event.effective;
    return row([event.id,
      window ? dateText(window.start_ms) + ' – ' + dateText(window.end_ms) : '—',
      state(event) + (event.override ? ' · override' : ' · base')]);
  }));
  const items = data.components.map(component => {
    const age = Math.max(0, data.now_ms - component.checked_at_ms);
    const status = age > 20000 ? 'Offline / stale' : component.read_error ? 'Read or apply error' :
      sameSettings(component.settings, data.settings) ? 'Applied' : 'Waiting';
    return row([component.component, status, Math.floor(age / 1000) + ' s ago']);
  });
  if (!items.length) {
    const empty = row(['No component has acknowledged the calendar. Deploy updated Edge and sims first.']);
    empty.firstElementChild.colSpan = 3;
    items.push(empty);
  }
  field('event-components').replaceChildren(...items);
}
async function request(options = {}) {
  const response = await fetch(URL, { cache: 'no-store', ...options });
  if (!response.ok) throw new Error(await response.text() || 'HTTP ' + response.status);
  return response.json();
}
async function refresh(force = false) {
  if (busy) return;
  busy = true;
  try {
    render(await request(), force);
    enabled(true);
    if (force || field('event-message').textContent === 'Reading calendar…') say('Calendar loaded.');
  } catch (error) {
    enabled(false);
    say(error.message);
  } finally { busy = false; }
}
async function save(override) {
  if (busy || !expected || !selected()) return;
  const reason = field('event-reason').value.trim();
  if (!reason) {
    say('Enter an audit reason.');
    field('event-reason').reportValidity();
    return;
  }
  const event = selected();
  const events = { ...expected.events };
  if (override === null) delete events[event.id];
  else events[event.id] = override;
  busy = true;
  enabled(false);
  try {
    const data = await request({ method: 'POST', headers: HEADERS,
      body: JSON.stringify({ settings: { events }, expected, reason }) });
    render(data, true);
    field('event-reason').value = '';
    say('Saved. Waiting for Edge and sims to acknowledge; clients receive the next config poll.');
  } catch (error) { say(error.message); }
  finally { enabled(true); busy = false; }
}
field('event-id').addEventListener('change', () => {
  dirty = false;
  expected = snapshot.settings;
  renderForm();
});
for (const id of ['event-start', 'event-end', 'event-hours', 'event-reason']) {
  field(id).addEventListener('input', () => { dirty = true; });
}
field('events-form').addEventListener('submit', event => {
  event.preventDefault();
  const start = Date.parse(field('event-start').value);
  const end = Date.parse(field('event-end').value);
  if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) {
    say('Choose an end after the start.'); return;
  }
  save({ mode: 'window', start_ms: start, end_ms: end });
});
field('event-start-now').addEventListener('click', () => {
  const hours = Number(field('event-hours').value);
  if (!Number.isInteger(hours) || hours < 1 || hours > 8760) {
    say('Choose 1 to 8760 whole hours.'); return;
  }
  const start = Math.floor((snapshot?.now_ms ?? Date.now()) / 1000) * 1000;
  save({ mode: 'window', start_ms: start, end_ms: start + hours * 3600000 });
});
field('event-stop').addEventListener('click', () => {
  if (selected() && window.confirm('Stop ' + selected().id + ' in this world?')) save({ mode: 'disabled' });
});
field('event-default').addEventListener('click', () => save(null));
field('event-refresh').addEventListener('click', () => {
  if (!dirty || window.confirm('Discard unsaved calendar changes?')) refresh(true);
});
refresh();
setInterval(refresh, 3000);
