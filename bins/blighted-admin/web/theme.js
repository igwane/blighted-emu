// SPDX-License-Identifier: AGPL-3.0-or-later
// The page theme: night watch (dark) unless the viewer chose the day theme. A plain script in
// <head>, so the page never shows the other theme first. The choice stays in this browser.
(() => {
  const DARK = 'dark';
  const LIGHT = 'light';
  const STORAGE_KEY = 'blighted-admin-theme';
  const BUTTON_ID = 'theme';
  const root = document.documentElement;

  function saved() {
    try {
      return localStorage.getItem(STORAGE_KEY);
    } catch {
      return null;
    }
  }

  function keep(theme) {
    try {
      localStorage.setItem(STORAGE_KEY, theme);
    } catch {
      // Without storage the choice lasts until the page is left.
    }
  }

  root.dataset.theme = saved() === LIGHT ? LIGHT : DARK;
  document.addEventListener('DOMContentLoaded', () => {
    // Keep the extension in the rail of the existing pages, without rewriting each page.
    for (const rail of document.querySelectorAll('nav.rail')) {
      const staff = rail.querySelector('a[href="/staff"]');
      if (staff && !rail.querySelector('a[href="/market"]')) {
        const market = document.createElement('a');
        market.href = '/market';
        market.textContent = 'Market';
        staff.after(market);
      }
      const market = rail.querySelector('a[href="/market"]');
      if (market && !rail.querySelector('a[href="/settings"]')) {
        const settings = document.createElement('a');
        settings.href = '/settings';
        settings.textContent = 'Settings';
        market.after(settings);
      }
    }
    const button = document.getElementById(BUTTON_ID);
    const label = () => {
      button.textContent = root.dataset.theme === DARK ? 'Day' : 'Night';
      button.title = root.dataset.theme === DARK ? 'Use the day (light) theme' : 'Use the night (dark) theme';
    };
    label();
    button.addEventListener('click', () => {
      root.dataset.theme = root.dataset.theme === DARK ? LIGHT : DARK;
      keep(root.dataset.theme);
      label();
    });
  });
})();
