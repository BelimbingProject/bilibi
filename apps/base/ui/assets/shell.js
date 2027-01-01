// Authenticated shell chrome (templates/shell.html, framed.html): hooks on the BilibiUI hook lifecycle. Navigation, capabilities,
// account and scope stay server-rendered; this file owns only what the server
// cannot: the desktop show/hide and width of the menu, branch expansion, the
// mobile drawer with Escape/backdrop close and focus return, pins, the account
// and time-display disclosures, theme projection and preference feedback.
//
// Theme, time-display mode and pins are the signed-in account's own, kept by
// Core User: the server renders them (`data-theme-choice`, `data-display-mode`,
// `data-pins`) and this file saves a choice through POST /preferences and the
// pins through /api/pins. Nothing about them is kept in the browser, so every
// device of the account agrees.
(() => {
  'use strict';

  const DESKTOP = '(min-width: 1024px)';
  const WORKSPACE = '/workspace';
  const MIN_WIDTH = 180;
  const MAX_WIDTH = 360;
  const DEFAULT_WIDTH = 240;
  const NAV_EXPANSION_STORAGE = 'sidebarExpandedBranches';
  const THEMES = ['light', 'dark', 'system'];
  const MODE_LABELS = {company: 'Company', local: 'Local', utc: 'UTC'};
  const FOCUSABLE = 'a[href], button:not([disabled]), [tabindex]:not([tabindex="-1"])';
  // A pointer or touch press must not leave a focus ring on a control the shell focuses
  // for it; keyboard activation keeps its ring.
  const pointerActivation = (event) => Boolean(event?.pointerType) || (event?.detail ?? 0) > 0 || window.matchMedia('(pointer: coarse)').matches;
  const focusFor = (element, event) => {
    if (!element) return;
    if (pointerActivation(event)) element.focus({focusVisible: false});
    else element.focus();
  };

  const read = (key) => { try { return window.localStorage.getItem(key); } catch { return null; } };
  const write = (key, value) => { try { window.localStorage.setItem(key, value); } catch { /* private mode */ } };

  // An explicit light/dark choice stamps data-theme (the server stamps it on
  // first paint); "system" stamps nothing so prefers-color-scheme governs
  // (assets/css/theme.css).
  function applyThemeToDoc(doc, theme) {
    if (!doc?.documentElement) return;
    const scheme = theme === 'light' || theme === 'dark' ? theme : 'light dark';
    if (theme === 'light' || theme === 'dark') {
      if (doc.documentElement.dataset.theme !== theme) doc.documentElement.dataset.theme = theme;
    } else if ('theme' in doc.documentElement.dataset) {
      delete doc.documentElement.dataset.theme;
    }
    const meta = doc.querySelector('meta[name="color-scheme"]');
    if (meta && meta.getAttribute('content') !== scheme) meta.setAttribute('content', scheme);
  }

  function projectTheme(theme) {
    applyThemeToDoc(document, theme);
    for (const frame of document.querySelectorAll('iframe')) {
      try { applyThemeToDoc(frame.contentDocument, theme); } catch {}
    }
  }

  // First sign-in: a device that reports a zone saves `local` as the person's
  // time display. A saved display mode leaves the attribute off. Quiet on
  // purpose: a "Time display saved" toast would greet every new account.
  let captureStarted = false
  let captureAbort = null
  // An explicit choice ends the first-sign-in capture: a late reply or retry
  // must not overwrite what the person picked.
  function stopCapture(root) {
    captureStarted = true
    captureAbort?.abort()
    root?.removeAttribute('data-capture-timezone')
  }
  function applySavedMode(root, mode) {
    const label = MODE_LABELS[mode]
    if (!root || !label) return
    root.setAttribute('data-display-mode', mode)
    root.removeAttribute('data-capture-timezone')
    root.querySelectorAll('[data-mode-label]').forEach((el) => {
      if (el.textContent !== label) el.textContent = label
    })
    root.querySelector('[data-timezone-toggle]')?.setAttribute('title', `Time display: ${label}`)
    for (const button of root.querySelectorAll('[data-preference-kind="timezone"]')) {
      button.setAttribute('aria-pressed', String(button.dataset.preferenceValue === mode))
    }
    window.BilibiLive?.preferenceSaved(root, 'data-display-mode')
    window.dispatchEvent(new CustomEvent('bilibi:display-mode', {detail: {mode}}))
  }
  function captureDeviceZone(root) {
    if (captureStarted || !root?.hasAttribute('data-capture-timezone')) return
    if (root.dataset.impersonating === 'true') return
    let zone = ''
    try { zone = Intl.DateTimeFormat().resolvedOptions().timeZone || '' } catch { return }
    if (!zone) return
    captureStarted = true
    captureAbort = new AbortController()
    accountRequest('/preferences', {method: 'POST', signal: captureAbort.signal, body: JSON.stringify({kind: 'timezone', value: 'local', capture: true})})
      .then((response) => (response.ok ? response.json() : Promise.reject(response.status)))
      .then((reply) => { if (root.hasAttribute('data-capture-timezone')) applySavedMode(root, reply.mode) })
      .catch(() => { if (root.hasAttribute('data-capture-timezone')) captureStarted = false })
  }

  // The signed-in account's write requests: same-origin JSON with its CSRF token.
  function accountRequest(path, options = {}) {
    const csrf = document.querySelector('#app-shell input[name="csrf"]')?.value || document.querySelector('#app-shell')?.dataset.csrf || '';
    const headers = {Accept: 'application/json', ...(options.headers || {})};
    if (options.method && options.method !== 'GET') {
      headers['Content-Type'] = 'application/json';
      headers['X-CSRF-Token'] = csrf;
    }
    return fetch(path, {...options, headers, credentials: 'same-origin'});
  }

  // One page as a workspace tree leaf, escaped.
  const leaf = (page) => page.replace(/[%(),]/g, (char) => `%${char.charCodeAt(0).toString(16).toUpperCase()}`);

  // ---- Disclosures and display preferences ----------
  class ShellControls {
    constructor(shell) {
      this.shell = shell;
      this.root = shell.el;
      this.pending = false;
      this.openPanelId = null;
      this.baselines = new Map();
      this.baselinePath = '';
      this.onClick = (event) => this.click(event);
      this.onKey = (event) => this.key(event);
      this.onFocus = (event) => this.noteField(event.target);
      this.onInput = (event) => { if (event.target.matches('[data-company-filter]')) this.filterCompanies(event.target); };
      this.onChange = (event) => {
        if (event.target.matches('#app-tenant-choice')) event.target.form?.requestSubmit();
      };
      this.onSubmit = (event) => {
        if (event.target.matches('#app-company-form')) this.submitCompany(event.target);
        else if (event.target.matches('#app-tenant')) this.updateTenantReturn(event.target);
        else if (event.target.matches('#app-feedback-form')) {
          event.preventDefault();
          this.submitFeedbackForm(event.target);
        }
      };
      this.onBlur = () => { if (this.openPanel()) this.closeAll(); };
      this.onFeedbackOpen = (event) => this.openFeedbackModal(event.detail?.area);
      document.addEventListener('click', this.onClick);
      document.addEventListener('keydown', this.onKey);
      window.addEventListener('blur', this.onBlur);
      window.addEventListener('bilibi:feedback-open', this.onFeedbackOpen);
      this.root.addEventListener('input', this.onInput);
      this.root.addEventListener('change', this.onChange);
      this.root.addEventListener('submit', this.onSubmit);
      this.root.addEventListener('focusin', this.onFocus);
      this.apply();
    }

    destroy() {
      clearTimeout(this.timer);
      this.abort?.abort();
      document.removeEventListener('click', this.onClick);
      document.removeEventListener('keydown', this.onKey);
      window.removeEventListener('blur', this.onBlur);
      window.removeEventListener('bilibi:feedback-open', this.onFeedbackOpen);
      this.root.removeEventListener('input', this.onInput);
      this.root.removeEventListener('change', this.onChange);
      this.root.removeEventListener('submit', this.onSubmit);
      this.root.removeEventListener('focusin', this.onFocus);
    }

    // The bell's dropdown is Core's `shell.notifications` embed and a status
    // bar tag's panel (`data-statusbar-panel`, Core's `shell.ai`) is another;
    // their contents follow the server while open/closed stays here, like
    // the other panels.
    panels() { return [...this.root.querySelectorAll('[data-account-panel], [data-timezone-panel], [data-company-panel], [data-notifications-panel], [data-statusbar-panel], [data-pinned-overflow-panel]')]; }
    openPanel() { return this.panels().find((panel) => panel.id === this.openPanelId) || null; }
    trigger(panel) { return this.root.querySelector(`[aria-controls="${panel.id}"]`); }
    close(panel, restore = false, event = null) {
      if (this.openPanelId === panel.id) this.openPanelId = null;
      this.apply();
      if (restore) focusFor(this.trigger(panel), event);
    }
    closeAll(restore = false, event = null) {
      const open = this.openPanel();
      if (open) this.close(open, restore, event);
    }
    toggle(button, event = null) {
      const panel = document.getElementById(button.getAttribute('aria-controls'));
      if (!panel) return;
      const opening = this.openPanelId !== panel.id;
      this.openPanelId = opening ? panel.id : null;
      this.apply();
      // The company switcher's type-to-find box, when it has one, takes
      // focus before its first row. A pointer or touch open moves focus without a ring.
      if (opening) focusFor(panel.querySelector('[data-company-filter], a[href], button:not([disabled])'), event);
    }
    // The company switcher (templates/company_bar.html): rows whose name
    // contains the typed text stay; the rest hide. Nothing is sent until a
    // row is pressed (the box is outside the form, so Enter sends nothing),
    // and the form carries the page's exact address so the switch comes back
    // here, query included.
    filterCompanies(input) {
      const panel = input.closest('[data-company-panel]');
      if (!panel) return;
      const query = input.value.trim().toLowerCase();
      let shown = 0;
      for (const option of panel.querySelectorAll('[data-company-option]')) {
        const match = !query || (option.dataset.companyLabel || '').toLowerCase().includes(query);
        option.parentElement.hidden = !match;
        if (match) shown += 1;
      }
      const none = panel.querySelector('[data-company-none]');
      if (none) none.hidden = shown > 0;
    }
    submitCompany(form) {
      const back = form.querySelector('[data-company-return]');
      if (back) back.value = `${window.location.pathname}${window.location.search}`;
    }
    updateTenantReturn(form) {
      const back = form.querySelector('[data-tenant-return]');
      if (back) back.value = `${window.location.pathname}${window.location.search}`;
    }
    click(event) {
      const leave = event.target.closest?.('#app-ai-leave button');
      if (leave) {
        event.preventDefault();
        this.answerLeave(leave.id === 'app-ai-leave-confirm');
        return;
      }
      if (event.target.closest?.('[data-feedback-open]')) {
        event.preventDefault();
        this.openFeedbackModal();
        return;
      }
      if (event.target.closest?.('#app-feedback-cancel')) {
        const dialog = document.getElementById('app-feedback-modal');
        if (dialog?.open) dialog.close();
        return;
      }
      const button = event.target.closest('button');
      if (button && this.root.contains(button)) {
        if (button.matches('[data-account-toggle], [data-timezone-toggle], [data-company-toggle], [data-notifications-toggle], [data-statusbar-toggle], [data-pinned-overflow-toggle]')) {
          if (button.id === 'app-ai-tag' && this.openAiChat()) return;
          this.toggle(button, event);
          return;
        }
        if (button.matches("[data-statusbar-close]")) {
          this.closeAll(true, event);
          return;
        }
        // Opening a notification closes the bell; the
        // transport still sends the intent from its own listener.
        if (button.matches('[data-notifications-panel] [data-event="visit"]')) {
          this.closeAll(true, event);
          return;
        }
        if (button.matches('[data-preference-kind]')) {
          this.save(button.dataset.preferenceKind, button.dataset.preferenceValue, button);
          return;
        }
      }
      const open = this.openPanel();
      if (open && (!open.contains(event.target) || event.target.closest('a[href]'))) this.close(open);
    }
    key(event) {
      const dialog = document.getElementById('app-ai-leave');
      if (dialog?.open && event.key === 'Escape') {
        event.preventDefault();
        this.answerLeave(false);
        return;
      }
      const panel = this.openPanel();
      if (!panel) return;
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopImmediatePropagation();
        this.close(panel, true);
      } else if (event.key === 'Tab') {
        // Disclosures use the normal tab order. Close after focus leaves them.
        setTimeout(() => {
          if (!panel.contains(document.activeElement) && document.activeElement !== this.trigger(panel)) this.close(panel);
        }, 0);
      }
    }
    feedback(message, kind = 'success') {
      window.BilibiUI?.flash(kind, message);
    }
    finish(restore) {
      clearTimeout(this.timer);
      this.pending = false;
      this.apply();
      restore?.focus();
    }
    save(kind, value, origin) {
      if (this.pending) return
      if (kind === 'timezone') stopCapture(this.root);
      const open = this.openPanel();
      const restore = (open && open.contains(origin) && this.trigger(open)) || origin;
      if (kind === 'theme' && !THEMES.includes(value)) return;
      const name = kind === 'theme' ? 'data-theme-choice' : 'data-display-mode';
      const previous = this.root.getAttribute(name);
      // Apply the new preference immediately so the UI responds at 0ms, then
      // persist in the background and roll back only if the save fails.
      this.root.setAttribute(name, value);
      if (kind === 'timezone') window.dispatchEvent(new CustomEvent('bilibi:display-mode', {detail: {mode: value}}));
      this.apply();
      this.closeAll();
      this.pending = true;
      this.abort = new AbortController();
      this.timer = setTimeout(() => {
        this.abort.abort();
        if (previous !== null) this.root.setAttribute(name, previous);
        if (kind === 'timezone' && previous !== null) window.dispatchEvent(new CustomEvent('bilibi:display-mode', {detail: {mode: previous}}));
        this.feedback('Save could not be confirmed. Reload to check your saved preference.', 'error');
      }, 12000);
      accountRequest('/preferences', {method: 'POST', signal: this.abort.signal, body: JSON.stringify({kind, value})})
        .then((response) => (response.ok ? response.json() : Promise.reject(response.status)))
        .then((reply) => {
          const saved = kind === 'theme' ? reply.theme : reply.mode;
          window.BilibiLive?.preferenceSaved(this.root, name);
          this.root.setAttribute(name, saved);
          if (kind === 'timezone') window.dispatchEvent(new CustomEvent('bilibi:display-mode', {detail: {mode: reply.mode}}));
        })
        .catch(() => {
          if (!this.abort.signal.aborted) {
            if (previous !== null) this.root.setAttribute(name, previous);
            if (kind === 'timezone' && previous !== null) window.dispatchEvent(new CustomEvent('bilibi:display-mode', {detail: {mode: previous}}));
            this.feedback(`Could not save ${kind === 'theme' ? 'theme' : 'display preference'}. Your previous choice is still selected. Try again.`, 'error');
          }
        })
        .finally(() => this.finish(restore));
    }
    apply() {
      const theme = this.root.dataset.themeChoice || 'system';
      projectTheme(theme);
      const mode = this.root.dataset.displayMode;
      for (const button of this.root.querySelectorAll('[data-preference-kind]')) {
        button.disabled = this.pending;
        const current = button.dataset.preferenceKind === 'theme' ? theme : mode;
        button.setAttribute('aria-pressed', String(button.dataset.preferenceValue === current));
      }
      const label = MODE_LABELS[mode];
      // Text writes are child-list mutations, which ui.js reports back as
      // `updated`; writing only on change keeps that from looping.
      if (label) {
        this.root.querySelectorAll('[data-mode-label]').forEach((el) => {
          if (el.textContent !== label) el.textContent = label;
        });
        this.root.querySelector('[data-timezone-toggle]')?.setAttribute('title', `Time display: ${label}`);
      }
      for (const panel of this.panels()) {
        const open = panel.id === this.openPanelId;
        panel.hidden = !open;
        this.trigger(panel)?.setAttribute('aria-expanded', String(open));
      }
      for (const backdrop of this.root.querySelectorAll('[data-statusbar-backdrop]')) {
        const panel = document.getElementById(backdrop.dataset.statusbarBackdrop || '');
        backdrop.hidden = !(panel && panel.id === this.openPanelId);
      }
    }

    // The AI tag opens the chat page beside the current page. On the chat page
    // itself, and when the person cannot open AI Chat, the panel still opens.
    // TODO(copy): the leave dialog's title reuses "Discard changes" and has no sentence.
    openAiChat() {
      const chat = document.getElementById('app-ai')?.dataset.aiChat;
      if (!chat || !this.shell.isServedUrl(WORKSPACE)) return false;
      const path = chat.split('?')[0];
      if (!this.shell.isServedUrl(path)) return false;
      const {pathname} = window.location;
      const onChat = pathname === '/ai/chat' || pathname.startsWith('/ai/chat/');
      const workspace = pathname === WORKSPACE || pathname.startsWith(`${WORKSPACE}/`);
      if (onChat && !workspace) return false;
      if (!workspace && this.contentDirty()) {
        this.pendingChat = chat;
        const dialog = document.getElementById('app-ai-leave');
        if (dialog && !dialog.open) {
          dialog.showModal();
          dialog.querySelector('#app-ai-leave-cancel')?.focus();
          return true;
        }
      }
      this.openChatWorkspace(chat);
      return true;
    }
    notePage() {
      if (this.baselinePath !== window.location.pathname) {
        this.baselinePath = window.location.pathname;
        this.baselines = new Map();
      }
    }
    // Remember the field as it was when focus entered it. A live re-render can
    // copy the typed value into the attribute, which would hide the edit.
    noteField(el) {
      if (!el || !el.form) return;
      const content = document.getElementById('app-content');
      if (!content || !content.contains(el)) return;
      this.notePage();
      const key = el.id || el.name;
      if (!key || this.baselines.has(key)) return;
      this.baselines.set(key, this.fieldBaseline(el));
    }
    fieldBaseline(el) {
      if (el.type === 'checkbox' || el.type === 'radio') return String(el.defaultChecked);
      if (el.tagName === 'SELECT') return [...el.options].map((option) => option.defaultSelected).join(',');
      return el.defaultValue;
    }
    contentDirty() {
      const root = document.getElementById('app-content');
      if (!root) return false;
      this.notePage();
      for (const form of root.querySelectorAll('form')) {
        for (const el of form.elements) {
          if (this.fieldDirty(el)) return true;
        }
      }
      return false;
    }
    fieldDirty(el) {
      if (el?.bilibiUnsaved) return true;
      if (el?.matches('[data-grid-cell]') && el.closest('[data-hook="Worksheet"]')?.querySelector('[data-grid-form-rows]')) return false;
      if (!el || el.disabled || el.type === 'hidden' || el.type === 'submit' || el.type === 'button') return false;
      const key = el.id || el.name;
      const remembered = key && this.baselines.has(key) ? this.baselines.get(key) : null;
      if (el.type === 'checkbox' || el.type === 'radio') {
        return (remembered ?? String(el.defaultChecked)) !== String(el.checked);
      }
      if (el.tagName === 'SELECT') {
        const now = [...el.options].map((option) => option.selected).join(',');
        const base = remembered ?? [...el.options].map((option) => option.defaultSelected).join(',');
        return now !== base;
      }
      if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
        return (remembered ?? el.defaultValue) !== el.value;
      }
      return false;
    }
    answerLeave(discard) {
      const dialog = document.getElementById('app-ai-leave');
      const chat = this.pendingChat;
      this.pendingChat = null;
      if (dialog?.open) dialog.close();
      if (discard && chat) this.openChatWorkspace(chat);
    }
    openFeedbackModal(area = window.location.pathname) {
      const dialog = document.getElementById('app-feedback-modal');
      const form = document.getElementById('app-feedback-form');
      if (!dialog || !form) return;
      const targetArea = typeof area === 'string' && area ? area : window.location.pathname;
      const label = document.getElementById('app-feedback-area-label');
      if (label) label.textContent = targetArea;
      form.dataset.area = targetArea;
      if (!dialog.open) dialog.showModal();
      document.getElementById('app-feedback-summary')?.focus();
    }

    submitFeedbackForm(form) {
      const dialog = document.getElementById('app-feedback-modal');
      const send = form.querySelector('#app-feedback-submit');
      if (send.disabled) return;
      const data = new FormData(form);
      const summary = String(data.get('summary') || '').trim();
      if (!summary) {
        this.feedback('Enter a summary.', 'error');
        return;
      }
      // Match system::feedback::submit, which truncates longer details.
      const details = String(data.get('details') || '').trim();
      if ([...summary].length > 200) {
        this.feedback('Shorten the summary to 200 characters or fewer.', 'error');
        return;
      }
      if ([...details].length > 4000) {
        this.feedback('Shorten the details to 4,000 characters or fewer.', 'error');
        return;
      }
      const payload = {
        kind: String(data.get('kind') || 'friction'),
        area: form.dataset.area || window.location.pathname,
        summary,
        details,
      };
      send.disabled = true;
      form.querySelector('[data-modal-error]').replaceChildren();
      accountRequest('/api/feedback', {method: 'POST', body: JSON.stringify(payload)})
        .then((response) => (response.ok ? response.json() : Promise.reject(response.status)))
        .then(() => {
          // A slow reply must not discard a newer draft.
          const current = new FormData(form);
          if (form.dataset.area === payload.area && [...data].every(([key, value]) => current.get(key) === value)) {
            if (dialog?.open) dialog.close();
            form.reset();
          }
          this.feedback('Feedback sent.', 'success');
        })
        .catch(() => {
          this.feedback('Could not send feedback. Try again.', 'error');
        })
        .finally(() => { send.disabled = false; });
    }

    openChatWorkspace(chat) {
      const {pathname, search} = window.location;
      const workspace = pathname === WORKSPACE || pathname.startsWith(`${WORKSPACE}/`);
      const params = workspace
        ? new URLSearchParams(search)
        : new URLSearchParams({t: leaf(pathname + search), inplace: '1'});
      params.set('open', chat);
      params.set('beside', '1');
      params.set('focus', '/ai/chat');
      if (workspace) {
        document.dispatchEvent(new CustomEvent('bilibi:patch', {
          cancelable: true,
          detail: {path: pathname, params: Object.fromEntries(params)},
        }));
        return;
      }
      window.location.assign(`${WORKSPACE}?${params}`);
    }
  }

  // ---- Page search (templates/page_search.html) ----------------------------
  // The top bar's search button, or `/` outside a field, opens #app-search as
  // a modal dialog (showModal: the page behind is inert and focus stays in
  // it). The server renders every page the person may open, hidden; this shows
  // those with a label (else the page's description) containing the query, ignoring case, and keeps one
  // highlighted for the arrow keys and Enter. Escape, a click outside, Close or
  // a chosen page closes it and returns focus to the button. A live patch
  // renders the rows hidden again, so updated() calls apply().
  //
  // Records (page_search_records.html, the `shell.search.records` panel) are
  // the server's: once the query is as long as the panel asks, it goes to the
  // panel after a pause in typing, and the rows the panel sends back are never
  // filtered here, only shown and highlighted with the pages around them.
  // While the answer for the query is on its way, rows answering an earlier
  // one stay hidden and "Nothing found" waits.
  const TYPING = 'input, textarea, select, [contenteditable]:not([contenteditable="false"])';
  const RECORDS_PAUSE = 150;
  const RECORDS_TEXT = 200;

  // The agent's page and section results use the same rules in web/src/page_search.rs.
  const searchWords = (text) => text.match(/[\p{L}\p{M}\p{N}]+/gu) ?? [];
  const SEARCH_STOP_WORDS = new Set(['a', 'an', 'the', 'my', 'to', 'for', 'of', 'in', 'on', 'up']);

  function normalizeSearchWord(word) {
    const len = Array.from(word).length;
    if (len > 4 && word.endsWith('ies')) return `${word.slice(0, -3)}y`;
    if (len > 4 && (
      word.endsWith('sses') || word.endsWith('uses') || word.endsWith('xes')
      || word.endsWith('ches') || word.endsWith('shes')
    )) return word.slice(0, -2);
    if (len > 3 && word.endsWith('s')
      && !word.endsWith('ss') && !word.endsWith('us') && !word.endsWith('is')) {
      return word.slice(0, -1);
    }
    return word;
  }

  function searchQueryWords(query) {
    const raw = searchWords(query);
    const kept = raw.length > 1 ? raw.filter((word) => !SEARCH_STOP_WORDS.has(word)) : raw;
    return (kept.length ? kept : raw).map(normalizeSearchWord);
  }

  const normalizedSearchWords = (text) => searchWords(text).map(normalizeSearchWord);

  // Compare whole words for typos, with adjacent swaps counting as one edit.
  function closeSearchWord(query, label) {
    if (label.includes(query)) return true;
    const from = Array.from(query);
    const to = Array.from(label);
    const limit = from.length >= 6 ? 2 : 1;
    if (from.length < 4 || Math.abs(from.length - to.length) > limit) return false;
    let previous = Array.from({length: to.length + 1}, (_, i) => i);
    let beforePrevious = previous;
    for (let i = 1; i <= from.length; i++) {
      const row = [i];
      for (let j = 1; j <= to.length; j++) {
        row[j] = Math.min(previous[j] + 1, row[j - 1] + 1,
          previous[j - 1] + Number(from[i - 1] !== to[j - 1]));
        if (i > 1 && j > 1 && from[i - 1] === to[j - 2] && from[i - 2] === to[j - 1]) {
          row[j] = Math.min(row[j], beforePrevious[j - 2] + 1);
        }
      }
      beforePrevious = previous;
      previous = row;
    }
    return previous[to.length] <= limit;
  }

  function pageSearchRank(option, query, words) {
    if (!query) return Infinity;
    const labels = option.dataset.pageSearchLabels.toLowerCase().split('\n');
    if (labels.includes(query)) return 0;
    if (labels.some((label) => label.includes(query))) return 1;
    if (words.length && labels.some((label) => {
      const parts = normalizedSearchWords(label);
      return words.every((word) => parts.includes(word));
    })) return 1;
    const keywords = option.dataset.pageSearchKeywords
      ? option.dataset.pageSearchKeywords.toLowerCase().split('\n')
      : [];
    if (keywords.some((keyword) => keyword.includes(query))) return 2;
    if (words.length && keywords.some((keyword) => {
      const parts = normalizedSearchWords(keyword);
      return words.every((word) => parts.includes(word));
    })) return 2;
    const description = option.dataset.pageSearchDescription?.toLowerCase() ?? '';
    // Cross-field all-words match across labels, task keywords and description,
    // after a direct label or keyword match and before a close spelling.
    if (words.length) {
      const tokens = [];
      for (const label of labels) tokens.push(...normalizedSearchWords(label));
      for (const keyword of keywords) tokens.push(...normalizedSearchWords(keyword));
      if (description) tokens.push(...normalizedSearchWords(description));
      if (words.every((word) => tokens.some((token) => token.startsWith(word)))) return 3;
    }
    if (words.length && [...labels, ...keywords].some((text) => {
      const parts = normalizedSearchWords(text);
      return words.every((word) => parts.some((part) => closeSearchWord(word, part)));
    })) return 4;
    return Infinity;
  }

  class PageSearch {
    constructor(shell) {
      this.shell = shell;
      this.root = shell.el;
      this.active = null;
      this.asked = null;
      this.timer = null;
      this.onClick = (event) => this.click(event);
      this.onInput = (event) => {
        if (event.target !== this.input()) return;
        this.apply();
        // An input method's keystrokes wait for the text it settles on.
        if (!event.isComposing) this.schedule();
      };
      this.onComposed = (event) => { if (event.target === this.input()) this.schedule(); };
      this.onKey = (event) => this.key(event);
      this.onClose = () => this.toggle()?.focus();
      this.dialogEl = this.dialog();
      this.root.addEventListener('click', this.onClick);
      this.root.addEventListener('input', this.onInput);
      this.root.addEventListener('compositionend', this.onComposed);
      document.addEventListener('keydown', this.onKey);
      this.dialogEl?.addEventListener('close', this.onClose);
      this.apply();
    }

    destroy() {
      clearTimeout(this.timer);
      this.root.removeEventListener('click', this.onClick);
      this.root.removeEventListener('input', this.onInput);
      this.root.removeEventListener('compositionend', this.onComposed);
      document.removeEventListener('keydown', this.onKey);
      this.dialogEl?.removeEventListener('close', this.onClose);
    }

    dialog() { return this.root.querySelector('#app-search'); }
    input() { return this.root.querySelector('#app-search-input'); }
    toggle() { return this.root.querySelector('#app-search-toggle'); }
    options() { return [...this.root.querySelectorAll('[data-page-search-option]')]; }
    records() { return this.root.querySelector('#app-search-records'); }
    isOpen() { return !!this.dialog()?.open; }
    // The panel is on only for a person who may search records.
    searchesRecords() { return this.records()?.dataset.searchRecords === 'on'; }

    // What the records panel is asked for: the trimmed query, at most 200
    // characters as the server counts them, or nothing while it is shorter
    // than the panel's minimum.
    recordQuery() {
      if (!this.searchesRecords()) return '';
      const query = Array.from((this.input()?.value ?? '').trim()).slice(0, RECORDS_TEXT);
      const minimum = Number(this.records().dataset.minChars) || 1;
      return query.length >= minimum ? query.join('') : '';
    }

    schedule() {
      clearTimeout(this.timer);
      this.timer = setTimeout(() => this.ask(), RECORDS_PAUSE);
    }

    // Raises the panel's `query` event for the field's query once; `again`
    // asks once more (opening the dialog), so a grant revoked meanwhile takes
    // its rows away. Asking for nothing clears the rows of an earlier query.
    ask(again = false) {
      clearTimeout(this.timer);
      const records = this.records();
      if (!records || !this.searchesRecords()) return;
      const query = this.recordQuery();
      // Nothing shown and nothing to ask for, or this query asked already.
      if (query === '' && (records.dataset.query ?? '') === '') {
        this.asked = query;
        return;
      }
      if (query === this.asked && !again) return;
      this.asked = query;
      document.dispatchEvent(new CustomEvent('bilibi:event', {
        detail: {target: records.id, payload: {type: 'query', q: query}, passive: true},
      }));
    }

    open() {
      const dialog = this.dialog();
      if (!dialog || dialog.open) return;
      this.shell.controls?.closeAll();
      this.shell.setPinnedMenu(false);
      this.shell.closeDrawer();
      dialog.showModal();
      this.input()?.focus();
      this.input()?.select();
      this.apply();
      this.ask(true);
    }

    close() {
      if (this.isOpen()) this.dialog().close();
    }

    rankPages(query) {
      const words = searchQueryWords(query);
      const groups = new Map();
      for (const option of this.options()) {
        const home = option.dataset.pageSearchHome;
        if (!home) continue;
        const rank = pageSearchRank(option, query, words);
        const hidden = rank === Infinity;
        if (option.hidden !== hidden) option.hidden = hidden;
        const group = rank === 4 ? 'close' : home;
        if (!groups.has(group)) groups.set(group, []);
        groups.get(group).push({
          option, rank, account: home === 'account', position: Number(option.dataset.pageSearchPosition),
        });
      }
      for (const [id, matches] of groups) {
        const group = this.root.querySelector(`#app-search-group-${id}`);
        matches.sort((a, b) => a.rank - b.rank || Number(a.account) - Number(b.account) || a.position - b.position);
        let next = group.firstElementChild.nextElementSibling;
        for (const {option} of matches) {
          if (option === next) next = next.nextElementSibling;
          else group.insertBefore(option, next);
        }
      }
    }

    // Shows the matching rows and their groups, then the hint or "No pages
    // found"; writes only what changed.
    apply() {
      const query = Array.from((this.input()?.value ?? '').trim().toLowerCase())
        .slice(0, RECORDS_TEXT).join('').trimEnd().replace(/\s+/g, ' ');
      if (query !== this.query) {
        this.active = null;
        this.query = query;
      }
      const searching = this.searchesRecords();
      const asked = this.recordQuery();
      const answered = this.records()?.dataset.query ?? '';
      // Record rows show only while they answer the field's query. Rows of an
      // earlier query go at once, with their groups, "All results" and the
      // notice, so neither Enter nor a click opens one; the reply shows them.
      const records = asked !== '' && answered === asked;
      this.rankPages(query);
      const shown = [];
      for (const option of this.options()) {
        if ('pageSearchRemote' in option.dataset && option.hidden === records) option.hidden = !records;
        if (!option.hidden) shown.push(option);
      }
      for (const group of this.root.querySelectorAll('[data-page-search-group]')) {
        const empty = !group.querySelector('[data-page-search-option]:not([hidden])');
        if (group.hidden !== empty) group.hidden = empty;
      }
      const notice = this.root.querySelector('#app-search-records-notice');
      if (notice && notice.hidden !== !records) notice.hidden = !records;
      const hint = this.root.querySelector('#app-search-hint');
      this.word(hint, searching);
      if (hint && hint.hidden !== (query !== '')) hint.hidden = query !== '';
      const none = this.root.querySelector('#app-search-empty');
      this.word(none, searching);
      const waiting = asked !== '' && answered !== asked;
      const nothing = query === '' || shown.length > 0 || waiting;
      if (none && none.hidden !== nothing) none.hidden = nothing;
      this.highlight(shown.find((option) => option.id === this.active) ?? shown[0] ?? null, false);
    }

    // The hint and "nothing found" lines name records too while the panel
    // searches them; the server renders both wordings on the line.
    word(line, records) {
      if (!line?.dataset.recordsText) return;
      const text = records ? line.dataset.recordsText : line.dataset.pagesText;
      if (text !== undefined && line.textContent !== text) line.textContent = text;
    }

    highlight(option, scroll = true) {
      this.active = option?.id ?? null;
      for (const each of this.options()) {
        const selected = each === option ? 'true' : 'false';
        if (each.getAttribute('aria-selected') !== selected) each.setAttribute('aria-selected', selected);
      }
      const input = this.input();
      if (input) {
        if (option) {
          if (input.getAttribute('aria-activedescendant') !== option.id) input.setAttribute('aria-activedescendant', option.id);
        } else if (input.hasAttribute('aria-activedescendant')) {
          input.removeAttribute('aria-activedescendant');
        }
        const expanded = option ? 'true' : 'false';
        if (input.getAttribute('aria-expanded') !== expanded) input.setAttribute('aria-expanded', expanded);
      }
      if (scroll) option?.scrollIntoView({block: 'nearest'});
    }

    key(event) {
      // Leave composition keys with the input method, including its final Enter.
      if (event.isComposing || event.keyCode === 229) return;
      if (!this.isOpen()) {
        if (event.key !== '/' || event.ctrlKey || event.metaKey || event.altKey || event.defaultPrevented) return;
        const target = event.target instanceof Element ? event.target : null;
        if (target?.closest(TYPING) || target?.isContentEditable || document.querySelector('dialog[open]')) return;
        event.preventDefault();
        this.open();
        return;
      }
      // Escape closes at once, whatever inside the dialog has focus.
      if (event.key === 'Escape') {
        event.preventDefault();
        this.close();
        return;
      }
      if (event.target !== this.input()) return;
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        const shown = this.options().filter((option) => !option.hidden);
        if (shown.length === 0) return;
        const at = shown.findIndex((option) => option.id === this.active);
        const step = event.key === 'ArrowDown' ? 1 : -1;
        this.highlight(shown[(at + step + shown.length) % shown.length]);
      } else if (event.key === 'Enter') {
        const option = this.active && this.root.querySelector(`#${CSS.escape(this.active)}`);
        if (!option || option.hidden) return;
        event.preventDefault();
        option.click();
      }
    }

    click(event) {
      const target = event.target instanceof Element ? event.target : null;
      if (!target) return;
      if (target.closest('[data-page-search-toggle]')) {
        event.preventDefault();
        this.open();
        return;
      }
      const dialog = this.dialog();
      if (!dialog?.open) return;
      // A chosen page or record closes the search and the browser follows the link.
      if (target.closest('[data-page-search-close], [data-page-search-option]')) {
        this.close();
        return;
      }
      // The dialog itself is the target only for a click on its backdrop or
      // its own edge; inside the rounded surface counts as inside.
      if (target === dialog) {
        const box = dialog.getBoundingClientRect();
        const inside = event.clientX >= box.left && event.clientX <= box.right
          && event.clientY >= box.top && event.clientY <= box.bottom;
        if (!inside) this.close();
      }
    }
  }

  // A pin, unpin or reorder that did not save is shown on screen and said to a
  // screen reader; what is drawn stays the account's saved pins.
  function pinUpdateFailed(shell) {
    const message = 'Unable to update pinned pages.';
    shell?.setPinAnnouncement(message);
    window.BilibiUI?.flash('error', message);
  }

  // The shared page header names its own address, including inside a tile.
  // Every document re-reads account state after another document changes it.
  class PagePins {
    constructor(root, shell) {
      this.root = root;
      this.shell = shell;
      this.pins = [];
      this.channel = new BroadcastChannel('bilibi-pins');
      this.channel.onmessage = () => this.refresh();
      this.click = (event) => {
        const button = event.target.closest('[data-role="page-pin"]');
        if (button && this.root.contains(button)) this.toggle(button);
      };
      root.addEventListener('click', this.click);
      this.location = () => this.apply();
      window.addEventListener('bilibi:location', this.location);
      this.layoutPin = (event) => this.pinLayout(event.detail);
      window.addEventListener('bilibi:workspace_pin', this.layoutPin);
      this.refresh();
    }
    destroy() { this.root.removeEventListener('click', this.click); window.removeEventListener('bilibi:location', this.location); window.removeEventListener('bilibi:workspace_pin', this.layoutPin); this.channel.close(); }
    address() {
      const url = new URL(window.location.href);
      url.hash = '';
      const query = url.searchParams;
      query.delete('return_to');
      query.sort();
      return url.pathname.replace(/\/+$/, '') + (query.size ? `?${query}` : '') || '/';
    }
    apply() {
      const address = this.address();
      for (const slot of this.root.querySelectorAll('[data-page-pin-slot]')) {
        const button = slot.querySelector('[data-role="page-pin"]');
        const title = slot.parentElement.querySelector('h1')?.textContent.trim();
        if (!button || !title || slot.closest('dialog')) continue;
        slot.hidden = false;
        const pinned = this.pins.some((pin) => pin.url === address);
        button.dataset.pinned = String(pinned);
        button.setAttribute('aria-pressed', String(pinned));
        button.setAttribute('aria-label', `${pinned ? 'Unpin' : 'Pin'} ${title}`);
        button.title = button.getAttribute('aria-label');
        button.disabled = this.root.dataset.impersonating === 'true';
      }
    }
    async refresh() {
      try {
        const response = await accountRequest('/api/pins');
        if (!response.ok) return;
        this.pins = (await response.json()).pins;
        this.apply();
        if (this.shell) { this.shell.pinnedEntries = this.shell.acceptServerPins(this.pins); this.shell.renderPinnedItems(); }
      } catch { /* The next update will retry. */ }
    }
    async toggle(button) {
      if (this.pending) return;
      const label = button.closest('[data-page-header]')?.querySelector('h1')?.textContent.trim().replaceAll('/', ' ');
      if (!label) return;
      this.pending = true;
      try {
        const response = await accountRequest('/api/pins/toggle', {method: 'POST', body: JSON.stringify({label, url: this.address()})});
        if (!response.ok) throw new Error('Pin update failed');
        const reply = await response.json();
        await this.refresh();
        this.channel.postMessage('changed');
        this.shell?.setPinAnnouncement(`${reply.pinned ? 'Pinned' : 'Unpinned'} ${label}.`);
      } catch {
        pinUpdateFailed(this.shell);
      } finally { this.pending = false; }
    }
    async pinLayout(detail) {
      if (!detail?.label || !detail?.url || this.pending) return;
      this.pending = true;
      try {
        // Read current state before using the toggle, so an existing pin is not removed.
        const existing = await accountRequest('/api/pins');
        if (!existing.ok) throw new Error('Pin lookup failed');
        this.pins = (await existing.json()).pins;
        if (this.pins.some((pin) => pin.url === detail.url || pin.url === this.canonical(detail.url))) {
          this.layoutPinResult('exists');
          return;
        }
        const response = await accountRequest('/api/pins/toggle', {method: 'POST', body: JSON.stringify({...detail, icon: 'clarity-pinboard-line'})});
        if (!response.ok) throw new Error('Pin update failed');
        await this.refresh();
        this.channel.postMessage('changed');
        this.layoutPinResult('pinned');
      } catch { this.layoutPinResult('failed'); }
      finally { this.pending = false; }
    }
    layoutPinResult(outcome) {
      this.root.dispatchEvent(new CustomEvent('bilibi:event', {bubbles: true, detail: {event: 'pin_result', outcome, passive: true}}));
    }
    canonical(address) {
      const url = new URL(address, window.location.origin);
      const query = new URLSearchParams(url.search); query.sort();
      return url.pathname + (query.size ? `?${query}` : '');
    }
    changed() { this.channel.postMessage('changed'); this.refresh(); }
  }

  // ---- Sidebar, drawer and pins --------------------------
  const AppShell = {
    mounted() {
      this.root = this.el;
      this.toggle = this.el.querySelector('#app-sidebar-toggle');
      this.sidebar = this.el.querySelector('#app-sidebar');
      this.backdrop = this.el.querySelector('#app-sidebar-backdrop');
      this.content = this.el.querySelector('#app-content');
      this.statusbar = this.el.querySelector('#app-statusbar');
      this.drag = this.el.querySelector('#app-sidebar-drag');
      this.pinned = this.el.querySelector('#app-pinned');
      this.pinnedItems = this.el.querySelector('#app-pinned-items');
      this.pinnedButton = this.el.querySelector('#app-pinned-button');
      this.pinnedOverflow = this.el.querySelector('#app-pinned-overflow');
      this.pinnedOverflowPanel = this.el.querySelector('#app-pinned-overflow-panel');
      this.pinnedAnnouncement = this.el.querySelector('#app-pinned-announcement');
      this.drawnOverflow = null;
      this.pinnedFitFrame = null;
      this.resolvedPins = [];
      this.impersonating = this.el.dataset.impersonating === 'true';
      this.servedRoutes = this.readServedRoutes();
      this.mq = window.matchMedia(DESKTOP);
      this.hidden = read('sidebarHidden') === '1';
      this.width = this.readWidth();
      this.expandedBranches = this.readExpandedBranches();
      this.closedCurrentBranches = new Set();
      this.navVisitKey = this.currentNavVisitKey();
      this.pinnedEntries = this.readRenderedPins();
      this.pinning = false;
      this.navPinMode = false;
      this.drawerOpen = false;
      this.lastFocus = null;
      this.dragging = false;
      this.draggedPinnedKey = null;
      this.dropPinnedKey = null;
      this.pinOrderTurn = 0;
      this.pinOrderSaves = Promise.resolve();
      this.savedPinOrder = null;

      // A pointer open must not focus the wordmark: that ring reads as a
      // selected button around the logo. A keyboard click has no pointer type
      // and a detail of 0, so focus still moves to the wordmark.
      this.onToggle = (event) => {
        const fromPointer = Boolean(event.pointerType) || (event.detail ?? 0) > 0;
        this.toggleSidebar(fromPointer);
      };
      this.onBackdrop = () => this.closeDrawer();
      this.onKey = (event) => this.onGlobalKey(event);
      this.onLocation = () => this.applyNavBranches();
      this.onMq = () => this.onViewportChange();
      this.onNav = (event) => this.onSidebarClick(event);
      this.onDragStart = (event) => this.startDrag(event);
      this.onDragMove = (event) => this.moveDrag(event);
      this.onDragEnd = () => this.endDrag();
      this.onDragKey = (event) => this.keyDrag(event);
      this.onPinnedDragStart = (event) => this.startPinnedDrag(event);
      this.onPinnedDragOver = (event) => this.overPinnedDrag(event);
      this.onPinnedDrop = (event) => this.dropPinnedDrag(event);
      this.onPinnedDragEnd = () => this.endPinnedDrag();
      this.onPinnedHover = (event) => this.positionPinnedActions(event);

      this.toggle?.addEventListener('click', this.onToggle);
      this.backdrop?.addEventListener('click', this.onBackdrop);
      this.root.addEventListener('click', this.onNav);
      this.drag?.addEventListener('mousedown', this.onDragStart);
      this.drag?.addEventListener('keydown', this.onDragKey);
      this.pinnedItems?.addEventListener('dragstart', this.onPinnedDragStart);
      this.pinnedItems?.addEventListener('dragover', this.onPinnedDragOver);
      this.pinnedItems?.addEventListener('drop', this.onPinnedDrop);
      this.pinnedItems?.addEventListener('dragend', this.onPinnedDragEnd);
      this.pinnedItems?.addEventListener('mouseover', this.onPinnedHover);
      this.pinnedItems?.addEventListener('focusin', this.onPinnedHover);
      window.addEventListener('keydown', this.onKey);
      window.addEventListener('bilibi:location', this.onLocation);
      this.mq.addEventListener('change', this.onMq);
      if (typeof ResizeObserver === 'function' && this.pinned) {
        this.pinnedResize = new ResizeObserver(() => this.schedulePinnedFit());
        this.pinnedResize.observe(this.pinned);
        const main = this.el.querySelector('#app-topbar-main');
        if (main) this.pinnedResize.observe(main);
      }
      this.pagePins = new PagePins(this.root, this);
      this.controls = new ShellControls(this);
      this.search = new PageSearch(this);
      captureDeviceZone(this.root);
      this.tenantChannel = window.parent === window && typeof BroadcastChannel === 'function'
        ? new BroadcastChannel('bilibi-tenant')
        : null;
      if (this.tenantChannel) {
        this.tenantChannel.onmessage = ({data}) => {
          if (!data?.tenantId || data.tenantId === this.root.dataset.tenantId) return;
          window.dispatchEvent(new CustomEvent('bilibi:tenant-switched', {detail: {tenantId: data.tenantId}}));
          if (!document.querySelector('[data-live]')) window.location.assign('/dashboard');
        };
        if (this.root.dataset.tenantId) {
          this.tenantChannel.postMessage({tenantId: this.root.dataset.tenantId});
        }
      }
      this.apply();
    },

    // A live patch rewrites the server-rendered state (hidden panels, sidebar
    // data attributes, search rows); the browser's own state is re-applied over it.
    updated() {
      this.pagePins?.apply();
      this.controls?.apply();
      this.search?.apply();
      this.apply();
      captureDeviceZone(this.root);
    },

    opening() { this.controls?.baselines.clear(); },

    destroyed() {
      this.tenantChannel?.close();
      this.pagePins?.destroy();
      this.controls?.destroy();
      this.search?.destroy();
      this.toggle?.removeEventListener('click', this.onToggle);
      this.backdrop?.removeEventListener('click', this.onBackdrop);
      this.root?.removeEventListener('click', this.onNav);
      this.drag?.removeEventListener('mousedown', this.onDragStart);
      this.drag?.removeEventListener('keydown', this.onDragKey);
      this.pinnedItems?.removeEventListener('dragstart', this.onPinnedDragStart);
      this.pinnedItems?.removeEventListener('dragover', this.onPinnedDragOver);
      this.pinnedItems?.removeEventListener('drop', this.onPinnedDrop);
      this.pinnedItems?.removeEventListener('dragend', this.onPinnedDragEnd);
      this.pinnedItems?.removeEventListener('mouseover', this.onPinnedHover);
      this.pinnedItems?.removeEventListener('focusin', this.onPinnedHover);
      window.removeEventListener('mousemove', this.onDragMove);
      window.removeEventListener('mouseup', this.onDragEnd);
      window.removeEventListener('keydown', this.onKey);
      window.removeEventListener('bilibi:location', this.onLocation);
      this.pinnedResize?.disconnect();
      if (this.pinnedFitFrame !== null) cancelAnimationFrame(this.pinnedFitFrame);
      this.mq?.removeEventListener('change', this.onMq);
    },

    desktop() { return this.mq.matches; },

    readWidth() {
      const stored = Number.parseInt(read('sidebarWidth'), 10);
      if (Number.isFinite(stored) && stored >= MIN_WIDTH && stored <= MAX_WIDTH) return stored;
      return DEFAULT_WIDTH;
    },

    readExpandedBranches() {
      try {
        const stored = JSON.parse(read(NAV_EXPANSION_STORAGE) ?? '{}');
        return stored && typeof stored === 'object' && !Array.isArray(stored) ? stored : {};
      } catch {
        return {};
      }
    },

    readServedRoutes() {
      try {
        const routes = JSON.parse(this.root.dataset.servedRoutes ?? '[]');
        return Array.isArray(routes) ? routes.filter((route) => typeof route === 'string') : [];
      } catch {
        return [];
      }
    },

    // The account's pins, rendered by the server into `data-pins` as
    // {id, label, url, icon, sort_order}, in the order the person arranged.
    readRenderedPins() {
      try {
        const parsed = JSON.parse(this.root.dataset.pins ?? '[]');
        return this.acceptServerPins(parsed);
      } catch {
        return [];
      }
    },

    acceptServerPins(pins) {
      if (!Array.isArray(pins)) return [];
      return pins.map((pin) => this.normalizePin(pin)).filter((pin) => pin && this.isServedUrl(pin.url));
    },

    normalizePin(pin) {
      if (!pin || typeof pin !== 'object' || Array.isArray(pin)) return null;
      const url = this.normalizePinnedUrl(pin.url);
      const label = typeof pin.label === 'string' ? pin.label.trim() : '';
      return label && url && Number.isInteger(pin.id) ? {pinId: pin.id, label, url, icon: pin.icon || null} : null;
    },

    normalizePinnedUrl(url) {
      if (typeof url !== 'string') return null;
      try {
        const parsed = new URL(url, window.location.origin);
        if (parsed.origin !== window.location.origin) return null;
        const path = parsed.pathname.replace(/\/+$/, '') || '/';
        const query = new URLSearchParams(parsed.search);
        query.sort();
        const search = query.toString();
        return search ? `${path}?${search}` : path;
      } catch {
        return null;
      }
    },

    // A pin is identified by its page, as the server does.
    pinnedItemKey(item) { return item?.url ?? null; },

    pinnedUrl(item) { return item?.url ?? null; },

    pinRequest(path, options = {}) { return accountRequest(path, options); },

    // Discovered page routes use `{param}` segments.
    isServedUrl(url) {
      const normalized = this.normalizePinnedUrl(url);
      if (!normalized) return false;
      const actual = normalized.split('?', 1)[0].split('/').filter(Boolean);
      return this.servedRoutes.some((route) => {
        const pattern = route.split('/').filter(Boolean);
        return pattern.length === actual.length &&
          pattern.every((segment, index) => segment.startsWith('{') || segment === actual[index]);
      });
    },

    startDrag(event) {
      if (!this.desktop() || event.button !== 0) return;
      event.preventDefault();
      this.dragging = true;
      this.dragStartX = event.clientX;
      this.dragStartWidth = this.width;
      document.documentElement.style.cursor = 'col-resize';
      document.documentElement.style.userSelect = 'none';
      window.addEventListener('mousemove', this.onDragMove);
      window.addEventListener('mouseup', this.onDragEnd);
    },

    moveDrag(event) {
      if (!this.dragging) return;
      const next = this.dragStartWidth + (event.clientX - this.dragStartX);
      this.width = Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, next));
      this.apply();
    },

    endDrag() {
      if (!this.dragging) return;
      this.dragging = false;
      document.documentElement.style.cursor = '';
      document.documentElement.style.userSelect = '';
      window.removeEventListener('mousemove', this.onDragMove);
      window.removeEventListener('mouseup', this.onDragEnd);
      write('sidebarWidth', String(this.width));
    },

    // The separator is focusable, so arrow keys resize it as a drag does.
    keyDrag(event) {
      const step = {ArrowLeft: -16, ArrowRight: 16}[event.key];
      if (!step || !this.desktop()) return;
      event.preventDefault();
      this.width = Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, this.width + step));
      write('sidebarWidth', String(this.width));
      this.apply();
    },

    toggleSidebar(fromPointer = false) {
      if (this.desktop()) {
        this.hidden = !this.hidden;
        write('sidebarHidden', this.hidden ? '1' : '0');
      } else if (this.drawerOpen) {
        this.closeDrawer();
        return;
      } else {
        this.lastFocus = document.activeElement;
        this.drawerOpen = true;
        this.apply();
        this.focusSidebar(fromPointer);
        return;
      }
      this.apply();
    },

    closeDrawer() {
      if (this.desktop() || !this.drawerOpen) return;
      this.controls?.closeAll();
      this.navPinMode = false;
      this.drawerOpen = false;
      this.apply();
      const restore = this.lastFocus || this.toggle;
      this.lastFocus = null;
      restore?.focus?.();
    },

    onViewportChange() {
      this.setPinnedMenu(false);
      if (this.desktop()) {
        this.drawerOpen = false;
        this.navPinMode = false;
        this.lastFocus = null;
      }
      this.controls?.closeAll();
      this.apply();
    },

    onGlobalKey(event) {
      // The open search is a modal dialog: Escape is its own.
      if (this.search?.isOpen()) return;
      if (event.key === 'Escape') {
        if (this.pinnedMenuOpen()) {
          this.setPinnedMenu(false);
          this.pinnedButton?.focus();
          return;
        }
        if (this.controls?.panels().some((panel) => !panel.hidden)) return;
        this.closeDrawer();
      }
    },

    pinnedMenuOpen() { return this.pinnedItems?.dataset.open === 'true'; },

    // Below `lg` the pinned items are a dropdown; from `lg` the same element is
    // a row and this state is inert (app.css shows it either way).
    setPinnedMenu(open) {
      if (!this.pinnedItems || !this.pinnedButton) return;
      if (open) {
        this.controls?.closeAll();
        this.pinnedItems.dataset.open = 'true';
      } else {
        delete this.pinnedItems.dataset.open;
      }
      this.pinnedButton.setAttribute('aria-expanded', open ? 'true' : 'false');
    },

    onSidebarClick(event) {
      if (this.pinnedButton?.contains(event.target)) {
        this.setPinnedMenu(!this.pinnedMenuOpen());
        return;
      }
      if (this.pinnedMenuOpen()) {
        if (event.target.closest('.app-pinned-link, .app-pinned-tile')) {
          // Let the link navigate before hiding its mobile menu.
          setTimeout(() => this.setPinnedMenu(false), 0);
        } else if (!this.pinned.contains(event.target)) {
          this.setPinnedMenu(false);
        }
      }
      const unpin = event.target.closest('[data-nav-unpin]');
      if (unpin && this.root.contains(unpin)) {
        event.preventDefault();
        this.removePinnedItem(unpin.dataset.navUnpin);
        return;
      }
      const move = event.target.closest('[data-nav-move]');
      if (move && this.root.contains(move)) {
        event.preventDefault();
        this.movePinnedItem(move.dataset.navMove, Number(move.dataset.navMoveBy));
        return;
      }
      const pinToggle = event.target.closest('[data-nav-pin-toggle]');
      if (pinToggle && this.sidebar?.contains(pinToggle)) {
        event.preventDefault();
        this.navPinMode = !this.navPinMode;
        this.applyNavPinMode();
        return;
      }
      const pin = event.target.closest('[data-nav-pin]');
      if (pin && this.root.contains(pin)) {
        event.preventDefault();
        this.togglePinnedItem(this.pinFromControl(pin));
        return;
      }
      const tile = event.target.closest('[data-nav-tile]');
      if (tile && this.root.contains(tile)) this.retargetTileLink(tile, event);
      const navLink = event.target.closest('a[href]');
      if (navLink && !tile && this.navMainTileIfAiOpen(navLink, event)) {
        if (!this.desktop() && this.sidebar?.contains(navLink)) this.closeDrawer();
        return;
      }
      if (!this.sidebar?.contains(event.target)) return;
      const toggle = event.target.closest('[data-nav-toggle]');
      if (toggle && this.sidebar.contains(toggle)) {
        event.preventDefault();
        this.toggleNavBranch(toggle.closest('[data-nav-branch]'));
        return;
      }
      if (this.desktop() || !event.target.closest('a[href]')) return;
      this.closeDrawer();
    },

    // While the AI Chat tile is open in the workspace, clicking a menu item,
    // pinned page, or page-search result navigates the main tile instead of
    // leaving the workspace and closing the AI tile.
    navMainTileIfAiOpen(link, event) {
      if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return false;
      const fromNav = this.sidebar?.contains(link)
        || link.classList.contains('app-pinned-link')
        || link.hasAttribute('data-page-search-option');
      if (!fromNav) return false;
      if (link.target && link.target !== '_self') return false;
      const {pathname} = window.location;
      if (pathname !== WORKSPACE && !pathname.startsWith(`${WORKSPACE}/`)) return false;
      const workspaceEl = document.getElementById('workspace');
      if (!workspaceEl) return false;
      const hasAiTile = [...workspaceEl.querySelectorAll('iframe[data-tile-frame]')].some((frame) => {
        try {
          const src = new URL(frame.getAttribute('src') || '', window.location.origin);
          return src.pathname === '/ai/chat' || src.pathname.startsWith('/ai/chat/');
        } catch {
          return false;
        }
      });
      if (!hasAiTile) return false;
      let target;
      try {
        target = new URL(link.href, window.location.origin);
      } catch {
        return false;
      }
      if (target.origin !== window.location.origin) return false;
      if (target.pathname === WORKSPACE || target.pathname.startsWith(`${WORKSPACE}/`)) return false;
      if (target.pathname === '/ai/chat' || target.pathname.startsWith('/ai/chat/')) return false;
      const show = new CustomEvent('bilibi:show_page', {
        cancelable: true,
        detail: {path: target.pathname + target.search, place: 'main', anchor: '/ai/chat'},
      });
      if (!window.dispatchEvent(show)) {
        event.preventDefault();
        return true;
      }
      return false;
    },

    // "Open in a tile": a plain link to the page, retargeted on a wide screen
    // to the workspace with the current page in `t` and the clicked one in
    // `open`. Until the workspace route is served the link
    // stays a plain link, so it never leads to a missing page. From the
    // workspace it is a patch of its own address (live.js `bilibi:patch`), so
    // the tiles on screen keep their frames; from a page it opens the
    // workspace. The tree is never built here: `t` is only ever the current
    // address, and the server does the splitting.
    retargetTileLink(link, event) {
      const page = link.dataset.navTile;
      if (!page || !this.desktop() || !this.isServedUrl(WORKSPACE)) return;
      const {pathname, search} = window.location;
      const workspace = pathname === WORKSPACE || pathname.startsWith(`${WORKSPACE}/`);
      const params = workspace
        ? new URLSearchParams(search)
        : new URLSearchParams({t: leaf(pathname + search), inplace: '1'});
      params.set('open', page);
      link.setAttribute('href', `${workspace ? pathname : WORKSPACE}?${params}`);
      if (!workspace || event?.defaultPrevented || event?.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      const patch = new CustomEvent('bilibi:patch', {cancelable: true, detail: {path: pathname, params: Object.fromEntries(params)}});
      if (!document.dispatchEvent(patch)) event.preventDefault();
    },

    currentNavVisitKey() {
      const current = this.sidebar?.querySelector('[aria-current="page"]');
      return `${window.location.pathname}::${current?.id || ''}`;
    },

    branchContainsCurrent(branch) {
      return Boolean(branch?.querySelector('[aria-current="page"]'));
    },

    toggleNavBranch(branch) {
      if (!branch) return;
      const id = branch.dataset.navBranch;
      const expanded = branch.dataset.navExpanded !== 'true';
      this.expandedBranches[id] = expanded;
      write(NAV_EXPANSION_STORAGE, JSON.stringify(this.expandedBranches));
      if (!expanded && this.branchContainsCurrent(branch)) {
        this.closedCurrentBranches.add(id);
      } else {
        this.closedCurrentBranches.delete(id);
      }
      this.setNavBranch(branch, expanded);
    },

    // Every ancestor branch of the current page opens on each page visit so the
    // highlighted entry is always in view, even if the reader closed that
    // section earlier. Closing an active section still holds during the current
    // visit, while all other sections follow the reader's saved open/closed
    // state. A group with no saved state stays closed, including on the
    // dashboard, where no menu page is active.
    applyNavBranches() {
      const visitKey = this.currentNavVisitKey();
      if (visitKey !== this.navVisitKey) {
        this.navVisitKey = visitKey;
        this.closedCurrentBranches.clear();
      }
      for (const branch of this.sidebar?.querySelectorAll('[data-nav-branch]') ?? []) {
        const id = branch.dataset.navBranch;
        const holdsCurrent = this.branchContainsCurrent(branch);
        const expanded = holdsCurrent && !this.closedCurrentBranches.has(id)
          ? true
          : Object.hasOwn(this.expandedBranches, id)
            ? Boolean(this.expandedBranches[id])
            : branch.dataset.navDefaultExpanded === 'true';
        this.setNavBranch(branch, expanded);
      }
    },

    setNavBranch(branch, expanded) {
      const value = expanded ? 'true' : 'false';
      if (branch.dataset.navExpanded !== value) branch.dataset.navExpanded = value;
      const toggle = branch.querySelector('[data-nav-toggle]');
      if (toggle && toggle.getAttribute('aria-expanded') !== value) toggle.setAttribute('aria-expanded', value);
      const children = branch.querySelector('.app-nav-children');
      if (children && children.hasAttribute('hidden') === expanded) children.toggleAttribute('hidden', !expanded);
    },

    // The sidebar row a pin control names: its page and label.
    pinFromControl(control) {
      const item = this.navItem(control.dataset.navPin);
      const url = this.normalizePinnedUrl(item?.getAttribute('href'));
      const label = item?.dataset.navLabel;
      return url && label ? {label, url, icon: item.dataset.navIcon || null} : null;
    },

    // Pin or unpin a page. The server answers with the account's pins, which
    // replace what is drawn; a failure re-reads them rather than guessing.
    async togglePinnedItem(item) {
      if (this.impersonating || !item || !this.isServedUrl(item.url) || this.pinning) return;
      this.pinning = true;
      try {
        const response = await this.pinRequest('/api/pins/toggle', {
          method: 'POST',
          body: JSON.stringify({label: item.label, url: item.url, icon: item.icon || null}),
        });
        if (!response.ok) throw new Error(`Pin update failed with status ${response.status}`);
        const reply = await response.json();
        this.pinnedEntries = this.acceptServerPins(reply.pins);
        this.renderPinnedItems();
        this.pagePins?.changed();
        this.setPinAnnouncement(`${reply.pinned ? 'Pinned' : 'Unpinned'} ${item.label}.`);
      } catch {
        pinUpdateFailed(this);
        await this.refreshPins();
      } finally {
        this.pinning = false;
      }
    },

    removePinnedItem(key) {
      const item = this.pinnedEntries.find((pinned) => this.pinnedItemKey(pinned) === key);
      return this.togglePinnedItem(item);
    },

    async refreshPins() {
      try {
        const response = await this.pinRequest('/api/pins');
        if (!response.ok) throw new Error(`Pin read failed with status ${response.status}`);
        this.pinnedEntries = this.acceptServerPins((await response.json()).pins);
        this.redrawPinnedItems();
        return true;
      } catch {
        // The failed change was already reported; the next one retries.
        return false;
      }
    },

    // Saves the order of the pins and resolves to whether it was saved. Saves
    // run one after another, so the server ends on the newest order, and only
    // the newest reply is drawn, so a quick second move is not undone by the
    // first one's reply. `before` is the order drawn before the move; when the
    // save fails and the saved pins cannot be re-read, the last saved order is
    // drawn again.
    reorderServerPins(pins, before) {
      const turn = ++this.pinOrderTurn;
      this.savedPinOrder ??= before;
      const body = JSON.stringify({pins: pins.map((pin) => ({id: pin.pinId}))});
      this.pinOrderSaves = this.pinOrderSaves.then(() => this.savePinOrder(body, turn));
      return this.pinOrderSaves;
    },

    async savePinOrder(body, turn) {
      try {
        const response = await this.pinRequest('/api/pins/reorder', {method: 'POST', body});
        if (!response.ok) throw new Error(`Pin reorder failed with status ${response.status}`);
        const pins = (await response.json()).pins;
        if (turn === this.pinOrderTurn) {
          this.savedPinOrder = null;
          this.pinnedEntries = this.acceptServerPins(pins);
          this.redrawPinnedItems();
        } else {
          this.savedPinOrder = this.acceptServerPins(pins);
        }
        // Other open documents re-read the saved order; this one drew it already.
        this.pagePins?.channel.postMessage('changed');
        return true;
      } catch {
        if (turn === this.pinOrderTurn) {
          pinUpdateFailed(this);
          const saved = this.savedPinOrder;
          this.savedPinOrder = null;
          if (!(await this.refreshPins()) && saved) {
            this.pinnedEntries = saved;
            this.redrawPinnedItems();
          }
        }
        return false;
      }
    },

    // The keys of the pins drawn, in order: pins to pages this deployment no
    // longer serves are kept but not drawn.
    drawnPinnedKeys() {
      return this.pinnedEntries.filter((pin) => this.isServedUrl(pin.url)).map((pin) => this.pinnedItemKey(pin));
    },

    // Moves a pin one place earlier (-1) or later (1) among the drawn pins:
    // what dragging does, from the keyboard or with a single click. Focus
    // stays on the pin and the live region says where it went.
    async movePinnedItem(key, step) {
      if (this.impersonating || (step !== -1 && step !== 1)) return;
      const drawn = this.drawnPinnedKeys();
      const from = drawn.indexOf(key);
      const neighbour = drawn[from + step];
      const moved = this.pinnedEntries.find((item) => this.pinnedItemKey(item) === key);
      if (from < 0 || neighbour === undefined || !moved) return;
      const reordered = this.pinnedEntries.filter((item) => item !== moved);
      const at = reordered.findIndex((item) => this.pinnedItemKey(item) === neighbour);
      reordered.splice(step < 0 ? at : at + 1, 0, moved);
      const before = this.pinnedEntries;
      this.pinnedEntries = reordered;
      this.redrawPinnedItems();
      const saving = this.reorderServerPins(reordered, before);
      const turn = this.pinOrderTurn;
      const saved = await saving;
      // A later move speaks for itself.
      if (turn !== this.pinOrderTurn) return;
      const keys = this.drawnPinnedKeys();
      const position = keys.indexOf(key) + 1;
      if (saved && position > 0) {
        this.setPinAnnouncement(`Moved ${moved.label} to position ${position} of ${keys.length}.`);
      }
    },

    // Redraws the pins. When that took away the pin control that had focus,
    // focus goes back to the same control of the same pin.
    redrawPinnedItems() {
      const focused = document.activeElement;
      const key = this.pinnedRow(focused)?.dataset.pinnedItem;
      const control = ['app-pinned-link', 'app-pinned-tile', 'app-pinned-earlier', 'app-pinned-later', 'app-pinned-unpin']
        .find((name) => focused?.classList?.contains(name));
      this.renderPinnedItems();
      if (key && !focused.isConnected) this.focusPinnedKey(key, control);
    },

    // A move control the pin no longer has (it is now first or last) hands
    // focus to the pin's other move control.
    focusPinnedKey(key, control = 'app-pinned-link') {
      const row = Array.from(this.pinnedItems?.querySelectorAll('[data-pinned-item]') ?? [])
        .find((item) => item.dataset.pinnedItem === key);
      const link = row?.querySelector('.app-pinned-link');
      if (!link) return;
      // From `lg` a row shows its buttons only while it holds focus.
      link.focus();
      if (control === 'app-pinned-link') return;
      (row.querySelector(`.${control}:not(:disabled)`) ?? row.querySelector('.app-pinned-move:not(:disabled)'))?.focus();
    },

    navItem(id) {
      const item = document.getElementById(id);
      return this.sidebar?.contains(item) ? item : null;
    },

    // The sidebar row of the pinned page, when the account can see one: its
    // icon is drawn beside the pin.
    navItemForUrl(url) {
      for (const item of this.sidebar?.querySelectorAll('[data-nav-item]') ?? []) {
        if (this.normalizePinnedUrl(item.getAttribute('href')) === url) return item;
      }
      return null;
    },

    resolvePinnedItem(pin) {
      if (!this.isServedUrl(pin.url)) return null;
      const item = this.navItemForUrl(pin.url);
      return {key: this.pinnedItemKey(pin), pin, item, icon: this.pinnedIcon(pin, item), label: pin.label, url: pin.url};
    },

    // The glyph drawn before a pin's label: its sidebar row's icon, else the
    // `<template data-pin-icon>` the shell rendered for the icon name the pin
    // was stored with. A pin with neither shows its label alone.
    pinnedIcon(pin, item) {
      // Existing and newly pinned personal settings pages share the account glyph.
      const settings = this.root.querySelector('#app-pinned-settings-icon');
      const path = pin.url.split('?')[0];
      if (settings?.dataset.pages.trim().split(/\s+/).includes(path)) {
        return settings.content.firstElementChild?.cloneNode(true) ?? null;
      }
      const fromSidebar = item?.querySelector('.app-nav-icon');
      if (fromSidebar) return fromSidebar.cloneNode(true);
      if (!pin.icon) return null;
      for (const template of document.querySelectorAll('template[data-pin-icon]')) {
        if (template.dataset.pinIcon === pin.icon) return template.content.firstElementChild?.cloneNode(true) ?? null;
      }
      return null;
    },

    pinnedRow(event) {
      const target = event?.target || event;
      if (!target?.closest) return null;
      const row = target.closest('[data-pinned-item]');
      return this.pinnedItems?.contains(row) ? row : null;
    },

    positionPinnedActions(event) {
      if (!this.desktop()) return;
      const row = this.pinnedRow(event);
      const actions = row?.querySelector('.app-pinned-actions');
      if (!actions) return;
      const rect = row.getBoundingClientRect();
      const maxLeft = Math.max(8, window.innerWidth - 96);
      actions.style.top = `${Math.round(rect.bottom - 1)}px`;
      actions.style.left = `${Math.round(Math.min(rect.left, maxLeft))}px`;
    },

    setPinAnnouncement(message) {
      if (this.pinnedAnnouncement) this.pinnedAnnouncement.textContent = message;
    },

    startPinnedDrag(event) {
      const row = this.pinnedRow(event);
      if (!row || !event.dataTransfer) {
        event.preventDefault();
        return;
      }
      this.draggedPinnedKey = row.dataset.pinnedItem;
      event.dataTransfer.effectAllowed = 'move';
      event.dataTransfer.setData('text/plain', this.draggedPinnedKey);
      row.dataset.pinnedDragging = 'true';
    },

    overPinnedDrag(event) {
      const row = this.pinnedRow(event);
      if (!row || !this.draggedPinnedKey || !event.dataTransfer) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = 'move';
      if (row.dataset.pinnedItem === this.draggedPinnedKey) return;
      this.setPinnedDropTarget(row.dataset.pinnedItem);
    },

    dropPinnedDrag(event) {
      const row = this.pinnedRow(event);
      if (!row || !this.draggedPinnedKey) return;
      event.preventDefault();
      const targetKey = row.dataset.pinnedItem;
      const draggedKey = this.draggedPinnedKey;
      if (targetKey !== draggedKey) {
        const dragged = this.pinnedEntries.find((item) => this.pinnedItemKey(item) === draggedKey);
        const reordered = this.pinnedEntries.filter((item) => this.pinnedItemKey(item) !== draggedKey);
        const targetIndex = reordered.findIndex((item) => this.pinnedItemKey(item) === targetKey);
        if (dragged && targetIndex >= 0) {
          reordered.splice(targetIndex, 0, dragged);
          const before = this.pinnedEntries;
          this.pinnedEntries = reordered;
          this.reorderServerPins(reordered, before);
        }
      }
      this.endPinnedDrag();
      this.redrawPinnedItems();
    },

    endPinnedDrag() {
      this.draggedPinnedKey = null;
      this.dropPinnedKey = null;
      for (const row of this.pinnedItems?.querySelectorAll('[data-pinned-item]') ?? []) {
        delete row.dataset.pinnedDragging;
        delete row.dataset.pinnedDropTarget;
      }
    },

    setPinnedDropTarget(id) {
      if (this.dropPinnedKey === id) return;
      this.dropPinnedKey = id;
      for (const row of this.pinnedItems?.querySelectorAll('[data-pinned-item]') ?? []) {
        if (row.dataset.pinnedItem === id) row.dataset.pinnedDropTarget = 'true';
        else delete row.dataset.pinnedDropTarget;
      }
    },

    // Pins to a page this deployment no longer serves are not drawn, but stay
    // stored, so a restored page brings them back.
    renderPinnedItems() {
      if (!this.pinned || !this.pinnedItems) return;
      const items = this.pinnedEntries.map((pin) => this.resolvePinnedItem(pin)).filter(Boolean);
      this.resolvedPins = items;
      // Rebuilding is a child-list mutation that ui.js reports as `updated`,
      // which calls back here: rebuild only when the drawn pins change.
      const drawn = JSON.stringify([this.impersonating, items.map(({key, label, url, icon}) => [
        key, label, url, icon?.outerHTML ?? null,
      ])]);
      if (drawn !== this.drawnPins || this.pinnedItems.childElementCount !== items.length) {
        this.drawnPins = drawn;
        this.drawnOverflow = null;
        this.rebuildPinnedItems(items);
      }
      for (const pin of this.root.querySelectorAll('[data-nav-pin]')) {
        const url = this.pinFromControl(pin)?.url;
        const pinned = this.pinnedEntries.some((item) => url && this.pinnedUrl(item) === url);
        pin.disabled = this.impersonating;
        pin.setAttribute('aria-disabled', String(this.impersonating));
        pin.dataset.pinned = String(pinned);
        const row = pin.closest('.app-nav-item-row, .app-nav-parent');
        if (row) {
          if (pinned) row.dataset.navPinned = 'true';
          else delete row.dataset.navPinned;
        }
        pin.setAttribute('aria-pressed', String(pinned));
        pin.title = `${pinned ? 'Unpin' : 'Pin'} ${pin.getAttribute('aria-label')?.replace(/^(Pin|Unpin) /, '')}`;
        pin.setAttribute('aria-label', pin.title);
      }
      this.pinned.hidden = items.length === 0;
      if (items.length === 0) this.setPinnedMenu(false);
      this.fitPinnedItems();
    },

    schedulePinnedFit() {
      if (this.pinnedFitFrame !== null) return;
      this.pinnedFitFrame = requestAnimationFrame(() => {
        this.pinnedFitFrame = null;
        this.fitPinnedItems();
      });
    },

    // Fits complete pinned items in the desktop top bar and moves any that do
    // not fit cleanly into the overflow dropdown so no item ever squeezes or
    // clips down to a single character.
    fitPinnedItems() {
      if (!this.pinned || !this.pinnedItems || !this.pinnedOverflow || !this.pinnedOverflowPanel) return;
      const rows = [...this.pinnedItems.querySelectorAll('.app-pinned-row')];
      if (!this.desktop() || rows.length === 0) {
        for (const row of rows) {
          if ('pinnedOverflow' in row.dataset) delete row.dataset.pinnedOverflow;
        }
        if (!this.pinnedOverflow.hidden) this.pinnedOverflow.hidden = true;
        if (this.controls?.openPanelId === this.pinnedOverflowPanel.id) this.controls.close(this.pinnedOverflowPanel);
        if (this.drawnOverflow !== '') {
          this.drawnOverflow = '';
          this.pinnedOverflowPanel.replaceChildren();
        }
        return;
      }
      for (const row of rows) {
        if ('pinnedOverflow' in row.dataset) delete row.dataset.pinnedOverflow;
      }
      const available = this.pinned.clientWidth;
      if (available <= 0) return;
      const gap = 4;
      const widths = rows.map((row) => Math.ceil(row.getBoundingClientRect().width));
      const total = widths.reduce((sum, width, index) => sum + width + (index > 0 ? gap : 0), 0);
      let firstOverflow = rows.length;
      if (total > available + 1) {
        // Reserve room for the "+N" overflow trigger button and its gap.
        const budget = Math.max(0, available - 44);
        let used = 0;
        firstOverflow = 0;
        for (let i = 0; i < widths.length; i += 1) {
          const next = used + (i > 0 ? gap : 0) + widths[i];
          if (next <= budget) {
            used = next;
            firstOverflow = i + 1;
          } else {
            break;
          }
        }
      }
      for (let i = 0; i < rows.length; i += 1) {
        if (i >= firstOverflow) rows[i].dataset.pinnedOverflow = 'true';
        else if ('pinnedOverflow' in rows[i].dataset) delete rows[i].dataset.pinnedOverflow;
      }
      const overflowEntries = this.resolvedPins.slice(firstOverflow);
      if (overflowEntries.length === 0) {
        if (!this.pinnedOverflow.hidden) this.pinnedOverflow.hidden = true;
        if (this.controls?.openPanelId === this.pinnedOverflowPanel.id) this.controls.close(this.pinnedOverflowPanel);
        if (this.drawnOverflow !== '') {
          this.drawnOverflow = '';
          this.pinnedOverflowPanel.replaceChildren();
        }
        return;
      }
      const badge = `+${overflowEntries.length}`;
      const label = `${overflowEntries.length} more pinned ${overflowEntries.length === 1 ? 'page' : 'pages'}`;
      if (this.pinnedOverflow.hidden) this.pinnedOverflow.hidden = false;
      if (this.pinnedOverflow.textContent !== badge) this.pinnedOverflow.textContent = badge;
      if (this.pinnedOverflow.getAttribute('aria-label') !== label) {
        this.pinnedOverflow.setAttribute('aria-label', label);
        this.pinnedOverflow.title = label;
      }
      const overflowKey = `${this.drawnPins}::${firstOverflow}`;
      if (overflowKey !== this.drawnOverflow) {
        this.drawnOverflow = overflowKey;
        this.pinnedOverflowPanel.replaceChildren();
        for (let i = firstOverflow; i < this.resolvedPins.length; i += 1) {
          this.pinnedOverflowPanel.append(this.buildPinnedRow(this.resolvedPins[i], i, this.resolvedPins, true));
        }
      }
    },

    buildPinnedRow({key, icon, label: pinLabel, url}, index, items, inOverflow = false) {
      const row = document.createElement('div');
      row.className = inOverflow
        ? 'app-pinned-row group flex min-w-0 items-center rounded-sm'
        : 'app-pinned-row group flex min-w-0 items-center rounded-sm lg:max-w-36 lg:shrink-0';
      row.dataset.pinnedItem = key;
      row.draggable = !inOverflow && !this.impersonating;

      const link = document.createElement('a');
      link.href = url;
      link.title = pinLabel;
      link.className = 'app-pinned-link flex min-h-6 min-w-0 flex-1 items-center rounded-sm px-1 py-1.5 text-sm font-normal text-link transition hover:bg-surface-muted hover:text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-strong';
      if (icon) link.append(inOverflow ? icon.cloneNode(true) : icon);
      const label = document.createElement('span');
      // One spacing step tighter than ml-1.5: the bar's icons
      // read as part of the label at this size.
      label.className = ['app-nav-label app-pinned-label min-w-0 truncate', icon && 'ml-1'].filter(Boolean).join(' ');
      label.textContent = pinLabel;
      label.title = pinLabel;
      link.append(label);

      const unpin = document.createElement('button');
      unpin.type = 'button';
      unpin.dataset.navUnpin = key;
      unpin.disabled = this.impersonating;
      unpin.title = `Unpin ${pinLabel}`;
      unpin.setAttribute('aria-label', `Unpin ${pinLabel}`);
      unpin.className = 'app-pinned-unpin grid size-4 shrink-0 place-items-center rounded-sm text-muted transition hover:bg-surface-muted hover:text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-strong';
      const pinIcon = this.sidebar?.querySelector('[data-nav-pin] svg')?.cloneNode(true);
      if (pinIcon) unpin.append(pinIcon);

      const tile = document.createElement('a');
      tile.href = url;
      if (!inOverflow) tile.id = `pinned-tile-${key.replace(/[^a-z0-9]+/gi, '-')}`;
      tile.dataset.navTile = url;
      tile.title = `Open ${pinLabel} in a tile`;
      tile.setAttribute('aria-label', `Open ${pinLabel} in a tile`);
      tile.className = unpin.className.replace('app-pinned-unpin', 'app-pinned-tile');
      const tileIcon = document.getElementById('app-pinned-tile-icon')?.content.firstElementChild;
      if (tileIcon) tile.append(tileIcon.cloneNode(true));

      // Move earlier and later: the way to reorder without dragging. The
      // first pin has no earlier, the last no later; in the dropdown a gap
      // stands in for it, so the rows' buttons line up.
      const moves = [[-1, 'earlier'], [1, 'later']].map(([step, word]) => {
        if (!items[index + step]) {
          const gap = document.createElement('span');
          gap.className = inOverflow ? 'size-4 shrink-0' : 'size-4 shrink-0 lg:hidden';
          return gap;
        }
        const move = document.createElement('button');
        move.type = 'button';
        move.dataset.navMove = key;
        move.dataset.navMoveBy = String(step);
        move.disabled = this.impersonating;
        move.title = `Move ${pinLabel} ${word}`;
        move.setAttribute('aria-label', `Move ${pinLabel} ${word}`);
        move.className = unpin.className.replace('app-pinned-unpin', `app-pinned-move app-pinned-${word}`);
        const moveIcon = document.getElementById(`app-pinned-${word}-icon`)?.content.firstElementChild;
        if (moveIcon) move.append(moveIcon.cloneNode(true));
        return move;
      });

      const actions = document.createElement('div');
      actions.className = inOverflow
        ? 'app-pinned-actions flex items-center gap-0.5'
        : 'app-pinned-actions flex items-center lg:fixed lg:z-50 lg:hidden lg:gap-0.5 lg:rounded-md lg:border lg:border-line lg:bg-surface lg:p-0.5 lg:shadow-md lg:group-focus-within:flex lg:group-hover:flex';
      actions.append(tile, ...moves, unpin);
      row.append(link, actions);
      return row;
    },

    rebuildPinnedItems(items) {
      this.pinnedItems.replaceChildren();
      for (const [index, entry] of items.entries()) {
        this.pinnedItems.append(this.buildPinnedRow(entry, index, items, false));
      }
    },

    focusable() {
      return Array.from(this.sidebar?.querySelectorAll(FOCUSABLE) ?? []).filter(
        (node) => !node.hasAttribute('disabled') && node.offsetParent !== null);
    },

    // A pointer opens the drawer onto the sidebar itself, which has no ring,
    // so the wordmark does not look selected. A keyboard open moves focus to
    // the wordmark, and that control keeps its focus mark.
    focusSidebar(fromPointer = false) {
      if (fromPointer) {
        this.sidebar?.focus({preventScroll: true});
        return;
      }
      const nodes = this.focusable();
      (nodes[0] || this.sidebar)?.focus?.();
    },

    applyNavPinMode() {
      const hasPinnable = Boolean(this.sidebar?.querySelector('[data-nav-pin]'));
      const available = !this.impersonating && hasPinnable;
      if (!available && this.navPinMode) this.navPinMode = false;
      const active = this.navPinMode ? 'true' : 'false';
      if (this.sidebar && this.sidebar.dataset.navPinMode !== active) {
        this.sidebar.dataset.navPinMode = active;
      }
      const toggle = this.sidebar?.querySelector('#app-sidebar-pin-toggle');
      if (toggle) {
        if (toggle.hidden !== !available) toggle.hidden = !available;
        if (toggle.getAttribute('aria-pressed') !== active) toggle.setAttribute('aria-pressed', active);
      }
    },

    apply() {
      const desktop = this.desktop();
      const open = desktop ? !this.hidden : this.drawerOpen;
      this.root.dataset.sidebarMode = desktop ? 'desktop' : 'mobile';
      this.root.dataset.sidebarHidden = desktop && this.hidden ? 'true' : 'false';
      this.root.dataset.sidebarOpen = open ? 'true' : 'false';
      if (this.toggle) {
        const label = open ? 'Hide menu' : 'Show menu';
        this.toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
        this.toggle.setAttribute('aria-label', label);
        this.toggle.setAttribute('title', label);
      }
      const drawerOpen = !desktop && this.drawerOpen;
      const hideDrawer = !desktop && !this.drawerOpen;
      if (this.sidebar) {
        this.sidebar.toggleAttribute('inert', hideDrawer);
        this.sidebar.setAttribute('aria-hidden', hideDrawer ? 'true' : 'false');
        this.sidebar.style.width = desktop ? `${this.width}px` : '';
      }
      this.drag?.setAttribute('aria-valuenow', String(this.width));
      // The open drawer overlays and disables only the page body: the top bar,
      // search included, stays usable, so the drawer is not modal and Tab
      // moves between the top bar and the menu.
      for (const region of [this.content, this.statusbar]) {
        if (!region) continue;
        region.toggleAttribute('inert', drawerOpen);
        region.setAttribute('aria-hidden', drawerOpen ? 'true' : 'false');
      }
      if (this.backdrop) {
        this.backdrop.setAttribute('aria-hidden', drawerOpen ? 'false' : 'true');
        this.backdrop.style.pointerEvents = drawerOpen ? 'auto' : 'none';
      }
      this.applyNavBranches();
      this.applyNavPinMode();
      this.renderPinnedItems();
    },
  };

  // A page inside a workspace tile has no chrome; it follows the same theme
  // and delegates feedback modal triggers to the same-origin outer shell.
  const FramedDisplay = {
    mounted() {
      projectTheme(this.el.dataset.themeChoice);
      this.pagePins = new PagePins(this.el, null);
      captureDeviceZone(this.el);
      this.onClick = (event) => {
        if (!event.target.closest?.('[data-feedback-open]')) return;
        event.preventDefault();
        if (window.parent === window) return;
        try {
          if (window.parent.location.origin !== window.location.origin) return;
          window.parent.dispatchEvent(new CustomEvent('bilibi:feedback-open', {
            detail: {area: window.location.pathname},
          }));
        } catch {}
      };
      document.addEventListener('click', this.onClick);
    },
    updated() { projectTheme(this.el.dataset.themeChoice); this.pagePins?.apply(); captureDeviceZone(this.el); },
    destroyed() { document.removeEventListener('click', this.onClick); this.pagePins?.destroy(); },
  };

  window.BilibiUI.registerHook('AppShell', AppShell);
  window.BilibiUI.registerHook('FramedDisplay', FramedDisplay);
})();
