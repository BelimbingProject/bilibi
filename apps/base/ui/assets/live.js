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
// The transport is one function in five files, served in this order as
// /assets/live.js (src/assets.rs): this one (state, queue and connection),
// live_replies.js, live_patch.js, live_intents.js and live_navigation.js. The
// function opens here and closes at the end of the last one.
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
        const root = document.getElementById('app');
        const digest = full ? null : root?.dataset.bodyDigest;
        if (digest) intent.body_digest = digest;
        const shellDigest = full ? null : root?.dataset.shellDigest;
        if (shellDigest) intent.shell_digest = shellDigest;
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

