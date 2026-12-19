// SPDX-License-Identifier: AGPL-3.0-or-later
const $ = id => document.getElementById(id);
const headers = { 'Content-Type': 'application/json', 'X-Blighted-Admin': '1' };
let database = 'world', tables = [], selected = null, page = null, offset = 0;
let filter = '', filterColumn = null, reveal = false, revealReason = '', busy = false;
let editing = null, fields = [];
const size = 25;
const status = message => { $('status').textContent = message; };
const editStatus = message => { $('edit-status').textContent = message; };
function el(tag, value) {
  const node = document.createElement(tag);
  if (value !== undefined) node.textContent = value;
  return node;
}
function cell(tr, value, tag = 'td') {
  const node = el(tag, value);
  tr.append(node);
  return node;
}
async function request(action, body) {
  const res = await fetch('/api/staff/database/' + database + '/' + action, {
    cache: 'no-store', credentials: 'same-origin',
    ...(body === undefined ? {} : { method: 'POST', headers, body: JSON.stringify(body) })
  });
  if (res.status === 401) { location.href = '/login'; throw new Error('Session expired'); }
  if (!res.ok) throw new Error((await res.text()) || 'HTTP ' + res.status);
  return res.json();
}
function controls() {
  $('database').disabled = busy;
  $('refresh').disabled = busy || !selected;
  $('prev').disabled = busy || offset === 0;
  $('next').disabled = busy || !page?.has_more;
  $('table-list').inert = busy;
  $('filter-form').inert = busy;
  $('reveal').disabled = busy;
  $('save').disabled = busy;
  $('close-editor').disabled = busy;
}
async function run(task, report = status) {
  if (busy) return;
  busy = true;
  controls();
  try { await task(); } catch (error) { report(error.message); }
  finally { busy = false; controls(); }
}
function drawTables() {
  const query = $('table-search').value.toLowerCase();
  const matches = tables.filter(t => (t.schema + '.' + t.name).toLowerCase().includes(query));
  $('table-count').textContent = matches.length + ' / ' + tables.length + ' tables';
  $('table-list').replaceChildren(...matches.map(t => {
    const button = el('button', t.schema + '.' + t.name);
    button.type = 'button';
    button.setAttribute('aria-current', String(t === selected));
    const count = t.estimated_rows === null ? 'Estimate unavailable' : '~' + t.estimated_rows.toLocaleString() + ' rows';
    button.append(el('small', count + (t.sensitive ? ' · Sensitive' : '')));
    if (t.sensitive) button.lastElementChild.className = 'db-sensitive';
    button.addEventListener('click', () => run(async () => select(t)));
    return button;
  }));
}
function scrub() {
  page = null;
  $('rows').replaceChildren();
  $('row-head').replaceChildren();
  $('columns').replaceChildren();
  $('filter-column').replaceChildren();
  $('page-info').textContent = '';
}
function hideReveal() {
  reveal = false;
  revealReason = '';
  $('reveal').textContent = 'Reveal sensitive data';
}
async function loadTables() {
  selected = null;
  tables = [];
  hideReveal();
  scrub();
  $('table-title').textContent = 'Select a table';
  $('table-controls').hidden = true;
  drawTables();
  status('Loading tables…');
  tables = await request('tables');
  drawTables();
  status('Select a table to browse its rows.');
}
async function select(t) {
  selected = t;
  offset = 0; filter = ''; filterColumn = null;
  $('filter').value = '';
  hideReveal();
  scrub();
  $('structure-box').hidden = true;
  $('structure').setAttribute('aria-expanded', 'false');
  $('table-title').textContent = t.schema + '.' + t.name;
  $('table-controls').hidden = false;
  drawTables();
  await readPage();
}
function readBody(locator = null) {
  return { query: { schema: selected.schema, table: selected.name, offset,
    filter_column: filterColumn, filter: filter || null, locator },
    reveal, confirmed: reveal, reason: revealReason };
}
async function readPage() {
  if (!selected) return;
  status('Reading rows…');
  page = null;
  $('rows').replaceChildren();
  $('row-head').replaceChildren();
  const data = await request('read', readBody());
  page = data;
  drawPage();
  status('Loaded ' + data.rows.length + ' rows. Row order is physical; refresh after concurrent changes.');
}
function drawPage() {
  const cols = page.columns;
  const labeled = cols.some(c => c.sensitive);
  $('sensitivity').textContent = labeled
    ? (reveal ? 'Sensitive values are visible. Hide them again when finished.' : 'Sensitive values are masked. Reveal requires a reason and is audited.')
    : 'No sensitive names detected; classification is heuristic, not a guarantee.';
  const head = el('tr');
  cell(head, 'Action', 'th');
  for (const c of cols) {
    const th = cell(head, c.name + (c.sensitive ? ' ⚠' : ''), 'th');
    th.title = c.data_type;
    if (c.sensitive) th.className = 'db-sensitive';
  }
  $('row-head').replaceChildren(head);
  $('rows').replaceChildren(...page.rows.map(row => {
    const tr = el('tr');
    const edit = el('button', 'Edit');
    edit.type = 'button';
    edit.addEventListener('click', () => run(() => openEditor(row.locator)));
    cell(tr, '').append(edit);
    row.cells.forEach(c => {
      const td = cell(tr, c.masked ? '••••••' : c.value === null ? 'NULL' : c.value + (c.truncated ? '…' : ''));
      if (c.masked) td.className = 'db-sensitive';
    });
    return tr;
  }));
  $('columns').replaceChildren(...cols.map(c => {
    const tr = el('tr');
    for (const v of [c.name, c.data_type, c.nullable ? 'Yes' : 'No', c.primary_key ? 'Yes' : 'No',
      c.generated ? 'Yes' : 'No', c.sensitive ? 'Sensitive' : '—']) cell(tr, v);
    return tr;
  }));
  $('filter-column').replaceChildren(el('option', 'Select column'), ...cols.filter(c => !c.sensitive || reveal).map(c => {
    const option = el('option', c.name);
    option.value = c.name;
    return option;
  }));
  $('filter-column').firstElementChild.value = '';
  $('filter-column').value = filterColumn ?? '';
  $('page-info').textContent = page.rows.length ? (offset + 1) + '–' + (offset + page.rows.length) : 'No rows on this page';
}
function closeEditor() {
  editing = null; fields = [];
  $('edit-fields').replaceChildren();
  $('reason').value = '';
  editStatus('');
  if ($('editor').open) $('editor').close();
}
async function openEditor(locator) {
  const data = await request('read', readBody(locator));
  editing = data.rows[0];
  fields = [];
  $('edit-title').textContent = 'Edit ' + selected.schema + '.' + selected.name;
  $('edit-fields').replaceChildren();
  data.columns.forEach((column, i) => {
    const cell = editing.cells[i];
    const box = el('div'); box.className = 'db-edit-row';
    const title = el('strong', column.name + ' · ' + column.data_type + (column.primary_key ? ' · PK' : '') + (column.sensitive ? ' · Sensitive' : ''));
    if (column.sensitive) title.className = 'db-sensitive';
    box.append(title);
    if (cell.masked) {
      box.append(el('small', 'Masked. Close this editor and reveal sensitive data to edit.'));
    } else {
      const input = el('textarea');
      input.setAttribute('aria-label', column.name);
      input.value = cell.value ?? '';
      const nullBox = el('input'); nullBox.type = 'checkbox'; nullBox.checked = cell.value === null;
      const label = el('label'); label.append(nullBox, document.createTextNode(' SQL NULL'));
      const original = input.value;
      let replace = null;
      const disabled = () => {
        input.disabled = column.generated || nullBox.checked || (cell.truncated && !replace?.checked);
        nullBox.disabled = column.generated || !column.nullable || (cell.truncated && !replace?.checked);
      };
      if (cell.truncated && !column.generated) {
        replace = el('input'); replace.type = 'checkbox';
        const notice = el('label');
        notice.append(replace, document.createTextNode(' Replace entire large value (preview truncated; original content will be lost)'));
        box.append(notice);
        replace.addEventListener('change', () => {
          input.value = replace.checked ? '' : original;
          nullBox.checked = false;
          disabled();
        });
      }
      nullBox.addEventListener('change', disabled);
      box.append(input, label);
      if (column.generated) box.append(el('small', 'Generated by PostgreSQL — read only.'));
      if (cell.truncated) box.append(el('small', 'Preview limited to 65,536 characters.'));
      disabled();
      fields.push({ column, cell, input, nullBox, original, replace });
    }
    $('edit-fields').append(box);
  });
  $('reason').value = '';
  editStatus('');
  $('editor').showModal();
}
$('database').addEventListener('change', () => {
  database = $('database').value; $('table-search').value = ''; run(loadTables);
});
$('table-search').addEventListener('input', drawTables);
$('refresh').addEventListener('click', () => run(readPage));
$('prev').addEventListener('click', () => run(async () => { offset = Math.max(0, offset - size); await readPage(); }));
$('next').addEventListener('click', () => run(async () => { if (page?.has_more) { offset += size; await readPage(); } }));
$('structure').addEventListener('click', () => {
  $('structure-box').hidden = !$('structure-box').hidden;
  $('structure').setAttribute('aria-expanded', String(!$('structure-box').hidden));
});
$('filter-form').addEventListener('submit', event => {
  event.preventDefault();
  run(async () => {
    filterColumn = $('filter-column').value || null; filter = $('filter').value;
    if (filter && !filterColumn) { status('Select a filter column first.'); return; }
    offset = 0; await readPage();
  });
});
$('clear-filter').addEventListener('click', () => run(async () => {
  filter = ''; filterColumn = null; $('filter').value = ''; offset = 0; await readPage();
}));
$('reveal').addEventListener('click', () => {
  if (busy || !selected) return;
  if (reveal) {
    hideReveal(); filter = ''; filterColumn = null; $('filter').value = ''; offset = 0;
    scrub(); run(readPage); return;
  }
  const reason = prompt('Why do you need sensitive data? This reason will be audited. Do not enter secret values.');
  if (!reason?.trim() || reason.length > 500) return;
  if (!confirm('Reveal potentially private or authentication-related data for this table?')) return;
  reveal = true; revealReason = reason; $('reveal').textContent = 'Hide sensitive data';
  run(readPage);
});
$('editor').addEventListener('cancel', event => { event.preventDefault(); if (!busy) closeEditor(); });
$('close-editor').addEventListener('click', () => { if (!busy) closeEditor(); });
$('edit-form').addEventListener('submit', event => {
  event.preventDefault();
  if (busy || !editing) return;
  const changed = fields.filter(f => !f.column.generated && (!f.cell.truncated || f.replace?.checked) &&
    (f.replace?.checked || f.nullBox.checked !== (f.cell.value === null) ||
      (!f.nullBox.checked && f.input.value !== f.original)));
  if (!changed.length) { editStatus('No changes.'); return; }
  const reason = $('reason').value.trim();
  if (!reason) { editStatus('An audit reason is required.'); return; }
  const names = changed.map(f => f.column.name).join(', ');
  if (!confirm('Update ONE row of ' + selected.schema + '.' + selected.name + '?\nColumns: ' + names + '\nThis bypasses gameplay validation and can affect related tables.')) return;
  const sensitive = changed.some(f => f.column.sensitive);
  if (sensitive && !confirm('SENSITIVE UPDATE: this may affect credentials, access, or private player data. Confirm?')) return;
  run(async () => {
    const result = await request('update', {
      schema: selected.schema, table: selected.name, locator: editing.locator,
      changes: changed.map(f => ({ column: f.column.name, value: f.nullBox.checked ? null : f.input.value })),
      confirmed: true, sensitive_confirmed: sensitive, reason
    });
    closeEditor();
    try { await readPage(); } catch (error) {
      status('Row saved; refresh failed: ' + error.message + (result.audit_persisted ? '' : ' — final audit write failed; check server log.'));
      return;
    }
    status(result.audit_persisted ? 'Row saved and audited.' : 'Row saved, but final audit write failed. Check the server log; do not retry blindly.');
  }, editStatus);
});
$('logout').addEventListener('click', async () => {
  scrub(); closeEditor(); hideReveal();
  await fetch('/api/auth/logout', { method: 'POST', headers });
  location.href = '/login';
});
fetch('/api/auth/me', { cache: 'no-store' }).then(r => r.ok ? r.json() : null).then(me => {
  if (!me) return;
  $('me').textContent = me.actor?.username ?? '';
  $('logout').hidden = false;
}).catch(() => {});
run(loadTables);
