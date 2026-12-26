(function () {
  'use strict';

  const PAGE_SIZE = 10;
  const HISTORY_KEY = 'nexus_search_history';
  const SAVED_KEY = 'nexus_saved_searches';
  const MODES = { web: 'Search the web', local: 'Search your files', tor: 'Search onion pages' };
  const ELSEWHERE = [
    ['DuckDuckGo', 'https://duckduckgo.com/?q='],
    ['Brave', 'https://search.brave.com/search?q='],
    ['Bing', 'https://www.bing.com/search?q='],
    ['Google', 'https://www.google.com/search?q='],
  ];

  const $ = (id) => document.getElementById(id);
  const input = $('search-input');
  const list = $('autocomplete-list');
  const results = $('results-list');
  const tabs = $('tabs');

  const state = {
    query: '',
    mode: 'web',
    page: 1,
    results: [],
    total: 0,
    selected: -1,
    suggestions: [],
    active: -1,
    // What the index holds; null until the server has said.
    health: null,
  };

  /* ---------- Helpers ---------- */
  function make(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  function icon(path) {
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    const shape = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    shape.setAttribute('d', path);
    svg.appendChild(shape);
    return svg;
  }

  // Storage can be unavailable (private windows, full disk); the page then
  // simply forgets things when it closes.
  function load(key, fallback) {
    try { return JSON.parse(localStorage.getItem(key)) || fallback; } catch { return fallback; }
  }
  function store(key, value) {
    try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* see load() */ }
  }

  const isTouch = () => matchMedia('(pointer: coarse)').matches;

  // Opening a file starts a program on the computer Nexus runs on. From a
  // phone or another computer the file is shown in the browser instead.
  const isServerDevice = () => ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);

  // Addresses come from crawled pages; never turn "javascript:" into a link.
  const safeUrl = (url) => (/^https?:/i.test(url || '') ? url : '#');

  /* ---------- Theme ---------- */
  function applyTheme(theme) {
    document.documentElement.dataset.theme = theme;
    document.querySelector('meta[name="theme-color"]').content = theme === 'dark' ? '#15171c' : '#ffffff';
  }
  const systemDark = matchMedia('(prefers-color-scheme: dark)');
  function preferredTheme() {
    let chosen = null;
    try { chosen = localStorage.getItem('nexus-theme'); } catch { /* see load() */ }
    return chosen === 'light' || chosen === 'dark' ? chosen : systemDark.matches ? 'dark' : 'light';
  }
  applyTheme(preferredTheme());
  systemDark.addEventListener('change', () => applyTheme(preferredTheme()));

  function toggleTheme() {
    const next = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
    try { localStorage.setItem('nexus-theme', next); } catch { /* see load() */ }
    applyTheme(next);
  }

  /* ---------- Address: everything needed to repeat a search ---------- */
  function filters() {
    return {
      site: state.mode === 'local' ? '' : $('filter-site').value.trim(),
      filetype: state.mode === 'local' ? $('filter-filetype').value : '',
      date: $('filter-date').value,
    };
  }

  function writeAddress() {
    const params = new URLSearchParams({ q: state.query });
    if (state.mode !== 'web') params.set('m', state.mode);
    if (state.page > 1) params.set('p', state.page);
    for (const [name, value] of Object.entries(filters())) if (value) params.set(name, value);
    const target = '#' + params;
    if (target !== location.hash) history.pushState(null, '', location.pathname + target);
  }

  function readAddress() {
    const params = new URLSearchParams(location.hash.slice(1));
    const query = params.get('q') || '';
    input.value = query;
    $('filter-site').value = params.get('site') || '';
    $('filter-filetype').value = params.get('filetype') || '';
    $('filter-date').value = params.get('date') || '';
    showMode(params.get('m') || 'web');
    showClearButton();
    if (query) search({ page: parseInt(params.get('p'), 10) || 1, record: false });
    else goHome();
  }

  function goHome() {
    if (state.request) state.request.abort();
    closeSuggestions();
    Object.assign(state, { query: '', results: [], total: 0, page: 1, selected: -1 });
    results.replaceChildren();
    document.title = 'Nexus';
    document.body.classList.remove('has-results');
    if (location.hash) history.pushState(null, '', location.pathname);
  }

  /* ---------- What to search ---------- */
  function showMode(mode) {
    state.mode = MODES[mode] ? mode : 'web';
    document.body.dataset.searchMode = state.mode;
    input.placeholder = MODES[state.mode];
    for (const tab of tabs.querySelectorAll('[data-mode]')) {
      tab.setAttribute('aria-pressed', String(tab.dataset.mode === state.mode));
      if (tab.dataset.mode === state.mode) tab.hidden = false;
    }
  }

  // The other tabs appear only when there is something behind them.
  function loadHealth() {
    return fetch('/health').then((res) => res.json()).then((health) => {
      state.health = health;
      const files = health.documents - health.web_pages;
      tabs.querySelector('[data-mode="local"]').hidden = files <= 0 && state.mode !== 'local';
      tabs.querySelector('[data-mode="tor"]').hidden = !health.tor_configured && state.mode !== 'tor';
    }).catch(() => {});
  }

  /* ---------- Search ---------- */
  function search(options) {
    const { page = 1, record = true } = options || {};
    const query = input.value.trim();
    closeSuggestions();
    if (!query) return goHome();

    state.query = query;
    state.page = page;
    state.selected = -1;
    const params = new URLSearchParams({ q: query, n: PAGE_SIZE, mode: state.mode });
    if (page > 1) params.set('p', page);
    for (const [name, value] of Object.entries(filters())) if (value) params.set(name, value);
    const url = '/search?' + params;

    // "!g cats" goes to another site. The server knows the full list; it
    // answers with a redirect, which only a real navigation can follow.
    if (/(^|\s)!\w+/.test(query)) {
      location.href = url;
      return;
    }

    if (state.request) state.request.abort();
    const request = new AbortController();
    state.request = request;

    document.title = query + ' - Nexus';
    document.body.classList.add('has-results');
    $('filter-toggle').classList.toggle('in-use', Object.values(filters()).some(Boolean));
    $('empty-section').hidden = true;
    $('error-section').hidden = true;
    $('results-section').hidden = false;
    results.setAttribute('aria-busy', 'true');
    if (!state.results.length) showSkeleton();
    writeAddress();

    fetch(url, { signal: request.signal, headers: { Accept: 'application/json' } })
      .then((res) => res.json().catch(() => ({})).then((data) => {
        if (!res.ok) throw new Error(data.error || 'The server returned an error.');
        return data;
      }))
      .then((data) => {
        if (request.signal.aborted) return;
        state.results = data.results || [];
        state.total = data.total || 0;
        render(data);
        if (record) remember(query);
      })
      .catch((error) => {
        if (request.signal.aborted) return;
        state.results = [];
        results.replaceChildren();
        $('results-section').hidden = true;
        $('error-section').hidden = false;
        $('error-message').textContent =
          error instanceof TypeError ? 'Nexus is not running or cannot be reached.' : error.message;
      });
  }

  function showSkeleton() {
    $('results-stats').textContent = '';
    $('pagination').hidden = true;
    results.replaceChildren(...Array.from({ length: 4 }, () => {
      const block = make('div', 'skeleton');
      block.append(make('i'), make('i'), make('i'));
      return block;
    }));
  }

  /* ---------- Results ---------- */
  function render(data) {
    results.removeAttribute('aria-busy');
    results.replaceChildren(...state.results.map(renderResult));

    const answer = data.instant_answer;
    $('instant-answer').hidden = !answer;
    $('instant-answer').textContent = answer ? answer.display : '';

    const seconds = (data.took_ms || 0) / 1000;
    const time = seconds < 0.001 ? 'under 0.001' : seconds.toFixed(3);
    $('results-stats').textContent = state.results.length
      ? (state.page > 1 ? 'Page ' + state.page + ' of ' : '') +
        state.total.toLocaleString() + (state.total === 1 ? ' result' : ' results') + ' (' + time + ' seconds)'
      : '';
    $('export-csv-btn').hidden = $('export-json-btn').hidden = !state.results.length;
    renderPages();
    if (!state.results.length && !answer) renderEmpty();
  }

  function renderResult(result, index) {
    const item = make('article', 'result');
    item.setAttribute('role', 'listitem');

    const link = make('a', 'result-link');
    link.href = result.is_web ? safeUrl(result.url) : result.url;
    link.rel = 'noopener noreferrer';
    link.addEventListener('click', (event) => {
      if (event.ctrlKey || event.metaKey || event.shiftKey) return;
      event.preventDefault();
      openResult(index);
    });

    const site = make('div', 'result-site');
    const text = make('div', 'site-text');
    if (result.is_web) {
      const name = (result.domain || '').replace(/^www\./, '');
      const mark = make('span', 'site-icon', (name[0] || '?').toUpperCase());
      mark.style.setProperty('--hue', hueOf(name));
      mark.setAttribute('aria-hidden', 'true');
      text.append(make('span', 'site-name', name), make('span', 'site-path', breadcrumb(result.url)));
      site.append(mark, text);
    } else {
      const type = (result.filetype || 'file').slice(0, 4).toUpperCase();
      const mark = make('span', 'site-icon file-icon', type);
      mark.style.setProperty('--hue', hueOf(type));
      const parts = (result.path || '').replace(/^\\\\\?\\/, '').split(/[\\/]/).slice(0, -1);
      text.append(make('span', 'site-name', parts[parts.length - 1] || 'File'), make('span', 'site-path', parts.join(' › ')));
      site.append(mark, text);
    }
    const title = make('h2', 'result-title');
    title.append(result.title || result.url);
    link.append(site, title);
    item.append(link);

    if (result.snippet) {
      const snippet = make('p', 'result-snippet');
      appendMarked(snippet, result.snippet);
      item.append(snippet);
    }

    const extra = make('p', 'result-extra');
    if (result.is_web) {
      const cached = make('a', '', 'Saved text');
      cached.href = '/view?url=' + encodeURIComponent(result.url);
      cached.target = '_blank';
      cached.rel = 'noopener noreferrer';
      extra.append(cached);
    } else {
      extra.textContent = [result.size, result.date].filter(Boolean).join(' · ');
    }
    item.append(extra);
    return item;
  }

  // The server marks matching words as **word**.
  function appendMarked(node, text) {
    text.split(/\*\*(.+?)\*\*/).forEach((part, i) => {
      if (part) node.append(i % 2 ? make('mark', '', part) : part);
    });
  }

  function hueOf(text) {
    let hash = 0;
    for (const ch of text) hash = (hash * 31 + ch.codePointAt(0)) % 360;
    return String(hash);
  }

  function breadcrumb(url) {
    try {
      const { host, pathname } = new URL(url);
      const parts = pathname.split('/').filter(Boolean).map((part) => {
        try { return decodeURIComponent(part); } catch { return part; }
      });
      return [host, ...parts].join(' › ');
    } catch {
      return url;
    }
  }

  function renderPages() {
    const nav = $('pagination');
    const last = Math.ceil(state.total / PAGE_SIZE);
    nav.replaceChildren();
    nav.hidden = last <= 1;
    if (last <= 1) return;
    const add = (label, page, name) => {
      const button = make('button', '', label);
      button.type = 'button';
      if (name) button.setAttribute('aria-label', name);
      if (page === state.page && !name) button.setAttribute('aria-current', 'page');
      button.addEventListener('click', () => {
        search({ page, record: false });
        scrollTo(0, 0);
      });
      nav.append(button);
    };
    if (state.page > 1) add('‹', state.page - 1, 'Previous page');
    const first = Math.max(1, Math.min(state.page - 2, last - 4));
    for (let page = first; page <= Math.min(last, first + 4); page++) add(String(page), page);
    if (state.page < last) add('›', state.page + 1, 'Next page');
  }

  function renderEmpty() {
    const noWebPages = state.mode === 'web' && state.health && state.health.web_pages === 0;
    $('empty-section').hidden = false;
    $('empty-title').textContent = noWebPages ? 'No web pages indexed yet' : 'Nothing found for “' + state.query + '”';
    $('empty-message').textContent = noWebPages
      ? 'Nexus searches the pages it has crawled itself. Add a site to get started:'
      : 'Check the spelling, use fewer words, or clear the filters.';
    $('empty-command').hidden = !noWebPages;
    $('empty-command').textContent = 'nexus crawl https://example.com --max-pages 100';
    $('elsewhere').hidden = state.mode !== 'web';
    $('elsewhere-links').replaceChildren(...ELSEWHERE.map(([name, url]) => {
      const link = make('a', '', name);
      link.href = url + encodeURIComponent(state.query);
      link.rel = 'noopener noreferrer';
      return link;
    }));
  }

  function openResult(index, newTab) {
    const result = state.results[index];
    if (!result) return;
    if (result.is_onion) return confirmOnion(result.url);
    if (!result.is_web && isServerDevice() && !newTab) {
      fetch('/open?path=' + encodeURIComponent(result.path))
        .then((res) => res.json().then((data) => { if (!res.ok) throw new Error(data.error); }))
        .catch((error) => alert('Could not open this file: ' + error.message));
      return;
    }
    const url = result.is_web ? safeUrl(result.url) : result.url;
    if (newTab) open(url, '_blank', 'noopener,noreferrer');
    else location.href = url;
  }

  let onionUrl = '';
  function confirmOnion(url) {
    onionUrl = safeUrl(url);
    $('onion-confirm-modal').hidden = false;
    $('onion-confirm-ok').focus();
  }

  function selectResult(step) {
    const items = results.querySelectorAll('.result');
    if (!items.length) return;
    if (items[state.selected]) items[state.selected].classList.remove('active');
    state.selected = (state.selected + step + items.length + (state.selected < 0 && step < 0 ? 1 : 0)) % items.length;
    items[state.selected].classList.add('active');
    items[state.selected].scrollIntoView({ block: 'nearest' });
  }

  /* ---------- Suggestions ---------- */
  function closeSuggestions() {
    clearTimeout(state.suggestTimer);
    if (state.suggestRequest) state.suggestRequest.abort();
    state.suggestions = [];
    state.active = -1;
    list.hidden = true;
    list.replaceChildren();
    input.setAttribute('aria-expanded', 'false');
    input.removeAttribute('aria-activedescendant');
  }

  function fetchSuggestions() {
    const typed = input.value.trim().toLowerCase();
    // Earlier searches come first and need no round trip.
    const recent = load(HISTORY_KEY, [])
      .map((entry) => entry.query)
      .filter((query) => query.toLowerCase().startsWith(typed) && query.toLowerCase() !== typed)
      .slice(0, 3);
    if (state.suggestRequest) state.suggestRequest.abort();
    const request = new AbortController();
    state.suggestRequest = request;
    fetch('/suggest?' + new URLSearchParams({ prefix: typed, mode: state.mode }), { signal: request.signal })
      .then((res) => (res.ok ? res.json() : []))
      .catch(() => [])
      .then((data) => {
        if (request.signal.aborted) return;
        const found = data.suggestions || data || [];
        showSuggestions([...new Set([...recent, ...found.filter((word) => word !== typed)])].slice(0, 8), typed, recent.length);
      });
  }

  function showSuggestions(items, typed, recentCount) {
    state.suggestions = items;
    state.active = -1;
    input.removeAttribute('aria-activedescendant');
    list.replaceChildren(...items.map((text, i) => {
      const item = make('li', 'suggestion');
      item.id = 'suggestion-' + i;
      item.setAttribute('role', 'option');
      item.setAttribute('aria-selected', 'false');
      item.append(icon(i < recentCount ? 'M12 7v5l3 3M3 12a9 9 0 1 0 3-6.7M3 4v4h4' : 'm20 20-4-4M18 11a7 7 0 1 1-14 0 7 7 0 0 1 14 0z'));
      // What is not typed yet stands out, as that is what you choose by.
      const label = make('span');
      if (text.toLowerCase().startsWith(typed)) label.append(text.slice(0, typed.length), make('b', '', text.slice(typed.length)));
      else label.append(make('b', '', text));
      item.append(label);
      item.addEventListener('mousedown', (event) => {
        event.preventDefault();
        input.value = text;
        search();
        if (isTouch()) input.blur();
      });
      return item;
    }));
    list.hidden = !items.length;
    input.setAttribute('aria-expanded', String(items.length > 0));
  }

  function selectSuggestion(step) {
    const items = list.children;
    if (items[state.active]) {
      items[state.active].classList.remove('active');
      items[state.active].setAttribute('aria-selected', 'false');
    }
    state.active = (state.active + step + items.length + (state.active < 0 && step < 0 ? 1 : 0)) % items.length;
    items[state.active].classList.add('active');
    items[state.active].setAttribute('aria-selected', 'true');
    items[state.active].scrollIntoView({ block: 'nearest' });
    input.setAttribute('aria-activedescendant', items[state.active].id);
    input.value = state.suggestions[state.active];
  }

  /* ---------- History and saved searches (kept in this browser only) ---------- */
  function remember(query) {
    const rest = load(HISTORY_KEY, []).filter((entry) => entry.query !== query);
    store(HISTORY_KEY, [{ query, ts: Date.now() }, ...rest].slice(0, 50));
  }

  function renderMenu(key, listId, emptyId, label, run) {
    const entries = load(key, []);
    $(emptyId).hidden = entries.length > 0;
    $(listId).replaceChildren(...entries.map((entry, i) => {
      const row = make('li');
      const open = make('button', 'menu-item', label(entry));
      open.type = 'button';
      open.addEventListener('click', () => { closeMenus(); run(entry); });
      const remove = make('button', 'menu-remove', '×');
      remove.type = 'button';
      remove.setAttribute('aria-label', 'Remove ' + label(entry));
      remove.addEventListener('click', (event) => {
        event.stopPropagation();
        store(key, entries.filter((_, j) => j !== i));
        renderMenu(key, listId, emptyId, label, run);
      });
      row.append(open, remove);
      return row;
    }));
  }

  const renderHistory = () => renderMenu(HISTORY_KEY, 'history-list', 'history-empty', (e) => e.query, (entry) => {
    input.value = entry.query;
    showClearButton();
    search();
  });

  const renderSaved = () => renderMenu(SAVED_KEY, 'saved-list', 'saved-empty', (e) => e.name, (entry) => {
    const saved = entry.filters || {};
    input.value = entry.query;
    showMode(entry.mode || 'web');
    $('filter-site').value = saved.site || '';
    $('filter-filetype').value = saved.filetype || '';
    $('filter-date').value = saved.date || '';
    showClearButton();
    search();
  });

  function saveCurrent() {
    const query = input.value.trim();
    if (!query) return;
    const rest = load(SAVED_KEY, []).filter((entry) => entry.name !== query);
    store(SAVED_KEY, [{ name: query, query, mode: state.mode, filters: filters(), ts: Date.now() }, ...rest]);
    renderSaved();
  }

  const menus = [['history-toggle', 'history-panel', renderHistory], ['saved-toggle', 'saved-panel', renderSaved]];

  function closeMenus() {
    let closed = false;
    for (const [toggle, panel] of menus) {
      closed = closed || !$(panel).hidden;
      $(panel).hidden = true;
      $(toggle).setAttribute('aria-expanded', 'false');
    }
    return closed;
  }

  /* ---------- Export (this page of results) ---------- */
  function download(extension, content, type) {
    const link = make('a');
    link.href = URL.createObjectURL(new Blob([content], { type }));
    link.download = 'nexus-' + (state.query.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 40) || 'results') + '.' + extension;
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 1000);
  }

  function exportCsv() {
    const columns = ['rank', 'title', 'url', 'snippet', 'size', 'date', 'filetype', 'score'];
    const cell = (value) => {
      let text = String(value ?? '');
      // Page titles are untrusted; a spreadsheet would run "=..." as a formula.
      if (typeof value === 'string' && /^[=+\-@\t\r]/.test(text)) text = "'" + text;
      return /[",\r\n]/.test(text) ? '"' + text.replace(/"/g, '""') + '"' : text;
    };
    const rows = state.results.map((result) => columns.map((name) => cell(result[name])).join(','));
    download('csv', [columns.join(','), ...rows].join('\r\n'), 'text/csv');
  }

  /* ---------- Events ---------- */
  function showClearButton() {
    $('search-clear').hidden = !input.value;
  }

  function toggleShortcuts(show) {
    $('keyboard-shortcuts-help').hidden = !show;
    if (show) $('shortcuts-close').focus();
  }

  input.addEventListener('input', () => {
    showClearButton();
    clearTimeout(state.suggestTimer);
    if (input.value.trim()) state.suggestTimer = setTimeout(fetchSuggestions, 60);
    else closeSuggestions();
  });

  input.addEventListener('keydown', (event) => {
    if (event.isComposing) return; // choosing characters in an input method
    if (event.key === 'Enter') {
      event.preventDefault();
      const unchanged = input.value.trim() === state.query;
      if (state.selected >= 0 && unchanged && list.hidden) {
        openResult(state.selected, event.ctrlKey || event.metaKey);
        return;
      }
      search();
      if (isTouch()) input.blur(); // put the on-screen keyboard away
    } else if (event.key === 'Escape') {
      event.preventDefault(); // browsers would clear the box when only the list should close
      if (!list.hidden) closeSuggestions();
      else { input.value = ''; showClearButton(); }
    } else if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      (list.hidden ? selectResult : selectSuggestion)(event.key === 'ArrowDown' ? 1 : -1);
    }
  });
  input.addEventListener('blur', closeSuggestions);

  document.addEventListener('keydown', (event) => {
    const typing = /^(INPUT|SELECT|TEXTAREA)$/.test(document.activeElement.tagName);
    if (event.key === '/' && !typing) {
      event.preventDefault();
      input.focus();
      input.select();
    } else if (event.key === '?' && !typing) {
      toggleShortcuts(true);
    } else if (event.key === 'Escape') {
      toggleShortcuts(false);
      $('onion-confirm-modal').hidden = true;
      closeMenus();
    }
  });

  document.addEventListener('click', (event) => {
    if (!event.target.closest('.head-nav')) closeMenus();
    if (event.target.classList.contains('modal')) event.target.hidden = true;
  });

  for (const [toggle, panel, renderPanel] of menus) {
    $(toggle).addEventListener('click', () => {
      const show = $(panel).hidden;
      closeMenus();
      $(panel).hidden = !show;
      $(toggle).setAttribute('aria-expanded', String(show));
      if (show) renderPanel();
    });
  }
  $('history-clear').addEventListener('click', () => { store(HISTORY_KEY, []); renderHistory(); });
  $('saved-add').addEventListener('click', saveCurrent);

  $('brand').addEventListener('click', (event) => {
    if (event.ctrlKey || event.metaKey || event.shiftKey) return;
    event.preventDefault();
    input.value = '';
    showClearButton();
    showMode('web');
    goHome();
    if (!isTouch()) input.focus();
  });
  $('search-submit').addEventListener('click', () => search());
  $('search-clear').addEventListener('click', () => {
    input.value = '';
    showClearButton();
    closeSuggestions();
    input.focus();
  });
  $('theme-toggle').addEventListener('click', toggleTheme);
  $('retry-btn').addEventListener('click', () => search({ page: state.page, record: false }));
  $('shortcuts-open').addEventListener('click', () => toggleShortcuts(true));
  $('shortcuts-close').addEventListener('click', () => toggleShortcuts(false));
  $('onion-confirm-cancel').addEventListener('click', () => { $('onion-confirm-modal').hidden = true; });
  $('onion-confirm-ok').addEventListener('click', () => {
    $('onion-confirm-modal').hidden = true;
    open(onionUrl, '_blank', 'noopener,noreferrer');
  });

  tabs.addEventListener('click', (event) => {
    const mode = event.target.dataset.mode;
    if (!mode || mode === state.mode) return;
    showMode(mode);
    state.results = [];
    search({ record: false });
  });
  $('filter-toggle').addEventListener('click', () => {
    const show = $('filter-panel').hidden;
    $('filter-panel').hidden = !show;
    $('filter-toggle').setAttribute('aria-expanded', String(show));
  });
  for (const id of ['filter-site', 'filter-filetype', 'filter-date']) {
    $(id).addEventListener('change', () => search({ record: false }));
  }
  $('filter-reset').addEventListener('click', () => {
    $('filter-site').value = $('filter-filetype').value = $('filter-date').value = '';
    search({ record: false });
  });
  $('export-csv-btn').addEventListener('click', exportCsv);
  $('export-json-btn').addEventListener('click', () => {
    download('json', JSON.stringify({ query: state.query, results: state.results }, null, 2), 'application/json');
  });
  window.addEventListener('popstate', readAddress);

  /* ---------- Start ---------- */
  // Browser address-bar searches and text shared to the installed app arrive
  // as "/?q=...".
  const shared = new URLSearchParams(location.search);
  const sharedQuery = shared.get('q') || shared.get('title') || shared.get('url');
  if (sharedQuery) history.replaceState(null, '', '/#' + new URLSearchParams({ q: sharedQuery }));

  // A search that finds nothing needs to know why, so ask first.
  if (location.hash.length > 1) loadHealth().then(readAddress);
  else { readAddress(); loadHealth(); }
  // On a phone, focusing would open the keyboard over the page.
  if (!isTouch() && !location.hash) input.focus();

  if ('serviceWorker' in navigator) {
    // Only possible over HTTPS or on localhost; everything else works without.
    navigator.serviceWorker.register('/sw.js').catch(() => {});
  }
})();
