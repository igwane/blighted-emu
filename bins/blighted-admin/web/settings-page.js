// SPDX-License-Identifier: AGPL-3.0-or-later
const field = id => document.getElementById(id);
const URL = '/api/staff/live-settings';
const heads = { 'Content-Type': 'application/json', 'X-Blighted-Admin': '1' };
let expected = null, dirty = false, busy = false;

function say(text) { field('status').textContent = text; }
function editable(enabled) {
  for (const id of ['logging', 'mining', 'reason', 'save', 'reset']) field(id).disabled = !enabled;
}
function same(a, b) {
  return a.logging_duration_percent === b.logging_duration_percent &&
    a.mining_duration_percent === b.mining_duration_percent;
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
function render(data, replaceForm = false) {
  field('toml-default').textContent = data.toml_default + '%';
  field('logging').placeholder = data.toml_default + '%';
  field('mining').placeholder = data.toml_default + '%';
  field('desired').textContent = 'Saved values: logging ' + data.desired.logging_duration_percent
    + '%, mining ' + data.desired.mining_duration_percent + '%';
  if (!dirty || replaceForm) {
    expected = data.settings;
    field('logging').value = data.settings.logging_duration_percent ?? '';
    field('mining').value = data.settings.mining_duration_percent ?? '';
    dirty = false;
  }
  let online = 0, applied = 0;
  const rows = data.sims.map(sim => {
    const age = Math.max(0, data.now_ms - sim.checked_at_ms);
    const live = age <= 20_000;
    const confirmed = live && !sim.read_error && same(sim.overrides, data.settings);
    if (live) online++;
    if (confirmed) applied++;
    const state = !live ? 'Offline / stale' : sim.read_error ? 'Read error' : confirmed ? 'Applied' : 'Waiting';
    return row([sim.sim_id, sim.effective.logging_duration_percent + '%',
      sim.effective.mining_duration_percent + '%', state, Math.floor(age / 1000) + ' s ago']);
  });
  field('summary').textContent = online ? applied + '/' + online + ' online sims applied' : 'No online sim acknowledgement';
  if (!rows.length) {
    const empty = row(['No sim acknowledgement yet. Deploy the updated sim first.']);
    empty.firstElementChild.colSpan = 5;
    rows.push(empty);
  }
  field('sims').replaceChildren(...rows);
}
async function request(options = {}) {
  const response = await fetch(URL, { cache: 'no-store', ...options });
  if (!response.ok) {
    if (response.status === 401) location.href = '/login';
    throw new Error((await response.text()) || 'HTTP ' + response.status);
  }
  return response.json();
}
async function refresh(force = false) {
  if (busy) return;
  busy = true;
  try {
    const data = await request();
    render(data, force);
    editable(true);
    if (force || !expected) say('Settings loaded.');
    else if (field('status').textContent === 'Reading settings…') say('Settings loaded.');
  } catch (error) {
    editable(false);
    say(error.message);
  } finally { busy = false; }
}
for (const id of ['logging', 'mining']) field(id).addEventListener('input', () => { dirty = true; });
field('reset').addEventListener('click', () => {
  field('logging').value = '';
  field('mining').value = '';
  dirty = true;
  say('TOML defaults selected. Save to apply.');
});
field('refresh').addEventListener('click', () => {
  if (!dirty || window.confirm('Discard unsaved changes?')) refresh(true);
});
const value = id => field(id).value === '' ? null : Number(field(id).value);
field('settings-form').addEventListener('submit', async event => {
  event.preventDefault();
  if (busy || expected === null) return;
  busy = true;
  editable(false);
  try {
    const settings = { logging_duration_percent: value('logging'), mining_duration_percent: value('mining') };
    const data = await request({ method: 'POST', headers: heads, body: JSON.stringify({
      settings, expected, reason: field('reason').value
    }) });
    render(data, true);
    field('reason').value = '';
    say('Saved. Waiting for the sims to acknowledge the change.');
  } catch (error) { say(error.message); }
  finally { editable(true); busy = false; }
});
field('logout').addEventListener('click', async () => {
  await fetch('/api/auth/logout', { method: 'POST', headers: heads });
  location.href = '/login';
});
fetch('/api/auth/me').then(response => response.ok ? response.json() : null).then(me => {
  if (!me) return;
  field('me').textContent = me.actor.username;
  field('logout').hidden = me.mode !== 'server';
}).catch(() => {});
refresh();
setInterval(refresh, 3000);
