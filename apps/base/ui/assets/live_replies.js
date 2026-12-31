  // Part of the one function live.js opens: busy state, step-up drafts and replies.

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
    // A worksheet's untouched rows are no draft: they follow the server.
    const texts = [...form.querySelectorAll('textarea[name]')]
      .filter((field) => !field.hasAttribute('data-grid-form-rows') || field.value !== field.defaultValue)
      .map((field) => [field.name, field.value]);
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
        window.BilibiUI?.patched(form.querySelectorAll('[data-hook]'));
        if (form.hasAttribute('data-change')) sendChange(form);
      }
    }
    forgetStepUpDraft();
  }

  // ---- Replies -------------------------------------------------------------
  function preserve(form, id) {
    preservedForms.set(form, Math.max(preservedForms.get(form) || 0, id));
  }

  function showError(message, form = null) {
    if (showFlash('error', message, form)) return;
    feedback.setAttribute('role', 'alert');
    feedback.textContent = message;
  }

  // Render through the shared flash outlet (which forwards to the outer shell's
  // single toast rail when running inside a framed workspace tile).
  // False where the document has no flash group.
  function showFlash(kind, message, form = null) {
    if (window.BilibiUI?.flash) return Boolean(window.BilibiUI.flash(kind, message, {form}));
    const region = document.getElementById('live-feedback');
    const template = region?.querySelector(`[data-local-flash-template="${kind}"]`);
    const outlet = region?.querySelector('[data-local-flash-outlet]');
    if (!template || !outlet) return false;
    const flash = template.content.cloneNode(true);
    const root = flash.firstElementChild;
    if (root) root.removeAttribute('id');
    const text = flash.querySelector('[data-flash-message]');
    text.textContent = message;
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
      // A preserved form keeps its own error until a complete reply replaces the draft.
      showError(message.message, entry?.form?.matches(draftSelector) ? entry.form : null);
      if (message.clear && message.target && !['app', 'page', 'shell'].includes(message.target)) {
        // A refused panel keeps an empty anchor so the parent stays usable.
        const placeholder = document.createElement('div');
        placeholder.id = message.target;
        const current = document.getElementById(message.target);
        if (current) {
          const slot = current.closest(slotSelector);
          current.replaceWith(placeholder);
          if (slot) markPanel(slot);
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

