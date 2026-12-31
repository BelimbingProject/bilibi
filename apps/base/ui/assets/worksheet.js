// Browser half of `base/ui` Worksheet (`src/worksheet.rs`,
// `templates/worksheet.html`). Gives document-line tables spreadsheet
// speed: in-cell editing (including auto-growing multi-line textareas),
// Tab/Enter/Arrow navigation, Shift+Enter/Alt+Enter newlines, Undo/Redo
// snapshot stack (Ctrl+Z / Ctrl+Shift+Z), Duplicate/Delete toolbar
// actions, Ctrl+D row duplication, multi-row TSV paste from Excel/Google
// Sheets, inline arithmetic (`=12*45`), 0ms live computed columns &
// summary totals, and serialized background auto-save. A worksheet in a
// form (`[data-grid-form-rows]`) keeps its rows in that hidden field for the
// form's own submit and sends nothing itself.
(function () {
  // Half away from zero, like `bilibi_locale::money`. Rounding works on the
  // decimal digits, so 67 x 0.015 (1.0049999999999999 as a double) gives 1.01.
  function roundTo(value, places) {
    if (!Number.isFinite(value)) return NaN;
    const shift = (n, by) => {
      const [digits, exponent = '0'] = String(n).split('e');
      return Number(`${digits}e${Number(exponent) + by}`);
    };
    const rounded = shift(Math.round(shift(Number(Math.abs(value).toPrecision(15)), places)), -places);
    return value < 0 && rounded ? -rounded : rounded;
  }

  // Safe recursive-descent arithmetic evaluator (+, -, *, /, parentheses,
  // numeric literals and variable lookup). Zero eval/Function usage.
  function evalExpr(expr, vars) {
    if (!expr || typeof expr !== 'string') return NaN;
    const src = expr.trim().replace(/^=/, '');
    if (!src) return NaN;
    let i = 0;
    const len = src.length;
    const skip = () => { while (i < len && /\s/.test(src[i])) i += 1; };

    function parseAdd() {
      let left = parseMul();
      while (true) {
        skip();
        if (src[i] === '+') { i += 1; left += parseMul(); }
        else if (src[i] === '-') { i += 1; left -= parseMul(); }
        else break;
      }
      return left;
    }

    function parseMul() {
      let left = parseUnary();
      while (true) {
        skip();
        if (src[i] === '*') { i += 1; left *= parseUnary(); }
        else if (src[i] === '/') {
          i += 1;
          const right = parseUnary();
          left = right === 0 ? 0 : left / right;
        } else break;
      }
      return left;
    }

    function parseUnary() {
      skip();
      if (src[i] === '+') { i += 1; return parseUnary(); }
      if (src[i] === '-') { i += 1; return -parseUnary(); }
      return parsePrimary();
    }

    function parsePrimary() {
      skip();
      if (src[i] === '(') {
        i += 1;
        const val = parseAdd();
        skip();
        if (src[i] === ')') i += 1;
        return val;
      }
      const start = i;
      if (/[0-9.]/.test(src[i] || '')) {
        while (i < len && /[0-9.]/.test(src[i])) i += 1;
        return Number(src.slice(start, i));
      }
      if (/[A-Za-z_]/.test(src[i] || '')) {
        while (i < len && /[A-Za-z0-9_]/.test(src[i])) i += 1;
        const name = src.slice(start, i);
        const v = vars && Object.prototype.hasOwnProperty.call(vars, name) ? vars[name] : 0;
        return Number.isFinite(v) ? v : 0;
      }
      return NaN;
    }

    const result = parseAdd();
    skip();
    return i === len && Number.isFinite(result) ? result : NaN;
  }

  // Same convention as `bilibi_locale::money` (apps/base/locale/src/money.rs):
  // comma thousands groups, a period decimal point, ASCII digits. The browser
  // locale is never consulted. A comma counts as grouping only inside groups
  // of three (1,234 or 1,234.50). A comma decimal such as 12,50 is left as
  // typed so the server can refuse it, and it is not turned into 1250.
  function ungroupValidCommas(text) {
    const trimmed = String(text).trim();
    if (!trimmed.includes(',')) return {ok: true, value: trimmed};
    let out = '';
    for (let i = 0; i < trimmed.length;) {
      const match = /^-?\d{1,3}(?:,\d{3})+(?:\.\d+)?/.exec(trimmed.slice(i));
      const token = match ? match[0] : '';
      const after = i + token.length;
      const boundaryBefore = i === 0 || !/[\d.]/.test(trimmed[i - 1]);
      const boundaryAfter = after >= trimmed.length || !/[\d.]/.test(trimmed[after]);
      if (token && boundaryBefore && boundaryAfter) {
        out += token.replace(/,/g, '');
        i = after;
        continue;
      }
      if (trimmed[i] === ',') return {ok: false, value: trimmed};
      out += trimmed[i];
      i += 1;
    }
    return {ok: true, value: out};
  }

  function parseNumber(text) {
    if (typeof text !== 'string') return 0;
    const grouped = ungroupValidCommas(text);
    if (!grouped.ok) return NaN;
    const cleaned = grouped.value;
    if (!cleaned) return 0;
    if (/^[=+\-*/().0-9\s]+$/.test(cleaned)) {
      const evaluated = evalExpr(cleaned, null);
      if (Number.isFinite(evaluated)) return evaluated;
    }
    const n = Number(cleaned);
    return Number.isFinite(n) ? n : 0;
  }

  function groupThousands(whole) {
    return whole.replace(/\B(?=(\d{3})+$)/g, ',');
  }

  function formatNumber(value, decimals, grouping = true) {
    const num = Number.isFinite(value) ? value : 0;
    const dp = Math.max(0, Math.min(6, Number.isFinite(decimals) ? Math.trunc(decimals) : 2));
    const fixed = Math.abs(num).toFixed(dp);
    const dot = fixed.indexOf('.');
    const whole = dot === -1 ? fixed : fixed.slice(0, dot);
    const fraction = dot === -1 ? '' : fixed.slice(dot + 1);
    const grouped = grouping ? groupThousands(whole) : whole;
    let out = fraction ? `${grouped}.${fraction}` : grouped;
    if (num < 0 && !/^0(?:\.0+)?$/.test(fixed)) out = `-${out}`;
    return out;
  }

  // An editable cell's own value is what gets saved, so showing it must not
  // change it: every typed digit stays, `least` places only pad with zeros.
  // With `asEntered`, only commas and padding are added. Returns null when the
  // text is not a plain decimal.
  function formatTyped(text, least, grouping = true, asEntered = false) {
    const match = /^([+-]?)(\d*)(\.?)(\d*)$/.exec(text);
    if (!match || !(match[2] || match[4])) return null;
    if (asEntered) {
      const kept = match[4].padEnd(least, '0');
      return `${match[1]}${grouping ? groupThousands(match[2]) : match[2]}${kept ? `.${kept}` : match[3]}`;
    }
    const whole = match[2].replace(/^0+(?=\d)/, '') || '0';
    const fraction = match[4].replace(/0+$/, '').padEnd(least, '0');
    const sign = match[1] === '-' && /[1-9]/.test(whole + fraction) ? '-' : '';
    return `${sign}${grouping ? groupThousands(whole) : whole}${fraction ? `.${fraction}` : ''}`;
  }

  // What a number cell holds, without grouping commas. A sum such as
  // `=12.5/1000` becomes its result, rounded only to places the column
  // declares (ten otherwise, which drops binary float noise). Null means it
  // cannot be read: leave the text as typed, so the server can refuse it.
  function cellNumber(text, col, least) {
    const {ok, value} = ungroupValidCommas(text);
    if (!ok) return null;
    if (!value.startsWith('=') && !/[+\-*/()]/.test(value.slice(1))) return value;
    const places = col?.decimals ?? null;
    const result = roundTo(evalExpr(value, null), places === null ? 10 : Math.min(20, places));
    // `String` writes a small result with an exponent.
    const written = places !== null ? result.toFixed(Math.min(20, places))
      : Math.abs(result) < 1e-6 ? result.toFixed(10) : String(result);
    return formatTyped(written, least, false);
  }

  function normalizeRowMeta(meta) {
    if (!meta || typeof meta !== 'object' || Array.isArray(meta)) return null;
    const keys = Object.keys(meta)
      .filter((k) => k !== '__proto__' && k !== 'constructor' && k !== 'prototype' && typeof meta[k] === 'string')
      .sort();
    if (keys.length === 0) return null;
    const out = {};
    for (const k of keys) out[k] = meta[k];
    return out;
  }

  function readRowMeta(tr) {
    const raw = tr?.getAttribute?.('data-row-meta');
    if (!raw) return null;
    try {
      return normalizeRowMeta(JSON.parse(raw));
    } catch {
      return null;
    }
  }

  function writeRowMeta(tr, meta) {
    if (!tr) return;
    const clean = normalizeRowMeta(meta);
    if (clean) {
      tr.setAttribute('data-row-meta', JSON.stringify(clean));
    } else {
      tr.removeAttribute('data-row-meta');
    }
  }

  const CELL_SELECTOR = '[data-grid-cell]';
  const MAX_HISTORY = 50;

  const Worksheet = {
    mounted() {
      this.readConfig();
      this.saveTimer = null;
      this.historyTimer = null;
      this.inFlight = null;
      this.uncertain = false;
      this.revision = this.el.dataset.gridRevision;
      this.selfMutating = false;
      this.activeRow = null;
      this.activeColKey = null;
      this.toolbarEl = null;
      this.colFormats = {};
      this.sel = {mode: 'none', r1: -1, c1: -1, r2: -1, c2: -1};
      this.draggingSel = null;
      this.lastSavedJson = '';
      this.history = [];
      this.historyIdx = -1;

      this.onDocMouseMove = (e) => this.handleDocMouseMove(e);
      this.onDocMouseUp = () => this.handleDocMouseUp();
      this.onCopy = (e) => this.handleCopy(e);
      this.onToolbarClick = (e) => this.handleClick(e);
      this.onToolbarMouseDown = (e) => this.handleMouseDown(e);

      if (!this.readonly) {
        this.beforeNavigation = ({detail}) => {
          if (this.saveTimer || this.inFlight) detail.waitUntil(this.saveNow());
        };
        window.addEventListener('bilibi:before-navigation', this.beforeNavigation);
        this.releaseDraft = window.BilibiLive?.hold(() => !!(this.saveTimer || this.inFlight || this.uncertain));
        this.onInput = (e) => this.handleInput(e);
        this.onKeyDown = (e) => this.handleKeyDown(e);
        this.onFocusIn = (e) => this.handleFocusIn(e);
        this.onFocusOut = (e) => this.handleFocusOut(e);
        this.onPaste = (e) => this.handlePaste(e);
        this.onClick = (e) => this.handleClick(e);
        this.onMouseDown = (e) => this.handleMouseDown(e);

        // Bind on this.el (never a cached tbody) so listeners survive any
        // DOM patch or iframe/tile navigation cleanly.
        this.el.addEventListener('input', this.onInput);
        this.el.addEventListener('change', this.onInput);
        this.el.addEventListener('keydown', this.onKeyDown);
        this.el.addEventListener('focusin', this.onFocusIn);
        this.el.addEventListener('focusout', this.onFocusOut);
        this.el.addEventListener('paste', this.onPaste);
        this.el.addEventListener('click', this.onClick);
        this.el.addEventListener('mousedown', this.onMouseDown);
      } else {
        this.onClick = (e) => this.handleClick(e);
        this.onMouseDown = (e) => this.handleMouseDown(e);
        this.el.addEventListener('click', this.onClick);
        this.el.addEventListener('mousedown', this.onMouseDown);
      }
      document.addEventListener('mousemove', this.onDocMouseMove);
      document.addEventListener('mouseup', this.onDocMouseUp);
      document.addEventListener('copy', this.onCopy);

      this.dockToolbar();
      this.formatAllNumericCells();
      this.autoGrowAll();
      this.recalcAll();
      const initial = JSON.stringify(this.collectRows());
      this.lastSavedJson = initial;
      this.history = [initial];
      this.historyIdx = 0;
      const field = this.formField();
      if (field) {
        // The field's text while it holds the server's rows; null once edited.
        this.unedited = field.defaultValue;
        // A draft restored before this mount is already in the field.
        this.followFormRows();
        // A reset puts the field and cells back without patching the sheet.
        this.onFormReset = () => setTimeout(() => this.updated());
        this.form = field.form;
        this.form?.addEventListener('reset', this.onFormReset);
      }
      this.updateToolbar();
    },

    readConfig() {
      this.columns = JSON.parse(this.el.dataset.columns || '[]');
      this.summary = JSON.parse(this.el.dataset.summary || '[]');
      this.currency = this.el.dataset.currency || '';
      this.places = Number(this.el.dataset.places || '2');
      this.saveEvent = this.el.dataset.saveEvent || '';
      this.readonly = this.el.dataset.readonly === 'true';
      this.minRows = Number(this.el.dataset.minRows || '0');
      this.maxRows = Number(this.el.dataset.maxRows || '100');
      this.editableCols = this.columns.filter((c) => c.kind !== 'computed');
    },

    updated() {
      if (this.selfMutating) return;
      this.readConfig();
      this.dockToolbar();
      this.followFormRows();
      this.formatAllNumericCells();
      this.autoGrowAll();
      this.recalcAll();
      this.applySelection();
      this.updateToolbar();
    },

    destroyed() {
      if (this.saveTimer) clearTimeout(this.saveTimer);
      if (this.historyTimer) clearTimeout(this.historyTimer);
      document.removeEventListener('mousemove', this.onDocMouseMove);
      document.removeEventListener('mouseup', this.onDocMouseUp);
      document.removeEventListener('copy', this.onCopy);
      this.toolbarObserver?.disconnect();
      this.form?.removeEventListener('reset', this.onFormReset);
      if (this.toolbarEl) {
        this.toolbarEl.removeEventListener('click', this.onToolbarClick);
        this.toolbarEl.removeEventListener('mousedown', this.onToolbarMouseDown);
      }
      if (this.onInput) {
        window.removeEventListener('bilibi:before-navigation', this.beforeNavigation);
        this.releaseDraft?.();
        this.el.removeEventListener('input', this.onInput);
        this.el.removeEventListener('change', this.onInput);
        this.el.removeEventListener('keydown', this.onKeyDown);
        this.el.removeEventListener('focusin', this.onFocusIn);
        this.el.removeEventListener('focusout', this.onFocusOut);
        this.el.removeEventListener('paste', this.onPaste);
      }
      if (this.onClick) {
        this.el.removeEventListener('click', this.onClick);
        this.el.removeEventListener('mousedown', this.onMouseDown);
      }
    },

    // `colFormats` holds only what the person set on the toolbar, so a column
    // follows the sheet when its currency changes.
    colFormat(colKey) {
      if (this.colFormats[colKey]) return this.colFormats[colKey];
      const col = this.columns.find((c) => c.key === colKey);
      const decimals = col?.kind === 'number' ? this.padding(col) : col?.decimals ?? this.places;
      return {decimals, grouping: true};
    },

    // A number cell pads only to places its column declares, and no further
    // than the currency's.
    padding(col) {
      return Math.min(this.places, col?.decimals ?? 0);
    },

    // Dock the sheet toolbar into the enclosing Card's title bar when present.
    dockToolbar() {
      if (this.readonly) return;
      const inline = this.el.querySelector('[data-grid-toolbar]');
      const cardActions = this.el.closest('[data-card]')?.querySelector('[data-card-actions]');
      if (!this.toolbarEl && inline) {
        this.toolbarEl = inline;
        this.toolbarEl.addEventListener('click', this.onToolbarClick);
        this.toolbarEl.addEventListener('mousedown', this.onToolbarMouseDown);
        // The live patcher matches unkeyed siblings by position. Leave a
        // slot when docking or a reply replaces the table (and newer edits)
        // with the toolbar before it reaches the browser-owned tbody.
        if (cardActions) {
          const slot = inline.cloneNode(false);
          slot.hidden = true;
          inline.before(slot);
          // A refusal or unrelated update can patch just the header.
          this.toolbarObserver = new MutationObserver(() => {
            if (this.el.isConnected && !inline.isConnected) this.dockToolbar();
          });
          this.toolbarObserver.observe(cardActions, {childList: true});
        }
      }
      if (this.toolbarEl && cardActions && this.toolbarEl.parentElement !== cardActions) {
        this.withLocalMutation(() => {
          cardActions.appendChild(this.toolbarEl);
        });
      }
    },

    body() {
      return this.el.querySelector('[data-grid-body]');
    },

    statusEl() {
      return (this.toolbarEl || this.el).querySelector('[data-grid-status]');
    },

    rows() {
      const b = this.body();
      return b ? [...b.querySelectorAll('tr[data-grid-row]')] : [];
    },

    realRows() {
      return this.rows().filter((tr) => !tr.hasAttribute('data-grid-ghost'));
    },

    ghostRow() {
      return this.body()?.querySelector('tr[data-grid-ghost]') || null;
    },

    withLocalMutation(fn) {
      this.selfMutating = true;
      try {
        return fn();
      } finally {
        queueMicrotask(() => {
          this.selfMutating = false;
        });
      }
    },

    setText(el, text) {
      if (el && el.textContent !== text) {
        this.withLocalMutation(() => {
          el.textContent = text;
        });
      }
    },

    setStatus(text, retry = false) {
      this.setText(this.statusEl(), text);
      const button = (this.toolbarEl || this.el).querySelector('[data-grid-action="retry"]');
      if (button) button.hidden = !retry;
    },

    autoGrow(el) {
      if (!el || el.tagName !== 'TEXTAREA') return;
      el.style.height = 'auto';
      if (el.scrollHeight > 0) {
        el.style.height = `${el.scrollHeight}px`;
      }
    },

    autoGrowAll() {
      const b = this.body();
      if (!b) return;
      // Every height is read before any is written: one layout for the whole
      // sheet, where a layout per cell made a 200-row paste take seconds.
      const cells = [...b.querySelectorAll('textarea[data-grid-cell]')];
      for (const ta of cells) ta.style.height = 'auto';
      const heights = cells.map((ta) => ta.scrollHeight);
      cells.forEach((ta, i) => {
        if (heights[i] > 0) ta.style.height = `${heights[i]}px`;
      });
    },

    // ---- Undo / Redo snapshot stack ----------------------------------------
    pushHistory() {
      if (this.historyTimer) {
        clearTimeout(this.historyTimer);
        this.historyTimer = null;
      }
      const snap = JSON.stringify(this.collectRows());
      if (this.history[this.historyIdx] === snap) {
        this.updateToolbar();
        return;
      }
      this.history = this.history.slice(0, this.historyIdx + 1);
      this.history.push(snap);
      if (this.history.length > MAX_HISTORY) {
        this.history.shift();
      }
      this.historyIdx = this.history.length - 1;
      this.updateToolbar();
    },

    scheduleHistory(ms = 350) {
      if (this.historyTimer) clearTimeout(this.historyTimer);
      this.historyTimer = setTimeout(() => this.pushHistory(), ms);
    },

    applySnapshot(snapJson) {
      let parsed = [];
      try {
        parsed = JSON.parse(snapJson);
      } catch {
        return;
      }
      this.showRows(parsed);
      this.saveNow();
    },

    showRows(parsed) {
      const b = this.body();
      if (!b) return;
      this.withLocalMutation(() => {
        b.replaceChildren(...parsed.map((row, idx) => this.buildRowElement(row, idx + 1, false)));
      });
      this.syncGhostRow(parsed.length);
      this.activeRow = this.realRows()[0] || null;
      this.clearSelection();
      this.formatAllNumericCells();
      this.autoGrowAll();
      this.recalcAll();
      this.updateToolbar();
    },

    undo() {
      this.pushHistory();
      if (this.historyIdx <= 0) return;
      this.historyIdx -= 1;
      this.applySnapshot(this.history[this.historyIdx]);
    },

    redo() {
      if (this.historyIdx >= this.history.length - 1) return;
      this.historyIdx += 1;
      this.applySnapshot(this.history[this.historyIdx]);
    },

    updateToolbar() {
      if (this.readonly) return;
      const toolbar = this.toolbarEl || this.el.querySelector('[data-grid-toolbar]');
      if (!toolbar) return;
      const real = this.realRows();
      const selectedRows = this.selectedRealRows();
      const hasRowTarget = selectedRows.length > 0 || !!(
        this.activeRow &&
        this.activeRow.isConnected &&
        !this.activeRow.hasAttribute('data-grid-ghost')
      );
      const numericCols = this.selectedNumericCols();
      const setDisabled = (action, disabled) => {
        const btn = toolbar.querySelector(`[data-grid-action="${action}"]`);
        if (btn) btn.disabled = !!disabled;
      };
      setDisabled('undo', this.historyIdx <= 0);
      setDisabled('redo', this.historyIdx >= this.history.length - 1);
      setDisabled('duplicate-row', !hasRowTarget || real.length >= this.maxRows);
      const deleteCount = selectedRows.length > 0 ? selectedRows.length : 1;
      setDisabled('delete-row', !hasRowTarget || real.length - deleteCount < this.minRows);
      setDisabled('toggle-grouping', numericCols.length === 0);
      setDisabled('dec-decimals', numericCols.length === 0);
      setDisabled('inc-decimals', numericCols.length === 0);
      const grpBtn = toolbar.querySelector('[data-grid-action="toggle-grouping"]');
      if (grpBtn) {
        const allGrouped = numericCols.length > 0 && numericCols.every((k) => this.colFormat(k).grouping);
        grpBtn.dataset.active = allGrouped ? 'true' : 'false';
      }
    },

    // ---- Row DOM builder ---------------------------------------------------
    buildRowElement(rowData, indexNum, isGhost) {
      const tr = document.createElement('tr');
      tr.setAttribute('data-grid-row', '');
      if (isGhost) {
        tr.setAttribute('data-grid-ghost', '');
        tr.className = 'bg-surface-sunken/20 hover:bg-surface-muted/30';
      } else {
        tr.className = 'group hover:bg-surface-muted/40';
        writeRowMeta(tr, rowData?._meta);
      }

      const idxTd = document.createElement('td');
      idxTd.className = `align-top ${isGhost ? '' : 'cursor-pointer hover:bg-surface-muted '}border border-line/70 px-1.5 py-1.5 text-center text-xs tabular-nums text-ink-faint select-none`;
      idxTd.setAttribute('data-grid-index', '');
      idxTd.textContent = isGhost ? '+' : String(indexNum);
      tr.appendChild(idxTd);

      this.columns.forEach((col, colIdx) => {
        const td = document.createElement('td');
        td.setAttribute('data-grid-col-idx', String(colIdx));
        td.className = `align-top border border-line/70 p-0 ${col.width_class || ''}`;
        const val = isGhost ? '' : (rowData?.[col.key] ?? '');
        if (col.kind === 'computed') {
          const span = document.createElement('span');
          span.setAttribute('data-grid-computed', col.key);
          span.className = `block px-2.5 py-1.5 text-sm ${isGhost ? 'text-ink-faint/70' : 'text-ink-muted'} ${col.align_right ? 'text-right tabular-nums' : ''}`;
          td.appendChild(span);
        } else if (col.multiline) {
          const ta = document.createElement('textarea');
          ta.rows = 1;
          ta.setAttribute('data-grid-cell', col.key);
          ta.setAttribute('data-cell-kind', 'text');
          ta.setAttribute('data-multiline', 'true');
          ta.value = val;
          ta.placeholder = col.placeholder || '';
          ta.setAttribute('aria-label', isGhost ? `New row ${col.label}` : `${col.label}, row ${indexNum}`);
          ta.autocomplete = 'off';
          ta.className = 'block w-full resize-none overflow-hidden border-0 bg-transparent px-2.5 py-1.5 text-sm leading-snug text-ink placeholder:text-ink-faint/60 focus:bg-surface-muted/70 focus:outline-none focus:ring-1 focus:ring-inset focus:ring-brand-strong/60';
          td.appendChild(ta);
        } else {
          const input = document.createElement('input');
          input.type = 'text';
          input.setAttribute('data-grid-cell', col.key);
          input.setAttribute('data-cell-kind', col.kind === 'number' ? 'number' : 'text');
          input.value = val;
          input.placeholder = col.placeholder || '';
          input.setAttribute('aria-label', isGhost ? `New row ${col.label}` : `${col.label}, row ${indexNum}`);
          input.autocomplete = 'off';
          input.className = `block w-full border-0 bg-transparent px-2.5 py-1.5 text-sm text-ink placeholder:text-ink-faint/60 focus:bg-surface-muted/70 focus:outline-none focus:ring-1 focus:ring-inset focus:ring-brand-strong/60 ${col.align_right ? 'text-right tabular-nums' : ''}`;
          td.appendChild(input);
        }
        tr.appendChild(td);
      });

      return tr;
    },

    // ---- Calculation -------------------------------------------------------
    rowVars(tr) {
      const vars = {};
      for (const col of this.columns) {
        if (col.kind === 'computed') continue;
        const field = tr.querySelector(`[data-grid-cell="${col.key}"]`);
        const raw = field
          ? field.value
          : (tr.querySelector(`[data-grid-computed="${col.key}"]`)?.textContent ?? '');
        vars[col.key] = parseNumber(raw);
      }
      for (const col of this.columns) {
        if (col.kind !== 'computed') continue;
        const stored = this.readonly
          ? tr.querySelector(`[data-grid-computed="${col.key}"]`)?.textContent.trim()
          : '';
        if (!stored && !col.formula) continue;
        // Rounded before a later column or a total uses it, so figures that
        // are shown together add up.
        const val = stored
          ? parseNumber(stored)
          : roundTo(evalExpr(col.formula, vars), col.decimals ?? this.places);
        vars[col.key] = Number.isFinite(val) ? val : 0;
      }
      return vars;
    },

    setTotal(row, text) {
      const dd = this.el.querySelector(`[data-grid-total="${row.id}"]`);
      const prefix = row.emphasize && this.currency ? `${this.currency} ` : '';
      this.setText(dd, `${prefix}${text}`);
    },

    recalcAll() {
      const real = this.realRows();
      const totals = Object.fromEntries(this.summary.map((s) => [s.id, 0]));

      real.forEach((tr, idx) => {
        const num = tr.querySelector('[data-grid-index]');
        this.setText(num, String(idx + 1));
        const vars = this.rowVars(tr);
        for (const col of this.columns) {
          if (col.kind !== 'computed') continue;
          const cell = tr.querySelector(`[data-grid-computed="${col.key}"]`);
          // What was stored is what was agreed: never worked out again.
          if (this.readonly && cell?.textContent.trim()) continue;
          const fmt = this.colFormat(col.key);
          this.setText(cell, formatNumber(vars[col.key] || 0, fmt.decimals, fmt.grouping));
        }
        for (const s of this.summary) {
          if (!s.row_formula) continue;
          const v = evalExpr(s.row_formula, vars);
          // Rounded before it is added, so a total is the sum of its lines.
          if (Number.isFinite(v)) totals[s.id] += roundTo(v, s.decimals ?? this.places);
        }
      });

      for (const s of this.summary) {
        const places = s.decimals ?? this.places;
        if (s.row_formula && !(this.readonly && s.value)) {
          this.setTotal(s, formatNumber(roundTo(totals[s.id] || 0, places), places));
        } else {
          const {ok, value} = ungroupValidCommas(s.value);
          this.setTotal(s, (ok && formatTyped(value, places)) || s.value);
        }
      }
    },

    formatCellText(raw, colKey) {
      const {decimals, grouping} = this.colFormat(colKey);
      const col = this.columns.find((c) => c.key === colKey);
      const held = cellNumber(raw, col, this.padding(col));
      const asEntered = col?.kind === 'number' && col.decimals === null;
      return held === null ? null : formatTyped(held, decimals, grouping, asEntered);
    },

    formatNumericCell(field) {
      if (!field || field.dataset.cellKind !== 'number') return;
      if (document.activeElement === field) return;
      const raw = field.value.trim();
      if (!raw) return;
      const shown = this.formatCellText(raw, field.dataset.gridCell);
      if (shown !== null) field.value = shown;
    },

    formatAllNumericCells() {
      const b = this.body();
      if (!b) return;
      for (const tr of this.realRows()) {
        for (const field of tr.querySelectorAll('[data-grid-cell][data-cell-kind="number"]')) {
          this.formatNumericCell(field);
        }
        if (this.readonly) {
          for (const col of this.columns) {
            if (col.kind !== 'number' && col.kind !== 'computed') continue;
            const span = tr.querySelector(`[data-grid-computed="${col.key}"]`);
            if (!span) continue;
            const raw = span.textContent.trim();
            if (!raw) continue;
            const shown = this.formatCellText(raw, col.key);
            if (shown !== null) this.setText(span, shown);
          }
        }
      }
    },

    // ---- Selection (cells, rows, columns, all) -----------------------------
    clearSelection() {
      this.sel = {mode: 'none', r1: -1, c1: -1, r2: -1, c2: -1};
      this.applySelection();
    },

    normalizedSelection() {
      const real = this.realRows();
      const maxR = real.length - 1;
      const maxC = this.columns.length - 1;
      if (this.sel.mode === 'none' || maxR < 0 || maxC < 0) return null;
      if (this.sel.mode === 'all') return {r1: 0, r2: maxR, c1: 0, c2: maxC};
      if (this.sel.mode === 'rows') {
        return {
          r1: Math.max(0, Math.min(this.sel.r1, this.sel.r2)),
          r2: Math.min(maxR, Math.max(this.sel.r1, this.sel.r2)),
          c1: 0,
          c2: maxC,
        };
      }
      if (this.sel.mode === 'cols') {
        return {
          r1: 0,
          r2: maxR,
          c1: Math.max(0, Math.min(this.sel.c1, this.sel.c2)),
          c2: Math.min(maxC, Math.max(this.sel.c1, this.sel.c2)),
        };
      }
      return {
        r1: Math.max(0, Math.min(this.sel.r1, this.sel.r2)),
        r2: Math.min(maxR, Math.max(this.sel.r1, this.sel.r2)),
        c1: Math.max(0, Math.min(this.sel.c1, this.sel.c2)),
        c2: Math.min(maxC, Math.max(this.sel.c1, this.sel.c2)),
      };
    },

    selectedRealRows() {
      if (this.sel.mode !== 'rows' && this.sel.mode !== 'all') return [];
      const range = this.normalizedSelection();
      if (!range) return [];
      const real = this.realRows();
      return real.slice(range.r1, range.r2 + 1);
    },

    selectedNumericCols() {
      const keys = [];
      const range = this.normalizedSelection();
      if (range) {
        for (let c = range.c1; c <= range.c2; c += 1) {
          const col = this.columns[c];
          if (col && (col.kind === 'number' || col.kind === 'computed')) {
            keys.push(col.key);
          }
        }
      } else if (this.activeColKey) {
        const col = this.columns.find((c) => c.key === this.activeColKey);
        if (col && (col.kind === 'number' || col.kind === 'computed')) {
          keys.push(col.key);
        }
      }
      return keys;
    },

    applySelection() {
      const range = this.normalizedSelection();
      const real = this.realRows();
      const headers = this.el.querySelectorAll('th[data-grid-col-header]');
      headers.forEach((th) => {
        const c = Number(th.dataset.gridColHeader);
        const on = !!(range && (this.sel.mode === 'cols' || this.sel.mode === 'all') && c >= range.c1 && c <= range.c2);
        if (on) th.dataset.selected = 'true';
        else delete th.dataset.selected;
      });
      const corner = this.el.querySelector('th[data-grid-select-all]');
      if (corner) {
        if (this.sel.mode === 'all') corner.dataset.selected = 'true';
        else delete corner.dataset.selected;
      }
      real.forEach((tr, r) => {
        const idxTd = tr.querySelector('td[data-grid-index]');
        const rowSel = !!(range && (this.sel.mode === 'rows' || this.sel.mode === 'all') && r >= range.r1 && r <= range.r2);
        if (idxTd) {
          if (rowSel) idxTd.dataset.selected = 'true';
          else delete idxTd.dataset.selected;
        }
        tr.querySelectorAll('td[data-grid-col-idx]').forEach((td) => {
          const c = Number(td.dataset.gridColIdx);
          const inRange = !!(range && r >= range.r1 && r <= range.r2 && c >= range.c1 && c <= range.c2);
          if (inRange) td.dataset.selected = 'true';
          else delete td.dataset.selected;
        });
      });
      this.updateToolbar();
    },

    adjustFormat(kind) {
      const cols = this.selectedNumericCols();
      if (cols.length === 0) return;
      for (const key of cols) {
        const fmt = this.colFormat(key);
        if (kind === 'toggle-grouping') {
          this.colFormats[key] = {...fmt, grouping: !fmt.grouping};
        } else if (kind === 'inc-decimals') {
          this.colFormats[key] = {...fmt, decimals: Math.min(6, fmt.decimals + 1)};
        } else if (kind === 'dec-decimals') {
          this.colFormats[key] = {...fmt, decimals: Math.max(0, fmt.decimals - 1)};
        }
      }
      this.formatAllNumericCells();
      this.recalcAll();
      this.updateToolbar();
    },

    deleteSelectedRows() {
      const rows = this.selectedRealRows();
      if (rows.length === 0) {
        this.deleteRow(this.activeRow);
        return;
      }
      const real = this.realRows();
      if (real.length - rows.length < this.minRows) return;
      this.withLocalMutation(() => {
        for (const tr of rows) tr.remove();
      });
      this.syncGhostRow(real.length - rows.length);
      this.clearSelection();
      this.activeRow = this.realRows()[0] || null;
      this.recalcAll();
      this.pushHistory();
      this.saveNow();
    },

    clearSelectedCells() {
      const range = this.normalizedSelection();
      if (!range) return false;
      const real = this.realRows();
      let changed = false;
      for (let r = range.r1; r <= range.r2; r += 1) {
        const tr = real[r];
        if (!tr) continue;
        for (let c = range.c1; c <= range.c2; c += 1) {
          const col = this.columns[c];
          if (!col || col.kind === 'computed') continue;
          const field = tr.querySelector(`[data-grid-cell="${col.key}"]`);
          if (field && field.value !== '') {
            field.value = '';
            this.autoGrow(field);
            changed = true;
          }
        }
      }
      if (changed) {
        this.recalcAll();
        this.pushHistory();
        this.saveNow();
      }
      return changed;
    },

    handleCopy(event) {
      const range = this.normalizedSelection();
      if (!range) return;
      const active = document.activeElement;
      // If the user is selecting text inside a single focused input, let native copy run.
      const singleCell = this.sel.mode === 'cells' && range.r1 === range.r2 && range.c1 === range.c2;
      if (singleCell && active && this.el.contains(active) && active.selectionStart !== active.selectionEnd) {
        return;
      }
      const real = this.realRows();
      const lines = [];
      for (let r = range.r1; r <= range.r2; r += 1) {
        const tr = real[r];
        if (!tr) continue;
        const vals = [];
        for (let c = range.c1; c <= range.c2; c += 1) {
          const col = this.columns[c];
          if (!col) continue;
          if (col.kind === 'computed' || this.readonly) {
            const span = tr.querySelector(`[data-grid-computed="${col.key}"]`);
            vals.push((span?.textContent || '').trim());
          } else {
            const field = tr.querySelector(`[data-grid-cell="${col.key}"]`);
            vals.push((field?.value || '').replace(/\n/g, ' '));
          }
        }
        lines.push(vals.join('\t'));
      }
      event.preventDefault();
      event.clipboardData?.setData('text/plain', lines.join('\n'));
    },

    promoteGhost(tr) {
      if (!tr || !tr.hasAttribute('data-grid-ghost')) return;
      const count = this.realRows().length;
      if (count >= this.maxRows) return;
      tr.removeAttribute('data-grid-ghost');
      tr.removeAttribute('data-row-meta');
      tr.classList.remove('bg-surface-sunken/20');
      tr.classList.add('group');
      // Populate defaults on untouched cells of the newly promoted row.
      for (const col of this.editableCols) {
        const field = tr.querySelector(`[data-grid-cell="${col.key}"]`);
        if (field && !field.value && col.default_value) {
          field.value = col.default_value;
          this.autoGrow(field);
        }
      }
      for (const span of tr.querySelectorAll('[data-grid-computed]')) {
        span.classList.remove('text-ink-faint/70');
        span.classList.add('text-ink-muted');
      }
      this.syncGhostRow(count + 1);
      this.updateToolbar();
    },

    // A blank row is an invitation to type a line we can actually save.
    syncGhostRow(count) {
      const ghost = this.ghostRow();
      if (count >= this.maxRows) {
        if (ghost) this.withLocalMutation(() => ghost.remove());
      } else if (!ghost) {
        this.withLocalMutation(() => this.body().appendChild(this.buildRowElement({}, 0, true)));
      }
    },

    // ---- Row actions (toolbar & keyboard) ----------------------------------
    duplicateRow(tr, colKey) {
      if (!tr || !tr.isConnected || tr.hasAttribute('data-grid-ghost')) return;
      const count = this.realRows().length;
      if (count >= this.maxRows) return;
      const clone = tr.cloneNode(true);
      writeRowMeta(clone, readRowMeta(tr));
      const origFields = tr.querySelectorAll(CELL_SELECTOR);
      const cloneFields = clone.querySelectorAll(CELL_SELECTOR);
      origFields.forEach((orig, idx) => {
        if (cloneFields[idx]) cloneFields[idx].value = orig.value;
      });
      this.withLocalMutation(() => {
        tr.after(clone);
      });
      this.syncGhostRow(count + 1);
      this.activeRow = clone;
      this.autoGrowAll();
      this.recalcAll();
      this.pushHistory();
      const target = clone.querySelector(`[data-grid-cell="${colKey || this.editableCols[0]?.key || ''}"]`)
        || clone.querySelector(CELL_SELECTOR);
      target?.focus();
      target?.select?.();
      this.saveNow();
    },

    deleteRow(tr) {
      if (!tr || !tr.isConnected || tr.hasAttribute('data-grid-ghost')) return;
      if (this.realRows().length <= this.minRows) return;
      const real = this.realRows();
      const idx = real.indexOf(tr);
      this.withLocalMutation(() => {
        tr.remove();
      });
      const remaining = this.realRows();
      this.syncGhostRow(remaining.length);
      this.activeRow = remaining[Math.min(idx, remaining.length - 1)] || null;
      this.recalcAll();
      this.pushHistory();
      this.saveNow();
    },

    evaluateNumericCell(field) {
      if (!field || field.dataset.cellKind !== 'number') return;
      const raw = field.value.trim();
      if (!raw) return;
      const col = this.columns.find((c) => c.key === field.dataset.gridCell);
      const held = cellNumber(raw, col, this.padding(col));
      if (held === null) return;
      field.value = held;
      this.formatNumericCell(field);
    },

    // ---- Event handlers ----------------------------------------------------
    handleMouseDown(event) {
      // Prevent toolbar buttons from blurring the active cell before running.
      if (event.target.closest?.('[data-grid-action]')) {
        event.preventDefault();
        return;
      }
      if (event.button !== 0) return;

      const corner = event.target.closest?.('th[data-grid-select-all]');
      if (corner) {
        event.preventDefault();
        this.sel = {mode: 'all', r1: 0, c1: 0, r2: 0, c2: 0};
        this.applySelection();
        return;
      }

      const colHeader = event.target.closest?.('th[data-grid-col-header]');
      if (colHeader) {
        event.preventDefault();
        const c = Number(colHeader.dataset.gridColHeader);
        if (event.shiftKey && this.sel.mode === 'cols') {
          this.sel.c2 = c;
        } else {
          this.sel = {mode: 'cols', r1: 0, c1: c, r2: 0, c2: c};
        }
        this.draggingSel = 'cols';
        this.applySelection();
        return;
      }

      const idxTd = event.target.closest?.('td[data-grid-index]');
      if (idxTd) {
        const tr = idxTd.closest('tr[data-grid-row]');
        if (tr && !tr.hasAttribute('data-grid-ghost')) {
          event.preventDefault();
          const r = this.realRows().indexOf(tr);
          if (r >= 0) {
            if (event.shiftKey && this.sel.mode === 'rows') {
              this.sel.r2 = r;
            } else {
              this.sel = {mode: 'rows', r1: r, c1: 0, r2: r, c2: 0};
            }
            this.activeRow = tr;
            this.draggingSel = 'rows';
            this.applySelection();
          }
          return;
        }
      }

      const td = event.target.closest?.('td[data-grid-col-idx]');
      if (td) {
        const tr = td.closest('tr[data-grid-row]');
        if (tr && !tr.hasAttribute('data-grid-ghost')) {
          const r = this.realRows().indexOf(tr);
          const c = Number(td.dataset.gridColIdx);
          if (r >= 0 && Number.isFinite(c)) {
            if (event.shiftKey && this.sel.r1 >= 0 && this.sel.c1 >= 0) {
              event.preventDefault();
              this.sel = {mode: 'cells', r1: this.sel.r1, c1: this.sel.c1, r2: r, c2: c};
            } else {
              this.sel = {mode: 'cells', r1: r, c1: c, r2: r, c2: c};
              this.draggingSel = 'cells';
            }
            this.applySelection();
          }
        }
      }
    },

    handleDocMouseMove(event) {
      if (!this.draggingSel) return;
      const el = document.elementFromPoint(event.clientX, event.clientY);
      if (!el || !this.el.contains(el)) return;
      if (this.draggingSel === 'rows') {
        const tr = el.closest?.('tr[data-grid-row]');
        if (tr && !tr.hasAttribute('data-grid-ghost')) {
          const r = this.realRows().indexOf(tr);
          if (r >= 0 && r !== this.sel.r2) {
            this.sel.r2 = r;
            this.applySelection();
          }
        }
      } else if (this.draggingSel === 'cols') {
        const th = el.closest?.('th[data-grid-col-header]');
        const td = el.closest?.('td[data-grid-col-idx]');
        const c = th ? Number(th.dataset.gridColHeader) : td ? Number(td.dataset.gridColIdx) : -1;
        if (c >= 0 && c !== this.sel.c2) {
          this.sel.c2 = c;
          this.applySelection();
        }
      } else if (this.draggingSel === 'cells') {
        const td = el.closest?.('td[data-grid-col-idx]');
        const tr = td?.closest('tr[data-grid-row]');
        if (td && tr && !tr.hasAttribute('data-grid-ghost')) {
          const r = this.realRows().indexOf(tr);
          const c = Number(td.dataset.gridColIdx);
          if (r >= 0 && Number.isFinite(c) && (r !== this.sel.r2 || c !== this.sel.c2)) {
            this.sel.r2 = r;
            this.sel.c2 = c;
            this.applySelection();
          }
        }
      }
    },

    handleDocMouseUp() {
      this.draggingSel = null;
    },

    handleFocusIn(event) {
      const field = event.target.closest?.(CELL_SELECTOR);
      if (!field) return;
      if (field.dataset.cellKind === 'number' && field.value.includes(',')) {
        const grouped = ungroupValidCommas(field.value);
        if (grouped.ok) field.value = grouped.value;
      }
      field.dataset.prevValue = field.value;
      this.activeRow = field.closest('tr[data-grid-row]');
      this.activeColKey = field.dataset.gridCell || null;
      const r = this.realRows().indexOf(this.activeRow);
      const c = this.columns.findIndex((col) => col.key === this.activeColKey);
      if (r >= 0 && c >= 0 && !this.draggingSel) {
        this.sel = {mode: 'cells', r1: r, c1: c, r2: r, c2: c};
        this.applySelection();
      } else {
        this.updateToolbar();
      }
    },

    handleInput(event) {
      const field = event.target.closest?.(CELL_SELECTOR);
      if (!field) return;
      this.autoGrow(field);
      const tr = field.closest('tr[data-grid-row]');
      if (tr?.hasAttribute('data-grid-ghost') && field.value.trim() !== '') {
        this.promoteGhost(tr);
      }
      this.recalcAll();
      this.scheduleHistory(350);
      this.scheduleSave(450);
    },

    handleFocusOut(event) {
      if (this.selfMutating) return;
      const field = event.target.closest?.(CELL_SELECTOR);
      if (!field || !field.isConnected) return;
      this.evaluateNumericCell(field);
      this.recalcAll();
      this.pushHistory();
      this.scheduleSave(80);
    },

    handleKeyDown(event) {
      const field = event.target.closest?.(CELL_SELECTOR);
      if (!field) return;
      const isTextarea = field.tagName === 'TEXTAREA';
      const tr = field.closest('tr[data-grid-row]');
      const allRows = this.rows();
      const rowIdx = allRows.indexOf(tr);
      const colKey = field.dataset.gridCell;
      const colIdx = this.editableCols.findIndex((c) => c.key === colKey);
      const mod = event.ctrlKey || event.metaKey;

      if (mod && event.key.toLowerCase() === 'z') {
        event.preventDefault();
        if (event.shiftKey) this.redo();
        else this.undo();
        return;
      }

      if (mod && event.key.toLowerCase() === 'y') {
        event.preventDefault();
        this.redo();
        return;
      }

      if (event.key === 'Escape') {
        event.preventDefault();
        if (field.dataset.prevValue !== undefined) {
          field.value = field.dataset.prevValue;
          this.autoGrow(field);
          this.recalcAll();
          this.writeFormRows(true);
        }
        this.clearSelection();
        return;
      }

      if ((event.key === 'Delete' || event.key === 'Backspace') && this.sel.mode !== 'none') {
        const range = this.normalizedSelection();
        const isMulti = range && (range.r1 !== range.r2 || range.c1 !== range.c2);
        if (this.sel.mode === 'rows') {
          event.preventDefault();
          this.deleteSelectedRows();
          return;
        }
        if (isMulti || this.sel.mode === 'cols' || this.sel.mode === 'all') {
          event.preventDefault();
          this.clearSelectedCells();
          return;
        }
      }

      if (mod && event.key.toLowerCase() === 'd') {
        event.preventDefault();
        this.duplicateRow(tr, colKey);
        return;
      }

      if (event.key === 'Enter') {
        if (isTextarea && event.shiftKey) {
          // Native Shift+Enter inserts a newline inside the cell.
          return;
        }
        if (isTextarea && event.altKey) {
          // Excel-style Alt+Enter inserts a newline at the caret.
          event.preventDefault();
          const start = field.selectionStart ?? field.value.length;
          const end = field.selectionEnd ?? field.value.length;
          field.value = `${field.value.slice(0, start)}\n${field.value.slice(end)}`;
          field.selectionStart = field.selectionEnd = start + 1;
          this.autoGrow(field);
          if (tr?.hasAttribute('data-grid-ghost') && field.value.trim() !== '') {
            this.promoteGhost(tr);
          }
          this.recalcAll();
          this.scheduleHistory(350);
          this.writeFormRows(true);
          this.scheduleSave(450);
          return;
        }
        event.preventDefault();
        this.evaluateNumericCell(field);
        this.recalcAll();
        this.pushHistory();
        const nextRow = allRows[rowIdx + 1] || this.ghostRow();
        const nextField = nextRow?.querySelector(`[data-grid-cell="${colKey}"]`);
        if (nextField) {
          nextField.focus();
          nextField.select?.();
        }
        this.saveNow();
        return;
      }

      if (event.key === 'ArrowDown') {
        if (isTextarea && field.value.slice(field.selectionEnd ?? field.value.length).includes('\n')) {
          return;
        }
        event.preventDefault();
        this.evaluateNumericCell(field);
        this.recalcAll();
        const nextRow = allRows[rowIdx + 1] || this.ghostRow();
        const nextField = nextRow?.querySelector(`[data-grid-cell="${colKey}"]`);
        if (nextField) {
          nextField.focus();
          nextField.select?.();
        }
        return;
      }

      if (event.key === 'ArrowUp') {
        if (isTextarea && field.value.slice(0, field.selectionStart ?? 0).includes('\n')) {
          return;
        }
        event.preventDefault();
        this.evaluateNumericCell(field);
        this.recalcAll();
        const prevRow = allRows[rowIdx - 1];
        const prevField = prevRow?.querySelector(`[data-grid-cell="${colKey}"]`);
        if (prevField) {
          prevField.focus();
          prevField.select?.();
        }
        return;
      }

      if (event.key === 'Tab') {
        this.evaluateNumericCell(field);
        this.recalcAll();
        // Let native Tab handle movement unless wrapping onto a fresh ghost row.
        if (!event.shiftKey && colIdx === this.editableCols.length - 1 && rowIdx === allRows.length - 1) {
          const ghost = this.ghostRow();
          if (ghost && ghost === tr && field.value.trim() !== '') {
            this.promoteGhost(tr);
          }
        }
      }
    },

    handlePaste(event) {
      const field = event.target.closest?.(CELL_SELECTOR);
      if (!field) return;
      const text = (event.clipboardData?.getData('text/plain') || '').replace(/\r\n?/g, '\n');
      // If pasting plain multi-line text (no tabs) into a multiline textarea,
      // let native paste put all lines into that single cell.
      if (!text.includes('\t') && (field.tagName === 'TEXTAREA' || !text.includes('\n'))) {
        if (field.tagName === 'TEXTAREA') {
          queueMicrotask(() => this.autoGrow(field));
        }
        return;
      }

      event.preventDefault();
      if (!text.trim()) return;
      // A spreadsheet ends the block with a newline. Keep blank rows inside
      // the block so later values stay aligned with their intended lines.
      const pastedRows = text.replace(/\n$/, '').split('\n').map((line) => line.split('\t'));
      const startRow = this.rows().indexOf(field.closest('tr[data-grid-row]'));
      const startCol = this.editableCols.findIndex((c) => c.key === field.dataset.gridCell);
      if (startRow < 0 || startCol < 0) return;

      // Check every line before changing any cells or promoting the blank row.
      const rowsLeft = this.maxRows - startRow;
      const colsLeft = this.editableCols.length - startCol;
      if (pastedRows.length > rowsLeft) {
        registry.flash('error', rowsLeft === 1 ? 'Paste one row here.' : `Paste up to ${rowsLeft} rows here.`);
        return;
      }
      if (pastedRows.some((line) => line.length > colsLeft)) {
        registry.flash('error', colsLeft === 1 ? 'Paste one column here.' : `Paste up to ${colsLeft} columns here.`);
        return;
      }

      const existing = this.realRows();
      if (startRow + pastedRows.length > existing.length) this.syncGhostRow(existing.length);
      pastedRows.forEach((line, r) => {
        const tr = existing[startRow + r] || this.ghostRow();
        this.promoteGhost(tr);
        line.forEach((value, c) => {
          const col = this.editableCols[startCol + c];
          const target = tr.querySelector(`[data-grid-cell="${col.key}"]`);
          target.value = value.trim();
        });
      });

      this.autoGrowAll();
      this.formatAllNumericCells();
      this.recalcAll();
      this.pushHistory();
      this.saveNow();
    },

    handleClick(event) {
      const actionBtn = event.target.closest?.('[data-grid-action]');
      if (actionBtn && !actionBtn.disabled) {
        const action = actionBtn.dataset.gridAction;
        if (action === 'retry') this.saveNow();
        else if (action === 'undo') this.undo();
        else if (action === 'redo') this.redo();
        else if (action === 'duplicate-row') this.duplicateRow(this.activeRow, this.activeColKey);
        else if (action === 'delete-row') this.deleteSelectedRows();
        else if (action === 'toggle-grouping' || action === 'dec-decimals' || action === 'inc-decimals') {
          this.adjustFormat(action);
        }
        return;
      }
    },

    // ---- Serialization & auto-save -----------------------------------------
    collectRows() {
      return this.realRows().map((tr) => this.rowData(
        (key) => tr.querySelector(`[data-grid-cell="${key}"]`)?.value ?? '',
        readRowMeta(tr),
      ));
    },

    rowData(read, meta) {
      const obj = {};
      for (const col of this.editableCols) {
        let val = String(read(col.key)).replace(/\r\n?/g, '\n').trim();
        if (col.kind === 'number') val = cellNumber(val, col, this.padding(col)) ?? val;
        obj[col.key] = val;
      }
      if (meta) {
        obj._meta = meta;
      }
      return obj;
    },

    // A worksheet in a form: the hidden field always holds the rows shown, so
    // the form's submit carries them. Nothing is sent and nothing reads Saved.
    // Until the rows differ from the server's, the field keeps the server's own
    // text, so the form's draft rules see an untouched control. A change that
    // typing did not announce (paste, undo, a deleted row) raises `change`,
    // which a form that follows changes hears.
    formField() {
      return this.el.querySelector('[data-grid-form-rows]');
    },

    writeFormRows(announce = false) {
      const field = this.formField();
      if (!field) return false;
      const rows = JSON.stringify(this.collectRows());
      const server = rows === this.rowsText(field.defaultValue);
      const value = server ? field.defaultValue : rows;
      this.unedited = server ? value : null;
      if (field.value !== value) {
        field.value = value;
        if (announce) field.dispatchEvent(new Event('change', {bubbles: true}));
      }
      return true;
    },

    rowsText(text) {
      return JSON.stringify(JSON.parse(text).map((row) => this.rowData((key) => row[key] ?? '', row._meta)));
    },

    // The server's render, a reset or a restored draft can change the field or
    // the cells: make the cells show the field's rows.
    followFormRows() {
      const field = this.formField();
      if (!field) return;
      // A field edited and then undone no longer takes a new default by itself.
      if (field.value === this.unedited && field.value !== field.defaultValue) {
        field.value = field.defaultValue;
      }
      if (field.value === field.defaultValue) this.unedited = field.value;
      // The server echoing the rows on screen leaves focus and undo alone.
      if (this.rowsText(field.value) === JSON.stringify(this.collectRows())) return;
      const focused = this.body().contains(document.activeElement) ? document.activeElement : null;
      const row = this.rows().indexOf(focused?.closest('tr[data-grid-row]'));
      const key = focused?.dataset.gridCell;
      clearTimeout(this.historyTimer);
      this.showRows(JSON.parse(field.value));
      if (key) this.rows()[row]?.querySelector(`[data-grid-cell="${key}"]`)?.focus();
      this.history = [JSON.stringify(this.collectRows())];
      this.historyIdx = 0;
      this.updateToolbar();
    },

    scheduleSave(ms) {
      if (this.writeFormRows()) return;
      if (this.saveTimer) clearTimeout(this.saveTimer);
      if (!this.inFlight && !this.uncertain && !this.saveTimer) this.revision = this.el.dataset.gridRevision;
      if (!this.inFlight && !this.uncertain) this.setStatus('');
      this.saveTimer = setTimeout(() => this.saveNow(), ms);
    },

    saveNow() {
      clearTimeout(this.saveTimer);
      this.saveTimer = null;
      if (this.writeFormRows(true)) return;
      if (!this.saveEvent || !this.el.isConnected) return;
      // The reply checks the live cells, including edits still inside the
      // debounce window and an undo back to the previous saved value.
      if (this.inFlight) return this.inFlight;
      const rows = JSON.stringify(this.collectRows());
      if (!this.uncertain && rows === this.lastSavedJson) {
        this.setStatus('');
        return;
      }
      this.setStatus('Saving…');
      let finish;
      const pending = new Promise(resolve => { finish = resolve; });
      this.inFlight = pending;
      this.emit(this.saveEvent, {
        rows,
        revision: this.revision,
        onReply: (reply) => {
          if (this.inFlight !== pending) return;
          this.inFlight = null;
          if (!this.el.isConnected) return finish();
          clearTimeout(this.saveTimer);
          this.saveTimer = null;
          const outcome = ['page', 'fragment'].includes(reply?.type)
            && reply.events?.find(e => e.name === 'worksheet-save' && e.detail?.id === this.el.id);
          const saved = outcome?.detail?.saved;
          if (saved === true) {
            this.lastSavedJson = rows;
            this.revision = this.el.dataset.gridRevision;
            this.uncertain = false;
          }
          if (typeof saved !== 'boolean') {
            // A lost reply can mean either side of commit. Keep the original
            // revision and allow even an unchanged snapshot to be sent again.
            this.uncertain = true;
            this.setStatus('Save unconfirmed', true);
          } else if (JSON.stringify(this.collectRows()) !== rows) {
            return finish(this.saveNow());
          } else {
            this.setStatus(saved ? 'Saved' : 'Not saved', !saved);
          }
          finish(saved === true);
          return true; // The worksheet already shows the unconfirmed save and Retry.
        },
      });
      return pending;
    },
  };

  const registry = window.BilibiUI;
  if (!registry) throw new Error('worksheet.js needs ui.js loaded first');
  registry.registerHook('Worksheet', Worksheet);
})();
