// SPDX-License-Identifier: AGPL-3.0-or-later
// Read-only staff market page. All item IDs and server data are rendered as text.
import { RANK_NAMES } from '/web/gm.js';

const field = (id) => document.getElementById(id);
const number = (value) => value == null ? '—' : Number(value).toLocaleString();
const gold = (cents) => cents == null ? '—' : (Number(cents) / 100).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const when = (value) => value == null ? '—' : new Date(value).toLocaleString();
let snapshot = null;
let loading = false;
let headAdmin = false;
let managementReady = false;
let dirty = true;
let busy = false;
let preview = null;
let savedSettings = null;
let marketResources = [];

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
    for (const [id, columns] of [['merchants', 3], ['items', 5], ['orders', 9], ['purchases', 5]]) {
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
  table('purchases',(snapshot.purchases??[]).map(p=>row([p.seller,p.item_id,number(p.quantity),gold(p.cost_cents),when(p.at)])),5,'No player offers purchased yet.');
  const items = snapshot.items.filter(matches);
  table('items', items.map((item) => row([
    item.item_id, number(item.sell_units), gold(item.lowest_sell_cents),
    number(item.buy_units), gold(item.highest_buy_cents),
  ])), 5, 'No matching active items.');
  const orders = snapshot.orders.filter((order) => matches(order)
    && (!side || String(order.kind) === side)
    && (!origin || order.virtual_merchant === (origin === 'merchant')));
  field('order-count').textContent = `${orders.length} shown`;
  table('orders', orders.map((o) => {
    const tr = row([
      o.item_id, o.kind === 1 ? 'Sell' : 'Buy', number(o.quantity_open), gold(o.price_cents),
      o.virtual_merchant ? 'IGWMarket' : 'Player', o.outpost, when(o.expires_at), o.id,
    ]);
    const action = document.createElement('td');
    if (headAdmin && managementReady && o.virtual_merchant) {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'danger';
      button.textContent = 'Cancel';
      button.disabled = busy || dirty || !savedSettings?.merchant_id;
      button.addEventListener('click', () => cancelOrder(o.id));
      action.append(button);
    } else {
      action.textContent = '—';
    }
    tr.append(action);
    return tr;
  }), 9, 'No matching open orders.');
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


const MARKET_API = '/api/staff/market';
const writeHeaders = { 'Content-Type': 'application/json', 'X-Blighted-Admin': '1' };
function managementMessage(message) { field('management-status').textContent = message; }

async function request(path, body) {
  const options = body === undefined ? {cache:'no-store'} : {
    method:'POST', headers:writeHeaders, body:JSON.stringify(body), cache:'no-store',
  };
  const response = await fetch(MARKET_API + path, options);
  if (response.status === 401) {
    window.location.assign('/login');
    throw new Error('Session expired.');
  }
  if (!response.ok) throw new Error((await response.text()) || `Request failed (${response.status}).`);
  return await response.json();
}

function option(value, label) {
  const el = document.createElement('option');
  el.value = String(value); el.textContent = label;
  return el;
}

function control(value, name, min, max) {
  if (name === 'item_id') {
    const el = document.createElement('input');
    el.name = name;
    el.required = true;
    el.setAttribute('list','market-catalog');
    el.setAttribute('aria-label','Tradable item ID');
    const existing = marketResources.find(item => item.id.toLowerCase() === String(value).toLowerCase());
    el.value = existing?.id || value || '';
    el.title = existing?.name || '';
    return el;
  }
  const el = document.createElement('input');
  el.type = 'number';
  el.value = value;
  el.name = name;
  el.required = true;
  el.setAttribute('aria-label', name.replaceAll('_',' '));
  el.min = min; el.max = max; el.step = 1;
  return el;
}

function addRule(rule = {item_id:'',sell_target:0,sell_price_cents:20,buy_target:0,buy_price_cents:10}) {
  if (field('market-rules').children.length >= 400) return;
  const tr = document.createElement('tr');
  for (const [name,min,max] of [['item_id',0,0],['sell_target',0,100],['sell_price_cents',1,1000000],
                                 ['buy_target',0,100],['buy_price_cents',1,1000000]]) {
    const td = document.createElement('td');
    td.append(control(rule[name],name,min,max));
    tr.append(td);
  }
  const action = document.createElement('td');
  const remove = document.createElement('button');
  remove.type = 'button'; remove.textContent = 'Remove';
  remove.addEventListener('click', () => { tr.remove(); changed(); });
  action.append(remove); tr.append(action);
  field('market-rules').append(tr);
}

// Round-robin across item families/groups instead of filling the market with one resource.
function diverse(items, limit, special=false) {
  const groups = new Map();
  for (const item of items) {
    const key = [item.category,item.family,item.group].join('/');
    if (!groups.has(key)) groups.set(key,[]);
    groups.get(key).push(item);
  }
  const sorted = [...groups.values()];
  for (const group of sorted) group.sort((a,b)=>(special ? (b.rarity??0)-(a.rarity??0)||(b.tier??0)-(a.tier??0) : (a.tier??9)-(b.tier??9))||a.name.localeCompare(b.name)||a.id.localeCompare(b.id));
  const result = [];
  for (let i=0; result.length<limit && sorted.some(group=>i<group.length);i++) {
    for (const group of sorted) {
      if (group[i]) result.push(group[i]);
      if (result.length===limit) break;
    }
  }
  return result;
}

function starterAssortment(catalog, limit=240) {
  const selected = new Map();
  const add = items => {
    for (const item of items) {
      if (selected.size>=limit) break;
      selected.set(item.id.toLowerCase(),item);
    }
  };
  const lower = value => String(value??'').toLowerCase();
  const weapon = i => lower(i.category)==='weapons';
  const equips = i => (i.gear_score??0)>0;
  const resource = i => lower(i.category)==='resources' && !equips(i);
  const consumable = i => !equips(i) && (lower(i.category)==='consumables'||lower(i.item_type)==='consumable');
  // Prefer entries with a real localized name and avoid internal/test definitions.
  const usable = catalog.filter(i=>i.name && i.name!==i.id && !/(^|[_-])(debug|test|dummy|deprecated|unused)([_-]|$)/i.test(i.id));
  const seed = ['FlintT1','WoodT1','IronOreT1','FiberT1','RawhideT1','StoneT1','CharcoalT1',
    'TimberT2','IngotT2','ClothT2','LeatherT2','HealthPotionT1','ManaPotionT1'];
  add(seed.map(id=>catalog.find(i=>lower(i.id)===lower(id))).filter(Boolean));
  add(diverse(usable.filter(i=>weapon(i)&&equips(i)&&i.rarity>=2&&i.tier>=3),12,true));
  add(diverse(usable.filter(i=>equips(i)&&i.tier<=3&&i.rarity<=1),28));
  add(diverse(usable.filter(i=>consumable(i)&&i.tier<=3&&!resource(i)),45));
  add(diverse(usable.filter(i=>resource(i)&&i.tier<=3),155));
  // Backfill when installed content has fewer items in a particular group.
  add(diverse(usable.filter(i=>resource(i)||consumable(i)),limit));
  add(diverse(catalog.filter(i=>resource(i)||consumable(i)),limit));
  return [...selected.values()].map(item=>{
    const gear = equips(item);
    const tier = item.tier||1;
    const price = gear ? (item.rarity>=2 ? 3000*tier : 500*tier) : (consumable(item)?50*tier:20*tier);
    return {item_id:item.id,sell_target:gear?1:Math.min(item.max_stack||1,resource(item)?40:15),
      sell_price_cents:price,buy_target:0,buy_price_cents:Math.max(1,Math.floor(price/2))};
  });
}
function applyPreset() {
  const rules = starterAssortment(marketResources);
  if (!rules.length) throw new Error('No eligible items in the installed catalog.');
  if (!window.confirm(`Replace current rules with ${rules.length} catalog items? Existing posted orders remain intact. Review and save the proposed settings before publishing.`)) return;
  field('market-rules').replaceChildren();
  rules.forEach(addRule);
  field('daily-sell').value = Math.max(10000,rules.reduce((sum,r)=>sum+r.sell_target,0));
  field('daily-buy').value = 10000;
  field('max-open').value = Math.max(300,rules.length+20);
  if ([...field('duration-days').options].some(o=>o.value==='7')) field('duration-days').value='7';
  field('enable-buys').checked = false;
  field('auto-buy').checked = true;
  field('automatic-cycle').checked = false;
  const players = [...field('player-seller').options].filter(o=>o.value);
  if (players.length===1) field('player-seller').value = players[0].value;
  changed();
  managementMessage(`${rules.length} items ready. Select the seller, review the budget, save, then preview.`);
}
function showPreview(value) {
  preview = value;
  const orders = (value?.proposals ?? []).map(p=>row([p.item_id,p.side,number(p.quantity),gold(p.price_cents),number(p.market_open_units)]));
  const purchases = (value?.purchases ?? []).map(p=>row([p.item_id,'BUY listed offer',number(p.quantity),gold(p.price_cents),`Cost incl. tax: ${gold(p.cost_cents)}`]));
  table('market-preview',[...purchases,...orders],5,value ? 'Nothing to buy or replenish.' : 'Save your configuration, then run a preview.');
  field('budget-status').textContent = value ? `24-hour purchase funds used: ${gold(value.daily_buy_used_cents)} / ${gold(value.daily_buy_budget_cents)} gold.` : '';
}

function buttons() {
  const disabled = busy || !managementReady;
  field('save-market').disabled = disabled;
  field('provision').disabled = disabled;
  field('preset').disabled = disabled;
  field('add-rule').disabled = disabled || field('market-rules').children.length >= 400;
  const canPlan = managementReady && !dirty && !!savedSettings?.merchant_id && !!savedSettings?.outpost;
  field('plan-market').disabled = busy || !canPlan;
  field('apply-market').disabled = busy || !canPlan || !preview?.publication_enabled || !(preview?.proposals?.length || preview?.purchases?.length);
  show();
}

function changed() {
  dirty = true;
  showPreview(null);
  managementMessage('Configuration has unsaved changes.');
  buttons();
}

function collect() {
  const form = field('market-config-form');
  if (!form.reportValidity()) throw new Error('Correct the configuration values.');
  const value = (id) => Number(field(id).value);
  return {
    merchant_id: field('merchant-select').value || null,
    outpost: field('outpost-select').value || null,
    duration_days: value('duration-days'),
    daily_sell_units: value('daily-sell'),
    daily_buy_cents: Math.round(value('daily-buy')*100),
    max_open_orders: value('max-open'),
    allow_virtual_issuance: field('allow-issuance').checked,
    enable_buy_orders: field('enable-buys').checked,
    auto_buy_player_offers: field('auto-buy').checked,
    buyer_seller_id: field('player-seller').value || null,
    automatic_cycle: field('automatic-cycle').checked,
    rules: [...field('market-rules').rows].map(tr => {
      const read = name => tr.querySelector(`[name="${name}"]`).value;
      return { item_id:read('item_id').trim(),sell_target:Number(read('sell_target')),
        sell_price_cents:Number(read('sell_price_cents')),buy_target:Number(read('buy_target')),
        buy_price_cents:Number(read('buy_price_cents')) };
    }),
  };
}

function reason() {
  const text = field('market-reason').value.trim();
  if (!text || text.length > 500) throw new Error('Enter an audit reason (max. 500 characters).');
  return text;
}

async function loadManagement() {
  const data = await request('/config');
  const s = data.settings;
  marketResources = data.resources ?? [];
  field('resource-count').textContent = `${marketResources.length} eligible items`;
  field('market-catalog').replaceChildren(...marketResources.map(i=>option(i.id, `${i.name} · ${i.category} · T${i.tier??'?'}`)));
  field('player-seller').replaceChildren(option('', 'All players'),...(data.players??[]).map(p=>option(p.id,p.name)));
  field('player-seller').value = s.buyer_seller_id || '';
  if (s.buyer_seller_id && !field('player-seller').value) {
    field('player-seller').append(option(s.buyer_seller_id,'Previously selected character (unavailable)'));
    field('player-seller').value = s.buyer_seller_id;
  }
  savedSettings = s;
  field('merchant-select').replaceChildren(option('', 'Not configured'),
    ...data.merchants.map(m=>option(m.id,`${m.name} — locked`)));
  field('merchant-select').value = s.merchant_id || '';
  if (s.merchant_id && !field('merchant-select').value) {
    savedSettings = {...s,merchant_id:null};
  }
  field('outpost-select').replaceChildren(option('', 'Select settlement'),
    ...data.settlements.map(o=>option(o.id,`${o.name} · ${o.x.toFixed(0)}, ${o.y.toFixed(0)}`)));
  field('outpost-select').value = s.outpost || '';
  if (s.outpost && !field('outpost-select').value) savedSettings={...savedSettings,outpost:null};
  field('duration-days').replaceChildren(...data.durations.map(d=>option(d,`${d} day(s)`)));
  field('duration-days').value = String(s.duration_days);
  field('daily-sell').value = s.daily_sell_units;
  field('daily-buy').value = s.daily_buy_cents / 100;
  field('max-open').value = s.max_open_orders;
  field('allow-issuance').checked = s.allow_virtual_issuance;
  field('enable-buys').checked = s.enable_buy_orders;
  field('auto-buy').checked = s.auto_buy_player_offers;
  field('automatic-cycle').checked = s.automatic_cycle;
  field('market-rules').replaceChildren();
  s.rules.forEach(addRule);
  showPreview(null);
  dirty = false;
  managementReady = true;
  buttons();
  const invalid = s.rules.filter(rule => !marketResources.some(item => item.id.toLowerCase() === rule.item_id.toLowerCase()));
  if (invalid.length) {
    managementMessage(`Replace or remove the ineligible rules: ${invalid.map(rule => rule.item_id).join(', ')}.`);
  } else {
    managementMessage(s.automatic_cycle ? 'Automatic cycle enabled (every five minutes).' : s.allow_virtual_issuance ? 'Publication enabled. Run a manual preview.' : 'Publication disabled.');
  }
}

async function action(work) {
  if (busy) return;
  busy = true;
  buttons();
  try {await work();}
  catch (error) {
    showPreview(null);
    managementMessage(error.message || 'Operation failed; refresh the market before retrying.');
  } finally {busy = false;buttons();}
}

async function cancelOrder(id) {
  await action(async () => {
    const why = reason();
    if (!window.confirm('Cancel this IGWMarket order? Remaining goods or funds will return to its locked account.')) return;
    await request('/cancel',{id,reason:why,confirm:true});
    showPreview(null);
    managementMessage('Order cancelled.');
    await refresh();
  });
}

field('market-config-form').addEventListener('input', (event) => {
  if (event.target.id !== 'market-reason') changed();
});
field('market-config-form').addEventListener('change', (event) => {
  if (event.target.id !== 'market-reason') changed();
});
field('add-rule').addEventListener('click', () => { addRule(); changed(); });
field('preset').addEventListener('click', () => { try { applyPreset(); } catch(error) { managementMessage(error.message); } });
field('market-config-form').addEventListener('submit', event => {
  event.preventDefault();
  action(async () => {
    const s = collect();
    const why = reason();
    if (s.allow_virtual_issuance && !savedSettings?.allow_virtual_issuance
        && !window.confirm('Enable bounded virtual goods and optional purchase funds? Nothing is posted until a preview is confirmed.')) return;
    if (s.automatic_cycle && !s.allow_virtual_issuance) throw new Error('Enable issuance to run automatically.');
    if (s.auto_buy_player_offers && (!savedSettings?.auto_buy_player_offers || s.buyer_seller_id!==savedSettings?.buyer_seller_id || s.daily_buy_cents!==savedSettings?.daily_buy_cents)
         && !window.confirm(`Buy sell orders from ${field('player-seller').selectedOptions[0]?.textContent} at asking price, subject to a rolling 24-hour budget of ${gold(s.daily_buy_cents)} gold including tax?`)) return;
    if (s.automatic_cycle && !savedSettings?.automatic_cycle && !window.confirm('Start recurring publication and purchases every five minutes while the admin server runs? No confirmation is requested for individual cycles.')) return;
    await request('/config',{settings:s,reason:why});
    savedSettings = s; dirty = false; showPreview(null);
    managementMessage(s.automatic_cycle ? 'Configuration saved. Automatic cycle enabled.' : 'Configuration saved. Automatic cycle disabled.');
  });
});
field('provision').addEventListener('click', () => action(async () => {
  const why = reason();
  if (!window.confirm('Create or reuse the locked IGWMarket service character? Unsaved form changes are discarded and publication is disabled.')) return;
  await request('/provision',{confirm:true,reason:why});
  await loadManagement();
  managementMessage('Locked merchant ready. Select a settlement and save the rules.');
  await refresh();
}));
field('plan-market').addEventListener('click', () => action(async () => {
  if (dirty) throw new Error('Save the current configuration first.');
  managementMessage('Calculating the preview…');
  const data = await request('/plan',{});
  showPreview(data);
  managementMessage(`${data.proposals.length} proposed order(s), ${data.purchases?.length??0} player purchase(s). No data was changed.`);
}));
field('apply-market').addEventListener('click', () => action(async () => {
  if (!preview || dirty || !preview.publication_enabled) throw new Error('Save and preview an enabled configuration first.');
  const why = reason();
  if (!window.confirm(`Publish ${preview.proposals.length} order(s) and buy ${preview.purchases?.length??0} listed offer(s)? The server checks this exact preview again before writing.`)) return;
  const result = await request('/apply',{confirm:true,reason:why,expected:preview});
  showPreview(null);
  managementMessage(`Published ${result.published.length} order(s); bought ${result.purchased?.length??0} offer(s); skipped ${result.skipped?.length??0} changed offer(s).`);
  await refresh();
}));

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
    headAdmin = me.actor.rank === 'head_admin';
  }
} catch (_) {
  // The market API still enforces the session and role.
}
if (headAdmin) {
  field('market-management').hidden = false;
  field('market-mode').textContent = 'Head admin';
  try { await loadManagement(); }
  catch (error) { managementMessage(error.message || 'Management settings unavailable.');buttons(); }
}
await refresh();
setInterval(() => {
  if (!document.hidden) refresh();
}, 30000);
