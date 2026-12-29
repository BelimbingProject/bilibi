// Browser half of the live-page transport (apps/web/src/live.rs). The browser
// sends intent and installs escaped server-rendered HTML; page data, sorting,
// editing, permissions and notification counts remain on the server.
//
// This file provides four behaviours:
//
//   * An intent queue with request IDs. Every intent is sent in order and
//     acknowledged by the echoed `request_id`; the server processes a socket
//     sequentially, so rapid input is never dropped while a round trip is in
//     flight (a page change is the exception, below). Intents raised while the
//     socket is down wait for the remount.
//   * A keyed DOM patch. A `page` or `fragment` reply is reconciled into the
//     existing tree: elements with an `id` keep their identity, unkeyed siblings
//     match by position, attributes and text are written only where they
//     differ. Focus, selection, scroll positions, unfinished drafts, open
//     disclosures and <iframe> documents therefore survive a patch that does not
//     change them. `data-live-ignore` marks a subtree the browser owns (only its
//     data-* attributes are patched).
//   * Busy state. The control that raised an intent carries aria-busy until its
//     reply arrives (the aria-busy mirror); a `data-working` label is
//     restored by ui.js at the same moment. Page-level round trips after the
//     initial page load (navigate, params, Back) show the topbar loading bar
//     after 300ms; the initial mount leaves it hidden because the HTTP page is
//     already on screen.
//   * Reconnect with backoff. A dropped socket reconnects, remounts the current
//     URL into the existing DOM and then sends the intents raised meanwhile.
//     A drop the first reconnects repair (two seconds) is not announced, and
//     the remount after a drop of any length shows no loading bar, so a proxy
//     closing an idle socket goes unnoticed.
//     Intents that were in flight when the socket dropped cannot be confirmed;
//     when one of them was an event, the shared flash says that click was not
//     confirmed, and the same words are repeated inside a dialog the server
//     still has open. The toast rail sits outside the dialog's top layer, so
//     on a phone the dialog covers it and the click looks ignored. A
//     reconnect no longer reloads the page for fresh assets (the old
//     development reload is gone): a resumed socket patches the DOM in place,
//     so scroll, focus and drafts stay, and a dialog the server still renders
//     stays open (BilibiLive.hold names the work a hook carries across the
//     drop, such as a resumable upload).
//     The server can still send the page back through its address when the
//     session ended or its company changed.
//
// Back within a page marked `data-history="params"` is a params update in
// place; inside a workspace tile no address change adds a history entry.
//
// Pages open in place (ADR 49, "Pages opened in place" below): a plain link
// to another workspace page, Back and Forward ask for the page over the open
// socket, and the reply replaces the page's content inside the shell that is
// already there. Whatever the server cannot show that way loads in full.
//
// Hooks: ui.js mounts and destroys `data-hook` controllers from DOM mutations;
// this patcher reports the hooks whose attributes or subtree it touched through
// BilibiUI.patched so each receives exactly one `updated` per patch.
(() => {
  'use strict';
  const eventLimit = __BILIBI_EVENT_LIMIT__;
  const eventTooLarge = __BILIBI_EVENT_TOO_LARGE__;
  const encoder = new TextEncoder();
  const feedback = document.createElement('div');
  feedback.id = 'feedback';
  feedback.className = 'sr-only';
  feedback.setAttribute('role', 'status');
  document.body.append(feedback);

  // ---- Transport, queue and acknowledgement --------------------------------
  let socket = null;
  let sequence = 0;
  let answered = 0;
  let highestAnswered = 0;
  const queued = []; // intents not yet sent: {intent, source, form, loading}
  // Guard a submitted form, including Enter and any alternate submit button,
  // and a button that writes. View controls are never held.
  // Keep this separate from the busy mirror: patches can replace attributes.
  const pendingPress = new WeakMap();
  const redirects = new Set();
  // The delivery sequence protects newer drafts. Only the wire ID can be
  // reused when a person retries an unchanged, unanswered action.
  const unansweredActions = new WeakMap();
  function held(control) {
    return pendingPress.has(control)
      || ((control.type === 'submit' || control.type === 'image') && pendingPress.has(control.form));
  }
  document.addEventListener('click', (event) => {
    const control = event.target.closest?.('button, input[type=submit], input[type=image]');
    if (control && held(control)) {
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  }, true);
  document.addEventListener('submit', (event) => {
    if (!pendingPress.has(event.target)) return;
    event.preventDefault();
    event.stopImmediatePropagation();
  }, true);
  window.addEventListener('pageshow', () => {
    for (const entry of redirects) settle(entry);
  });
  const inflight = new Map(); // request_id -> entry awaiting the server's echo
  // Change forms normally follow server values outside the focused field.
  // A transport refusal/disconnect must keep their entire draft until retry.
  const preservedForms = new WeakMap(); // form -> latest refused request ID
  const newerDrafts = new WeakMap();
  const editedDrafts = new WeakSet();
  let reconnecting = false;
  let stopped = false; // the page is finished (cleared, or left by a Back): no reconnect
  let tenantReconnectTimer = null;
  let unconfirmed = false; // an in-flight event was lost to a dropped socket
  // Kept until the next click the person asks for, so a later patch of an
  // open dialog puts the note back. The toast alone is outside the top layer.
  let showUnconfirmedNote = false;
  const holders = new Set(); // hooks holding work only this page carries across a drop (BilibiLive.hold)
  let retryDelay = 500;
  let retryTimer = null;
  // A drop that the first reconnect or two repair is not announced: the banner
  // and the status text would flash at someone who did nothing and make a
  // resumed page look reloaded. Only a longer outage says so.
  const dropGrace = 2000;
  let dropTimer = null;
  let dropShown = false;
  let dropSince = 0;
  let dropLongTimer = null;
  // A planned stop: the server announced it is updating before closing the
  // socket, so the page says so at once instead of calling it a fault, and on
  // return reports the version it came back on.
  let plannedStop = false;
  let returnFromUpdate = null; // the version shown when the planned stop began
  let lastHTML = null;
  let panelPath = null; // Query-owning panels restore only within this record.
  // A page shown in a workspace tile shares the tab's history with the
  // workspace around it (see "Framed pages" below).
  const framed = window.parent !== window;

  const params = () => Object.fromEntries(new URLSearchParams(location.search));
  const address = () => location.pathname + location.search;
  let shown = address(); // The path and query the page on screen was mounted for.
  // ---- Pages opened in place: state ----------------------------------------
  // The newest page change still unanswered: {id, href, pathname, hash, back, timer}.
  // Until it is answered the page on screen is the one being left, so nothing
  // it raises is sent: the server would hand it to the page that takes its place.
  let turning = null;
  let flushing = null; // a page change waiting for a debounced edit to finish
  let leaving = false; // its content is being taken out, its answer in hand
  let stepped = 0; // the request number of a Back or Forward step, until a page is drawn for its address
  const superseded = new Set(); // page changes sent, overtaken and not yet replaced by a drawn page
  const LEFT_PAGE = 'Not sent while another page was opening. Try again.';
  const unsentKey = 'bilibi:unsent';
  let unsent = false; // something pressed was not sent: the next page says so too
  const PAGE_WAIT = 3000; // how long a page change waits for its page
  // The stylesheet and scripts this document loaded (`Assets::document_version`).
  // Once the server names others, an update replaced them: the next page then
  // loads in full, so no tab keeps running old scripts.
  const ownAssets = document.querySelector('meta[name="bilibi-assets"]')?.content || '';
  let outdated = false;
  // Paths the server answered with a full load, so the next click goes straight there.
  const inFull = new Set();
  // Where each page was scrolled to when it was left, for Back and Forward.
  const scrolls = new Map();
  let loadingUntil = 0; // when a full load the browser is making would long be done
  let settling = null; // {top, until}: a Back still waiting for panels to restore its scroll
  // Says the new page's name to a screen reader, as a loaded document would.
  const announcer = document.createElement('div');
  announcer.id = 'page-announcer';
  announcer.className = 'sr-only';
  announcer.setAttribute('aria-live', 'polite');
  if (document.querySelector('#app-shell[data-hook="AppShell"]')) document.body.append(announcer);
  // Names this page instance across a dropped socket. The server keeps what it
  // last mounted under this name for a short while, so a reconnect resumes the
  // page (an open dialog and its typed values) instead of mounting it anew.
  // It lives only in this page's memory, so a reload starts fresh.
  const resumeId = crypto.randomUUID
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
  // Each reconnect is a newer mount of the same instance, so a socket that has
  // not noticed its drop yet hands its state over instead of saving it late.
  let resumeSeq = 0;
  const addressIntent = () => ({type: 'mount', path: location.pathname, params: params()});
  const gateSelector = '[data-hook="StepUpGate"]';
  const draftSelector = 'form[data-preserve-newer-draft]';
  let stepUpDraft = null;
  const promptIntent = (prompt, returnTo) => ({
    type: 'mount',
    path: prompt.pathname,
    params: Object.fromEntries(prompt.searchParams),
    step_up_return: returnTo,
  });
  const mountIntent = (initial = false, full = false) => {
    const gate = document.querySelector(gateSelector);
    if (!gate?.dataset.stepUpPrompt || shown !== address()) {
      const intent = addressIntent();
      if (initial) {
        resumeSeq = 1;
        // A return from a planned stop asks for the shell again, so the
        // version it shows is the new one even when the page body is unchanged.
        const digest = full ? null : document.getElementById('app')?.dataset.bodyDigest;
        if (digest) intent.body_digest = digest;
      } else {
        resumeSeq += 1;
      }
      intent.resume = {id: resumeId, seq: resumeSeq};
      return intent;
    }
    return promptIntent(new URL(gate.dataset.stepUpPrompt, location.href), gate.dataset.stepUpReturn);
  };

  function connect() {
    if (stopped || !document.querySelector('[data-live]')) return;
    clearTimeout(retryTimer);
    retryTimer = null;
    // The page names its socket: the staff shell's `/live`, or the portal
    // layout's `/portal/live`, where the customer's cookie is sent.
    const url = new URL(document.querySelector('[data-live]').dataset.liveSocket || '/live', location.href);
    if (document.querySelector('[data-framed=true]')) url.searchParams.set('framed', 'true');
    // The tenant and company this page was rendered under (the shell's
    // `data-tenant-id` and `data-company-id`): the socket binds to them so a
    // reconnect after another tab switched tenant resolves the active page
    // against the new tenant (or /dashboard), and a company switch reloads
    // instead of re-rendering under a stale top bar.
    url.searchParams.set('tenant', document.getElementById('app-shell')?.dataset.tenantId ?? '');
    url.searchParams.set('company', document.getElementById('app-shell')?.dataset.companyId ?? '');
    if (window.DecompressionStream) url.searchParams.set('deflate', '1');
    url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
    socket = new WebSocket(url);
    socket.binaryType = 'arraybuffer';
    socket.onopen = opened;
    listen(socket);
  }

  // Large replies arrive deflated (apps/web/src/live_frame.rs) and unpack in
  // the background. Whatever follows one, the close included, waits for it, so
  // the page still hears everything in the order the server said it.
  function listen(from) {
    let last = null; // the newest step still waiting, if any
    const inOrder = (ready, act) => {
      const step = Promise.all([ready, last]).then(([value]) => act(value)).catch(reportError)
        .then(() => { if (last === step) last = null; });
      last = step;
    };
    // dropSocket and sign-out detach onmessage: nothing heard before then is acted on after.
    const heard = (text) => { if (from.onmessage) receive(JSON.parse(text)); };
    from.onmessage = ({data}) => {
      if (typeof data !== 'string') inOrder(inflate(data), heard);
      else if (last) inOrder(data, heard);
      else heard(data);
    };
    from.onclose = (event) => {
      if (last) inOrder(null, () => { if (from.onclose) closed(event); });
      else closed(event);
    };
  }

  function inflate(bytes) {
    return new Response(new Blob([bytes]).stream().pipeThrough(new DecompressionStream('deflate-raw'))).text();
  }

  function opened() {
    retryDelay = 500;
    clearTimeout(dropTimer);
    dropTimer = null;
    clearTimeout(dropLongTimer);
    dropLongTimer = null;
    dropShown = false;
    setConnectionMessage('Reconnecting…');
    // Captured before the connected event hides the planned-stop banner.
    const returning = plannedStop;
    plannedStop = false;
    window.dispatchEvent(new CustomEvent('bilibi:connected'));
    const resumed = reconnecting;
    reconnecting = false;
    // The mount at the current URL goes first; intents raised before the socket
    // was open (or while it was down) follow it in the order they were raised.
    const held = queued.splice(0);
    enqueue(mountIntent(!resumed, returning), {loading: false, navigation: !resumed});
    if (document.hidden) reportVisibility();
    // Hooks that carry work across the drop (resumable uploads) send it now,
    // right behind the remount, which the server answers first.
    if (resumed) window.dispatchEvent(new CustomEvent('bilibi:remounted'));
    for (const entry of held) { queued.push(entry); }
    if (resumed || unconfirmed) {
      const lost = unconfirmed ? UNCONFIRMED_CLICK : '';
      // Through the shared flash where the page has one: as plain text in
      // #feedback, after the shell, the line pushed the whole page up.
      feedback.textContent = lost && !showFlash('info', lost) ? lost : '';
      showUnconfirmedNote = unconfirmed;
      unconfirmed = false;
    }
    flush();
  }

  function releaseInflight() {
    // Drafts survive the drop: a form's values stay on screen and are kept
    // until a retry or a later full snapshot releases them.
    const pending = new Set([...inflight.values(), ...queued].map((entry) => entry.ownerForm));
    const drafts = [...document.forms].filter((form) => [...form.elements].some(dirty)
      || (form.matches(draftSelector)
        && (editedDrafts.has(form) || pending.has(form))));
    for (const form of drafts) {
      const sent = [...inflight.values()].filter((entry) => entry.ownerForm === form).map((entry) => entry.id);
      preserve(form, Math.max(0, ...sent));
    }
    for (let index = queued.length - 1; index >= 0; index--) {
      const entry = queued[index];
      if (!entry.sensitive) continue;
      queued.splice(index, 1);
      settle(entry);
      unconfirmed = true;
    }
    const hasDraft = stepUpDraft || drafts.length || [...inflight.values()].some((entry) => entry.form)
      || [...holders].some((holds) => holds());
    for (const entry of inflight.values()) {
      if (entry.guard) {
        unansweredActions.set(entry.guard, {id: entry.requestId, intent: entry.sensitive ? null : entry.intent});
      }
      settle(entry);
      // Hooks with their own retry status can acknowledge the drop here.
      const handled = entry.onReply?.({type: 'error', message: 'The connection dropped before this change was confirmed. The draft is kept; check the stored value before retrying.'});
      if (entry.intent.type === 'event' && handled !== true) unconfirmed = true;
    }
    // A page change the socket dropped under is not lost: it loads in full.
    const lost = turning;
    overtake();
    superseded.clear();
    inflight.clear();
    advanceAnswered();
    loading();
    if (lost) loadInFull(lost);
    return hasDraft;
  }

  function closed(event) {
    socket = null;
    if (stopped || !document.getElementById('app')) return;
    // The server announced a planned stop before closing (code 1012): this is
    // an update or restart, not a fault.
    const planned = event?.code === 1012;
    if (planned && !reconnecting) {
      plannedStop = true;
      returnFromUpdate = versionShown();
    }
    const hasDraft = releaseInflight();
    if (stopped) return;
    // Hooks that carry work across the drop (upload.js) hear of it at once,
    // and once: a failed reconnect closes again without being a new drop.
    if (!reconnecting) window.dispatchEvent(new CustomEvent('bilibi:dropped'));
    reconnecting = true;
    // The shared connection banner reveals itself from `bilibi:disconnected`,
    // once the drop has outlasted the grace; a planned stop says so at once
    // in the neutral banner instead.
    // A failed attempt closes again; the clock of the drop is not restarted.
    if (planned) {
      dropShown = true;
      announceUpdating(hasDraft);
    } else if (!dropTimer && !dropShown) {
      dropTimer = setTimeout(() => {
        dropTimer = null;
        dropShown = true;
        dropSince = Date.now();
        window.dispatchEvent(new CustomEvent('bilibi:disconnected'));
        feedback.textContent = `Live connection lost. Reconnecting…${hasDraft ? ' Your draft is kept.' : ''}`;
        scheduleLongDrop();
      }, dropGrace);
    }
    retry();
  }

  // The version the shell shows in its footer, if this page has one.
  function versionShown() {
    return document.getElementById('app-version')?.textContent.trim() || '';
  }

  // A planned stop: reveal the neutral banner, saying a draft is kept only
  // when this page really has one.
  function announceUpdating(hasDraft) {
    const message = `This page reconnects automatically when the system is back online.${hasDraft ? ' Your draft is kept.' : ''}`;
    document.querySelectorAll('[data-updating] [data-flash-message]').forEach((el) => { el.textContent = message; });
    window.dispatchEvent(new CustomEvent('bilibi:updating'));
  }

  // After a planned stop, say the page is back and, when the version changed,
  // which one it now runs. Framed workspace tiles skip this because the outer
  // shell announces the return once in the shared toast rail.
  function reportReturn() {
    if (returnFromUpdate === null) return;
    const before = returnFromUpdate;
    returnFromUpdate = null;
    if (framed && window.BilibiUI?.isToastDelegated?.()) return;
    const after = versionShown();
    showFlash('info', before && after && after !== before ? `Bilibi is back. Updated to ${after}.` : 'Bilibi is back.');
  }

  // The browser is the only one that knows how long an outage has lasted:
  // after a minute, say it, and what the person can do.
  function scheduleLongDrop() {
    clearTimeout(dropLongTimer);
    dropLongTimer = setTimeout(function describe() {
      if (!reconnecting || !dropShown) return;
      const minutes = Math.max(1, Math.floor((Date.now() - dropSince) / 60000));
      setConnectionMessage(`Still reconnecting after ${minutes} minute${minutes === 1 ? '' : 's'}. Check your network connection, then reload the page if it does not come back.`);
      dropLongTimer = setTimeout(describe, 60000);
    }, 60000);
  }

  function setConnectionMessage(message) {
    document.querySelectorAll('[data-connection] [data-flash-message]').forEach((el) => { el.textContent = message; });
  }

  function retry() {
    clearTimeout(retryTimer);
    retryTimer = setTimeout(() => {
      retryDelay = Math.min(retryDelay * 2, 5000);
      connect();
    }, retryDelay);
  }

  // Leaves for `href` by an ordinary load. A download leaves the page where
  // it is, so nothing is torn down here.
  function depart(href) {
    loadingUntil = performance.now() + 10000;
    keepPage();
    location.assign(href);
  }

  // Ends the wait for the page change in hand: what still answers it is not drawn.
  function overtake() {
    if (!turning) return;
    clearTimeout(turning.timer);
    const held = queued.findIndex((entry) => entry.turn);
    if (held < 0) superseded.add(turning.id);
    else queued.splice(held, 1);
    turning = null;
  }
  // The page on screen may stay (a download, a mail link). If a page change was
  // sent from it, the server holds that other page: the socket starts over,
  // which mounts this one before anything more is sent from here. A page left
  // by a Back that is not yet drawn is finished instead: its socket stays shut.
  function keepPage() {
    overtake();
    if (stepped) {
      loadingUntil = performance.now() + 10000;
      stopped = true;
      dropSocket();
    } else if (superseded.size) startOver();
  }
  // Any other navigation the browser starts takes over from a pending one.
  window.addEventListener('beforeunload', keepPage);
  window.addEventListener('pageshow', (event) => {
    if (event.persisted && stepped && stopped) location.reload();
  });
  // A full load would take the note about an unsent press with it.
  window.addEventListener('pagehide', () => {
    if (!unsent || performance.now() >= loadingUntil) return;
    try { sessionStorage.setItem(unsentKey, '1'); } catch { /* storage blocked */ }
  });
  function sayUnsent() {
    try {
      if (!sessionStorage.getItem(unsentKey)) return;
      sessionStorage.removeItem(unsentKey);
    } catch { return; /* storage blocked */ }
    showError(LEFT_PAGE);
  }

  // A tab out of view tells the server, which stops this page's 15-second
  // refresh until the tab is shown again; the answer to that is a fresh page.
  function reportVisibility() {
    if (document.querySelector('[data-live]')) enqueue({type: 'visibility', hidden: document.hidden});
  }
  document.addEventListener('visibilitychange', reportVisibility);

  // A tab that comes back or a network that returns need not wait out the backoff.
  for (const name of ['online', 'focus']) {
    window.addEventListener(name, () => { if (reconnecting && !socket && retryTimer) connect(); });
  }

  // Another tab finished loading under a new tenant, so the replacement
  // session cookie is now committed in this browser profile.
  function dropSocket() {
    clearTimeout(retryTimer);
    retryTimer = null;
    if (socket) {
      socket.onmessage = null;
      socket.onclose = null;
      socket.close();
      socket = null;
    }
    releaseInflight();
  }
  function reconnectTenant() {
    clearTimeout(tenantReconnectTimer);
    tenantReconnectTimer = null;
    if (stopped || !document.querySelector('[data-live]')) return;
    dropSocket();
    connect();
  }
  window.addEventListener('bilibi:tenant-switched', reconnectTenant);

  function enqueue(intent, meta = {}) {
    if ((turning || leaving || stepped) && !meta.turn && ['event', 'params', 'upload', 'upload_cancel', 'step_up_setup'].includes(intent.type)) {
      if (meta.source) settle({source: meta.source});
      if (meta.pressed && !leaving) {
        if (stopped && performance.now() >= loadingUntil) location.reload();
        else {
          unsent = true;
          showError(LEFT_PAGE);
        }
      }
      if (typeof meta.onReply === 'function') {
        meta.onReply({type: 'error', target: intent.target || 'page', message: LEFT_PAGE, clear: false});
      }
      return;
    }
    const form = meta.form || null;
    const entry = {intent, source: meta.source || null, form, turn: meta.turn || null,
      submitDialog: form ? form.closest('dialog') : null,
      loading: !!meta.loading, navigation: !!meta.navigation, onReply: meta.onReply,
      prepareOriginal: meta.prepareOriginal, asked: !!meta.asked,
      history: meta.history === 'replace' ? 'replace' : null};
    entry.ownerForm = entry.form || (entry.source?.tagName === 'FORM' ? entry.source : entry.source?.closest('form'));
    // A new click replaces the note about the one the drop ate.
    if (entry.asked) showUnconfirmedNote = false;
    if (meta.guard && pendingPress.has(meta.guard)) return;
    if (meta.sensitive && socket?.readyState !== WebSocket.OPEN) {
      showError('Wait for the connection, then try again.');
      return;
    }
    entry.id = ++sequence;
    entry.requestId = entry.id;
    const last = meta.guard && unansweredActions.get(meta.guard);
    if (!meta.sensitive && last?.intent && JSON.stringify(intent) === JSON.stringify(last.intent)) {
      entry.requestId = last.id;
    }
    if (!entry.prepareOriginal && !encode(entry)) return;
    if (meta.sensitive) {
      entry.sensitive = true;
      entry.intent = {type: intent.type, target: intent.target};
    }
    if (meta.guard) {
      // Keep a retry associated with the original action until it is answered.
      if (entry.requestId === entry.id) unansweredActions.delete(meta.guard);
      entry.guard = meta.guard;
      pendingPress.set(entry.guard, entry);
    }
    if (entry.source) busy(entry.source);
    queued.push(entry);
    flush();
    return true;
  }

  function encode(entry) {
    const {intent} = entry;
    entry.wire = JSON.stringify({...intent, request_id: entry.requestId, retry: entry.requestId !== entry.id || undefined});
    // Count the actual UTF-8 wire bytes, including escaping and metadata, for
    // every intent (forms, filters, panels and hooks), even while disconnected.
    if (encoder.encode(entry.wire).byteLength > eventLimit) {
      if (entry.ownerForm) preserve(entry.ownerForm, entry.id);
      settle(entry);
      showError(eventTooLarge);
      entry.onReply?.({type: 'error', target: intent.target || 'page',
        message: eventTooLarge, clear: false, request_id: entry.id});
      return false;
    }
    return true;
  }

  function flush() {
    if (!socket || socket.readyState !== WebSocket.OPEN) return;
    while (queued.length) {
      const entry = queued[0];
      if (entry.prepareOriginal && [...inflight.values()].some((sent) =>
        sent.prepareOriginal && sent.intent.target === entry.intent.target
        && sent.intent.payload.fact === entry.intent.payload.fact)) break;
      queued.shift();
      if (entry.prepareOriginal) {
        entry.intent.payload.original = entry.prepareOriginal();
        if (!encode(entry)) {
          advanceAnswered();
          continue;
        }
      }
      inflight.set(entry.requestId, entry);
      try {
        socket.send(entry.wire);
      } finally {
        if (entry.sensitive) delete entry.wire;
      }
    }
    loading();
  }

  function advanceAnswered() {
    const waiting = [...inflight.values(), ...queued].map((entry) => entry.id);
    answered = Math.max(answered, Math.min(highestAnswered, ...waiting.map((id) => id - 1)));
  }

  // ---- Busy state ----------------------------------------------------------
  // The raising control is marked busy until its reply. The marker records that
  // this file owns the aria-busy: a server-rendered aria-busy stands untouched.
  function busy(el) {
    if (!el.isConnected || el.hasAttribute('aria-busy')) return;
    el.setAttribute('aria-busy', 'true');
    el.setAttribute('data-live-busy', '');
  }

  function settle(entry) {
    redirects.delete(entry);
    if (entry.guard && pendingPress.get(entry.guard) === entry) pendingPress.delete(entry.guard);
    const el = entry.source;
    if (!el) return;
    if (el.hasAttribute('data-live-busy')) {
      el.removeAttribute('data-live-busy');
      el.removeAttribute('aria-busy');
    }
    if (window.BilibiUI) window.BilibiUI.settle(el);
  }

  // The loading bar uses the orientation colour from the theme; a canvas cannot
  // paint a `var(--color-brand-strong)` token, so a probe resolves it per show.
  function brandStrong() {
    const probe = document.createElement('span');
    probe.style.color = 'var(--color-brand-strong)';
    document.documentElement.append(probe);
    const color = getComputedStyle(probe).color;
    probe.remove();
    return color;
  }

  let barShown = false;
  function loading() {
    const active = [...inflight.values()].some((entry) => entry.loading);
    if (active === barShown || !window.topbar) return;
    barShown = active;
    if (active) {
      window.topbar.config({barColors: {0: brandStrong()}, shadowColor: 'rgba(0, 0, 0, .3)'});
      window.topbar.show(300);
    } else {
      window.topbar.hide();
    }
  }

  // ---- Step-up drafts ------------------------------------------------------
  // A check given on another site (company sign-in) reloads the page on the
  // way back, so the text typed before it in a form that opts in waits in this
  // tab, for the same person at the same address, and is used once.
  const reloadDraftSelector = 'form[data-keep-draft-over-reload]';
  const draftKey = 'bilibi:step-up-draft';
  const draftOwner = () => {
    const shell = document.getElementById('app-shell');
    return `${shell?.dataset.tenantId}:${shell?.dataset.userId}`;
  };
  function forgetStepUpDraft() {
    try { sessionStorage.removeItem(draftKey); } catch { /* storage blocked */ }
  }
  function storeStepUpDraft(form, returnTo) {
    const texts = [...form.querySelectorAll('textarea[name]')].map((field) => [field.name, field.value]);
    try {
      sessionStorage.setItem(draftKey, JSON.stringify({owner: draftOwner(), returnTo, form: form.id, texts}));
    } catch { /* storage blocked */ }
  }
  function restoreStepUpDraft() {
    let saved = null;
    try { saved = JSON.parse(sessionStorage.getItem(draftKey)); } catch { /* storage blocked */ }
    if (!saved || !document.getElementById('app-shell')) return;
    if (saved.owner === draftOwner()) {
      if (saved.returnTo !== location.href) return;
      const form = document.getElementById(saved.form);
      if (form?.matches(reloadDraftSelector) && Array.isArray(saved.texts)) {
        for (const text of saved.texts) {
          if (!Array.isArray(text)) continue;
          const field = form.elements.namedItem(text[0]);
          if (field) field.value = text[1];
        }
        if (form.hasAttribute('data-change')) sendChange(form);
      }
    }
    forgetStepUpDraft();
  }

  // ---- Replies -------------------------------------------------------------
  function preserve(form, id) {
    preservedForms.set(form, Math.max(preservedForms.get(form) || 0, id));
  }

  function showError(message, link = null) {
    if (showFlash('error', message, link)) return;
    feedback.setAttribute('role', 'alert');
    feedback.textContent = message;
    if (link) feedback.append(' ', link);
  }

  // Render through the shared flash outlet (which forwards to the outer shell's
  // single toast rail when running inside a framed workspace tile).
  // False where the document has no flash group.
  function showFlash(kind, message, link = null) {
    if (window.BilibiUI?.flash) return Boolean(window.BilibiUI.flash(kind, message, {link}));
    const region = document.getElementById('live-feedback');
    const template = region?.querySelector(`[data-local-flash-template="${kind}"]`);
    const outlet = region?.querySelector('[data-local-flash-outlet]');
    if (!template || !outlet) return false;
    const flash = template.content.cloneNode(true);
    const root = flash.firstElementChild;
    if (root) root.removeAttribute('id');
    const text = flash.querySelector('[data-flash-message]');
    text.textContent = message;
    if (link) text.append(' ', link);
    outlet.append(flash);
    return true;
  }

  // Some pages already render the same outcome in a flash or panel notice.
  // Keep that page-owned message and avoid showing a second one.
  const notices = new Map();
  let noticePath = location.pathname;
  function showNotice(source, notice = null, asked = false) {
    const kind = ['info', 'success', 'warning', 'error'].includes(notice?.kind) ? notice.kind : 'info';
    const message = typeof notice?.message === 'string' ? notice.message : '';
    const key = message ? `${kind}\0${message}` : '';
    if (!asked && notices.get(source) === key) return;
    notices.set(source, key);
    if (!message) return;
    const alreadyVisible = [...document.querySelectorAll('[data-flash-message], [role="alert"], [role="status"]')]
      .some((node) => node !== feedback && node.getClientRects().length && node.textContent.trim() === message);
    const inFlashGroup = [...document.querySelectorAll('#flash-group [data-flash]:not([hidden]) [data-flash-message]')]
      .some((node) => node.textContent.trim() === message);
    if (alreadyVisible || inFlashGroup) return;
    if (!showFlash(kind, message)) {
      feedback.setAttribute('role', kind === 'error' || kind === 'warning' ? 'alert' : 'status');
      feedback.textContent = message;
    }
  }

  function leaveNotices(url) {
    const path = new URL(url || location.href, location.href).pathname;
    if (path === noticePath) return;
    noticePath = path;
    notices.clear();
    document.querySelector('#live-feedback [data-local-flash-outlet]')?.replaceChildren();
  }

  function receive(message) {
    // Every reply to a page change a later one overtook: the page it carries
    // is already being replaced, so neither it nor its panels are drawn.
    if (superseded.has(message.request_id)) {
      if (inflight.delete(message.request_id)) {
        highestAnswered = Math.max(highestAnswered, message.request_id);
        advanceAnswered();
        loading();
      }
      return;
    }
    const entry = message.request_id == null ? null : inflight.get(message.request_id);
    if (entry?.turn && turning?.id === entry.id) {
      clearTimeout(turning.timer);
      turning = null;
    }
    // Back moved the address before its page arrived. Until then nothing about
    // the page being left is drawn, nor may it take the address back. Nor is
    // what the server says unasked about a page that was overtaken.
    const arrives = !!(stepped && entry?.turn && entry.id > stepped);
    const late = !message.redirect && (
      (!!stepped && !arrives && ['page', 'fragment'].includes(message.type))
      || (message.request_id == null && superseded.size > 0 && ['page', 'fragment', 'error'].includes(message.type)));
    if (ownAssets && message.assets && message.assets !== ownAssets) outdated = true;
    // Acknowledge before patching: the busy mirror lifts and the control shows
    // whatever the reply renders for it.
    let draftReleased = false;
    if (entry) {
      inflight.delete(message.request_id);
      if (entry.guard) unansweredActions.delete(entry.guard);
      highestAnswered = Math.max(highestAnswered, entry.id);
      advanceAnswered();
      if (message.type === 'page' && message.redirect && entry.guard) {
        // A download or a cancelled navigation can leave this document open.
        redirects.add(entry);
        setTimeout(() => { if (redirects.has(entry)) settle(entry); }, 10000);
      } else settle(entry);
      if (entry.ownerForm) {
        if (message.type === 'error') preserve(entry.ownerForm, entry.id);
        // Only a later complete form snapshot releases a refused draft. An
        // older validation reply, upload or button action must not release it.
        else if (entry.form || entry.source === entry.ownerForm) {
          if (entry.id > (preservedForms.get(entry.ownerForm) || 0)) {
            draftReleased = preservedForms.delete(entry.ownerForm) && entry.ownerForm.matches(draftSelector);
          }
          const edit = newerDrafts.get(entry.ownerForm);
          if (edit && entry.id > edit) {
            newerDrafts.delete(entry.ownerForm);
            draftReleased = true;
          }
        }
      }
    }
    // A form whose submission the server accepted gives up its draft and shows
    // the stored value; a rejected submission keeps the person's input.
    const submitted = entry && entry.form && message.type !== 'error'
      && !preservedForms.has(entry.form) && !newerDrafts.has(entry.form) ? entry.form : null;
    const options = {
      submitted,
      submittedDialog: submitted ? entry.submitDialog : null,
      navigation: !!(entry && entry.navigation),
      anchor: entry?.navigation && entry.intent.type === 'mount' ? location.hash.slice(1) : '',
    };
    if (message.redirect && entry?.ownerForm
      && (preservedForms.has(entry.ownerForm) || newerDrafts.has(entry.ownerForm))) {
      // A previously sent save may redirect after a newer local refusal.
      // Its answer must not navigate away from that newer, unsent draft.
      const refusal = 'An earlier request was answered while this form changed. Your newer draft is kept. Check the stored value before trying again.';
      settle(entry);
      showError(refusal);
      entry.onReply?.({type: 'error', message: refusal});
      loading();
      return;
    }
    const gate = document.querySelector(gateSelector);
    if (message.type === 'page' && message.redirect && gate && entry) {
      const destination = new URL(message.redirect, location.href);
      const expected = new URL(gate.dataset.stepUpReturn || location.href, location.href);
      const sameQuery = destination.search === expected.search;
      const actionCompleted = !gate.dataset.stepUpPrompt && !destination.search;
      if (destination.origin === expected.origin && destination.pathname === expected.pathname && (sameQuery || actionCompleted)) {
        if (location.pathname !== expected.pathname) {
          depart(expected.href);
          return;
        }
        settle(entry);
        enqueue({type: 'navigate', path: expected.pathname, params: Object.fromEntries(expected.searchParams), step_up_complete: true}, {loading: true});
        loading();
        return;
      }
    }
    if (message.type === 'error' && entry?.turn) {
      loadInFull(entry.turn);
      return;
    }
    if (late) {
      entry?.onReply?.(message);
      loading();
      return;
    }
    if (message.type === 'tenant_switch') {
      forgetStepUpDraft();
      // This tab's session moved to another tenant. Reconnect once the
      // switching tab's replacement cookie is in place; the new socket
      // resolves the active page against the new tenant.
      dropSocket();
      clearTimeout(tenantReconnectTimer);
      tenantReconnectTimer = setTimeout(reconnectTenant, 400);
      return;
    }
    // A page opened in place replaces the page it leaves; any other reply is
    // reconciled into the page it belongs to.
    const fresh = !!(message.type === 'page' && !message.body_only && !message.unchanged && entry
      && (arrives || (message.mounted && (entry.turn || entry.intent.type === 'params'))));
    if (message.type === 'page') {
      if (message.redirect) {
        // The server cannot show this page in place: it loads in full, and so
        // does the next link to it. A Back already stands on that address.
        if (entry?.turn && message.in_full) {
          if (inFull.size > 200) inFull.clear();
          inFull.add(entry.turn.pathname);
        }
        if (entry?.turn && (message.in_full || entry.turn.back)) {
          loadInFull(entry.turn);
          return;
        }
        // The browser is loading another document. A reconnect for the page
        // it leaves (Firefox closes the socket as a load starts) may repeat
        // the redirect, or say to reload that page: let the load finish.
        if (performance.now() < loadingUntil
          && (entry ? ['mount', 'visibility'].includes(entry.intent.type)
            : new URL(message.redirect, location.href).pathname === location.pathname)) {
          loading();
          return;
        }
        // Consent replies can hand the browser back to an OAuth client.
        depart(message.redirect);
        return;
      }
      leaveNotices(message.url);
      // The address moves first, so the new page's hooks read their own.
      if (fresh) {
        if (entry.turn) superseded.clear();
        followAddress(message, entry);
        stepped = 0;
        leavePage(entry.turn?.href || location.href);
      }
      if (entry?.intent.type === 'mount') holdDialogs();
      const saved = document.getElementById('app-shell')?.bilibiSavedPreferences;
      let released = false;
      if (entry && saved) for (const [name, beforeSave] of saved) {
        if (entry.id > beforeSave) {
          saved.delete(name);
          released = true;
        }
      }
      if (message.unchanged) {
        const anchor = options.anchor && document.getElementById(options.anchor);
        if (anchor) anchor.scrollIntoView();
      } else if (message.body_only) {
        const main = document.getElementById('app-content');
        if (main) {
          const next = main.cloneNode(false);
          next.innerHTML = message.html;
          patchElement(main, next, {
            ...options, flash: message.flash, pageUrl: message.url || address(),
            stepUpComplete: entry?.intent.step_up_complete,
          });
          lastHTML = null;
        }
      } else if (fresh || released || draftReleased || message.flash || message.html !== lastHTML) {
        patch(document.getElementById('app'), message.html, {
          ...options, fresh, flash: message.flash, pageUrl: message.url || address(),
          stepUpComplete: entry?.intent.step_up_complete,
        });
        lastHTML = message.html;
      } else if (options.submitted) {
        revealSubmitError(document.getElementById('app'), options.submitted, options.submittedDialog);
      }
      if (entry?.intent.type === 'mount') replayDialogs('page');
      panelPath = message.panel_params ? new URL(message.url || location.href, location.href).pathname : null;
      if (fresh) {
        if (message.title) document.title = tabTitle(message.title);
        // Without a turn, it is a Back the page's own history step turned
        // into another page (`params`).
        arrive(entry.turn || {back: true, hash: ''});
        if (unsent) showError(LEFT_PAGE);
        unsent = false;
      }
      if (!message.unchanged || entry?.intent.type === 'mount') showNotice('page', message.notice, entry?.asked);
    } else if (message.type === 'fragment') {
      // A panel's action can open a local page (a notification's link).
      if (message.redirect) { depart(message.redirect); return; }
      const target = document.getElementById(message.target);
      if (target) patch(target, message.html, options);
      replayDialogs(message.target);
      showNotice(message.target, message.notice, entry?.asked);
      // A page restored by Back grows as its panels arrive: keep its place.
      if (settling) settleScroll();
    } else if (message.type === 'chunk') {
      // The upload hook that streams this entry reads its progress or error.
      window.dispatchEvent(new CustomEvent('bilibi:upload', {detail: message}));
    } else if (message.type === 'error') {
      const clearsPage = message.clear
        && !(message.target && !['app', 'page', 'shell'].includes(message.target));
      let signIn = null;
      if (clearsPage) {
        signIn = document.createElement('a');
        signIn.href = '/login';
        signIn.textContent = 'Sign in again';
      }
      showError(message.message, signIn);
      if (message.clear) {
        if (message.target && !['app', 'page', 'shell'].includes(message.target)) {
          // A refused panel keeps an empty anchor so the parent stays usable.
          const placeholder = document.createElement('div');
          placeholder.id = message.target;
          const current = document.getElementById(message.target);
          if (current) {
            const slot = current.closest(slotSelector);
            current.replaceWith(placeholder);
            if (slot) markPanel(slot);
          }
        } else {
          stopped = true;
          const app = document.getElementById('app');
          if (app) app.remove();
          if (socket) socket.close();
        }
      }
    }
    if (fresh) window.dispatchEvent(new CustomEvent('bilibi:location'));
    else if (['page', 'fragment'].includes(message.type) && followAddress(message, entry)) {
      window.dispatchEvent(new CustomEvent('bilibi:location'));
    }
    // Owner pushes (LiveBody.events) reach hooks once the patch is in place.
    for (const push of message.events || []) {
      window.dispatchEvent(new CustomEvent(`bilibi:${push.name}`, {detail: push.detail}));
    }
    entry?.onReply?.(message);
    if (message.type === 'page' && entry?.intent.type === 'mount') reportReturn();
    if (showUnconfirmedNote && (message.type === 'page' || message.type === 'fragment')) noteUnconfirmedDialogs();
    if (entry?.prepareOriginal) flush();
    loading();
  }

  // Shows the address a reply names. Says whether it changed.
  function followAddress(message, entry) {
    if (!message.url || flushing) return false;
    // A link opened in place is not the address yet: it is the one asked for,
    // and it keeps the fragment it named.
    const asked = new URL(entry?.turn ? entry.turn.href : location.href);
    const next = new URL(message.url, location.href);
    // The record's return address belongs to shared navigation, not the page's
    // query state. Keep it when a live render canonicalizes that same page.
    const returnTo = asked.searchParams.get('return_to');
    if (returnTo && next.origin === asked.origin && next.pathname === asked.pathname && !next.searchParams.has('return_to')) {
      next.searchParams.set('return_to', returnTo);
    }
    const url = next.pathname + next.search + next.hash;
    const hash = entry?.turn?.hash || '';
    if (url === address() && (!entry?.turn || hash === location.hash)) return false;
    // Framed pages and background/history corrections replace; a person's
    // action pushes unless the intent explicitly asks to replace.
    const push = message.history === 'push' && !framed && entry?.history !== 'replace';
    if (push && !entry?.turn) noteScroll(shown);
    history[push ? 'pushState' : 'replaceState'](null, '', url + hash);
    shown = address();
    return true;
  }

  // ---- Keyed DOM patch -----------------------------------------------------
  function patch(root, html, options) {
    if (!root) return;
    const template = document.createElement('template');
    template.innerHTML = html;
    const next = template.content.firstElementChild;
    if (!next) return;
    patchElement(root, next, options);
  }

  function patchElement(root, next, options) {
    if (!root || !next) return;
    if (options.pageUrl) {
      const gate = next.querySelector(gateSelector);
      if (gate) {
        const returnTo = new URL(gate.dataset.stepUpReturn, location.href);
        if (stepUpDraft && stepUpDraft.returnTo !== returnTo.href) stepUpDraft = null;
        const form = root.querySelector(draftSelector);
        if (form && returnTo.origin === location.origin && returnTo.pathname === location.pathname) {
          clearTimeout(changeTimers.get(form));
          stepUpDraft = {form, returnTo: returnTo.href};
          if (form.matches(reloadDraftSelector)) storeStepUpDraft(form, returnTo.href);
        }
      } else if (stepUpDraft) {
        const {form, returnTo} = stepUpDraft;
        const slot = next.querySelector(draftSelector);
        const destination = new URL(options.pageUrl, location.href);
        const expected = new URL(returnTo);
        if (options.stepUpComplete && slot && slot.id === form.id
          && destination.origin === expected.origin && destination.pathname === expected.pathname) {
          preserve(form, 0);
          slot.replaceWith(form);
          // The kept form still shows what it asked before 2FA. Sending its values gets the
          // server's current controls around them.
          if (form.hasAttribute('data-change')) setTimeout(() => { if (form.isConnected) sendChange(form); });
        }
        stepUpDraft = null;
        forgetStepUpDraft();
      }
    }
    if (options.flash) next.insertAdjacentHTML('beforeend', options.flash);
    const focus = captureFocus();
    const scroll = captureScroll(root);
    // A submit keeps the focused button in view. A warning inserted above
    // the form then stays off screen, so the press looks ignored.
    const revealId = "company-duplicates";
    const hadReveal = !!root.querySelector("#" + revealId);
    const submitFormId = options.submitted ? key(options.submitted) : '';
    const submitDialogId = options.submittedDialog ? key(options.submittedDialog) : '';
    const context = {
      submitted: options.submitted,
      touched: new Set(),
      consumed: new Set(),
      drafts: new Map(),
      lookup: new Map(),
    };
    for (const el of [root, ...root.querySelectorAll('[id]')]) {
      const id = key(el);
      if (id) context.lookup.set(id, el);
    }
    const slot = root.closest(slotSelector);
    const slots = panelSlots(root);
    morph(root, next, context);
    keepPanels(root, slots);
    if (slot) markPanel(slot);
    root.querySelectorAll(slotSelector).forEach(markPanel);
    if (context.submitted && context.submitted.isConnected) {
      const form = context.submitted;
      if (form.hasAttribute('data-draft-saved')) {
        editedMarkers.delete(form);
        editedDrafts.delete(form);
        clearTimeout(changeTimers.get(form));
        changeSent.delete(form);
      }
      form.reset();
    }
    const anchor = options.anchor && document.getElementById(options.anchor);
    // The shell around a page opened in place keeps its scroll (the menu);
    // `arrive` places the new content.
    restoreScroll(scroll, options.navigation && !options.fresh, anchor && root.contains(anchor) ? anchor : null);
    restoreFocus(focus);
    // A navigation replaces the page without parsing it, so the browser never
    // honours autofocus. Focus that control when the new page has none.
    if (options.navigation && !options.fresh) focusAutofocus(root);
    let revealedDuplicate = false;
    if (!hadReveal) {
      const reveal = document.getElementById(revealId);
      if (reveal) {
        revealedDuplicate = true;
        const box = reveal.getBoundingClientRect();
        if (box.bottom < 0 || box.top > window.innerHeight) reveal.scrollIntoView({block: "center"});
      }
    }
    if (window.BilibiUI) window.BilibiUI.patched(context.touched);
    record();
    if (!revealedDuplicate && options.submitted) {
      revealSubmitError(root, options.submitted, options.submittedDialog, submitFormId, submitDialogId);
    }
  }

  // A live panel's target, by the panel it holds (`live_panel_anchor`).
  const slotSelector = '[data-live-panel-slot]';
  function panelSlots(root) {
    const slots = new Map();
    for (const slot of root.querySelectorAll(slotSelector)) {
      const panel = slot.firstElementChild;
      if (panel && key(panel)) slots.set(key(panel), slot);
    }
    return slots;
  }

  // A patch that redraws the part of the page around a panel (another tab's
  // section) draws an empty target. The server sends a panel again only when
  // it may have changed, so the target keeps what it already showed.
  function keepPanels(root, before) {
    if (!before.size) return;
    for (const [id, slot] of panelSlots(root)) {
      const held = before.get(id);
      if (held && held !== slot && !held.isConnected) slot.replaceWith(held);
    }
  }

  // A panel with nothing in it takes no room (`.ui-panel-empty`). A class says
  // so, because a page patch writes the server's data-* over a kept target's.
  // The stylesheet cannot ask with :has(): the browser would then check the
  // whole page again on every change to it.
  function markPanel(slot) {
    const empty = !!slot.firstElementChild?.matches(':empty');
    slot.classList.toggle('ui-panel-empty', empty);
    const section = slot.parentElement;
    if (section?.matches('[data-section-id]')) section.classList.toggle('ui-panel-empty', empty);
  }

  function touch(node, context) {
    const el = node.nodeType === Node.ELEMENT_NODE ? node : node.parentElement;
    const hook = el && el.closest('[data-hook]');
    if (hook) context.touched.add(hook);
  }

  function morph(from, to, context) {
    context.consumed.add(from);
    const element = from.nodeType === Node.ELEMENT_NODE;
    if (from.nodeType !== to.nodeType || (element && from.tagName !== to.tagName)) {
      touch(from, context);
      from.replaceWith(to);
      return to;
    }
    if (!element) {
      if (from.nodeValue !== to.nodeValue) {
        from.nodeValue = to.nodeValue;
        touch(from, context);
      }
      return from;
    }
    // A browser-owned subtree and a control awaiting its own reply keep their
    // state; the data-* attributes still follow the server.
    if (from.hasAttribute('data-live-ignore') || from.hasAttribute('data-live-busy') || protectDraft(from)) {
      attributes(from, to, context, (name) => name.startsWith('data-') && name !== 'data-live-busy' && name !== 'data-working-from');
      return from;
    }
    const saved = from.bilibiSavedPreferences;
    attributes(from, to, context, (name) => !saved?.has(name) && !pinned(from, name, context));
    // An iframe's document belongs to the frame; its fallback children never render.
    if (from.tagName !== 'IFRAME') children(from, to, context);
    if (following(from) && dirty(from)) follow(from);
    return from;
  }

  // A control of a data-change form shows what the
  // server rendered unless the person is in it, so Clear,
  // Back and a corrected value reach every filter the person is not typing in.
  // A value changed after the request being answered was sent waits for its own
  // answer: on a long form the person is already two fields further.
  const edits = new WeakMap();
  const unanswered = (el) => (edits.get(el) || 0) > answered;
  const seen = new WeakMap();
  const state = (el) => el.type === 'checkbox' || el.type === 'radio' ? el.checked
    : el.tagName === 'SELECT' ? JSON.stringify([...el.selectedOptions].map((option) => option.value))
      : el.value;
  function sweep(form) {
    const at = ++sequence;
    for (const el of form.elements) {
      if (submitPassword(el)) continue;
      const now = state(el);
      if (seen.get(el) === now) continue;
      seen.set(el, now);
      edits.set(el, at);
    }
  }
  function record() {
    for (const form of document.querySelectorAll('form[data-change]')) {
      for (const el of form.elements) {
        if (!submitPassword(el)) seen.set(el, state(el));
      }
    }
  }
  // A current password on a validating form belongs only to the submit
  // event. Keep it in the browser while other fields are being corrected.
  function submitPassword(el) {
    return el?.autocomplete === 'current-password' && !!el.form?.dataset.submitEvent;
  }
  function following(el) {
    return ['INPUT', 'SELECT', 'TEXTAREA'].includes(el.tagName) && !!el.form
      && el.form.hasAttribute('data-change') && !preservedForms.has(el.form)
      && !submitPassword(el) && !unanswered(el)
      // A touch selection can leave the scan box focused. Follow a cleared
      // search after its reply, but never overwrite a newer code being typed.
      && (el !== document.activeElement || (el.hasAttribute('data-scan') && !el.defaultValue && !protectDraft(el.form)));
  }

  function follow(el) {
    if (el.tagName === 'SELECT') for (const option of el.options) option.selected = option.defaultSelected;
    else if (el.type === 'checkbox' || el.type === 'radio') el.checked = el.defaultChecked;
    else el.value = el.defaultValue;
  }

  // Attributes the person or a controller owns on an existing element.
  function pinned(el, name, context) {
    if (name === 'src' && el.tagName === 'IFRAME') return true; // the frame navigated itself
    if (name === 'open' && (el.tagName === 'DETAILS' || el.tagName === 'DIALOG')) return true;
    // A disclosure marked data-live-expanded (a multi-select whose checkboxes
    // raise a data-change event) keeps the open state the person gave its
    // trigger; the server only ever renders it closed.
    if (name === 'aria-expanded' && el.hasAttribute('aria-controls') && el.parentElement && el.parentElement.hasAttribute('data-live-expanded')) return true;
    // A draft keeps the context it was written in (its form's hidden values,
    // such as a record version) so a concurrent change still conflicts on save.
    // A date box's posted value is not context: it follows the server whenever
    // the box before it does, so a form never posts other than it shows.
    if (name === 'value' && el.type === 'hidden' && unanswered(el)) return true;
    if (name === 'value' && el.tagName === 'INPUT' && el.type === 'hidden' && el.form && drafting(el.form, context)) {
      if (el.hasAttribute('data-filled-value')) return false;
      return !el.hasAttribute('data-date-value') || dirty(el.previousElementSibling);
    }
    return false;
  }

  function drafting(form, context) {
    if (form === context.submitted) return false;
    if (!context.drafts.has(form)) context.drafts.set(form, [...form.elements].some(dirty));
    return context.drafts.get(form);
  }

  // A control whose current state differs from the state the server last
  // rendered. The browser's own dirty flags keep that state across attribute
  // patches, so only hidden companions need help.
  function dirty(control) {
    switch (control.tagName) {
      case 'SELECT':
        return [...control.options].some((option) => option.selected !== option.defaultSelected);
      case 'TEXTAREA':
        return control.value !== control.defaultValue;
      case 'INPUT':
        if (control.type === 'checkbox' || control.type === 'radio') return control.checked !== control.defaultChecked;
        if (control.type === 'hidden' || control.type === 'submit' || control.type === 'button') return false;
        return control.value !== control.defaultValue;
      default:
        return false;
    }
  }

  function attributes(from, to, context, allowed) {
    for (const {name, value} of [...to.attributes]) {
      if (!allowed(name) || from.getAttribute(name) === value) continue;
      from.setAttribute(name, value);
      touch(from, context);
    }
    for (const {name} of [...from.attributes]) {
      if (!allowed(name) || to.hasAttribute(name)) continue;
      from.removeAttribute(name);
      touch(from, context);
    }
  }

  // `el.id` cannot be trusted: a form whose control is named "id" returns that
  // control instead of its attribute, so keys are read from the attribute.
  const key = (el) => el.getAttribute('id') || '';
  const keyed = (node) => node.nodeType === Node.ELEMENT_NODE && key(node) !== '';

  function children(from, to, context) {
    const olds = [...from.childNodes];
    const siblings = new Map();
    for (const node of olds) if (keyed(node)) siblings.set(key(node), node);
    const kept = new Set();
    for (const node of to.childNodes) if (keyed(node)) kept.add(key(node));
    let cursor = from.firstChild;
    for (const next of [...to.childNodes]) {
      let match = null;
      if (keyed(next)) {
        // A keyed element is reused wherever it was, so moving it keeps its
        // identity, hook instance and (when it stays in order) its document.
        const candidate = siblings.get(key(next)) || context.lookup.get(key(next));
        if (candidate && candidate.isConnected && candidate.tagName === next.tagName
          && !context.consumed.has(candidate) && !candidate.contains(from)) {
          match = candidate;
          if (match === cursor) cursor = cursor.nextSibling;
          else if (departing(cursor, match, kept, context)) cursor = match.nextSibling;
          else from.insertBefore(match, cursor);
        }
      } else {
        // Unkeyed nodes pair by position with the next unkeyed, unconsumed old
        // node; a keyed old node is only ever matched by its key.
        while (cursor && (keyed(cursor) || context.consumed.has(cursor))) cursor = cursor.nextSibling;
        if (cursor) {
          match = cursor;
          cursor = cursor.nextSibling;
        }
      }
      if (match) {
        morph(match, next, context);
      } else {
        touch(from, context);
        from.insertBefore(next, cursor);
      }
    }
    for (const node of olds) {
      if (node.parentNode === from && !context.consumed.has(node)) {
        touch(from, context);
        node.remove();
      }
    }
  }

  // Whether everything from `cursor` up to `match`, a later sibling, is leaving
  // anyway: keyed elements the reply no longer has, and text or comments. The
  // match then stays where it is and they are removed after the pass. Moving
  // the match instead would reload an <iframe> inside it, so closing the first
  // of several tiles would reload every other.
  function departing(cursor, match, kept, context) {
    for (let node = cursor; node; node = node.nextSibling) {
      if (node === match) return true;
      if (context.consumed.has(node)) continue;
      if (keyed(node) ? kept.has(key(node)) : node.nodeType === Node.ELEMENT_NODE) return false;
    }
    return false;
  }

  // ---- Focus and scroll retention -------------------------------------------
  function captureFocus() {
    const el = document.activeElement;
    if (!el || el === document.body || !key(el)) return null;
    const saved = {id: key(el)};
    try {
      saved.start = el.selectionStart;
      saved.end = el.selectionEnd;
      saved.direction = el.selectionDirection;
    } catch {
      // Selection does not apply to this control.
    }
    return saved;
  }

  function focusAutofocus(root) {
    const active = document.activeElement;
    if (active && active !== document.body && root.contains(active)) return;
    const target = root.querySelector("[autofocus]");
    if (target && typeof target.focus === "function") target.focus();
  }

  function restoreFocus(saved) {
    if (!saved) return;
    const active = document.activeElement;
    if (active && active !== document.body && active.isConnected) return; // focus survived in place
    const el = document.getElementById(saved.id);
    if (!el || typeof el.focus !== 'function') return;
    el.focus({preventScroll: true});
    if (typeof saved.start === 'number' && typeof el.setSelectionRange === 'function') {
      try { el.setSelectionRange(saved.start, saved.end, saved.direction || 'none'); } catch {
        // The control changed type or lost its text; the caret goes where the browser puts it.
      }
    }
  }

  function captureScroll(root) {
    const boxes = [];
    for (const el of [root, ...root.querySelectorAll('[id]')]) {
      if (key(el) && (el.scrollTop || el.scrollLeft)) boxes.push({id: key(el), el, top: el.scrollTop, left: el.scrollLeft});
    }
    return {boxes, x: window.scrollX, y: window.scrollY};
  }

  // An addressed section stays in view after the first live mount. Other
  // navigations start at the top, and ordinary patches keep the scroll position.
  function restoreScroll(saved, navigation, anchor) {
    if (anchor) {
      anchor.scrollIntoView();
      return;
    }
    if (navigation) {
      for (const box of saved.boxes) { const el = document.getElementById(box.id); if (el) el.scrollTop = el.scrollLeft = 0; }
      window.scrollTo(0, 0);
      return;
    }
    for (const box of saved.boxes) {
      const el = document.getElementById(box.id);
      if (el && el !== box.el) { el.scrollTop = box.top; el.scrollLeft = box.left; }
    }
    if (window.scrollX !== saved.x || window.scrollY !== saved.y) window.scrollTo(saved.x, saved.y);
  }

  // Open any closed <details> ancestors so an error control or notice inside a
  // collapsed fold becomes visible and focusable.
  function openFolds(el) {
    for (let fold = el.closest('details:not([open])'); fold; fold = fold.parentElement?.closest('details:not([open])')) {
      fold.open = true;
    }
  }

  function elementHidden(el, boundary) {
    if (el.closest('[hidden], [inert], [aria-hidden="true"]')) return true;
    for (let node = el; node && node !== document.documentElement; node = node.parentElement) {
      const style = getComputedStyle(node);
      if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') return true;
      if (node === boundary) break;
    }
    if (!el.closest('details:not([open])') && !el.getClientRects().length) return true;
    return false;
  }

  function scrollContainer(el) {
    for (let node = el.parentElement; node && node !== document.documentElement; node = node.parentElement) {
      const style = getComputedStyle(node);
      if ((style.overflowY === 'auto' || style.overflowY === 'scroll' || style.overflowY === 'overlay')
        && node.scrollHeight > node.clientHeight + 1) {
        return node;
      }
      if (node.tagName === 'DIALOG' || style.position === 'fixed') return null;
    }
    return null;
  }

  function viewportOf(container) {
    if (!container) return {top: 0, bottom: window.innerHeight, height: window.innerHeight};
    const rect = container.getBoundingClientRect();
    return {top: rect.top, bottom: rect.bottom, height: container.clientHeight};
  }

  function visibleIn(box, view) {
    return box.top >= view.top - 1 && box.bottom <= view.bottom + 1;
  }

  function resolveSubmitScope(root, form, dialog, formId = form ? key(form) : '', dialogId = dialog ? key(dialog) : '') {
    if (!root) return null;
    let liveForm = form?.isConnected && root.contains(form) ? form : null;
    if (!liveForm && formId) {
      const el = document.getElementById(formId);
      if (el && root.contains(el)) liveForm = el;
    }
    let liveDialog = liveForm?.closest('dialog') || null;
    if (!liveDialog && dialog?.isConnected && root.contains(dialog)) liveDialog = dialog;
    if (!liveDialog && dialogId) {
      const el = document.getElementById(dialogId);
      if (el?.tagName === 'DIALOG' && root.contains(el)) liveDialog = el;
    }
    if (liveDialog && liveDialog.open) return liveDialog;
    return liveForm;
  }

  const invalidControlSelector = '[aria-invalid="true"]:not([hidden]):not([disabled]):not([tabindex="-1"]):not([aria-hidden="true"])';
  const submitAlertSelector = '[data-alert][role="alert"], [data-flash][role="alert"]:not([hidden]):not([data-connection]):not([data-updating]), [data-panel-notice][role="alert"]:not([hidden])';

  function findInvalidControl(scope) {
    for (const el of scope.querySelectorAll(invalidControlSelector)) {
      if (el.tagName === 'INPUT' && el.type === 'hidden') continue;
      if (el.tabIndex < 0 || el.matches(':disabled')) continue;
      if (!elementHidden(el, scope)) return el;
    }
    return null;
  }

  function findErrorSummary(root, scope) {
    const inside = scope.querySelector('[data-error-summary]');
    if (inside && !elementHidden(inside, scope)) return inside;
    if (scope.tagName !== 'FORM') return null;
    const card = scope.closest('[data-card]');
    for (const candidate of root.querySelectorAll('[data-error-summary]')) {
      if (elementHidden(candidate, root)) continue;
      const targetsScope = [...candidate.querySelectorAll('a[data-focus-link][href^="#"]')].some((link) => {
        const id = link.getAttribute('href').slice(1);
        const target = id && document.getElementById(id);
        return target && scope.contains(target);
      });
      if (targetsScope || candidate === scope.previousElementSibling || (card && candidate === card.previousElementSibling)) {
        return candidate;
      }
    }
    return null;
  }

  function findErrorAlert(scope) {
    for (const el of scope.querySelectorAll(submitAlertSelector)) {
      if (!elementHidden(el, scope)) return el;
    }
    return null;
  }

  // After an explicit form submit, a validation refusal or error banner above
  // the submit button can sit scrolled out of view. Reveal the summary and
  // focus the first invalid control (or reveal the refusal alert when no
  // field is marked invalid), scoped strictly to that form or open dialog.
  function revealSubmitError(root, form, dialog, formId, dialogId) {
    const scope = resolveSubmitScope(root, form, dialog, formId, dialogId);
    if (!scope) return;
    const invalid = findInvalidControl(scope);
    const summary = findErrorSummary(root, scope);
    if (invalid) {
      openFolds(invalid);
      if (summary) openFolds(summary);
      const container = scrollContainer(invalid);
      const view = viewportOf(container);
      const invalidRect = invalid.getBoundingClientRect();
      const summaryRect = summary && scrollContainer(summary) === container ? summary.getBoundingClientRect() : null;
      if (summaryRect && summaryRect.top < invalidRect.top && invalidRect.bottom - summaryRect.top + 36 <= view.height) {
        if (!visibleIn(summaryRect, view) || !visibleIn(invalidRect, view)) {
          summary.scrollIntoView({block: 'start'});
          if (!visibleIn(invalid.getBoundingClientRect(), viewportOf(container))) {
            invalid.scrollIntoView({block: 'center'});
          }
        }
      } else if (!visibleIn(invalidRect, view)) {
        invalid.scrollIntoView({block: 'center'});
      }
      invalid.focus({preventScroll: true});
      return;
    }
    const notice = summary || findErrorAlert(scope);
    if (!notice) return;
    openFolds(notice);
    const view = viewportOf(scrollContainer(notice));
    if (!visibleIn(notice.getBoundingClientRect(), view)) {
      notice.scrollIntoView({block: 'center'});
    }
  }

  // ---- Intent sources ------------------------------------------------------
  // A form names its event with data-event: `params` sends the list query,
  // `save` the Company edit shape, anything else an event of that name
  // carrying the form's values. data-target picks a mounted panel. A
  // data-change form submits as one more change, unless data-submit-event
  // names the event its submission raises instead (validate as values change, save on Enter or Save).
  // A form's values as the server reads them. A control named with a `[]`
  // suffix (a multi-select's checkboxes, the list parameter spelling)
  // posts every checked value as one array; any other name keeps its last
  // value, as Object.fromEntries would. A file input's File travels through
  // the upload stream (upload.js), never inside an intent. A named submit
  // button adds its value, as a native submission does.
  const editedMarkers = new WeakMap();
  function formValues(form, submitter, submitting = false) {
    sweep(form);
    const values = {};
    for (const [key, value] of new FormData(form, submitter)) {
      if (value instanceof File) continue;
      if (!submitting && submitPassword(form.elements.namedItem(key))) continue;
      // The no-JS post carries these. The socket event is the same shape as before.
      if (key === "csrf" || key === "_event") continue;
      if (key.endsWith('[]')) (values[key] ||= []).push(value);
      else values[key] = value;
    }
    for (const marker of editedMarkers.get(form) || []) values[marker] = true;
    return values;
  }
  document.addEventListener('submit', (event) => {
    const form = event.target;
    // The native logout and tenant-switch responses own the next navigation,
    // including optional provider sign-out and cookie rotation. Their
    // session-termination wake must not race that reply.
    const actionPath = !form.dataset.event
      ? new URL(form.getAttribute('action') || location.href, location.href).pathname
      : null;
    if (actionPath === '/logout' || actionPath === '/session/tenant') {
      forgetStepUpDraft();
      stopped = true;
      clearTimeout(retryTimer);
      if (socket) { socket.onmessage = null; socket.close(); }
      return;
    }
    if (!form.dataset.event) return;
    event.preventDefault();
    if (form.hasAttribute('data-change') && !form.dataset.submitEvent) return sendChange(form, true, true);
    const target = ownerTarget(form);
    const source = event.submitter || form;
    const type = form.dataset.submitEvent || form.dataset.event;
    if (type === 'params') {
      const values = formValues(form, event.submitter);
      enqueue({type: 'params', params: values}, {source, form, loading: true, pressed: true});
    } else if (type === 'save') {
      const values = formValues(form, event.submitter);
      enqueue({type: 'event', target, payload: {type, edit: {...values, id: Number(values.id), version: Number(values.version)}}}, {source, form, guard: form, asked: true, pressed: true});
    } else {
      const values = formValues(form, event.submitter, true);
      const passwords = [...form.elements].filter(submitPassword);
      const sensitive = passwords.some((el) => el.value);
      if (enqueue({type: 'event', target, payload: {type, ...values}}, {source, form, guard: form, asked: true, pressed: true, sensitive})) {
        for (const el of passwords) el.value = '';
      }
    }
  });

  // A form also marked data-change raises its event as its values change: at once for a select or checkbox,
  // after the control's data-debounce milliseconds of typing, and at once when
  // a debounced control commits (blur, Enter). Values are sent without the
  // accepted-submission reset, so typing that continues is never overwritten.
  // Enter both commits the control and submits, so the same values raised
  // twice within 500ms are sent once.
  const changeTimers = new WeakMap();
  const changeSent = new WeakMap();
  document.addEventListener('bilibi:cancel-change', (event) => {
    clearTimeout(changeTimers.get(event.detail));
  });
  // A picker raises its pick event and nothing else for the choice. The query
  // typed to find the record stays in its box, and the browser reports it as
  // changed when the pick's reply moves focus away, which a change form would
  // send as a late search. The pick drops that one change (and the pending
  // debounced send); typing in the box again clears the mark.
  const pickedControls = new Set();
  const controlKey = (control) => control.id || control.name;
  document.addEventListener('bilibi:picked', (event) => {
    const control = event.detail;
    if (control.form) clearTimeout(changeTimers.get(control.form));
    if (controlKey(control)) pickedControls.add(controlKey(control));
  });
  // A control inside a mounted panel names no data-target of its own: the
  // panel's root carries it, as for bilibi:event below.
  function ownerTarget(el) {
    if (el.dataset.target) return el.dataset.target;
    const owner = el.parentElement && el.parentElement.closest('[data-target]');
    return owner ? owner.dataset.target : 'page';
  }
  function protectDraft(form) {
    // A remount may reset generated fields such as a record code. Keep the
    // submitted values together until the first edit or explicit retry.
    return (form.tagName === 'FORM' && unansweredActions.has(form))
      || newerDrafts.has(form) || (form.matches(draftSelector) && preservedForms.has(form));
  }

  // After a mount the server state is the page again. A dialog it still
  // renders may hold values typed just before the socket dropped, including
  // one change that was in flight and never confirmed. Hold them by target
  // before the patch, then send them once that target's reply is patched and
  // only into a dialog the server kept open: a closed dialog is gone, so
  // nothing a page closed on purpose is sent again.
  // What a person reads when a click was sent and the socket dropped before
  // the server's answer arrived. The same words go in the toast and, when a
  // dialog is still open, inside that dialog: the toast is not in the top
  // layer, so a phone dialog covers it and the confirmation looks unchanged.
  const UNCONFIRMED_CLICK = 'That click was not confirmed. Check whether it went through, then try again if it did not.';
  function noteUnconfirmedDialogs() {
    for (const dialog of document.querySelectorAll('dialog[open]')) {
      if (dialog.querySelector('[data-unconfirmed-click]')) continue;
      const source = dialog.querySelector('[data-connection]');
      if (!source) continue;
      const note = source.cloneNode(true);
      note.removeAttribute('id');
      note.removeAttribute('data-connection');
      note.removeAttribute('data-event');
      note.removeAttribute('data-value-key');
      note.setAttribute('data-local-flash', '');
      note.setAttribute('data-unconfirmed-click', '');
      note.setAttribute('role', 'alert');
      note.hidden = false;
      const title = note.querySelector('p.font-semibold');
      if (title) title.textContent = 'Not confirmed';
      const message = note.querySelector('[data-flash-message]');
      if (message) message.textContent = UNCONFIRMED_CLICK;
      source.after(note);
    }
  }
  const heldDialogs = new Map();
  function holdDialogs() {
    heldDialogs.clear();
    if (document.querySelector(gateSelector)) return;
    for (const dialog of document.querySelectorAll('dialog[open]')) {
      for (const form of dialog.querySelectorAll('form[data-event][data-change]')) {
        if (!form.id || unansweredActions.has(form) || ![...form.elements].some(dirty)) continue;
        const target = form.closest('[data-target]')?.dataset.target || 'page';
        const held = heldDialogs.get(target) || [];
        held.push({form: form.id, type: form.dataset.event, values: formValues(form)});
        heldDialogs.set(target, held);
      }
    }
  }
  function replayDialogs(target) {
    const held = heldDialogs.get(target);
    if (!held) return;
    heldDialogs.delete(target);
    for (const draft of held) {
      if (!document.getElementById(draft.form)) continue;
      enqueue({type: 'event', target, payload: {type: draft.type, ...draft.values}});
    }
  }

  function sendChange(form, pressed = false, submit = false) {
    clearTimeout(changeTimers.get(form));
    // A timer that outlived its page: the form left with it.
    if (!form.isConnected) return;
    const type = form.dataset.event;
    const values = formValues(form);
    const key = JSON.stringify(values);
    const last = changeSent.get(form);
    if (last && last.key === key && performance.now() - last.at < 500
      && !protectDraft(form)) {
      for (const el of form.elements) if (edits.get(el) > last.id) edits.set(el, last.id);
      return;
    }
    if (type === 'params') enqueue({type: 'params', params: values}, {source: form, loading: true, pressed});
    else enqueue({type: 'event', target: ownerTarget(form), payload: {type, ...values}}, {source: form, guard: submit ? form : null, asked: true, pressed});
    changeSent.set(form, {key, at: performance.now(), id: sequence});
  }
  document.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter' || event.defaultPrevented || event.isComposing) return;
    const control = event.target;
    const form = control.form;
    // A scanner sends a final Enter. Queue each complete code, even if a
    // previous scan is unanswered. Do not also commit a change on Enter.
    if (control.matches('input[data-scan]') && form?.matches('[data-change][data-submit-event][data-preserve-newer-draft]')) {
      event.preventDefault();
      if (!control.value.trim() || !form.reportValidity()) return;
      const payload = {type: form.dataset.submitEvent, ...formValues(form)};
      if (enqueue({type: 'event', target: ownerTarget(form), payload}, {source: form, form, asked: true, pressed: true})) {
        clearTimeout(changeTimers.get(form));
        changeSent.delete(form);
        control.value = '';
      }
      return;
    }
    if (!control.hasAttribute('data-change-on-enter') || !form?.matches('[data-event][data-change]')) return;
    event.preventDefault();
    sendChange(form, true, true);
  });
  // A field the person changes after a refusal no longer shows that refusal:
  // its error lines hide and its box leaves the invalid state until the
  // server answers again, so a fixed value never sits under an old error
  // while it saves. A hidden value (the date box's) clears the visible
  // control beside it. The classes are `field_state_class` (src/forms.rs).
  function clearFieldErrors(control) {
    const field = control.matches('[aria-invalid="true"]') ? control
      : control.parentElement?.querySelector(':scope > [aria-invalid="true"]');
    if (!field) return;
    field.setAttribute('aria-invalid', 'false');
    field.classList.remove('border-danger', 'focus:border-danger', 'focus:ring-danger/20');
    field.classList.add('border-control-line');
    for (const id of (field.getAttribute('aria-describedby') || '').split(/\s+/)) {
      if (/-error-\d+$/.test(id)) document.getElementById(id)?.setAttribute('hidden', '');
    }
    if (field.id) clearSummaryItems(field.id);
  }
  // The error summary above the form (`error_summary` in feedback.html) drops
  // the lines that link to that field too, recounts its heading, and goes
  // when no line is left, so it never lists a problem already fixed.
  function clearSummaryItems(id) {
    for (const summary of document.querySelectorAll('[data-error-summary]')) {
      const links = [...summary.querySelectorAll('a[data-focus-link]')]
        .filter((link) => link.getAttribute('href') === `#${id}`);
      if (!links.length) continue;
      for (const link of links) link.closest('li')?.remove();
      const left = summary.querySelectorAll('li').length;
      if (!left) {
        summary.remove();
        continue;
      }
      const heading = document.getElementById(`${summary.id}-heading`);
      if (heading) heading.textContent = left === 1 ? summary.dataset.headingOne
        : summary.dataset.headingMany.replace('{count}', String(left));
    }
  }
  for (const kind of ['input', 'change']) {
    document.addEventListener(kind, (event) => {
      const control = event.target;
      const form = control.form;
      if (!form || !form.dataset.event) return;
      unansweredActions.delete(form);
      if (control.type === 'file') return;
      clearFieldErrors(control);
      if (submitPassword(control)) return;
      if (kind === 'input' && control.dataset.editedMarker) {
        if (!editedMarkers.has(form)) editedMarkers.set(form, new Set());
        editedMarkers.get(form).add(control.dataset.editedMarker);
      }
      if (!form.hasAttribute('data-change')) return;
      if (kind === 'input') pickedControls.delete(controlKey(control));
      else if (pickedControls.delete(controlKey(control))) return;
      if (form.matches(draftSelector)) {
        editedDrafts.add(form);
        newerDrafts.set(form, ++sequence);
      }
      const debounce = Number(control.dataset.debounce || 0);
      if (kind === 'input' && !debounce) return;
      if (kind === 'input') {
        clearTimeout(changeTimers.get(form));
        changeTimers.set(form, setTimeout(() => sendChange(form), debounce));
      }
      else sendChange(form, true);
    });
    window.addEventListener(kind, (event) => {
      const form = event.target.form;
      if (form?.hasAttribute('data-change')) sweep(form);
    });
  }

  document.addEventListener('click', (event) => {
    // A chart's bar or slice (`Chart::drill`) is an SVG shape, which cannot be
    // a button; it raises its event the same way, with the values it carries.
    const clear = event.target instanceof Element && event.target.closest('[data-record-picker-form] button[name="record-picker-clear"]');
    if (clear) {
      const field = clear.closest('[data-record-picker-form]').querySelector('input[type="hidden"]');
      field.value = '';
      field.dispatchEvent(new Event('change', {bubbles: true}));
      return;
    }
    const button = event.target instanceof Element && event.target.closest('button[data-event], svg [data-event]');
    if (!button || button.disabled) return;
    const {event: type, field, delta} = button.dataset;
    const target = ownerTarget(button);
    // `page` with data-delta is the relative pager; with data-page it carries
    // the absolute page as an ordinary value.
    const relative = type === 'page' && delta !== undefined;
    const payload = type === 'sort' && field !== undefined ? {type, field} : relative ? {type, delta: Number(delta)} : {type};
    if (!(relative || (type === 'sort' && field !== undefined))) {
      // Preserve module values.
      for (const [key, value] of Object.entries(button.dataset)) {
        if (['event', 'target', 'role', 'working', 'workingFrom', 'hook', 'liveBusy'].includes(key)) continue;
        payload[key.startsWith('value') && key.length > 5 ? key[5].toLowerCase() + key.slice(6) : key] = value;
      }
      if (button.name) payload[button.name] = button.value;
      else if (button.value && !('value' in payload)) payload.value = button.value;
    }
    const writes = button.matches('[data-working], [data-role="write"], [role="switch"]');
    enqueue({type: 'event', target, payload}, {source: button, guard: writes ? button : null, asked: true, pressed: true});
  });

  // Back and Forward remount the historical URL, except within a page that
  // marks itself `data-history="params"`: its state lives in its own query, so
  // the step is a params update in place and the DOM it keeps, frames included, is reconciled, not rebuilt.
  // The step names the historical path too: the server keeps the state when
  // that path is still this page's (a shared layout's address under the
  // workspace) and mounts the page it names otherwise.
  // A step that only changes the fragment (an in-page link followed or undone)
  // leaves the page as it is: remounting it would drop what was typed.
  window.addEventListener('popstate', () => {
    if (address() === shown) return;
    if (opensInPlace() && flushEdits(historyStep)) return;
    historyStep();
  });

  function historyStep() {
    noteScroll(shown);
    shown = address();
    if (!turning && !stepped && !document.querySelector(gateSelector) && (panelPath === location.pathname || document.querySelector('#app [data-history="params"]'))) {
      enqueue({type: 'params', path: location.pathname, params: params()}, {loading: true});
      return;
    }
    // A workspace page that cannot ask now (no connection, newer scripts
    // waiting, a 2FA cover up) loads the address it stands on.
    if (workspace()) {
      stepped = ++sequence;
      if (opensInPlace()) turn(new URL(location.href), true);
      else loadInFull({back: true});
      return;
    }
    enqueue(addressIntent(), {loading: true, navigation: true});
  }

  // ---- Pages opened in place ------------------------------------------------
  // The workspace shell (not a tile's, a standalone review's or the portal's).
  const workspace = () => !framed && !!document.querySelector('#app[data-live] #app-shell[data-hook="AppShell"] #app-content');
  function opensInPlace() {
    return workspace() && !outdated && !stopped && !!socket && socket.readyState === WebSocket.OPEN
      && !document.querySelector(gateSelector);
  }

  function noteScroll(left) {
    const main = document.getElementById('app-content');
    // A page change under way already noted the page it leaves.
    if (!main || turning || stepped) return;
    scrolls.delete(left);
    scrolls.set(left, main.scrollTop);
    if (scrolls.size > 50) scrolls.delete(scrolls.keys().next().value);
  }

  // Let hooks finish an edit while the socket still addresses its owner.
  // A Back has already changed location: keep replies from rewriting it.
  function flushEdits(resume) {
    const pending = [];
    window.dispatchEvent(new CustomEvent('bilibi:before-navigation', {
      detail: {waitUntil: task => { if (task) pending.push(task); }},
    }));
    flushing = pending.length ? pending : null;
    if (!flushing) return false;
    Promise.all(pending).then(results => {
      if (flushing !== pending) return;
      flushing = null;
      if (!results.includes(false)) resume();
      else if (address() !== shown) history.pushState(null, '', shown);
    });
    return true;
  }

  // Asks for the page at `url`. The address and the content change together
  // when the answer arrives; `back` is a history step, whose address the
  // browser already shows.
  function turn(url, back = false) {
    if (!back && flushEdits(() => turn(url))) return;
    if (!back && turning?.href === url.href) {
      startOver();
      return;
    }
    if (!back) noteScroll(shown);
    settling = null;
    if (turning) overtake();
    else unsent = false;
    const asked = {id: 0, href: url.href, pathname: url.pathname, hash: url.hash, back};
    enqueue({type: 'navigate', path: url.pathname, params: Object.fromEntries(url.searchParams), in_place: true}, {
      loading: true, navigation: true, history: back ? 'replace' : null, turn: asked,
    });
    asked.id = sequence;
    asked.timer = setTimeout(startOver, PAGE_WAIT);
    turning = asked;
  }

  // Drops the socket and reconnects, as after a lost connection. A page change
  // still waiting (no page came) then loads the ordinary way.
  function startOver() {
    if (socket) {
      socket.onmessage = null;
      socket.onclose = null;
      socket.close();
    }
    closed();
  }

  // A page change the live connection cannot answer is an ordinary load. Back
  // already stands on its address, where assigning it again could only jump
  // to its fragment.
  function loadInFull(turned) {
    if (turned.back) {
      keepPage();
      location.reload();
    } else depart(turned.href);
  }

  // The tab's title as a loaded document carries it: the page's own name, or
  // the heading of a page that shows one record.
  function tabTitle({page, product}) {
    const name = page || document.querySelector('#app-content h1')?.textContent.trim();
    return !name || name === product ? product : `${name} \u00b7 ${product}`;
  }

  // The page being left goes whole, with its drafts, dialogs and hooks, before
  // the one at `href` is put in. Reconciling one page into another would hand a
  // typed value to a field of the next. Focus leaves first, so the new page
  // finds none, as in a loaded document. Losing focus can commit a field, and
  // the server already shows the new page, so nothing raised here is sent.
  function leavePage(href) {
    leaving = true;
    document.activeElement?.blur();
    document.getElementById('app-content')?.replaceChildren();
    leaving = false;
    notices.clear();
    stepUpDraft = null;
    heldDialogs.clear();
    window.BilibiUI?.opening?.(href);
  }

  // The new page is in: place it as a loaded document would be. A link starts
  // at the top or at the fragment it names; Back returns to where the page
  // was left. Focus goes to the page (its autofocus control when it has one),
  // and a screen reader hears the page's name.
  function arrive(turned) {
    const main = document.getElementById('app-content');
    if (!main) return;
    const left = turned.back ? scrolls.get(address()) : undefined;
    const anchor = left === undefined && turned.hash ? fragmentTarget(turned.hash) : null;
    const top = left || 0;
    if (anchor) anchor.scrollIntoView();
    else main.scrollTop = top;
    settling = top ? {top, until: performance.now() + 3000} : null;
    const target = !anchor && [...main.querySelectorAll('[autofocus]')].find((el) => el.getClientRects().length);
    (target || main).focus({preventScroll: true});
    announcer.textContent = document.title;
  }
  function fragmentTarget(hash) {
    try {
      return document.getElementById(decodeURIComponent(hash.slice(1)));
    } catch {
      return null; // a fragment that is not valid text names nothing
    }
  }
  function settleScroll() {
    const main = document.getElementById('app-content');
    if (!main || performance.now() > settling.until) { settling = null; return; }
    main.scrollTop = settling.top;
    if (main.scrollTop >= settling.top) settling = null;
  }
  // The person scrolling ends the restoring.
  for (const name of ['wheel', 'touchmove', 'keydown', 'pointerdown']) {
    window.addEventListener(name, () => { settling = null; }, {passive: true, capture: true});
  }

  // A plain click on a link to another page of this site opens it in place.
  // Listening on `window` lets every other click handler speak first: one
  // that takes the click (a tab's patch, a post, a tile) leaves nothing here.
  window.addEventListener('click', (event) => {
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const link = event.target instanceof Element && event.target.closest('a[href]');
    if (!(link instanceof HTMLAnchorElement) || !opensInPlace()) return;
    if (link.hasAttribute('download') || link.dataset.method || (link.target && link.target !== '_self')) return;
    const url = new URL(link.href, location.href);
    if (url.origin !== location.origin || inFull.has(url.pathname)) return;
    // A fragment of the page on screen stays the browser's own jump.
    if (url.hash && url.pathname === location.pathname && url.search === location.search) return;
    event.preventDefault();
    turn(url);
  });

  document.addEventListener('click', event => {
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const setup = event.target instanceof Element && event.target.closest('[data-step-up-setup]');
    if (setup && document.querySelector('#app[data-live]')) {
      event.preventDefault();
      const modal = setup.closest('dialog[data-hook="Modal"][data-cancel]');
      const main = document.getElementById('app-content');
      if (modal && main && !main.contains(modal)) {
        modal.dispatchEvent(new CustomEvent('bilibi:event', {bubbles: true, detail: {event: modal.dataset.cancel}}));
      }
      enqueue({type: 'step_up_setup'}, {source: setup, loading: true, pressed: true});
      return;
    }
    const link = event.target instanceof Element && event.target.closest('[data-step-up-methods] a[href]');
    const gate = link && link.closest(gateSelector);
    if (!gate?.dataset.stepUpPrompt) return;
    event.preventDefault();
    enqueue(promptIntent(new URL(link.href), gate.dataset.stepUpReturn), {loading: true});
  });

  document.addEventListener('bilibi:navigate', ({detail}) => {
    const url = new URL(detail.path, location.origin);
    for (const [name, value] of Object.entries(detail.params || {})) url.searchParams.set(name, value);
    if (opensInPlace()) turn(url);
    else location.assign(url.href);
  });

  // The live page's own address with other params: the
  // page reads them in place, keeping its DOM and frames, and the address it
  // answers with is pushed. A different page is a navigation instead.
  document.addEventListener('bilibi:patch', (event) => {
    const {path, params: values} = event.detail || {};
    if (path !== location.pathname || !document.querySelector('#app[data-live]')) return;
    event.preventDefault();
    enqueue({type: 'params', params: values || {}}, {loading: true, pressed: true});
  });

  // A link marked `data-focus-link` (an error summary's link to its field)
  // takes focus to its target: a closed details around it opens first, and no
  // history entry is added.
  document.addEventListener('click', (event) => {
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const link = event.target instanceof Element && event.target.closest('a[data-focus-link][href^="#"]');
    const target = link && document.getElementById(link.getAttribute('href').slice(1));
    if (!target) return;
    event.preventDefault();
    openFolds(target);
    target.scrollIntoView({block: 'center'});
    target.focus({preventScroll: true});
  });

  // A link marked `data-patch` (a tab of the page's own views,
  // `patch=`) is that patch on a plain click; a modified click opens it as
  // the link it is.
  document.addEventListener('click', (event) => {
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const link = event.target instanceof Element && event.target.closest('a[data-patch][href]');
    if (!link || stopped) return;
    const url = new URL(link.href, location.href);
    if (url.origin !== location.origin) return;
    const patch = new CustomEvent('bilibi:patch', {cancelable: true,
      detail: {path: url.pathname, params: Object.fromEntries(url.searchParams)}});
    if (!document.dispatchEvent(patch)) event.preventDefault();
  });

  // Component adapters send module intent through this bounded transport entry
  // point in either shape: {target, payload} or the ui.js controller shape
  // {event, ...values}, which becomes payload {type: event, ...values} aimed at
  // the nearest data-target ancestor.
  document.addEventListener('bilibi:event', (event) => {
    const detail = event.detail || {};
    let payload = detail.payload;
    if (!payload) {
      const {event: type, target: _target, onReply: _onReply, history: _history, prepareOriginal: _prepareOriginal, passive: _passive, ...values} = detail;
      if (!type) return;
      payload = {type, ...values};
    }
    const origin = event.target instanceof Element ? event.target : null;
    const owner = origin && origin.closest('[data-target]');
    enqueue({type: 'event', target: detail.target || (owner && owner.dataset.target) || 'page', payload},
      {onReply: typeof detail.onReply === 'function' ? detail.onReply : null, history: detail.history,
        asked: true, pressed: !detail.passive,
        prepareOriginal: typeof detail.prepareOriginal === 'function' ? detail.prepareOriginal : null});
  });

  // ---- Uploads -------------------------------------------------------------
  // The file input hook (upload.js) announces chosen files and removals as
  // transport intents, queued and acknowledged like any other, and streams the
  // bytes as binary frames outside the queue: the server processes a socket in
  // order, so a frame sent after the announcement's reply reaches the entry it
  // named. A frame cannot wait for a remount, since the remounted state holds
  // no entries; sendBytes reports whether it went.
  window.BilibiLive = {
    preferenceSaved(shell, name) {
      (shell.bilibiSavedPreferences ||= new Map()).set(name, sequence);
      if (!document.hidden) reportVisibility();
    },
    send(intent, meta = {}) {
      if (!['upload', 'upload_cancel'].includes(intent.type)) return;
      enqueue(intent, {source: meta.source, pressed: true, onReply: typeof meta.onReply === 'function' ? meta.onReply : null});
    },
    sendBytes(bytes) {
      if (!socket || socket.readyState !== WebSocket.OPEN) return false;
      socket.send(bytes);
      return true;
    },
    // A hook that holds work only this page can carry on (files waiting to
    // resume) registers whether it does; a dropped connection then says the
    // draft is kept. Returns the release.
    hold(holds) {
      holders.add(holds);
      return () => holders.delete(holds);
    },
  };

  // ---- Framed pages --------------------------------------------------------
  // A page in a workspace tile shares the tab's history with the workspace, so
  // nothing it does may add an entry: Back then leaves the workspace, as a
  // person expects. Live address changes are replaced above;
  // a plain same-origin link replaces the frame's page instead of adding one.
  // The workspace reads the tile's address from the frame's `load` and the
  // `bilibi:location` this file raises after each address change.
  if (framed) {
    document.addEventListener('click', (event) => {
      if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      const link = event.target instanceof Element && event.target.closest('a[href]');
      if (!link || link.hasAttribute('download') || (link.target && link.target !== '_self')) return;
      const url = new URL(link.href, location.href);
      if (url.origin !== location.origin) return;
      if (url.hash && url.pathname === location.pathname && url.search === location.search) return;
      event.preventDefault();
      location.replace(url.href);
    });
  }

  record();
  restoreStepUpDraft();
  sayUnsent();
  connect();
})();
