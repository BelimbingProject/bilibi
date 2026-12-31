  // Part of the one function live.js opens: the keyed DOM patch, focus and scroll.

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
    const panel = slot.parentElement;
    if (panel?.matches('[data-section-id], [data-widget-id]')) panel.classList.toggle('ui-panel-empty', empty);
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
    if (following(from) && dirty(from)) {
      follow(from);
      touch(from, context);
    }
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
  // patches, so only hidden companions need help. A worksheet's cells are a
  // view of its rows field, which alone says whether a form's rows changed.
  function dirty(control) {
    if (control.hasAttribute('data-grid-cell')) return false;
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

