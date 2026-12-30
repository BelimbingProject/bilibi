  // Part of the one function live.js opens: the intent sources.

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

