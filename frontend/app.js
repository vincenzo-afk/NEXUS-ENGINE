(function () {
  'use strict';

  const MAX_RESULTS = 10000; // the server goes no further
  const HISTORY_KEY = 'nexus_search_history';
  const SAVED_KEY = 'nexus_saved_searches';
  const SITES_KEY = 'nexus_sites';
  const GROUPS_KEY = 'nexus_site_groups';
  const SETTINGS_KEY = 'nexus_settings';
  const SHORTCUTS_KEY = 'nexus_shortcuts';
  const PICTURE_KEY = 'nexus_background';
  const MAX_SHORTCUTS = 12;
  // The colours themselves are in style.css.
  const ACCENTS = { '': 'Blue', violet: 'Violet', pink: 'Pink', red: 'Red', orange: 'Orange', green: 'Green', teal: 'Teal' };
  const GROUPS = [
    { name: 'Programming', sites: 'doc.rust-lang.org, docs.rs, rust-lang.org, developer.mozilla.org, docs.python.org, go.dev, kernel.org, github.com' },
    { name: 'Reference', sites: 'wikipedia.org, wiktionary.org, britannica.com, gutenberg.org' },
    { name: 'Science and health', sites: 'nasa.gov, noaa.gov, usgs.gov, cdc.gov, nih.gov, who.int, cern.ch' },
    { name: 'Standards', sites: 'rfc-editor.org, ietf.org, w3.org, iana.org, unicode.org' },
  ];
  const MODES = {
    web: 'Search the web',
    images: 'Search pictures',
    news: 'Search the news',
    recipes: 'Search recipes',
    health: 'Search health sites',
    shopping: 'Search shops and reviews',
    local: 'Search your files',
    tor: 'Search onion pages',
  };
  // These search web pages, but only on sites about the subject.
  const TOPICS = ['recipes', 'health', 'shopping'];
  // These come from other servers as you search, not from the index.
  const LIVE = ['images', 'news'];
  const LIVE_PAGE_SIZE = { images: 30, news: 20 };

  const $ = (id) => document.getElementById(id);
  const input = $('search-input');
  const list = $('autocomplete-list');
  const results = $('results-list');
  const tabs = $('tabs');

  const state = {
    query: '',
    mode: 'web',
    newsTopic: '',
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

  /* ---------- Settings (kept in this browser only) ---------- */
  const DEFAULTS = {
    newTab: false, news: true, units: '', accent: '', textSize: '', background: '',
    homeLinks: true, pageSize: 10, compact: false, remember: true,
  };
  const settings = { ...DEFAULTS, ...load(SETTINGS_KEY, {}) };

  function saveSetting(name, value) {
    settings[name] = value;
    store(SETTINGS_KEY, settings);
    applyLook();
  }

  // For those that change what a search shows.
  function changeSetting(name, value) {
    saveSetting(name, value);
    if (state.query || state.mode === 'news') search({ page: 1, record: false });
  }

  function applyLook() {
    const look = document.documentElement.dataset;
    look.accent = settings.accent;
    look.textSize = settings.textSize;
    look.compact = settings.compact;
    look.homeLinks = settings.homeLinks;
    let picture = '';
    if (settings.background === 'picture') {
      picture = load(PICTURE_KEY, '');
      if (!/^data:image\/jpeg;base64,[\w+/=]+$/.test(picture)) picture = '';
    }
    look.background = settings.background === 'picture' && !picture ? '' : settings.background;
    document.documentElement.style.setProperty('--picture', picture ? 'url("' + picture + '")' : 'none');
  }
  applyLook();

  function showSettings() {
    let theme = null;
    try { theme = localStorage.getItem('nexus-theme'); } catch { /* see load() */ }
    $('set-theme').value = theme === 'light' || theme === 'dark' ? theme : '';
    $('set-accent').replaceChildren(...Object.entries(ACCENTS).map(([name, label]) => {
      const swatch = make('input', 'swatch');
      Object.assign(swatch, { type: 'radio', name: 'accent', title: label, checked: settings.accent === name });
      swatch.dataset.accent = name;
      swatch.setAttribute('aria-label', label);
      swatch.addEventListener('change', () => saveSetting('accent', name));
      return swatch;
    }));
    $('set-text-size').value = settings.textSize;
    $('set-background').value = settings.background;
    $('set-picture-error').hidden = true;
    $('set-home-links').checked = settings.homeLinks;
    $('set-page-size').value = settings.pageSize;
    $('set-compact').checked = settings.compact;
    $('set-remember').checked = settings.remember;
    $('set-new-tab').checked = settings.newTab;
    $('set-news').checked = settings.news;
    $('set-units').value = settings.units;
    renderShortcuts();
    $('settings').hidden = false;
    $('set-theme').focus();
  }

  function resetSettings() {
    for (const key of [SETTINGS_KEY, PICTURE_KEY, 'nexus-theme']) {
      try { localStorage.removeItem(key); } catch { /* see load() */ }
    }
    Object.assign(settings, DEFAULTS);
    applyLook();
    applyTheme(preferredTheme());
    showSettings();
  }

  // Keeps a smaller copy of the picture; browsers store only about 5 MB.
  async function choosePicture(file) {
    const LARGEST = 1920;
    try {
      const picture = await createImageBitmap(file);
      const scale = Math.min(1, LARGEST / Math.max(picture.width, picture.height));
      const canvas = make('canvas');
      canvas.width = Math.round(picture.width * scale);
      canvas.height = Math.round(picture.height * scale);
      canvas.getContext('2d').drawImage(picture, 0, 0, canvas.width, canvas.height);
      localStorage.setItem(PICTURE_KEY, JSON.stringify(canvas.toDataURL('image/jpeg', 0.8)));
      $('set-picture-error').hidden = true;
      saveSetting('background', 'picture');
    } catch {
      $('set-picture-error').textContent = 'This picture could not be used. Try another one.';
      $('set-picture-error').hidden = false;
    }
    $('set-background').value = settings.background;
  }

  /* ---------- Shortcuts on the home page (kept in this browser only) ---------- */
  function renderShortcuts() {
    const shortcuts = load(SHORTCUTS_KEY, []).filter((entry) => entry && safeUrl(entry.url) !== '#');
    $('shortcut-links').hidden = !shortcuts.length;
    $('shortcut-links').replaceChildren(...shortcuts.map(({ name, url }) => {
      const link = make('a', 'shortcut');
      link.href = url;
      link.rel = 'noopener noreferrer';
      if (settings.newTab) link.target = '_blank';
      const letter = make('span', 'site-icon', name.slice(0, 1).toUpperCase());
      letter.style.setProperty('--hue', [...name].reduce((sum, c) => sum + c.charCodeAt(0) * 37, 0) % 360);
      letter.setAttribute('aria-hidden', 'true');
      link.append(letter, make('span', 'shortcut-name', name));
      return link;
    }));
    $('shortcut-list').replaceChildren(...shortcuts.map((shortcut, i) => {
      const row = make('li');
      const remove = make('button', 'menu-remove', '×');
      remove.type = 'button';
      remove.setAttribute('aria-label', 'Remove ' + shortcut.name);
      remove.addEventListener('click', () => {
        store(SHORTCUTS_KEY, shortcuts.filter((_, j) => j !== i));
        renderShortcuts();
      });
      row.append(make('span', 'menu-item', shortcut.name), remove);
      return row;
    }));
    $('shortcut-form').hidden = shortcuts.length >= MAX_SHORTCUTS;
  }

  function addShortcut(event) {
    event.preventDefault();
    const typed = $('shortcut-url').value.trim();
    let url = null;
    try { url = new URL(/^https?:\/\//i.test(typed) ? typed : 'https://' + typed); } catch { /* not an address */ }
    const isAddress = url && /^https?:$/.test(url.protocol) && url.hostname.includes('.');
    $('shortcut-url').setCustomValidity(isAddress ? '' : 'Enter an address such as example.com');
    if (!isAddress) { $('shortcut-url').reportValidity(); return; }
    store(SHORTCUTS_KEY, [...load(SHORTCUTS_KEY, []), { name: $('shortcut-name').value.trim() || url.hostname, url: url.href }]);
    $('shortcut-form').reset();
    renderShortcuts();
  }

  // A link to another website.
  function outsideLink(className, url) {
    const link = make('a', className);
    link.href = safeUrl(url);
    link.rel = 'noopener noreferrer';
    if (settings.newTab) link.target = '_blank';
    return link;
  }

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

  function chooseTheme(theme) {
    try {
      if (theme) localStorage.setItem('nexus-theme', theme);
      else localStorage.removeItem('nexus-theme');
    } catch { /* see load() */ }
    applyTheme(theme || preferredTheme());
  }
  const toggleTheme = () => chooseTheme(document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark');

  // The server knows four kinds of index; the other tabs are views of the web.
  const indexMode = () => (TOPICS.includes(state.mode) || LIVE.includes(state.mode) ? 'web' : state.mode);

  /* ---------- Address: everything needed to repeat a search ---------- */
  function filters() {
    return {
      site: state.mode === 'local' ? '' : $('filter-site').value.trim(),
      filetype: state.mode === 'local' ? $('filter-filetype').value : '',
      date: $('filter-date').value,
    };
  }

  // Browsers list every address and title they saw in their history, so the
  // search is kept in the tab's own state and never becomes part of either.
  // Back, forward and reloading still work.
  function currentSearch() {
    return (history.state && history.state.search) || '';
  }

  function rememberSearch() {
    const params = new URLSearchParams(state.query ? { q: state.query } : {});
    if (state.mode !== 'web') params.set('m', state.mode);
    if (state.mode === 'news' && state.newsTopic) params.set('t', state.newsTopic);
    if (state.page > 1) params.set('p', state.page);
    for (const [name, value] of Object.entries(filters())) if (value) params.set(name, value);
    const search = params.toString();
    if (search !== currentSearch()) history.pushState({ search }, '', '/');
  }

  function restoreSearch() {
    // Links and bookmarks from before 0.6.5 are "/#q=...".
    if (location.hash.length > 1) history.replaceState({ search: location.hash.slice(1) }, '', '/');
    const params = new URLSearchParams(currentSearch());
    const query = params.get('q') || '';
    input.value = query;
    $('filter-site').value = params.get('site') || '';
    $('filter-filetype').value = params.get('filetype') || '';
    $('filter-date').value = params.get('date') || '';
    showGroups();
    state.newsTopic = params.get('t') || '';
    showMode(params.get('m') || 'web');
    showClearButton();
    if (query || state.mode === 'news') search({ page: parseInt(params.get('p'), 10) || 1, record: false });
    else goHome();
  }

  function goHome() {
    if (state.request) state.request.abort();
    closeSuggestions();
    Object.assign(state, { query: '', results: [], total: 0, page: 1, selected: -1 });
    results.replaceChildren();
    document.body.classList.remove('has-results');
    if (currentSearch()) history.pushState(null, '', '/');
  }

  /* ---------- What to search ---------- */
  function showMode(mode) {
    state.mode = MODES[mode] ? mode : 'web';
    document.body.dataset.searchMode = state.mode;
    input.placeholder = MODES[state.mode];
    for (const tab of document.querySelectorAll('[data-mode]')) {
      tab.setAttribute('aria-pressed', String(tab.dataset.mode === state.mode));
      if (tab.dataset.mode === state.mode) tab.hidden = false;
    }
    const isLive = LIVE.includes(state.mode);
    $('filter-toggle').hidden = isLive;
    if (isLive) $('filter-panel').hidden = true;
    $('news-topics').hidden = state.mode !== 'news';
    const tab = tabs.querySelector('[aria-pressed="true"]');
    // On a phone the tabs are wider than the screen.
    if (tab) tabs.scrollLeft = tab.offsetLeft - (tabs.clientWidth - tab.offsetWidth) / 2;
  }

  // The other tabs appear only when there is something behind them.
  function loadHealth() {
    return fetch('/health').then((res) => res.json()).then((health) => {
      state.health = health;
      $('api-open').hidden = !(state.health && state.health.api_keys);
      const files = health.documents - health.web_pages;
      tabs.querySelector('[data-mode="local"]').hidden = files <= 0 && state.mode !== 'local';
      tabs.querySelector('[data-mode="tor"]').hidden = !health.tor_configured && state.mode !== 'tor';
      const offered = [...(health.live ? LIVE : []), ...(health.topics || [])];
      for (const mode of [...LIVE, ...TOPICS]) {
        for (const tab of document.querySelectorAll('[data-mode="' + mode + '"]')) {
          tab.hidden = !offered.includes(mode) && state.mode !== mode;
        }
      }
      $('api-news-part').hidden = !health.live;
    }).catch(() => {});
  }

  /* ---------- Search ---------- */
  function search(options) {
    const { page = 1, record = true } = options || {};
    const query = input.value.trim();
    closeSuggestions();
    // Without words, the news tab shows the headlines.
    if (!query && state.mode !== 'news') return goHome();

    state.query = query;
    state.page = page;
    state.selected = -1;
    if (LIVE.includes(state.mode)) return searchLive(record);

    const params = new URLSearchParams({ q: query, n: settings.pageSize, mode: indexMode() });
    if (TOPICS.includes(state.mode)) params.set('topic', state.mode);
    if (page > 1) params.set('p', page);
    for (const [name, value] of Object.entries(filters())) if (value) params.set(name, value);
    if (state.mode !== 'local') {
      for (const choice of ['prefer', 'block']) {
        const sites = sitesWith(choice);
        if (sites.length) params.set(choice, sites.join(','));
      }
    }
    const url = '/search?' + params;

    // "!w cats" goes to another site. The server knows the full list; it
    // answers with a redirect, which only a real navigation can follow.
    if (/(^|\s)!\w+/.test(query)) {
      location.href = url;
      return;
    }

    $('filter-toggle').classList.toggle('in-use', Object.values(filters()).some(Boolean));
    fetchAndShow(url, record, render);
  }

  function searchFor(query, mode) {
    input.value = query;
    $('filter-site').value = $('filter-filetype').value = $('filter-date').value = '';
    showGroups();
    showMode(mode);
    showClearButton();
    search();
    scrollTo(0, 0);
  }

  function searchLive(record) {
    const params = new URLSearchParams(state.query ? { q: state.query } : {});
    if (state.mode === 'news' && state.newsTopic) params.set('topic', state.newsTopic);
    if (state.page > 1) params.set('p', state.page);
    const query = params.toString();
    fetchAndShow('/' + state.mode + (query ? '?' + query : ''), record, state.mode === 'news' ? renderNews : renderImages);
  }

  // Fetches what the current search asks for and shows it with `show`.
  function fetchAndShow(url, record, show) {
    if (state.request) state.request.abort();
    const request = new AbortController();
    state.request = request;

    document.body.classList.add('has-results');
    $('empty-section').hidden = true;
    $('error-section').hidden = true;
    $('results-section').hidden = false;
    results.setAttribute('aria-busy', 'true');
    if (!state.results.length) showSkeleton();
    rememberSearch();

    fetch(url, { signal: request.signal, headers: { Accept: 'application/json' } })
      .then((res) => res.json().catch(() => ({})).then((data) => {
        if (!res.ok) throw new Error(data.error || 'The server returned an error.');
        return data;
      }))
      .then((data) => {
        if (request.signal.aborted) return;
        results.removeAttribute('aria-busy');
        show(data, request.signal);
        if (record && state.query) remember(state.query);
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
  function render(data, signal) {
    state.results = data.results || [];
    state.total = data.total || 0;
    results.className = 'results';
    results.replaceChildren(...state.results.map(renderResult));
    $('card').hidden = true;
    const timerLength = timerSeconds(state.query);
    if (timerLength && state.page === 1) showTimer(timerLength);
    else if (data.card) showCard(signal);
    else if (settings.news && state.mode === 'web' && state.page === 1 && state.health && state.health.live) showTopStories(signal);

    const answer = data.instant_answer;
    $('instant-answer').hidden = !answer;
    $('instant-answer').textContent = answer ? answer.display : '';

    const summary = data.summary;
    $('summary').hidden = !summary;
    showDirectAnswer(summary);
    if (summary) {
      $('summary-title').textContent = summary.title;
      $('summary-text').textContent = summary.text;
      $('summary-link').href = safeUrl(summary.url);
      showFacts(summary, signal);
    }
    showSiteLinks(data.site_links || []);

    const seconds = (data.took_ms || 0) / 1000;
    const time = seconds < 0.001 ? 'under 0.001' : seconds.toFixed(3);
    $('results-stats').textContent = state.results.length
      ? (state.page > 1 ? 'Page ' + state.page + ' of ' : '') +
        state.total.toLocaleString() + (state.total === 1 ? ' result' : ' results') + ' (' + time + ' seconds)'
      : '';
    $('export-csv-btn').hidden = $('export-json-btn').hidden = !state.results.length;
    renderPages();
    if (!state.results.length && !answer) renderEmpty();

    $('corrected').hidden = !data.corrected_to;
    $('corrected-to').textContent = data.corrected_to || '';
    $('correction').hidden = !data.did_you_mean;
    $('correction-btn').textContent = data.did_you_mean || '';
    const related = data.related || [];
    $('related').hidden = !related.length;
    $('related-list').replaceChildren(...related.map((query) => {
      const button = make('button', '', query);
      button.type = 'button';
      button.addEventListener('click', () => searchFor(query, state.mode));
      return button;
    }));
    $('ai-answer').hidden = !(state.health && state.health.ai_configured && state.results.length && state.page === 1);
    $('ai-text').replaceChildren();
    $('ai-ask').hidden = false;
    $('ai-ask').disabled = false;
  }

  /* ---------- News, pictures and cards ---------- */
  function hideExtras() {
    for (const id of ['instant-answer', 'direct-answer', 'summary', 'card', 'corrected', 'correction', 'related', 'ai-answer']) $(id).hidden = true;
    $('export-csv-btn').hidden = $('export-json-btn').hidden = true;
  }

  function renderNews(data) {
    hideExtras();
    $('corrected').hidden = !data.corrected_to;
    $('corrected-to').textContent = data.corrected_to || '';
    state.results = (data.articles || []).map((article) => ({ ...article, is_web: true }));
    state.total = data.total || 0;
    results.className = 'results';
    results.replaceChildren(...state.results.map(renderStory));
    $('news-topics').replaceChildren(...['', ...(data.topics || [])].map((topic) => {
      const chip = make('button', 'chip', topic ? topic[0].toUpperCase() + topic.slice(1) : 'Top stories');
      chip.type = 'button';
      chip.setAttribute('aria-pressed', String(topic === state.newsTopic));
      chip.addEventListener('click', () => { state.newsTopic = topic; search({ record: false }); });
      return chip;
    }));
    $('results-stats').textContent = !state.results.length ? ''
      : state.query ? state.total.toLocaleString() + (state.total === 1 ? ' story' : ' stories') + ' from the past month'
        : 'From the news feeds of the publishers named';
    renderPages();
    if (!state.results.length) renderEmpty();
  }

  function renderStory(story) {
    const item = make('article', 'result story');
    item.setAttribute('role', 'listitem');
    const link = outsideLink('result-link', story.url);
    const from = make('div', 'story-from');
    from.append(make('span', 'story-source', story.source), ' · ', make('time', '', ago(story.published)));
    link.append(from, make('h2', 'result-title', story.title));
    item.append(link);
    if (story.excerpt) item.append(make('p', 'result-snippet', story.excerpt));
    if (story.also) {
      const also = make('p', 'story-also', 'Also: ');
      story.also.slice(0, 4).forEach((report, i) => {
        const other = outsideLink('', report.url);
        other.textContent = report.source;
        other.title = report.title;
        also.append(i ? ', ' : '', other);
      });
      item.append(also);
    }
    return item;
  }

  function ago(seconds) {
    const minutes = Math.max(1, Math.round((Date.now() / 1000 - seconds) / 60));
    const count = (n, unit) => n + ' ' + unit + (n === 1 ? '' : 's') + ' ago';
    if (minutes < 60) return count(minutes, 'minute');
    if (minutes < 24 * 60) return count(Math.round(minutes / 60), 'hour');
    return count(Math.round(minutes / 60 / 24), 'day');
  }

  // Fresh stories that are about exactly this, below the first few results.
  function showTopStories(signal) {
    const MAX_AGE = 3 * 24 * 60 * 60;
    fetch('/news?' + new URLSearchParams({ q: state.query }), { signal })
      .then((res) => (res.ok ? res.json() : {}))
      .then((data) => {
        const isFresh = (story) => story.in_title && Date.now() / 1000 - story.published < MAX_AGE;
        const stories = (data.articles || []).filter(isFresh).slice(0, 3);
        if (signal.aborted || !stories.length) return;
        const box = make('section', 'top-stories');
        box.setAttribute('aria-label', 'News');
        const more = make('button', '', 'More news');
        more.type = 'button';
        more.addEventListener('click', () => searchFor(state.query, 'news'));
        const list = make('div', 'top-stories-list');
        list.append(...stories.map((story) => {
          const link = outsideLink('top-story', story.url);
          link.append(make('span', 'story-source', story.source), make('b', '', story.title), make('time', '', ago(story.published)));
          return link;
        }));
        const head = make('div', 'top-stories-head');
        head.append(make('h2', '', 'In the news'), more);
        box.append(head, list);
        const after = results.children[Math.min(3, results.children.length) - 1];
        if (after) after.after(box);
        else results.append(box);
      })
      .catch(() => {});
  }

  function renderImages(data) {
    hideExtras();
    const images = data.images || [];
    state.results = images.map((image) => ({ ...image, url: image.page, is_web: true }));
    state.total = data.has_more ? (state.page + 1) * LIVE_PAGE_SIZE.images : (state.page - 1) * LIVE_PAGE_SIZE.images + images.length;
    results.className = 'results images';
    results.replaceChildren(...images.map((image, index) => {
      const item = make('figure', 'result image');
      item.setAttribute('role', 'listitem');
      item.style.setProperty('--ratio', String(image.width / image.height));
      const link = outsideLink('', image.page);
      link.addEventListener('click', (event) => {
        if (event.ctrlKey || event.metaKey || event.shiftKey) return;
        event.preventDefault();
        viewImage(index);
      });
      const picture = make('img');
      Object.assign(picture, { loading: 'lazy', alt: image.title, width: image.width, height: image.height });
      picture.addEventListener('error', () => item.remove());
      picture.src = safeUrl(image.thumbnail);
      link.append(picture);
      const about = make('figcaption');
      about.append(make('span', 'image-title', image.title), make('span', 'image-by', [image.author, image.license].filter(Boolean).join(' · ')));
      item.append(link, about);
      return item;
    }));
    $('results-stats').textContent = images.length ? 'Free to use under the licence shown, from Wikimedia Commons' : '';
    renderPages();
    if (!images.length) renderEmpty();
  }

  let viewed = 0;
  function viewImage(index) {
    const image = state.results[index];
    if (!image) return;
    viewed = index;
    const picture = $('viewer-image');
    // The small one is there already; the larger one replaces it once loaded.
    picture.src = safeUrl(image.thumbnail);
    const larger = new Image();
    larger.onload = () => { if (viewed === index) picture.src = larger.src; };
    larger.src = safeUrl(image.preview || image.thumbnail);
    picture.alt = $('viewer-title').textContent = image.title;
    picture.width = 960;
    picture.height = Math.round(960 * image.height / image.width);
    $('viewer-by').textContent = [image.author, image.license].filter(Boolean).join(' · ');
    $('viewer-page').href = safeUrl(image.page);
    $('viewer-previous').disabled = index === 0;
    $('viewer-next').disabled = index === state.results.length - 1;
    if ($('viewer').hidden) {
      $('viewer').hidden = false;
      $('viewer-close').focus();
    }
  }

  function closeViewer() {
    if ($('viewer').hidden) return;
    $('viewer').hidden = true;
    const link = results.children[viewed] && results.children[viewed].querySelector('a');
    if (link) link.focus();
  }

  // "5 minute timer", "timer 1 hour 30 minutes"; 0 if it is something else.
  function timerSeconds(query) {
    const words = query.toLowerCase().replace(/^(set|start)\s+/, '').replace(/^(a|an)\s+/, '');
    const length = (/^timer(?:\s+for)?\s+(.+)$/.exec(words) || /^(.+?)[\s-]+timer$/.exec(words) || [])[1];
    if (!length) return 0;
    const UNITS = { s: 1, m: 60, h: 3600 };
    let seconds = 0;
    const rest = length.replace(/(\d+(?:\.\d+)?)[\s-]*(h|hours?|hrs?|m|minutes?|mins?|s|seconds?|secs?)\b/g, (_, n, unit) => {
      seconds += n * UNITS[unit[0]];
      return '';
    });
    return /^(\s|and|,)*$/.test(rest) && seconds <= 24 * 3600 ? Math.round(seconds) : 0;
  }

  function showTimer(length) {
    let left = length;
    let end = 0; // when it will ring, while it runs
    let timer = null;
    let sound = null;
    const clock = make('p', 'card-main');
    clock.setAttribute('role', 'timer');
    const start = make('button', 'btn', 'Start');
    const reset = make('button', 'text-btn', 'Reset');
    start.type = reset.type = 'button';
    const show = () => {
      const [h, m, s] = [Math.floor(left / 3600), Math.floor(left / 60) % 60, left % 60];
      clock.textContent = [...(h ? [h] : []), h ? String(m).padStart(2, '0') : m, String(s).padStart(2, '0')].join(':');
      start.textContent = end ? 'Pause' : 'Start';
      start.hidden = !left;
    };
    const stop = () => { clearInterval(timer); end = 0; };
    const tick = () => {
      // Another search replaced the card.
      if (!clock.isConnected) return stop();
      left = Math.max(0, Math.ceil((end - Date.now()) / 1000));
      if (!left) { stop(); ring(); }
      show();
    };
    const ring = () => {
      clock.classList.add('ringing');
      for (let i = 0; sound && i < 6; i++) {
        const tone = sound.createOscillator();
        tone.frequency.value = i % 2 ? 660 : 880;
        tone.connect(sound.destination);
        tone.start(sound.currentTime + i * 0.35);
        tone.stop(sound.currentTime + i * 0.35 + 0.2);
      }
    };
    start.addEventListener('click', () => {
      if (end) stop();
      else {
        // Browsers only allow sound that begins with a click.
        try { sound = sound || new AudioContext(); } catch { /* silent then */ }
        end = Date.now() + left * 1000;
        timer = setInterval(tick, 200);
      }
      show();
    });
    reset.addEventListener('click', () => { stop(); left = length; clock.classList.remove('ringing'); show(); });
    const buttons = make('p', 'card-buttons');
    buttons.append(start, reset);
    show();
    $('card').replaceChildren(make('h2', '', 'Timer'), clock, buttons);
    $('card').hidden = false;
  }

  // "Tokyo" for "capital of japan", with the sentence that says so.
  function showDirectAnswer(summary) {
    const box = $('direct-answer');
    box.hidden = !(summary && summary.is_answer);
    if (box.hidden) return;
    const end = summary.text.search(/[.!?] (?=[A-Z])/);
    box.replaceChildren(make('p', 'answer-main', summary.title), make('p', 'answer-why', end < 0 ? summary.text : summary.text.slice(0, end + 1)));
  }

  // They come from another server, so the results do not wait for them.
  function showFacts(summary, signal) {
    for (const id of ['summary-image', 'summary-kind', 'summary-facts', 'summary-more']) $(id).hidden = true;
    if (!(state.health && state.health.live)) return;
    let article;
    try {
      const { hostname, pathname } = new URL(summary.url);
      if (hostname !== 'en.wikipedia.org') return;
      article = decodeURIComponent(pathname.replace(/^\/wiki\//, '')).replace(/_/g, ' ');
    } catch { return; }
    fetch('/facts?' + new URLSearchParams({ q: article }), { signal })
      .then((res) => (res.ok ? res.json() : null))
      .then((data) => {
        if (signal.aborted || !data) return;
        const image = data.image;
        if (image) {
          const page = outsideLink('', image.page);
          const picture = make('img');
          picture.src = safeUrl(image.thumbnail);
          picture.alt = image.title;
          picture.width = image.width;
          picture.height = image.height;
          picture.addEventListener('error', () => { $('summary-image').hidden = true; });
          page.append(picture);
          $('summary-image').replaceChildren(page, make('figcaption', '', [image.author, image.license].filter(Boolean).join(' · ')));
          $('summary-image').hidden = false;
        }
        if (data.description) {
          $('summary-kind').textContent = data.description[0].toUpperCase() + data.description.slice(1);
          $('summary-kind').hidden = false;
        }
        $('summary-facts').replaceChildren(...data.facts.map((fact) => {
          const row = make('div');
          row.append(make('dt', '', fact.name), make('dd', '', fact.value));
          return row;
        }));
        $('summary-facts').hidden = !data.facts.length;
        const more = $('summary-more');
        const source = outsideLink('', data.source.url);
        source.textContent = data.source.name;
        more.replaceChildren('Facts from ', source);
        if (data.website) {
          const website = outsideLink('', data.website);
          website.textContent = 'Official website';
          more.append(' · ', website);
        }
        more.hidden = false;
      })
      .catch(() => {});
  }

  // Pages of a site under its home page.
  function showSiteLinks(links) {
    const first = results.firstElementChild;
    if (!links.length || !first) return;
    const list = make('ul', 'site-links');
    list.setAttribute('aria-label', 'On this site');
    list.append(...links.map((link) => {
      const entry = outsideLink('', link.url);
      entry.textContent = link.title;
      const item = make('li');
      item.append(entry);
      return item;
    }));
    first.append(list);
  }

  function showCard(signal) {
    fetch('/card?' + new URLSearchParams({ q: state.query }), { signal })
      .then((res) => (res.ok ? res.json() : null))
      .then((data) => {
        if (signal.aborted || !data || !CARDS[data.kind]) return;
        const source = make('p', 'summary-source', 'From ');
        const link = make('a', '', data.source.name);
        link.href = safeUrl(data.source.url);
        link.rel = 'noopener noreferrer';
        source.append(link);
        $('card').replaceChildren(...CARDS[data.kind](data), source);
        $('card').hidden = false;
      })
      .catch(() => {});
  }

  const CARDS = {
    weather(data) {
      // Computers all over the world are set to American English.
      const fahrenheit = settings.units ? settings.units === 'f' : /-US$/.test(navigator.language) && /^America\/|Honolulu/.test(Intl.DateTimeFormat().resolvedOptions().timeZone);
      const degrees = (celsius) => Math.round(fahrenheit ? celsius * 1.8 + 32 : celsius) + '°';
      const wind = fahrenheit ? Math.round(data.wind / 1.609) + ' mph' : Math.round(data.wind) + ' km/h';
      const now = make('p', 'card-main', degrees(data.temperature) + (fahrenheit ? 'F' : 'C'));
      now.append(make('span', 'card-side', data.sky));
      const days = make('ul', 'days');
      days.append(...data.days.map((day, i) => {
        const row = make('li');
        // The date alone would count as midnight in London.
        const name = i ? new Date(day.date + 'T12:00').toLocaleDateString(undefined, { weekday: 'short' }) : 'Today';
        const range = make('span', '', degrees(day.high) + ' ');
        range.append(make('span', 'low', degrees(day.low)));
        row.append(make('b', '', name), make('span', 'day-sky', day.sky), range, make('span', 'low', (day.rain ?? 0) + '% rain'));
        return row;
      }));
      return [
        make('h2', '', data.place), now,
        make('p', 'card-note', 'Feels like ' + degrees(data.feels_like) + ' · Humidity ' + data.humidity + '% · Wind ' + wind),
        days,
      ];
    },
    time(data) {
      const clock = make('p', 'card-main');
      const date = make('p', 'card-note');
      const tick = () => {
        // Shifted by the offset, UTC reads as the time there.
        const there = new Date(Date.now() + data.utc_offset_seconds * 1000);
        const show = (options) => there.toLocaleString(undefined, { timeZone: 'UTC', ...options });
        clock.textContent = show({ hour: 'numeric', minute: '2-digit' });
        date.textContent = show({ weekday: 'long', day: 'numeric', month: 'long', year: 'numeric' });
        if (clock.isConnected || !timer) return;
        clearInterval(timer);
      };
      let timer = null;
      tick();
      timer = setInterval(tick, 5000);
      return [make('h2', '', 'Time in ' + data.place), clock, date];
    },
    currency(data) {
      const money = (value) => value.toLocaleString(undefined, { maximumFractionDigits: value < 1 ? 4 : 2 });
      return [
        make('h2', '', money(data.amount) + ' ' + data.from + ' ='),
        make('p', 'card-main', money(data.result) + ' ' + data.to),
        make('p', 'card-note', '1 ' + data.from + ' = ' + data.rate + ' ' + data.to + ', rate of ' + data.date),
      ];
    },
    definition(data) {
      return [make('h2', '', data.word), ...data.senses.flatMap((sense) => {
        const meanings = make('ol');
        meanings.append(...sense.meanings.map((meaning) => make('li', '', meaning)));
        return [make('h3', '', sense.part || ''), meanings];
      })];
    },
  };

  // Runs only when asked for: it sends the question to the AI service the
  // owner of this server configured.
  function askAi() {
    const query = state.query;
    $('ai-ask').disabled = true;
    $('ai-text').textContent = 'Reading the pages…';
    fetch('/ask?' + new URLSearchParams({ q: query, mode: indexMode() }))
      .then((res) => res.json().then((data) => { if (!res.ok) throw new Error(data.error); return data; }))
      .then((data) => {
        if (query !== state.query) return;
        $('ai-ask').hidden = true;
        const sources = make('ol');
        for (const source of (data.sources || []).filter((s) => s.cited)) {
          const link = make('a', '', source.title);
          link.href = safeUrl(source.url);
          link.rel = 'noopener noreferrer';
          const row = make('li');
          row.value = source.id;
          row.append(link);
          sources.append(row);
        }
        $('ai-text').replaceChildren(make('p', '', data.answer || 'These pages do not answer that.'), sources);
      })
      .catch((error) => {
        if (query !== state.query) return;
        $('ai-ask').disabled = false;
        $('ai-text').textContent = 'No answer: ' + error.message;
      });
  }

  /* ---------- Preferred and blocked sites (kept in this browser only) ---------- */
  const sitesWith = (choice) => Object.entries(load(SITES_KEY, {})).filter(([, c]) => c === choice).map(([site]) => site);

  function chooseSite(site, choice) {
    const sites = load(SITES_KEY, {});
    if (choice) sites[site] = choice;
    else delete sites[site];
    store(SITES_KEY, sites);
  }

  function renderMySites() {
    const sites = Object.entries(load(SITES_KEY, {})).sort();
    $('my-sites-list').replaceChildren(...sites.map(([site, choice]) => {
      const row = make('li');
      const remove = make('button', 'menu-remove', '×');
      remove.type = 'button';
      remove.setAttribute('aria-label', 'Remove ' + site);
      remove.addEventListener('click', () => { chooseSite(site, null); renderMySites(); });
      row.append(make('span', 'menu-item', site + (choice === 'block' ? ' (blocked)' : ' (preferred)')), remove);
      return row;
    }));
    if (!sites.length) $('my-sites-list').append(make('li', 'menu-empty', 'None yet. Use the ⋯ button next to a result.'));
  }

  function siteMenu(site) {
    const box = make('span', 'site-menu');
    const more = make('button', 'site-more', '⋯');
    more.type = 'button';
    more.setAttribute('aria-label', 'Options for ' + site);
    more.setAttribute('aria-expanded', 'false');
    const choices = make('span', 'site-choices');
    choices.hidden = true;
    const current = load(SITES_KEY, {})[site];
    const add = (label, run) => {
      const button = make('button', '', label);
      button.type = 'button';
      button.addEventListener('click', run);
      choices.append(button);
    };
    const set = (choice) => () => { chooseSite(site, choice); search({ page: state.page, record: false }); };
    add('Only this site', () => { $('filter-site').value = site; showGroups(); search({ record: false }); });
    if (current === 'prefer') add('Stop preferring', set(null));
    else add('Prefer site', set('prefer'));
    add('Block site', set('block'));
    more.addEventListener('click', () => {
      choices.hidden = !choices.hidden;
      more.setAttribute('aria-expanded', String(!choices.hidden));
    });
    box.append(more, choices);
    return box;
  }

  /* ---------- Site groups ---------- */
  function showGroups() {
    const own = load(GROUPS_KEY, []);
    const sites = $('filter-site').value.trim();
    const all = [...GROUPS, ...own];
    $('filter-group').replaceChildren(new Option('All sites', ''), ...all.map((group) => new Option(group.name, group.sites)));
    const match = all.find((group) => group.sites === sites);
    $('filter-group').value = match ? sites : '';
    $('group-save').hidden = !sites || Boolean(match);
    $('group-delete').hidden = !own.includes(match);
  }

  function saveGroup() {
    const sites = $('filter-site').value.trim();
    const name = (prompt('Name for this group of sites') || '').trim();
    if (!name) return;
    store(GROUPS_KEY, [...load(GROUPS_KEY, []).filter((group) => group.name !== name), { name, sites }]);
    showGroups();
  }

  /* ---------- Updates ---------- */
  const pageBuild = document.querySelector('meta[name="nexus-build"]').content;
  let updateAction = null;

  function showUpdateBar(text, label, run) {
    $('update-text').textContent = text;
    $('update-action').textContent = label;
    updateAction = run;
    $('update-bar').hidden = false;
  }

  function checkForUpdate() {
    return fetch('/version', { cache: 'no-store' }).then((res) => (res.ok ? res.json() : null)).then((server) => {
      if (!server) return;
      if (server.build !== pageBuild) {
        // Never reload on its own: that could throw away what is being typed.
        showUpdateBar('A new version of Nexus is ready.', 'Update', () => location.reload());
        return;
      }
      const last = load('nexus_version', null);
      store('nexus_version', server.version);
      if (last && last !== server.version) {
        showUpdateBar('Nexus was updated to ' + server.version + '.', "What's new", showWhatsNew);
      }
    }).catch(() => {});
  }

  function showWhatsNew() {
    fetch('/whats-new.json').then((res) => res.json()).then((releases) => {
      $('whats-new-list').replaceChildren(...releases.flatMap((release) => {
        const changes = make('ul');
        changes.append(...release.changes.map((change) => make('li', '', change)));
        return [make('h3', '', 'Version ' + release.version + ', ' + release.date), changes];
      }));
      $('whats-new').hidden = false;
      $('whats-new-close').focus();
    }).catch(() => {});
  }

  /* ---------- API keys ---------- */
  function showApi() {
    fillApi('YOUR_KEY');
    $('api-created').hidden = $('api-error').hidden = true;
    $('api').hidden = false;
    $('api-create').focus();
  }

  function fillApi(key) {
    const call = (path) => 'curl -H "Authorization: Bearer ' + key + '" "' + location.origin + path + '"';
    $('api-key').textContent = key;
    $('api-search').textContent = call('/api/v1/search?q=solar+eclipse');
    $('api-passages').textContent = call('/api/v1/search?q=how+do+vaccines+work&limit=5&passages=3&format=markdown');
    $('api-news').textContent = call('/api/v1/news?q=climate');
    $('api-page').textContent = call('/api/v1/page?url=https://en.wikipedia.org/wiki/Solar_eclipse&q=how+often');
    $('api-mcp').textContent = location.origin + '/mcp';
  }

  function createApiKey() {
    $('api-create').disabled = true;
    $('api-error').hidden = true;
    fetch('/api/keys', { method: 'POST' })
      .then((res) => res.json().then((data) => { if (!res.ok) throw new Error(data.error); return data; }))
      .then((data) => {
        fillApi(data.key);
        $('api-created').hidden = false;
      })
      .catch((error) => {
        $('api-error').textContent = 'No key was created: ' + error.message;
        $('api-error').hidden = false;
      })
      .finally(() => { $('api-create').disabled = false; });
  }

  function copy(element, button) {
    const done = (label) => {
      button.textContent = label;
      setTimeout(() => { button.textContent = 'Copy'; }, 1500);
    };
    const select = () => {
      getSelection().selectAllChildren(element);
      done('Selected');
    };
    // Browsers only offer the clipboard to pages from HTTPS or localhost.
    if (!navigator.clipboard) return select();
    navigator.clipboard.writeText(element.textContent).then(() => done('Copied'), select);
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
      openResult(index, settings.newTab && result.is_web);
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
    if (result.missing && result.missing.length) {
      const missing = make('p', 'result-missing', 'Missing: ');
      result.missing.forEach((word, i) => missing.append(i ? ' ' : '', make('s', '', word)));
      item.append(missing);
    }

    const extra = make('p', 'result-extra');
    if (result.is_web) {
      const cached = make('a', '', 'Saved text');
      cached.href = '/view?url=' + encodeURIComponent(result.url);
      cached.target = '_blank';
      cached.rel = 'noopener noreferrer';
      extra.append(cached);
      if (result.domain) extra.append(siteMenu(result.domain.replace(/^www\./, '')));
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
    const isLive = LIVE.includes(state.mode);
    const last = Math.min(Math.ceil(state.total / (isLive ? LIVE_PAGE_SIZE[state.mode] : settings.pageSize)), isLive ? 50 : Math.floor(MAX_RESULTS / settings.pageSize));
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
    if (state.page > 3) add('«', 1, 'First page');
    if (state.page > 1) add('‹', state.page - 1, 'Previous page');
    const shown = innerWidth < 600 ? 5 : 10;
    const first = Math.max(1, Math.min(state.page - Math.floor(shown / 2), last - shown + 1));
    for (let page = first; page <= Math.min(last, first + shown - 1); page++) add(String(page), page);
    if (state.page < last) add('›', state.page + 1, 'Next page');
  }

  function renderEmpty() {
    const noWebPages = state.mode === 'web' && state.health && state.health.web_pages === 0;
    $('empty-section').hidden = false;
    $('empty-title').textContent = noWebPages ? 'No web pages indexed yet' : 'Nothing found' + (state.query ? ' for “' + state.query + '”' : '');
    $('empty-message').textContent = noWebPages
      ? 'Nexus searches the pages it has crawled itself. Add a site to get started:'
      : LIVE.includes(state.mode) ? 'Check the spelling or use fewer words.'
      : 'Check the spelling, use fewer words, or clear the filters.';
    $('empty-command').hidden = !noWebPages;
    $('empty-command').textContent = 'nexus crawl https://example.com --max-pages 100';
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
    fetch('/suggest?' + new URLSearchParams({ prefix: typed, mode: indexMode() }), { signal: request.signal })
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
    if (!settings.remember) return;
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
    showGroups();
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
    const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    if (step && !$('viewer').hidden) return viewImage(viewed + step);
    const typing = /^(INPUT|SELECT|TEXTAREA)$/.test(document.activeElement.tagName);
    if (event.key === '/' && !typing) {
      event.preventDefault();
      input.focus();
      input.select();
    } else if (event.key === '?' && !typing) {
      toggleShortcuts(true);
    } else if (event.key === 'Escape') {
      toggleShortcuts(false);
      for (const id of ['onion-confirm-modal', 'whats-new', 'my-sites', 'api', 'settings', 'privacy']) $(id).hidden = true;
      closeViewer();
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
  $('home-links').addEventListener('click', (event) => {
    const mode = event.target.dataset.mode;
    if (!mode) return;
    // Pressing it again goes back to searching everything.
    showMode(mode === state.mode ? 'web' : mode);
    if (mode === 'news' || input.value.trim()) search({ record: false });
    else input.focus();
  });
  $('filter-toggle').addEventListener('click', () => {
    const show = $('filter-panel').hidden;
    $('filter-panel').hidden = !show;
    $('filter-toggle').setAttribute('aria-expanded', String(show));
  });
  for (const id of ['filter-site', 'filter-filetype', 'filter-date']) {
    $(id).addEventListener('change', () => { showGroups(); search({ record: false }); });
  }
  $('filter-group').addEventListener('change', () => {
    $('filter-site').value = $('filter-group').value;
    showGroups();
    search({ record: false });
  });
  $('group-save').addEventListener('click', saveGroup);
  $('group-delete').addEventListener('click', () => {
    store(GROUPS_KEY, load(GROUPS_KEY, []).filter((group) => group.sites !== $('filter-site').value.trim()));
    showGroups();
  });
  $('my-sites-open').addEventListener('click', () => { renderMySites(); $('my-sites').hidden = false; $('my-sites-close').focus(); });
  $('my-sites-close').addEventListener('click', () => { $('my-sites').hidden = true; search({ record: false }); });
  $('correction-btn').addEventListener('click', () => {
    input.value = $('correction-btn').textContent;
    search();
  });
  $('ai-ask').addEventListener('click', askAi);
  $('settings-open').addEventListener('click', showSettings);
  $('settings-reset').addEventListener('click', resetSettings);
  $('set-theme').addEventListener('change', (event) => chooseTheme(event.target.value));
  $('set-text-size').addEventListener('change', (event) => saveSetting('textSize', event.target.value));
  $('set-background').addEventListener('change', (event) => {
    // The setting changes once a picture is chosen.
    if (event.target.value === 'picture') $('set-picture').click();
    else saveSetting('background', event.target.value);
  });
  $('set-picture').addEventListener('change', (event) => {
    if (event.target.files[0]) choosePicture(event.target.files[0]);
    event.target.value = '';
  });
  $('set-picture').addEventListener('cancel', () => { $('set-background').value = settings.background; });
  $('set-home-links').addEventListener('change', (event) => saveSetting('homeLinks', event.target.checked));
  $('set-compact').addEventListener('change', (event) => saveSetting('compact', event.target.checked));
  $('set-page-size').addEventListener('change', (event) => changeSetting('pageSize', Number(event.target.value)));
  $('set-remember').addEventListener('change', (event) => {
    saveSetting('remember', event.target.checked);
    // Not to be remembered includes what already is.
    if (!event.target.checked) store(HISTORY_KEY, []);
  });
  $('shortcut-url').addEventListener('input', () => $('shortcut-url').setCustomValidity(''));
  $('shortcut-form').addEventListener('submit', addShortcut);
  renderShortcuts();
  $('settings-close').addEventListener('click', () => { $('settings').hidden = true; });
  $('set-new-tab').addEventListener('change', (event) => changeSetting('newTab', event.target.checked));
  $('set-news').addEventListener('change', (event) => changeSetting('news', event.target.checked));
  $('set-units').addEventListener('change', (event) => changeSetting('units', event.target.value));
  $('privacy-open').addEventListener('click', () => { $('privacy').hidden = false; $('privacy-close').focus(); });
  $('privacy-close').addEventListener('click', () => { $('privacy').hidden = true; });
  $('viewer-close').addEventListener('click', closeViewer);
  $('viewer-previous').addEventListener('click', () => viewImage(viewed - 1));
  $('viewer-next').addEventListener('click', () => viewImage(viewed + 1));
  $('api-open').addEventListener('click', showApi);
  $('api-create').addEventListener('click', createApiKey);
  $('api-close').addEventListener('click', () => { $('api').hidden = true; });
  for (const button of document.querySelectorAll('[data-copy]')) {
    button.addEventListener('click', () => copy($(button.dataset.copy), button));
  }
  $('whats-new-open').addEventListener('click', showWhatsNew);
  $('whats-new-close').addEventListener('click', () => { $('whats-new').hidden = true; });
  $('update-action').addEventListener('click', () => { $('update-bar').hidden = true; updateAction(); });
  $('update-close').addEventListener('click', () => { $('update-bar').hidden = true; });
  $('filter-reset').addEventListener('click', () => {
    $('filter-site').value = $('filter-filetype').value = $('filter-date').value = '';
    showGroups();
    search({ record: false });
  });
  $('export-csv-btn').addEventListener('click', exportCsv);
  $('export-json-btn').addEventListener('click', () => {
    download('json', JSON.stringify({ query: state.query, results: state.results }, null, 2), 'application/json');
  });
  window.addEventListener('popstate', restoreSearch);

  /* ---------- Start ---------- */
  // Browser address-bar searches and text shared to the installed app arrive
  // as "/?q=...".
  const shared = new URLSearchParams(location.search);
  const sharedQuery = shared.get('q') || shared.get('title') || shared.get('url');
  if (sharedQuery) history.replaceState({ search: new URLSearchParams({ q: sharedQuery }).toString() }, '', '/');
  // Entering the address of Nexus again asks for the home page, although the
  // browser keeps the state of the page before.
  else if (currentSearch() && !document.wasDiscarded && performance.getEntriesByType('navigation')[0]?.type === 'navigate') {
    history.replaceState(null, '', location.href);
  }
  // A search that finds nothing needs to know why, so ask first.
  const isSearch = Boolean(currentSearch()) || location.hash.length > 1;
  if (isSearch) loadHealth().then(restoreSearch);
  else { restoreSearch(); loadHealth(); }
  // On a phone, focusing would open the keyboard over the page.
  if (!isTouch() && !isSearch) input.focus();

  // Look for a new version now, whenever the page is returned to, and now
  // and then while it stays open.
  checkForUpdate();
  document.addEventListener('visibilitychange', () => { if (!document.hidden) checkForUpdate(); });
  setInterval(() => { if (!document.hidden) checkForUpdate(); }, 30 * 60 * 1000);

  if ('serviceWorker' in navigator) {
    // Only possible over HTTPS or on localhost; everything else works without.
    navigator.serviceWorker.register('/sw.js').catch(() => {});
  }
})();
