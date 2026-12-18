// SPDX-License-Identifier: AGPL-3.0-or-later
// Read-only staff market page. All item IDs and server data are rendered as text.
import { RANK_NAMES } from '/web/gm.js';

const field = (id) => document.getElementById(id);
const number = (value) => value == null ? '—' : Number(value).toLocaleString();
const gold = (cents) => cents == null ? '—' : (Number(cents) / 100).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const when = (value) => value == null ? '—' : new Date(value).toLocaleString();
let snapshot = null;
let loading = false;

function row(values) {
  const tr = document.createElement('tr');
  for (const value of values) {
    const td = document.createElement('td');
    td.textContent = value ?? '—';
    tr.append(td);
  }
  return tr;
}

function table(id, rows, columns, empty) {
  if (rows.length === 0) {
    const tr = row([empty]);
    tr.firstElementChild.colSpan = columns;
    tr.className = 'empty';
    field(id).replaceChildren(tr);
  } else {
    field(id).replaceChildren(...rows);
  }
}

function show() {
  const totals = snapshot?.totals ?? {};
  field('open-orders').textContent = number(totals.open_orders);
  field('sell-units').textContent = number(totals.sell_units);
  field('buy-units').textContent = number(totals.buy_units);
  field('buy-value').textContent = gold(totals.buy_value_cents);
  field('order-count').textContent = '';
  if (!snapshot) {
    for (const [id, columns] of [['merchants', 3], ['items', 5], ['orders', 8]]) {
      table(id, [], columns, 'Market unavailable.');
    }
    return;
  }
  const query = field('item-search').value.trim().toLowerCase();
  const matches = (item) => item.item_id.toLowerCase().includes(query);
  const side = field('order-side').value;
  const origin = field('order-origin').value;
  table('merchants', snapshot.merchants.map((m) => row([
    m.name, m.id, m.never_played && m.sole_character ? 'Eligible (never played)' : 'Not eligible',
  ])), 3, 'No IGWMarket character found.');
  const items = snapshot.items.filter(matches);
  table('items', items.map((item) => row([
    item.item_id, number(item.sell_units), gold(item.lowest_sell_cents),
    number(item.buy_units), gold(item.highest_buy_cents),
  ])), 5, 'No matching active items.');
  const orders = snapshot.orders.filter((order) => matches(order)
    && (!side || String(order.kind) === side)
    && (!origin || order.virtual_merchant === (origin === 'merchant')));
  field('order-count').textContent = `${orders.length} shown`;
  table('orders', orders.map((o) => row([
    o.item_id, o.kind === 1 ? 'Sell' : 'Buy', number(o.quantity_open), gold(o.price_cents),
    o.virtual_merchant ? 'IGWMarket' : 'Player', o.outpost, when(o.expires_at), o.id,
  ])), 8, 'No matching open orders.');
}

async function refresh() {
  if (loading) return;
  loading = true;
  field('refresh').disabled = true;
  try {
    const response = await fetch('/api/staff/market', { cache: 'no-store' });
    if (response.status === 401) {
      window.location.assign('/login');
      return;
    }
    if (!response.ok) {
      const messages = {403: 'Game master or admin rank required.', 404: 'The staff world database is not configured.'};
      throw new Error(messages[response.status] || `Market unavailable (${response.status}).`);
    }
    snapshot = await response.json();
    show();
    field('status').textContent = `Last refreshed: ${new Date().toLocaleTimeString()}`;
  } catch (error) {
    snapshot = null;
    show();
    field('status').textContent = error.message || 'Market unavailable.';
  } finally {
    loading = false;
    field('refresh').disabled = false;
  }
}

field('item-search').addEventListener('input', show);
field('order-side').addEventListener('change', show);
field('order-origin').addEventListener('change', show);
field('refresh').addEventListener('click', refresh);
field('market-tools').addEventListener('submit', (event) => event.preventDefault());
field('market-filters').addEventListener('submit', (event) => event.preventDefault());
field('logout').addEventListener('click', async () => {
  await fetch('/api/auth/logout', { method: 'POST', headers: { 'X-Blighted-Admin': '1' } });
  window.location.assign('/login');
});
try {
  const response = await fetch('/api/auth/me');
  if (response.ok) {
    const me = await response.json();
    field('me').textContent = `${me.actor.username} · ${RANK_NAMES[me.actor.rank] || me.actor.rank}`;
    field('logout').hidden = me.mode !== 'server';
  }
} catch (_) {
  // The market API still enforces the session and role.
}
await refresh();
setInterval(() => {
  if (!document.hidden) refresh();
}, 30000);
