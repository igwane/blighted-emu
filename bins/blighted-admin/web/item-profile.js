// SPDX-License-Identifier: AGPL-3.0-or-later
// Read-only item overview for Records. The rest of the record editor is unchanged.
import { iconUrl, rarityName } from '/web/gear.js';

const MAX_MODEL_BYTES = 32 * 1024 * 1024;

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== null && text !== undefined) node.textContent = String(text);
  if (className) node.className = className;
  return node;
}

async function getJson(url, signal) {
  const response = await fetch(url, { signal });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response.json();
}

function number(value) {
  return Number(value ?? 0).toLocaleString();
}

function coins(value) {
  return value == null ? '—' : (Number(value) / 100).toLocaleString(undefined, {
    minimumFractionDigits: 2, maximumFractionDigits: 2,
  });
}

function link(kind, id, onOpen) {
  const button = element('button', id, 'item-profile-link');
  button.type = 'button';
  button.addEventListener('click', () => onOpen(kind, id));
  return button;
}

function fact(label, value, rarity = null) {
  const box = element('div');
  if (rarity != null) {
    box.className = 'item-rarity';
    box.dataset.rarity = String(rarity);
  }
  box.append(element('dt', label), element('dd', value));
  return box;
}

function marketTile(label, price, units) {
  const box = element('div');
  box.append(element('small', label), element('b', coins(price)), element('small', `${number(units)} units`));
  return box;
}

// Exported for tests: distinguish an unlisted side from a real zero price.
export function marketSummary(data) {
  const grid = element('div', null, 'item-market-grid');
  grid.append(marketTile('From · sell orders', data.lowest_sell_cents, data.sell_units),
    marketTile('Up to · buy orders', data.highest_buy_cents, data.buy_units));
  return grid;
}

function makeRecipes(data, onOpen) {
  const recipes = data.recipes ?? [];
  if (!recipes.length) return [element('p', 'No crafting recipe producing this item was found in the loaded data.', 'item-detail-note')];
  const entries = recipes.map(recipe => {
    const section = element('div', null, 'item-recipe-entry');
    section.append(element('div', `${recipe.id} · yields ${recipe.quantity}`, 'item-recipe-title'));
    const facts = [recipe.tradeskill ? `${recipe.tradeskill} · level ${recipe.level}` : null,
      recipe.stations?.length ? recipe.stations.join(', ') : null,
      `Base fee (game data): ${recipe.base_fee ?? "—"}`].filter(Boolean).join(' · ');
    section.append(element('p', facts, 'item-detail-note'));
    const list = element('ul', null, 'item-recipe-components');
    for (const part of recipe.ingredients ?? []) {
      const row = element('li');
      row.append(document.createTextNode(`${part.quantity} × `));
      if (part.kind === 'item') row.append(link('item', part.name, onOpen));
      else {
        row.append(element('strong', part.name));
        const choices = element('div', null, 'item-link-list');
        for (const id of part.choices ?? []) choices.append(link('item', id, onOpen));
        if (part.choice_count > (part.choices?.length ?? 0)) {
          choices.append(element('small', `+${part.choice_count - part.choices.length} alternatives`));
        }
        row.append(choices);
      }
      list.append(row);
    }
    section.append(list);
    return section;
  });
  if (data.recipe_count > recipes.length) entries.push(element('p', `Showing ${recipes.length} of ${data.recipe_count} recipes.`, 'item-detail-note'));
  return entries;
}

function makeLoot(data, onOpen) {
  const rows = [];
  if (!data?.source_count) return [element('p', 'No loot table or bucket reference found. This does not exclude other acquisition methods.', 'item-detail-note')];
  rows.push(element('p', 'Potential references, not guaranteed drops. Level, tags, rolls and other conditions still apply.', 'item-detail-note'));
  const sources = element('div', null, 'item-link-list');
  for (const source of data.sources ?? []) {
    if (source.kind === 'table') sources.append(link('loot_table', source.id, onOpen));
    else sources.append(element('span', `${source.id} (bucket)`));
  }
  rows.push(sources);
  if (data.source_count > data.sources.length) rows.push(element('p', `Showing ${data.sources.length} of ${data.source_count} references.`, 'item-detail-note'));
  if (data.mob_count) {
    rows.push(element('h4', `Mob records using these tables (${data.mob_count})`));
    const mobs = element('div', null, 'item-link-list');
    for (const id of data.mobs ?? []) mobs.append(link('mob', id, onOpen));
    rows.push(mobs);
    if (data.mob_count > data.mobs.length) rows.push(element('p', `Showing ${data.mobs.length} of ${data.mob_count} mob records.`, 'item-detail-note'));
  }
  return rows;
}

/** One controller for the existing Records page. Never mutates the selected item. */
export function createItemProfile(onOpen) {
  const byId = id => document.getElementById(id);
  const panel = byId('item-profile');
  const status = byId('item-profile-status');
  const img = byId('item-profile-icon');
  const imgEmpty = byId('item-icon-empty');
  const mode2d = byId('item-view-2d');
  const mode3d = byId('item-view-3d');
  const modelPanel = byId('item-model-panel');
  const iconPanel = byId('item-icon-panel');
  const canvas = byId('item-model-canvas');
  const modelStatus = byId('item-model-status');
  const fileInput = byId('item-model-file');
  const reset = byId('item-model-reset');
  const market = byId('item-profile-market');
  const facts = byId('item-profile-facts');
  const recipeList = byId('item-recipe-list');
  const lootList = byId('item-loot-list');
  let generation = 0;
  let request = null;
  let modelRequest = null;
  let modelGeneration = 0;
  let viewer = null;
  let modelUrl = null;
  let file = null;
  let mode = '2d';

  function stopModel() {
    modelGeneration += 1;
    modelRequest?.abort();
    modelRequest = null;
    viewer?.dispose();
    viewer = null;
    canvas.hidden = true;
    reset.disabled = true;
  }

  async function loadModel(source) {
    stopModel();
    const current = modelGeneration;
    modelStatus.textContent = 'Loading model…';
    modelRequest = new AbortController();
    try {
      let buffer;
      if (source instanceof File) {
        if (source.size > MAX_MODEL_BYTES) throw new Error('Model exceeds 32 MiB.');
        buffer = await source.arrayBuffer();
      } else {
        if (typeof source !== 'string' || !source.startsWith('/api/gm/item-models/')) {
          throw new Error('Only locally supplied models are supported.');
        }
        const response = await fetch(source, { signal: modelRequest.signal });
        if (!response.ok) throw new Error(`Model unavailable (HTTP ${response.status}).`);
        if (Number(response.headers.get('Content-Length') ?? 0) > MAX_MODEL_BYTES) throw new Error('Model exceeds 32 MiB.');
        buffer = await response.arrayBuffer();
      }
      if (current !== modelGeneration) return;
      if (buffer.byteLength > MAX_MODEL_BYTES) throw new Error('Model exceeds 32 MiB.');
      const { createModelViewer } = await import('/web/item-model.js');
      if (current !== modelGeneration) return;
      canvas.hidden = false;
      const activeViewer = createModelViewer(canvas);
      viewer = activeViewer;
      await activeViewer.load(buffer);
      if (current !== modelGeneration) {
        activeViewer.dispose();
        return;
      }
      reset.disabled = false;
      modelStatus.textContent = 'Drag to rotate · scroll to zoom · right-drag to pan';
    } catch (error) {
      if (current !== modelGeneration || error.name === 'AbortError') return;
      viewer?.dispose();
      viewer = null;
      canvas.hidden = true;
      modelStatus.textContent = `Cannot preview: ${error.message}`;
    }
  }

  function setMode(next) {
    mode = next;
    mode2d.setAttribute('aria-pressed', String(mode === '2d'));
    mode3d.setAttribute('aria-pressed', String(mode === '3d'));
    iconPanel.hidden = mode !== '2d';
    modelPanel.hidden = mode !== '3d';
    if (mode === '2d') stopModel();
    else if (!viewer) {
      if (file || modelUrl) loadModel(file || modelUrl);
      else modelStatus.textContent = 'No 3D model for this item. Open a local, self-contained GLB file.';
    }
  }

  mode2d.addEventListener('click', () => setMode('2d'));
  mode3d.addEventListener('click', () => setMode('3d'));
  reset.addEventListener('click', () => viewer?.reset());
  fileInput.addEventListener('change', () => {
    file = fileInput.files?.[0] ?? null;
    if (file) loadModel(file);
  });
  img.addEventListener('error', () => {
    img.hidden = true;
    imgEmpty.hidden = false;
  });
  window.addEventListener('pagehide', stopModel);

  async function show(id, baseOfCopy = false) {
    const current = ++generation;
    request?.abort();
    request = new AbortController();
    const signal = request.signal;
    stopModel();
    modelUrl = null;
    file = null;
    fileInput.value = '';
    setMode('2d');
    panel.hidden = !id;
    if (!id) return;
    status.textContent = 'Loading item…';
    byId('item-profile-name').textContent = id;
    byId('item-profile-id').textContent = id;
    img.hidden = true;
    img.removeAttribute('src');
    imgEmpty.hidden = false;
    facts.replaceChildren();
    market.textContent = 'Loading market…';
    recipeList.replaceChildren();
    lootList.replaceChildren();
    byId('item-recipe-summary').textContent = 'Crafting recipes';
    byId('item-loot-summary').textContent = 'Potential loot sources';
    try {
      const data = await getJson(`/api/gm/item-profile/${encodeURIComponent(id)}`, signal);
      if (current !== generation) return;
      const item = data.item;
      const relations = data.relationships ?? {};
      status.textContent = baseOfCopy ? 'Active base item · new design not applied' : 'Active world content';
      byId('item-profile-name').textContent = item.name;
      byId('item-profile-id').textContent = item.id;
      const icon = iconUrl(item);
      if (icon) {
        img.alt = item.name;
        img.src = icon;
        img.hidden = false;
        imgEmpty.hidden = true;
      }
      modelUrl = data.model_url ?? null;
      if (mode === '3d' && !file && modelUrl) loadModel(modelUrl);
      const score = item.gear_score == null ? null :
        item.max_gear_score != null && item.max_gear_score !== item.gear_score
          ? `${item.gear_score}–${item.max_gear_score}` : item.gear_score;
      facts.replaceChildren(...[
        fact('Rarity', rarityName(item.rarity), item.rarity),
        fact('Category', item.family ? `${item.category} › ${item.family}` : item.category),
        item.tier != null ? fact('Tier', item.tier) : null,
        score != null ? fact('Gear score', score) : null,
        item.item_type ? fact('Type', item.item_type) : null,
        item.max_stack != null ? fact('Max stack', number(item.max_stack)) : null,
        item.group ? fact('Group', item.group) : null,
      ].filter(Boolean));
      byId('item-recipe-summary').textContent = `Crafting recipes (${relations.recipe_count ?? 0})`;
      recipeList.replaceChildren(...makeRecipes(relations, onOpen));
      byId('item-loot-summary').textContent = `Potential loot sources (${relations.loot?.source_count ?? 0})`;
      lootList.replaceChildren(...makeLoot(relations.loot, onOpen));
      try {
        const prices = await getJson(`/api/staff/market/item-summary/${encodeURIComponent(item.id)}`, signal);
        if (current === generation) {
          market.replaceChildren(marketSummary(prices),
            element('p', `${number(prices.open_orders)} open orders · prices per unit`, 'item-detail-note'));
        }
      } catch (error) {
        if (current === generation && error.name !== 'AbortError') market.textContent = 'Market data unavailable.';
      }
    } catch (error) {
      if (current !== generation || error.name === 'AbortError') return;
      status.textContent = `Overview unavailable (${error.message}); record fields remain accessible.`;
      market.textContent = '—';
      recipeList.replaceChildren(element('p', 'Data unavailable.', 'item-detail-note'));
      lootList.replaceChildren(element('p', 'Data unavailable.', 'item-detail-note'));
    }
  }
  return { show };
}
