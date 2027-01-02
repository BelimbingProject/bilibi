// Browser half of the shared feedback, dialog and tab-strip components
// (templates/feedback.html, dialog.html, tabs.html): the Modal,
// TabStrip, ScrollMore, FlashAutoDismiss and connection-banner hooks in plain DOM, joined
// to the page by two small contracts:
//
//   * A component names its controller with data-hook="Name". This file mounts
//     it when the element enters the document (mounted), calls updated when its
//     subtree is patched, and calls destroyed once the element leaves. The keyed
//     patcher in live.js inserts and removes elements and reports the hooks
//     whose attributes it rewrote through BilibiUI.patched; it never calls a
//     hook itself. Other components register with BilibiUI.registerHook.
//   * A controller reports intent by raising a bubbling `bilibi:event`
//     CustomEvent whose detail is {event, ...values}; the transport turns it
//     into a server event. The server stays the one source of truth: a dialog
//     stays open until the server stops rendering it.
//
// The transport reports the socket by dispatching `bilibi:disconnected` and
// `bilibi:connected` on window; the connection banners render hidden and this
// file reveals them while the connection is down.
(() => {
  'use strict';

  const hooks = {};
  const instances = new Map();
  let disconnected = false;
  let updating = false;

  const TOAST_SHOW = 'bilibi:toast:show';
  const TOAST_CLEAR = 'bilibi:toast:clear';
  const TOAST_DISMISS = 'bilibi:toast:dismiss';
  const TOAST_KINDS = ['info', 'success', 'warning', 'error'];
  const EVENT_NAME = /^[a-z0-9_-]+$/i;
  const frameSourceId = crypto.randomUUID
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
  const forwardedFlashes = new Map();
  const dismissedFlashes = new Map();
  const toastBindings = new WeakMap();

  function framedHost() {
    if (window.parent === window) return null;
    if (!document.querySelector('[data-framed="true"]')) return null;
    try {
      if (window.parent.location.origin !== location.origin) return null;
      if (!window.parent.document.getElementById('live-feedback')) return null;
      return window.parent;
    } catch {
      return null;
    }
  }

  function isToastDelegated() {
    return Boolean(framedHost());
  }

  function safeToastHref(href) {
    if (typeof href !== 'string' || !href.startsWith('/') || href.startsWith('//') || href.includes('\\')) return '';
    try {
      const url = new URL(href, location.origin);
      return url.origin === location.origin ? url.pathname + url.search + url.hash : '';
    } catch {
      return '';
    }
  }

  function serializeToastLink(link) {
    if (!link) return null;
    if (link instanceof Element) {
      const href = safeToastHref(link.getAttribute('href') || '');
      const text = (link.textContent || '').trim();
      return href && text ? {href, text} : null;
    }
    if (typeof link === 'object') {
      const href = safeToastHref(link.href || '');
      const text = typeof link.text === 'string' ? link.text.trim() : '';
      return href && text ? {href, text} : null;
    }
    return null;
  }

  function toastDedupKey(kind, title, message, link) {
    return `${kind}\0${title}\0${message}\0${link?.href || ''}\0${link?.text || ''}`;
  }

  function extractFlash(el) {
    const rawKind = el.dataset.valueKey || (el.id.startsWith('flash-') ? el.id.slice(6) : '');
    const kind = TOAST_KINDS.includes(rawKind) ? rawKind : 'info';
    const messageEl = el.querySelector('[data-flash-message]');
    if (!messageEl) return null;
    const linkEl = messageEl.querySelector('a[href]');
    const link = serializeToastLink(linkEl);
    let message = messageEl.textContent.trim();
    if (link && message.endsWith(link.text)) {
      message = message.slice(0, -link.text.length).trim();
    }
    if (!message) return null;
    const title = el.querySelector('p.font-semibold')?.textContent.trim() || '';
    const clearEvent = el.hasAttribute('data-local-flash') ? '' : (el.dataset.event || 'clear-flash');
    const clearKey = el.dataset.valueKey || kind;
    return {
      flashId: el.id || `flash-${kind}`,
      kind,
      title,
      message,
      link,
      autoDismiss: el.dataset.hook === 'FlashAutoDismiss',
      clearEvent,
      clearKey,
    };
  }

  function attachBinding(el, binding) {
    if (!binding) return;
    let list = toastBindings.get(el);
    if (!list) {
      list = [];
      toastBindings.set(el, list);
    }
    const existing = list.find((b) => b.sourceId === binding.sourceId && b.flashId === binding.flashId);
    if (existing) {
      existing.win = binding.win;
      existing.event = binding.event;
      existing.key = binding.key;
    } else {
      list.push(binding);
    }
  }

  function removeToastElement(el) {
    if (!el || !el.isConnected || el.dataset.dismissing === 'true') return;
    el.dataset.dismissing = 'true';
    transition(el, false).then(() => {
      el.remove();
      scheduleToastAlignment();
    });
  }

  function clearBindings(sourceId, flashId = '', exceptKey = '') {
    const outlet = document.getElementById('live-feedback')?.querySelector('[data-local-flash-outlet]');
    if (!outlet) return;
    for (const node of [...outlet.querySelectorAll('[data-flash]')]) {
      if (exceptKey && node.dataset.toastKey === exceptKey) continue;
      const list = toastBindings.get(node);
      if (!list) continue;
      const next = list.filter((b) => b.sourceId !== sourceId || (flashId && b.flashId !== flashId));
      if (next.length === list.length) continue;
      if (next.length) toastBindings.set(node, next);
      else {
        toastBindings.delete(node);
        if (node.dataset.forwarded === 'true') removeToastElement(node);
      }
    }
  }

  function clearFrameBindings(win, keepSourceId = '') {
    const outlet = document.getElementById('live-feedback')?.querySelector('[data-local-flash-outlet]');
    if (!outlet) return;
    for (const node of [...outlet.querySelectorAll('[data-flash]')]) {
      const list = toastBindings.get(node);
      if (!list) continue;
      const next = list.filter((b) => b.win !== win || (keepSourceId && b.sourceId === keepSourceId));
      if (next.length === list.length) continue;
      if (next.length) toastBindings.set(node, next);
      else {
        toastBindings.delete(node);
        if (node.dataset.forwarded === 'true') removeToastElement(node);
      }
    }
  }

  function pruneClosedFrameBindings() {
    const outlet = document.getElementById('live-feedback')?.querySelector('[data-local-flash-outlet]');
    if (!outlet) return;
    const liveWindows = new Set([...document.querySelectorAll('iframe')].map((f) => f.contentWindow).filter(Boolean));
    for (const node of [...outlet.querySelectorAll('[data-flash]')]) {
      const list = toastBindings.get(node);
      if (!list) continue;
      const next = list.filter((b) => {
        try { return !b.win.closed && liveWindows.has(b.win); } catch { return false; }
      });
      if (next.length === list.length) continue;
      if (next.length) toastBindings.set(node, next);
      else {
        toastBindings.delete(node);
        if (node.dataset.forwarded === 'true') removeToastElement(node);
      }
    }
  }

  function showLocalFlash({kind = 'info', title = '', message = '', link = null, autoDismiss = null, binding = null, forwarded = false, modal = null, form = null} = {}) {
    const normalizedKind = TOAST_KINDS.includes(kind) ? kind : 'info';
    const text = String(message || '').trim();
    if (!text) return false;
    const heading = String(title || '').trim();
    const safeLink = serializeToastLink(link);
    const dedupKey = toastDedupKey(normalizedKind, heading, text, safeLink);

    const pageGroup = document.getElementById('flash-group');
    if (!modal && !form && pageGroup && !isToastDelegated()) {
      for (const node of pageGroup.querySelectorAll('[data-flash]:not([hidden]):not([data-dismissing="true"])')) {
        const info = extractFlash(node);
        if (info && toastDedupKey(info.kind, info.title, info.message, info.link) === dedupKey) {
          attachBinding(node, binding);
          return true;
        }
      }
    }

    const region = document.getElementById('live-feedback');
    const template = region?.querySelector(`[data-local-flash-template="${normalizedKind}"]`);
    const outlet = modal || form || region?.querySelector('[data-local-flash-outlet]');
    if (!template || !outlet) return false;

    for (const node of outlet.querySelectorAll('[data-flash]:not([hidden]):not([data-dismissing="true"])')) {
      if (node.dataset.toastKey === dedupKey) {
        attachBinding(node, binding);
        return true;
      }
    }

    const fragment = template.content.cloneNode(true);
    const el = fragment.firstElementChild;
    if (!el) return false;
    el.removeAttribute('id');
    el.dataset.toastKey = dedupKey;
    if (forwarded && binding) el.dataset.forwarded = 'true';
    if (autoDismiss === false && el.dataset.hook === 'FlashAutoDismiss') {
      delete el.dataset.hook;
      delete el.dataset.autoDismissMs;
    }
    const textEl = el.querySelector('[data-flash-message]');
    if (heading && textEl) {
      const titleEl = document.createElement('p');
      titleEl.className = 'font-semibold';
      titleEl.textContent = heading;
      textEl.before(titleEl);
    }
    if (textEl) {
      textEl.textContent = text;
      if (safeLink) {
        const anchor = document.createElement('a');
        anchor.href = safeLink.href;
        anchor.className = 'underline underline-offset-2';
        anchor.textContent = safeLink.text;
        textEl.append(' ', anchor);
      }
    }
    attachBinding(el, binding);
    if (modal || form) {
      if (modal) modal.replaceChildren(el);
      else {
        form.querySelector(':scope > [data-local-flash]')?.remove();
        form.prepend(el);
      }
      el.scrollIntoView({block: 'nearest'});
    } else {
      outlet.append(el);
      scheduleToastAlignment();
    }
    return true;
  }

  function postToastToHost(host, payload) {
    try {
      host.postMessage({type: TOAST_SHOW, sourceId: frameSourceId, ...payload}, location.origin);
      return true;
    } catch {
      return false;
    }
  }

  function syncToastFallback() {
    if (!document.querySelector('[data-framed="true"]')) return;
    const delegated = isToastDelegated();
    for (const rail of document.querySelectorAll('.ui-toast-rail')) {
      if (delegated) rail.removeAttribute('data-toast-fallback');
      else rail.setAttribute('data-toast-fallback', 'true');
    }
  }

  function syncForwardedFlashes() {
    const host = framedHost();
    if (!host) return;
    const modalOwnsFlash = Boolean(document.querySelector('dialog:modal[data-owns-flash]'));
    const present = new Set();
    const group = document.getElementById('flash-group');
    if (group) {
      for (const node of group.querySelectorAll('[data-flash]:not([data-connection]):not([data-updating])')) {
        const info = extractFlash(node);
        if (!info) continue;
        present.add(info.flashId);
        if (node.hidden) continue;
        if (modalOwnsFlash && (node.id === 'flash-error' || node.id === 'flash-info')) continue;
        const sig = `${info.kind}\0${info.title}\0${info.message}\0${info.link?.href || ''}\0${info.link?.text || ''}\0${info.clearEvent}\0${info.clearKey}`;
        if (dismissedFlashes.get(info.flashId) === sig) continue;
        dismissedFlashes.delete(info.flashId);
        if (forwardedFlashes.get(info.flashId) === sig) continue;
        forwardedFlashes.set(info.flashId, sig);
        postToastToHost(host, info);
      }
    }
    for (const flashId of [...forwardedFlashes.keys()]) {
      if (present.has(flashId)) continue;
      forwardedFlashes.delete(flashId);
      dismissedFlashes.delete(flashId);
      try {
        host.postMessage({type: TOAST_CLEAR, sourceId: frameSourceId, flashId}, location.origin);
      } catch { /* host gone */ }
    }
    for (const flashId of [...dismissedFlashes.keys()]) {
      if (!present.has(flashId)) dismissedFlashes.delete(flashId);
    }
  }

  const reducedMotion = () => matchMedia('(prefers-reduced-motion: reduce)').matches;

  function emit(el, event, detail = {}) {
    el.dispatchEvent(new CustomEvent('bilibi:event', {bubbles: true, detail: {event, ...detail}}));
  }

  // The show/hide motion: 300ms in, 200ms out, rising
  // from below on a phone and scaling from 95% on larger screens.
  function transition(el, entering) {
    if (reducedMotion() || !el.animate) return Promise.resolve();
    const wide = matchMedia('(min-width: 640px)').matches;
    const away = {opacity: 0, transform: wide ? 'scale(0.95)' : 'translateY(1rem)'};
    const rest = {opacity: 1, transform: 'none'};
    const animation = el.animate(entering ? [away, rest] : [rest, away], {
      duration: entering ? 300 : 200,
      easing: entering ? 'ease-out' : 'ease-in',
    });
    return animation.finished.catch(() => {});
  }

  function reveal(el) {
    if (!el.hidden) return;
    el.hidden = false;
    scheduleToastAlignment();
    transition(el, true).then(scheduleToastAlignment);
  }

  function conceal(el) {
    if (el.hidden) return;
    transition(el, false).then(() => {
      el.hidden = true;
      delete el.dataset.dismissing;
      scheduleToastAlignment();
    });
  }

  // A connection banner that appears while the drop is on (a dialog opened
  // during an outage) shows at once. A planned stop says so in the neutral
  // banner instead of the error one. Framed workspace tiles skip their own
  // rail banners because the outer shell owns the connection banner once.
  function applyConnection(el) {
    if (isToastDelegated() && el.closest('.ui-toast-rail')) return;
    if (disconnected && !updating) reveal(el);
    else conceal(el);
  }

  function applyUpdating(el) {
    if (isToastDelegated() && el.closest('.ui-toast-rail')) return;
    if (updating) reveal(el);
    else conceal(el);
  }

  window.addEventListener('bilibi:disconnected', () => {
    disconnected = true;
    document.querySelectorAll('[data-connection]').forEach(applyConnection);
  });
  window.addEventListener('bilibi:updating', () => {
    updating = true;
    document.querySelectorAll('[data-updating]').forEach(applyUpdating);
  });
  window.addEventListener('bilibi:connected', () => {
    disconnected = false;
    updating = false;
    document.querySelectorAll('[data-connection]').forEach(applyConnection);
    document.querySelectorAll('[data-updating]').forEach(applyUpdating);
  });

  // Dismissing a flash hides it immediately (0ms optimistic) and tells the
  // server (or source workspace tile) to forget it. A connection banner or
  // browser-owned preference flash only hides; neither is server state.
  function dismissFlash(el) {
    if (el.hidden || el.dataset.dismissing === 'true') return;
    el.dataset.dismissing = 'true';
    if (!el.hasAttribute('data-connection') && !el.hasAttribute('data-updating') && !el.hasAttribute('data-local-flash')) {
      emit(el, el.dataset.event || 'clear-flash', {key: el.dataset.valueKey, passive: true});
    }
    const bindings = toastBindings.get(el);
    if (bindings) {
      toastBindings.delete(el);
      for (const b of bindings) {
        if (!b.event) continue;
        try {
          b.win.postMessage({
            type: TOAST_DISMISS,
            sourceId: b.sourceId,
            flashId: b.flashId,
            event: b.event,
            key: b.key,
          }, location.origin);
        } catch { /* iframe gone */ }
      }
    }
    if (el.hasAttribute('data-local-flash')) {
      transition(el, false).then(() => {
        el.remove();
        scheduleToastAlignment();
      });
    } else {
      conceal(el);
    }
  }

  document.addEventListener('click', (event) => {
    const flash = event.target.closest('[data-flash]');
    if (flash) dismissFlash(flash);
  });

  // A native POST can leave its page visible while the browser navigates.
  // Only take the guard after validation, without disabling named submitters.
  const posting = new Set();
  function releasePost(form) {
    if (posting.delete(form)) {
      form.removeAttribute('aria-busy');
      settle(form);
    }
  }
  window.addEventListener('pageshow', () => posting.forEach(releasePost));
  window.addEventListener('submit', (event) => {
    const form = event.target;
    if (event.defaultPrevented || form.dataset.event || form.method !== 'post' || form.target) return;
    if (posting.has(form)) {
      event.preventDefault();
      return;
    }
    posting.add(form);
    form.setAttribute('aria-busy', 'true');
    setTimeout(() => releasePost(form), 10000);
  });

  // A submitting action link uses the same Origin/CSRF boundary as a form.
  // The owner returns an HTTP redirect; normal navigation then mounts that page.
  document.addEventListener('click', async (event) => {
    const link = event.target.closest('a[data-method]');
    if (!link || event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    if (link.getAttribute('aria-busy') === 'true') return;
    const destination = new URL(link.dataset.to || link.href, location.href);
    if (destination.origin !== location.origin) return;
    const csrf = link.closest('[data-csrf]')?.dataset.csrf || document.querySelector('input[name=csrf]')?.value;
    link.setAttribute('aria-busy', 'true');
    try {
      const response = await fetch(destination, {method: link.dataset.method.toUpperCase(), headers: {'X-CSRF-Token': csrf || ''}, credentials: 'same-origin'});
      if (!response.ok) throw new Error('The request could not be sent. Try again.');
      location.assign(response.url);
    } catch (error) {
      let status = document.getElementById('action-link-status');
      if (!status) { status = document.createElement('p'); status.id = 'action-link-status'; status.setAttribute('role', 'alert'); link.after(status); }
      status.textContent = error.message;
      link.removeAttribute('aria-busy');
    }
  });

  // A control that names data-working shows that label, disabled and
  // aria-busy, from the click until the server replies. Deferred one task so the transport and a form submit
  // still see the enabled control; settle() restores it when a reply patches
  // the control in place. A submit button whose form fails the browser's own
  // constraint validation raises no submit and gets no reply, so it stays
  // enabled.
  const workingTimers = new WeakMap();
  const workingNodes = new WeakMap();
  document.addEventListener('click', (event) => {
    const button = event.target.closest('button[data-working]');
    if (!button || button.disabled) return;
    const form = button.form;
    if (form && button.type === 'submit' && !form.noValidate && !form.checkValidity()) return;
    const timer = setTimeout(() => {
      workingTimers.delete(button);
      if (!button.isConnected || button.disabled) return;
      workingNodes.set(button, [...button.childNodes]);
      button.dataset.workingFrom = button.textContent;
      button.textContent = button.dataset.working;
      button.disabled = true;
      button.setAttribute('aria-busy', 'true');
    }, 0);
    workingTimers.set(button, timer);
  });

  function settle(root = document) {
    // A local transport refusal can settle during the click/submit itself,
    // before the deferred working label. Cancel it so refusal cannot leave
    // the button disabled forever waiting for a reply that will never arrive.
    const pending = [...root.querySelectorAll('button[data-working]')];
    if (root instanceof Element && root.matches('button[data-working]')) pending.unshift(root);
    for (const button of pending) {
      clearTimeout(workingTimers.get(button));
      workingTimers.delete(button);
    }
    const buttons = [...root.querySelectorAll('button[data-working-from]')];
    if (root instanceof Element && root.matches('button[data-working-from]')) buttons.unshift(root);
    for (const button of buttons) {
      const nodes = workingNodes.get(button);
      if (nodes) {
        workingNodes.delete(button);
        button.replaceChildren(...nodes);
      } else {
        button.textContent = button.dataset.workingFrom;
      }
      delete button.dataset.workingFrom;
      button.disabled = false;
      button.removeAttribute('aria-busy');
    }
  }

  // ---- Modal ---------------------------------------------------------------
  // Gives the server-rendered <dialog> real modal semantics. The server decides
  // whether a dialog exists: it renders the element while the workflow it hosts
  // is in progress and removes it when that workflow ends. The browser owns the
  // rest -- the top layer, an inert page behind, focus containment and Escape --
  // through showModal(). This hook bridges the two: it promotes the dialog on
  // mount, forwards every close request, and returns focus to the control that
  // opened the dialog once the server has removed it.
  //
  // The opener cannot be read from document.activeElement alone: a browser that
  // does not focus a <button> on click leaves focus on <body>. One capture-phase
  // pointerdown listener records the control the user activated instead. It is
  // armed here because the click that opens the first dialog of a page session
  // lands before any dialog exists to mount a hook. A key press forgets it, and
  // each dialog consumes it, so an old click cannot claim a dialog later opened
  // from the keyboard.
  const ACTIVATION_TARGETS = 'button, a[href], [tabindex]';
  let lastActivated = null;

  function safeReturnTo(value) {
    if (!value || !value.startsWith('/') || value.startsWith('//')) return null;
    const target = URL.parse(value, location.origin);
    if (!target || target.origin !== location.origin || target.pathname.startsWith('//')) return null;
    if (target.pathname === location.pathname) return null;
    return target.pathname + target.search + target.hash;
  }

  // A page opened via an AddToMenu link carries `?drop=...&return_to=...`.
  // Capture the return address as the page opens, before live mount
  // canonicalizes the URL, so cancelling that initial review dialog returns to
  // the source list.
  const dropReturn = (query) => (query.has('drop') ? safeReturnTo(query.get('return_to')) : null);
  let dropReturnTo = dropReturn(new URL(location.href).searchParams);

  document.addEventListener('pointerdown', ({target}) => {
    lastActivated = target instanceof Element ? target.closest(ACTIVATION_TARGETS) : null;
  }, true);
  document.addEventListener('keydown', () => { lastActivated = null; }, true);

  hooks.Modal = {
    mounted() {
      this.opener = this.openerFrom(lastActivated) || this.openerFrom(document.activeElement);
      lastActivated = null;
      this.dropReturnTo = !this.opener && dropReturnTo ? dropReturnTo : null;
      dropReturnTo = null;

      // The server renders `open` so a later patch never strips the attribute
      // and closes the dialog under the user. An open non-modal dialog cannot
      // be promoted in place, so it is reopened as modal before anything paints.
      if (this.el.open) this.el.close();
      this.el.showModal();
      // A confirmation starts on Cancel even when its body contains a reason field.
      if (this.el.getAttribute('role') === 'alertdialog') {
        const cancel = Array.from(this.el.querySelectorAll('button[data-event]'))
          .find(button => button.dataset.event === this.el.dataset.cancel);
        if (cancel) cancel.focus();
      }

      // Clicking Cancel or the header Close button on a drop-opened review
      // dialog returns directly to the source list instead of stranding the
      // person on the target page.
      this.el.addEventListener('click', (event) => {
        if (!this.dropReturnTo) return;
        const cancel = this.el.getAttribute('data-cancel');
        if (!cancel) return;
        const button = event.target instanceof Element ? event.target.closest('button[data-event]') : null;
        if (!button || button.dataset.event !== cancel) return;
        event.preventDefault();
        event.stopPropagation();
        this.returnToOrigin();
      }, true);

      // Escape asks to close. The dialog stays open until the server removes
      // it, so there is one source of truth for whether the workflow is live.
      this.el.addEventListener('cancel', (event) => {
        event.preventDefault();
        this.requestClose();
      });
      // A close the browser refuses to cancel (a repeated Escape) or a script
      // close still tells the server, so the two cannot disagree for long.
      this.el.addEventListener('close', () => {
        if (!this.el.open) this.requestClose();
      });
    },

    updated() {
      // Moving a retained dialog during a patch drops it out of the top layer.
      // Restore modality without losing the reason field's focus or draft.
      if (this.el.open && !this.el.matches(':modal')) {
        const focused = this.el.contains(document.activeElement) ? document.activeElement : null;
        this.el.close();
        this.el.showModal();
        if (focused) focused.focus();
      }
    },

    destroyed() {
      const opener = this.opener;
      if (opener && opener.isConnected && typeof opener.focus === 'function') opener.focus();
    },

    openerFrom(candidate) {
      if (!candidate || candidate === document.body) return null;
      if (!candidate.isConnected || this.el.contains(candidate)) return null;
      return typeof candidate.focus === 'function' ? candidate : null;
    },

    returnToOrigin() {
      const destination = this.dropReturnTo;
      if (!destination) return;
      this.dropReturnTo = null;
      if (window.self !== window.top) location.replace(destination);
      else location.assign(destination);
    },

    requestClose() {
      if (this.dropReturnTo) {
        this.returnToOrigin();
        return;
      }
      const cancel = this.el.getAttribute('data-cancel');
      if (cancel) this.emit(cancel);
    },
  };

  // ---- TabStrip ------------------------------------------------------------
  // Keeps a tab strip on one line. Tabs that do not fit scroll inside the strip
  // instead of widening the page. The edge buttons are a pointer affordance:
  // they stay out of tab order, and focusing a tab scrolls it clear of the edge
  // that would cover it. The buttons and the fade exist only while a tab
  // actually sits outside the strip.
  const EDGE = 24;

  hooks.TabStrip = {
    mounted() {
      this.scroller = this.el.querySelector('[data-tab-scroller]');
      this.start = this.el.querySelector("[data-tab-scroll='start']");
      this.end = this.el.querySelector("[data-tab-scroll='end']");
      this.revealed = false;
      this.lastWidth = this.el.clientWidth;

      this.onScroll = () => this.sync();
      this.onFocus = (event) => {
        const tab = event.target.closest('[data-tab]');
        if (!tab || !this.scroller.contains(tab)) return;
        this.reveal(tab);
      };
      // A click would focus the button and drop the tabs out of the next Tab
      // press. Preventing the mousedown focus keeps keyboard order on the tabs.
      this.onMouseDown = (event) => {
        const button = event.target.closest('[data-tab-scroll]');
        if (button && this.el.contains(button)) event.preventDefault();
      };
      this.onClick = (event) => {
        const button = event.target.closest('[data-tab-scroll]');
        if (!button || !this.el.contains(button)) return;
        const target = findNeighbor(this.scroller, button.dataset.tabScroll === 'start' ? 'start' : 'end');
        if (target) this.reveal(target);
        else this.sync();
      };

      this.scroller.addEventListener('scroll', this.onScroll, {passive: true});
      this.el.addEventListener('focusin', this.onFocus);
      this.el.addEventListener('mousedown', this.onMouseDown);
      this.el.addEventListener('click', this.onClick);

      this.resize = new ResizeObserver(() => {
        const width = this.el.clientWidth;
        if (!this.revealed || width !== this.lastWidth) {
          this.lastWidth = width;
          this.revealed = this.revealCurrent();
        } else {
          this.sync();
        }
      });
      this.resize.observe(this.el);
      this.resize.observe(this.scroller);

      this.revealed = this.revealCurrent();
    },

    updated() {
      this.lastWidth = this.el.clientWidth;
      this.revealed = this.revealCurrent();
    },

    destroyed() {
      this.resize.disconnect();
    },

    reveal(tab) {
      if (!laidOut(this.scroller)) {
        this.sync();
        return false;
      }
      // Showing or hiding the edge scroll buttons changes scroller.clientWidth,
      // so re-seat the tab until the buttons and scroll position settle.
      for (let i = 0; i < 3; i++) {
        const startHidden = this.start.hidden;
        const endHidden = this.end.hidden;
        const before = this.scroller.scrollLeft;
        revealTab(this.scroller, tab);
        this.sync();
        if (
          this.start.hidden === startHidden &&
          this.end.hidden === endHidden &&
          Math.abs(this.scroller.scrollLeft - before) < 1
        ) {
          break;
        }
      }
      return true;
    },

    revealCurrent() {
      const current = this.scroller.querySelector("[aria-current='page']");
      if (current) return this.reveal(current);
      this.sync();
      return laidOut(this.scroller);
    },

    sync() {
      paint(this.el, this.scroller, this.start, this.end);
    },
  };

  const laidOut = (scroller) => scroller.clientWidth > 0 && scroller.scrollWidth > 0;
  const span = (scroller, tab) => {
    const start = tab.offsetParent === scroller ? tab.offsetLeft : tab.offsetLeft - scroller.offsetLeft;
    return {start, end: start + tab.offsetWidth};
  };

  function view(scroller) {
    return {
      start: scroller.scrollLeft + EDGE,
      end: scroller.scrollLeft + scroller.clientWidth - EDGE,
      max: Math.max(0, scroller.scrollWidth - scroller.clientWidth),
    };
  }

  function revealTab(scroller, tab) {
    if (!laidOut(scroller)) return;
    const box = span(scroller, tab);
    const visible = view(scroller);
    if (box.start < visible.start) {
      scroller.scrollLeft = Math.max(0, box.start - EDGE);
    } else if (box.end > visible.end) {
      scroller.scrollLeft = Math.min(visible.max, box.end - scroller.clientWidth + EDGE);
    }
  }

  function findNeighbor(scroller, toward) {
    if (!laidOut(scroller)) return null;
    const visible = view(scroller);
    const tabs = [...scroller.querySelectorAll('[data-tab]')];
    return toward === 'end'
      ? tabs.find((tab) => span(scroller, tab).end > visible.end + 1)
      : [...tabs].reverse().find((tab) => span(scroller, tab).start < visible.start - 1);
  }

  const fadeEnd = 'linear-gradient(to left, transparent, #000 1.25rem)';
  const fadeStart = 'linear-gradient(to right, transparent, #000 1.25rem)';
  const fadeBoth = 'linear-gradient(to right, transparent, #000 1.25rem, #000 calc(100% - 1.25rem), transparent)';

  function paint(strip, scroller, start, end) {
    if (!laidOut(scroller)) {
      if (!start.hidden) start.hidden = true;
      if (!end.hidden) end.hidden = true;
      mask(scroller, '');
      return;
    }
    const overflow = scroller.scrollWidth > strip.clientWidth + 1;
    const max = scroller.scrollWidth - scroller.clientWidth;
    const showStart = overflow && scroller.scrollLeft > 1;
    const showEnd = overflow && scroller.scrollLeft < max - 1;
    if (start.hidden !== !showStart) start.hidden = !showStart;
    if (end.hidden !== !showEnd) end.hidden = !showEnd;
    mask(scroller, showStart && showEnd ? fadeBoth : showStart ? fadeStart : showEnd ? fadeEnd : '');
  }

  function mask(scroller, value) {
    if (scroller.style.maskImage !== value) scroller.style.maskImage = value;
    if (scroller.style.webkitMaskImage !== value) scroller.style.webkitMaskImage = value;
  }

  // ---- FlashAutoDismiss ----------------------------------------------------
  // Dismisses a transient flash after the delay the server wrote on it. The
  // flash group attaches this hook only to success messages; info, warning and
  // error never carry it, so nothing a person must act on can disappear on a
  // timer. A timed dismissal and a clicked one leave the same state behind.
  hooks.FlashAutoDismiss = {
    mounted() {
      // Framed workspace tiles forward flashes to the outer shell, which owns
      // the single auto-dismiss timer and notifies the tile on dismiss.
      if (isToastDelegated() && this.el.closest('.ui-toast-rail')) return;
      this.delay = Number(this.el.dataset.autoDismissMs);
      if (!(this.delay > 0)) return;
      this.timer = setTimeout(() => {
        this.timer = null;
        dismissFlash(this.el);
      }, this.delay);
    },

    destroyed() {
      clearTimeout(this.timer);
    },
  };

  hooks.RecordBackLink = {
    apply() {
      const fallback = new URL(this.el.dataset.backHref, location.href);
      const value = new URL(location.href).searchParams.get('return_to');
      let href = this.el.dataset.backHref;
      if (value && value.startsWith('/') && !value.startsWith('//')) {
        const target = URL.parse(value, location.origin);
        if (target?.origin === location.origin && fallback.origin === location.origin && target.pathname === fallback.pathname && !target.pathname.startsWith('//')) {
          href = target.pathname + target.search;
        }
      }
      if (this.el.getAttribute('href') !== href) this.el.setAttribute('href', href);
    },
    // While the page holds unsaved changes it marks the link
    // `data-asking-event`: a plain click raises that event, carrying the
    // link's `href`, so the page asks before leaving. A modified click opens a new tab and loses nothing.
    ask(event) {
      const asking = this.el.dataset.askingEvent;
      if (!asking || event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      event.preventDefault();
      this.emit(asking, {href: this.el.getAttribute('href')});
    },
    mounted() {
      this.onClick = (event) => this.ask(event);
      this.el.addEventListener('click', this.onClick);
      this.apply();
    },
    updated() { this.apply(); },
    destroyed() { this.el.removeEventListener('click', this.onClick); },
  };

  // ---- ScrollMore --------------------------------------------------------
  // Shows a hint over a bounded scroll box while more content sits below its
  // visible edge, so a list that cuts a row never hides the rest silently.
  // The hint overlays the list and takes no height, so showing it cannot
  // change the scroll size it measures.
  hooks.ScrollMore = {
    mounted() {
      this.onScroll = () => this.sync();
      this.resize = new ResizeObserver(() => this.sync());
      this.bind();
      this.sync();
    },

    updated() {
      this.bind();
      this.sync();
    },

    destroyed() {
      if (this.list) this.list.removeEventListener('scroll', this.onScroll);
      if (this.resize) this.resize.disconnect();
    },

    bind() {
      const list = this.el.querySelector('[data-scroll-more]');
      if (list === this.list) return;
      if (this.list) {
        this.list.removeEventListener('scroll', this.onScroll);
        this.resize?.unobserve(this.list);
      }
      this.list = list;
      if (this.list) {
        this.list.addEventListener('scroll', this.onScroll, {passive: true});
        this.resize?.observe(this.list);
      }
    },

    sync() {
      const hint = this.el.querySelector('[data-scroll-more-hint]');
      if (!this.list || !hint) return;
      const more = this.list.scrollHeight - this.list.scrollTop - this.list.clientHeight > 1;
      if (hint.hidden !== !more) hint.hidden = !more;
    },
  };

  // ---- Hook lifecycle ------------------------------------------------------
  // `fresh` collects the hooks mounted in one pass so a patch that inserts a
  // control never follows its `mounted` with an `updated` for the same change.
  function mount(el, fresh) {
    if (instances.has(el)) return;
    const hook = hooks[el.dataset.hook];
    if (!hook) return;
    const instance = Object.create(hook);
    instance.el = el;
    instance.hookName = el.dataset.hook;
    instance.emit = (event, detail) => emit(el, event, detail);
    instances.set(el, instance);
    if (fresh) fresh.add(el);
    if (instance.mounted) instance.mounted();
  }

  function scan(root, fresh) {
    if (root.nodeType !== Node.ELEMENT_NODE) return;
    const matching = (selector, visit) => {
      if (root.matches(selector)) visit(root);
      root.querySelectorAll(selector).forEach(visit);
    };
    matching('[data-hook]', (el) => mount(el, fresh));
    matching('[data-connection]', applyConnection);
    matching('[data-updating]', applyUpdating);
  }

  function sweep() {
    for (const [el, instance] of instances) {
      // A patch can also drop or rename an element's data-hook in place.
      if (el.isConnected && el.dataset.hook === instance.hookName) continue;
      instances.delete(el);
      if (instance.destroyed) instance.destroyed();
    }
  }

  // One pass over mutation records: mount what arrived, destroy what left, then
  // call `updated` once per hook whose subtree changed. The live patcher adds
  // the hooks whose attributes it rewrote, which the observer does not watch,
  // and drains the observer first so the two never report the same patch twice.
  function process(records, touched = []) {
    const fresh = new Set();
    const patched = new Set(touched);
    let removed = false;
    for (const record of records) {
      record.addedNodes.forEach((node) => scan(node, fresh));
      if (record.removedNodes.length) removed = true;
      const owner = record.target.nodeType === Node.ELEMENT_NODE ? record.target : record.target.parentElement;
      const hooked = owner && owner.closest('[data-hook]');
      if (hooked) patched.add(hooked);
    }
    if (removed || touched.length || touched.size) sweep();
    // A patch can add data-hook to an element already on the page (a secret
    // becoming stored); the patcher reports it, and it mounts here.
    for (const el of patched) if (!instances.has(el) && el.isConnected) mount(el, fresh);
    for (const el of patched) {
      if (fresh.has(el)) continue;
      const instance = instances.get(el);
      if (instance && instance.updated && el.isConnected) instance.updated();
    }
    const initialHost = framedHost();
    if (initialHost) {
      try {
        initialHost.postMessage({type: TOAST_CLEAR, sourceId: frameSourceId, replaceFrame: true}, location.origin);
      } catch { /* host gone */ }
    }
    syncToastFallback();
    adoptToasts();
    if (isToastDelegated()) syncForwardedFlashes();
    else pruneClosedFrameBindings();
    scheduleToastAlignment();
  }

  const observer = new MutationObserver((records) => process(records));

  // The page flash and the browser-owned outlet share the same bottom-right
  // rail (templates/feedback.html). Lift the local rail above the page rail's
  // height so two messages never paint over each other.
  let toastFrame = 0;
  function alignToastRails() {
    const local = document.getElementById('live-feedback');
    if (!local) return;
    const page = document.getElementById('flash-group');
    const height = page ? Math.ceil(page.getBoundingClientRect().height) : 0;
    local.style.bottom = height
      ? `calc(2rem + env(safe-area-inset-bottom) + ${height}px + 0.5rem)`
      : '';
    local.style.top = '';
  }
  function scheduleToastAlignment() {
    if (toastFrame) return;
    toastFrame = requestAnimationFrame(() => {
      toastFrame = 0;
      alignToastRails();
    });
  }

  function adoptToasts() {
    const redirect = document.getElementById('flash-redirect');
    if (!redirect) return;
    const host = framedHost();
    for (const node of [...redirect.querySelectorAll('[data-flash]:not([data-connection]):not([data-updating])')]) {
      if (node.closest('template') || node.hidden) continue;
      const info = extractFlash(node);
      if (!info) continue;
      if (host) {
        postToastToHost(host, {...info, flashId: '', clearEvent: '', clearKey: ''});
      } else {
        showLocalFlash({
          kind: info.kind,
          title: info.title,
          message: info.message,
          link: info.link,
          autoDismiss: info.autoDismiss,
        });
      }
    }
    redirect.remove();
  }

  function handleToastMessage(event) {
    if (event.origin !== location.origin) return;
    const data = event.data;
    if (!data || typeof data !== 'object') return;

    if (data.type === TOAST_DISMISS) {
      if (event.source !== window.parent || data.sourceId !== frameSourceId) return;
      const flashId = typeof data.flashId === 'string' ? data.flashId : '';
      const eventName = typeof data.event === 'string' && EVENT_NAME.test(data.event) ? data.event : '';
      const key = typeof data.key === 'string' ? data.key : '';
      const el = flashId ? document.getElementById(flashId) : null;
      if (flashId && forwardedFlashes.has(flashId)) {
        dismissedFlashes.set(flashId, forwardedFlashes.get(flashId));
      }
      if (el) {
        el.hidden = true;
        if (eventName) emit(el, eventName, {key});
      }
      return;
    }

    if (data.type !== TOAST_SHOW && data.type !== TOAST_CLEAR) return;
    const sourceId = typeof data.sourceId === 'string' ? data.sourceId : '';
    const flashId = typeof data.flashId === 'string' ? data.flashId : '';
    if (data.type === TOAST_CLEAR && !data.replaceFrame) {
      if (sourceId) clearBindings(sourceId, flashId);
      return;
    }
    if (!event.source || event.source === window) return;
    const fromChild = [...document.querySelectorAll('iframe')].some((frame) => frame.contentWindow === event.source);
    if (!fromChild) return;

    if (data.type === TOAST_CLEAR) {
      if (sourceId) clearFrameBindings(event.source, sourceId);
      return;
    }

    const normalizedKind = TOAST_KINDS.includes(data.kind) ? data.kind : 'info';
    const text = String(data.message || '').trim();
    const heading = String(data.title || '').trim();
    const safeLink = serializeToastLink(data.link);
    const dedupKey = text ? toastDedupKey(normalizedKind, heading, text, safeLink) : '';
    if (sourceId && flashId) clearBindings(sourceId, flashId, dedupKey);
    const clearEvent = typeof data.clearEvent === 'string' && EVENT_NAME.test(data.clearEvent) ? data.clearEvent : '';
    const clearKey = typeof data.clearKey === 'string' ? data.clearKey : '';
    const binding = sourceId && flashId
      ? {win: event.source, sourceId, flashId, event: clearEvent, key: clearKey}
      : null;
    showLocalFlash({
      kind: normalizedKind,
      title: heading,
      message: text,
      link: safeLink,
      autoDismiss: typeof data.autoDismiss === 'boolean' ? data.autoDismiss : null,
      binding,
      forwarded: Boolean(binding),
    });
  }

  window.addEventListener('message', handleToastMessage);

  function start() {
    window.addEventListener('pagehide', () => {
      const host = framedHost();
      if (!host) return;
      try {
        host.postMessage({type: TOAST_CLEAR, sourceId: frameSourceId, flashId: ''}, location.origin);
      } catch { /* host gone */ }
    });
    const initialHost = framedHost();
    if (initialHost) {
      try {
        initialHost.postMessage({type: TOAST_CLEAR, sourceId: frameSourceId, replaceFrame: true}, location.origin);
      } catch { /* host gone */ }
    }
    syncToastFallback();
    adoptToasts();
    if (isToastDelegated()) syncForwardedFlashes();
    alignToastRails();
    window.addEventListener('resize', scheduleToastAlignment);
    document.addEventListener('click', (event) => {
      if (event.target?.closest?.('[data-print-button]')) {
        event.preventDefault();
        window.print();
      }
    });
    scan(document.documentElement);
    observer.observe(document.documentElement, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['aria-current'],
    });
  }

  window.BilibiUI = {
    emit,
    settle,
    isToastDelegated,
    // live.js is about to put the page asked for at `href` in place of this
    // one: what a loaded document reads from its address is read again, and a
    // click on the page being left opens none of the new page's dialogs.
    opening(href) {
      dropReturnTo = dropReturn(new URL(href).searchParams);
      lastActivated = null;
      for (const instance of instances.values()) instance.opening?.();
    },
    // The live patcher reports the hooks whose attributes or subtree it rewrote.
    patched(touched) {
      process(observer.takeRecords(), touched);
    },
    // A browser-raised message in the shared flash outlet (forwarded to the
    // outer shell's single bottom-right rail when running inside a framed tile);
    // success clears itself, error and info stay until closed.
    flash(kind, message, options = {}) {
      const normalizedKind = TOAST_KINDS.includes(kind) ? kind : 'info';
      const text = String(message || '').trim();
      if (!text) return false;
      // The page behind an open dialog is inert, including its toast rail.
      const modal = normalizedKind === 'error' && (document.activeElement?.closest('dialog:modal')
        ?.querySelector('[data-modal-error]') || document.querySelector('dialog:modal [data-modal-error]'));
      const host = framedHost();
      const form = options.form?.isConnected ? options.form : null;
      if (host && !modal && !form) {
        return postToastToHost(host, {
          flashId: '',
          kind: normalizedKind,
          title: typeof options.title === 'string' ? options.title : '',
          message: text,
          link: serializeToastLink(options.link),
          autoDismiss: typeof options.autoDismiss === 'boolean' ? options.autoDismiss : normalizedKind === 'success',
          clearEvent: '',
          clearKey: '',
        });
      }
      return showLocalFlash({
        modal, form,
        kind: normalizedKind,
        title: typeof options.title === 'string' ? options.title : '',
        message: text,
        link: options.link || null,
        autoDismiss: typeof options.autoDismiss === 'boolean' ? options.autoDismiss : null,
      });
    },
    registerHook(name, hook) {
      hooks[name] = hook;
      document.querySelectorAll(`[data-hook="${name}"]`).forEach((el) => mount(el));
    },
  };

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start);
  else start();
})();
