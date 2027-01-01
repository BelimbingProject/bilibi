  // Part of the one function live.js opens: pages opened in place, uploads, framed pages and start-up.

  // ---- Pages opened in place ------------------------------------------------
  // The workspace shell (not a tile's, a standalone review's or the portal's).
  const workspace = () => !framed && !!document.querySelector('#app[data-live] #app-shell[data-hook="AppShell"] #app-content');
  function opensInPlace() {
    return workspace() && !outdated && !stopped && !!socket && socket.readyState === WebSocket.OPEN
      && !document.querySelector(gateSelector);
  }

  // The page scrolls in <main> on a wide screen, and in the document on a
  // phone, where the top and status bars scroll away with it.
  function scrollBox() {
    const main = document.getElementById('app-content');
    if (main) {
      const overflow = getComputedStyle(main).overflowY;
      if (overflow === 'auto' || overflow === 'scroll') return main;
    }
    return document.scrollingElement || document.documentElement;
  }

  function noteScroll(left) {
    const main = document.getElementById('app-content');
    // A page change under way already noted the page it leaves.
    if (!main || turning || stepped) return;
    scrolls.delete(left);
    scrolls.set(left, scrollBox().scrollTop);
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
    else scrollBox().scrollTop = top;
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
    const box = scrollBox();
    box.scrollTop = settling.top;
    if (box.scrollTop >= settling.top) settling = null;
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
