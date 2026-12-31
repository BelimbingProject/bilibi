#!/usr/bin/env node
// Measure a rendered local page at desktop width and at phone width.
// Warnings only: layout findings are printed and the process still exits 0.
// A page that never loads, or a bad invocation, exits non-zero because nothing was measured.
//
// Usage:
//   BILIBI_PROOF_PASSWORD=… node scripts/rendered-page-checks.mjs --origin https://task.localhost [--email role@example.test] /page [/page…]
//
// Leave out --email to measure a page that needs no sign-in. The password is read from
// BILIBI_PROOF_PASSWORD, the same variable as scripts/browser-proof.mjs, never from an argument.
// Set WALKTHROUGH_CHROMIUM when Chromium is not on PATH.
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const usage = 'Usage: BILIBI_PROOF_PASSWORD=… node scripts/rendered-page-checks.mjs --origin https://task.localhost [--email role@example.test] /page [/page…]';
const args = process.argv.slice(2), options = {}, pages = [];
while (args.length) {
  const arg = args.shift();
  if (arg === '--origin' || arg === '--email') options[arg] = args.shift();
  else if (arg.startsWith('/') && !arg.startsWith('//')) pages.push(arg);
  else { console.error(usage); process.exit(2); }
}
const password = process.env.BILIBI_PROOF_PASSWORD || '';
if (!options['--origin'] || !pages.length || (options['--email'] && !password)) {
  console.error(usage); process.exit(2);
}
const origin = new URL(options['--origin']);
if (!['http:', 'https:'].includes(origin.protocol) || !(origin.hostname === 'localhost' || origin.hostname.endsWith('.localhost') || origin.hostname === '127.0.0.1') || origin.origin !== options['--origin']) {
  throw new Error('Origin must be the exact local app origin');
}

// Runs in the page. Keep it free of Node bindings: Runtime.evaluate calls this source.
function measurePage() {
  // clientWidth stays at the layout viewport. On a phone, innerWidth grows with overflowing content, so it hides a sideways page.
  const vw = document.documentElement.clientWidth || innerWidth;
  const vh = document.documentElement.clientHeight || innerHeight;
  const coarse = matchMedia('(pointer: coarse)').matches;
  const narrow = vw < 640;
  const issues = [];
  const seen = new Set();
  const counts = {};
  const add = (check, detail) => {
    const key = check + '|' + detail;
    if (seen.has(key) || (counts[check] || 0) >= 30) return;
    seen.add(key);
    counts[check] = (counts[check] || 0) + 1;
    issues.push({check, detail});
  };
  const shown = el => {
    const s = getComputedStyle(el), r = el.getBoundingClientRect();
    return s.display !== 'none' && s.visibility !== 'hidden' && +s.opacity > 0.05 && r.width > 1 && r.height > 1;
  };
  const textOf = el => (el.textContent || '').trim().replace(/\s+/g, ' ');
  const accessibleTextOf = (el, ignoreHidden = false) => {
    const parts = [];
    const walk = node => {
      if (node.nodeType === 3) {
        if (node.nodeValue) parts.push(node.nodeValue);
        return;
      }
      if (node.nodeType !== 1) return;
      const tag = node.tagName.toLowerCase();
      if (tag === 'style' || tag === 'script' || tag === 'template' || tag === 'noscript' || tag === 'defs') return;
      if (!ignoreHidden) {
        if (node.getAttribute('aria-hidden') === 'true' || node.hasAttribute('hidden')) return;
        const cs = getComputedStyle(node);
        if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return;
      }
      if (tag === 'img') {
        const alt = (node.getAttribute('alt') || '').trim();
        if (alt) parts.push(alt);
        return;
      }
      for (const child of node.childNodes) walk(child);
    };
    for (const child of el.childNodes) walk(child);
    return parts.join(' ').trim().replace(/\s+/g, ' ');
  };
  const nameOf = el => (
    (el.getAttribute('aria-label') || '').trim() ||
    accessibleTextOf(el) ||
    (el.getAttribute('title') || '').trim() ||
    (el.getAttribute('name') || '').trim() ||
    el.id ||
    el.tagName
  ).slice(0, 60);
  const openDialog = [...document.querySelectorAll('dialog[open]')].filter(shown).at(-1) || null;
  const root = openDialog || document.querySelector('main') || document.body;

  // The page content scrolls in <main>, not in the menu. A wide grid scrolls inside the table
  // frame (DESIGN.md, Wide grids) and must not count as the page scrolling sideways.
  const canScrollY = el => {
    const s = getComputedStyle(el);
    return /(auto|scroll)/.test(s.overflowY) && el.scrollHeight > el.clientHeight + 20;
  };
  const mains = [...document.querySelectorAll('main, [role="main"]')].filter(
    el => shown(el) && !el.closest('nav, [role="navigation"]')
  );
  const scrollables = openDialog
    ? [openDialog, ...openDialog.querySelectorAll('*')].filter(
      el => shown(el) && !el.closest('[data-viewport], [data-table-region], [data-board-scroller], [data-tab-scroller]') && canScrollY(el)
    )
    : mains.filter(canScrollY);
  scrollables.sort((a, b) => (b.scrollHeight - b.clientHeight) - (a.scrollHeight - a.clientHeight));
  const scroller = scrollables[0] || (openDialog || document.scrollingElement || document.documentElement);
  const de = document.documentElement;
  if (de.scrollWidth > vw + 1) add('sideways', `page is ${de.scrollWidth}px wide in a ${vw}px window`);
  const sidewaysBoxes = new Set(mains);
  if (openDialog) sidewaysBoxes.add(openDialog);
  if (scroller !== de && scroller !== document.body && shown(scroller)) sidewaysBoxes.add(scroller);
  for (const box of sidewaysBoxes) {
    if (box.scrollWidth > box.clientWidth + 1) {
      const where = box.tagName.toLowerCase() + (box.id ? '#' + box.id : '');
      add('sideways', `${where} scrolls sideways: ${box.scrollWidth}px in ${box.clientWidth}px`);
    }
  }

  const controlSel = 'a[href],button,input:not([type=hidden]),select,textarea,summary,[role=button],[role=tab],[role=link],label:has(input[type=checkbox],input[type=radio])';
  const controls = [...root.querySelectorAll(controlSel)].filter(shown);

  const clipBox = el => {
    let left = 0, top = 0, right = vw, bottom = vh;
    const elPos = getComputedStyle(el).position;
    if (elPos === 'fixed') return {left, top, right, bottom};
    let abs = elPos === 'absolute';
    for (let cur = el.parentElement; cur && cur !== document.body && cur !== document.documentElement; cur = cur.parentElement) {
      const cs = getComputedStyle(cur);
      if (cs.display === 'contents') continue;
      if (abs) {
        if (cs.position === 'static' && cs.transform === 'none') continue;
        abs = cs.position === 'absolute';
      }
      if (cs.display !== 'inline') {
        const cr = cur.getBoundingClientRect();
        if (/^(hidden|clip|auto|scroll)$/.test(cs.overflowX)) {
          const l = cr.left + cur.clientLeft;
          left = Math.max(left, l);
          right = Math.min(right, cr.right, l + cur.clientWidth);
        }
        if (/^(hidden|clip|auto|scroll)$/.test(cs.overflowY)) {
          const t = cr.top + cur.clientTop;
          top = Math.max(top, t);
          bottom = Math.min(bottom, cr.bottom, t + cur.clientHeight);
        }
      }
      if (cs.position === 'fixed') break;
    }
    return {left, top, right, bottom};
  };
  const ownHit = (el, hit) => {
    if (!hit || hit === el || el.contains(hit) || hit.contains(el)) return true;
    if (el.labels && [...el.labels].some(label => label.contains(hit))) return true;
    const label = el.closest('label');
    return !!(label && label.contains(hit));
  };
  const stickyOrFixed = (hit, el) => {
    for (let cur = hit; cur && cur !== document.body && cur !== document.documentElement; cur = cur.parentElement) {
      if (cur.contains(el)) return null;
      const pos = getComputedStyle(cur).position;
      if (pos === 'sticky' || pos === 'fixed') return cur;
    }
    return null;
  };
  const setScroll = y => {
    if (scroller === de || scroller === document.body) window.scrollTo(0, y);
    else scroller.scrollTop = y;
  };
  const maxY = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
  const stops = [...new Set([0, maxY / 2, maxY].map(y => Math.round(y)))];
  for (const y of stops) {
    setScroll(y);
    for (const el of controls) {
      const r = el.getBoundingClientRect();
      const clip = clipBox(el);
      if (clip.right <= clip.left || clip.bottom <= clip.top) continue;
      if (r.right <= clip.left || r.left >= clip.right || r.bottom <= clip.top || r.top >= clip.bottom) continue;
      const x = r.left + r.width / 2;
      const yy = r.top + r.height / 2;
      if (x <= clip.left + 1 || x >= clip.right - 1 || yy <= clip.top + 1 || yy >= clip.bottom - 1) continue;
      const hit = document.elementFromPoint(x, yy);
      if (ownHit(el, hit)) continue;
      const overlay = stickyOrFixed(hit, el);
      if (overlay) {
        let cleared = false;
        if (maxY > 0 && (scroller === de || scroller === document.body || scroller.contains(el))) {
          const sr = (scroller === de || scroller === document.body)
            ? {top: 0, height: vh}
            : scroller.getBoundingClientRect();
          const centeredY = Math.round(Math.min(maxY, Math.max(0, y + (yy - (sr.top + sr.height / 2)))));
          if (centeredY !== y) {
            setScroll(centeredY);
            const r2 = el.getBoundingClientRect();
            const clip2 = clipBox(el);
            const x2 = r2.left + r2.width / 2;
            const y2 = r2.top + r2.height / 2;
            if (x2 > clip2.left + 1 && x2 < clip2.right - 1 && y2 > clip2.top + 1 && y2 < clip2.bottom - 1) {
              cleared = ownHit(el, document.elementFromPoint(x2, y2));
            }
            setScroll(y);
          }
        }
        if (cleared) continue;
      }
      const blocker = overlay || hit;
      const where = blocker.tagName.toLowerCase() + (blocker.id ? '#' + blocker.id : '');
      add('covered', `${nameOf(el)} is covered by ${where}`);
    }
  }

  // A phone card that links to its own record taps as it, on its padding and its own link,
  // and a related-record pill on it opens only the related record. A card whose one link is
  // a pill taps as the pill.
  if (narrow) {
    const cardRows = '.flex-table:not([data-phone-table]) [data-viewport] > table > tbody > tr[data-phone-row~="card"]';
    for (const row of [...root.querySelectorAll(cardRows)].filter(shown)) {
      const links = [...row.querySelectorAll('td:not([data-phone-role="actions"]) :is(a[data-record-link], [data-record-select])')].filter(shown);
      const pills = links.filter(el => el.closest('[data-related-record]'));
      const own = links.filter(el => !pills.includes(el));
      if (!pills.length) continue;
      row.scrollIntoView({block: 'center', inline: 'nearest'});
      const opened = (x, y) => {
        const hit = document.elementFromPoint(x, y);
        return links.find(link => hit && link.contains(hit)) || hit;
      };
      const expect = (what, x, y, wanted) => {
        const got = opened(x, y);
        if (wanted.includes(got)) return;
        const gotName = links.includes(got) ? nameOf(got) : (got ? got.tagName.toLowerCase() + (got.id ? '#' + got.id : '') : 'nothing');
        add('card-tap', `${row.id || 'card'}: a tap on ${what} opens ${gotName}, not ${wanted.map(nameOf).join(' or ')}`);
      };
      const r = row.getBoundingClientRect();
      const card = own.length ? own : pills;
      expect('the card', r.left + 3, r.top + 3, card);
      for (const link of own) {
        const lr = link.getBoundingClientRect();
        expect(nameOf(link), lr.left + lr.width / 2, lr.top + lr.height / 2, [link]);
      }
      for (const pill of pills) {
        const pr = pill.getBoundingClientRect();
        const x = pr.left + pr.width / 2;
        expect(`the ${nameOf(pill)} pill`, x, pr.top + pr.height / 2, own.length ? [pill] : pills);
        // A pill's cell is its tap area on a card that opens its own record.
        const cell = own.length && pill.closest('td[data-phone-slot~="pill"]');
        if (cell) {
          const cr = cell.getBoundingClientRect();
          expect(`the top of the ${nameOf(pill)} pill's cell`, x, cr.top + 2, [pill]);
          expect(`the bottom of the ${nameOf(pill)} pill's cell`, x, cr.bottom - 2, [pill]);
        }
      }
      // Every other cell with nothing of its own to press taps as the card.
      for (const td of [...row.querySelectorAll(':scope > td:is([data-phone-role="name"], [data-phone-role="field"], [data-phone-role="status"])')].filter(shown)) {
        if (pills.some(pill => td.contains(pill))) continue;
        if ([...td.querySelectorAll('a[href], button, input, select, textarea, form')].some(el => !links.includes(el))) continue;
        const tr = td.getBoundingClientRect();
        expect(`the ${td.dataset.phoneLabel || td.dataset.phoneRole} cell`, tr.left + Math.min(tr.width / 2, 8), tr.top + tr.height / 2, card);
      }
    }
  }
  setScroll(0);

  // Clipped text with no ellipsis treatment and no tooltip. Deliberate one-line ellipsis
  // (sidebar, chips, tables, the truncate utility) is the layout, so it is not a warning.
  const leaves = 'h1,h2,h3,h4,td,th,p,label,span,a,button,dt,dd,li';
  for (const el of [...root.querySelectorAll(leaves)].filter(shown)) {
    if (el.childElementCount || el.closest('[aria-hidden="true"]')) continue;
    const t = textOf(el);
    if (!t) continue;
    const s = getComputedStyle(el);
    const clipped = (s.overflowX === 'hidden' || s.overflow === 'hidden') && el.scrollWidth > el.clientWidth + 2 && el.clientWidth > 1;
    if (!clipped) continue;
    const holders = [el, el.parentElement].filter(Boolean);
    const revealed = holders.some(h => {
      const tip = `${h.getAttribute('title') || ''} ${h.getAttribute('aria-label') || ''}`;
      return tip.includes(t.slice(0, Math.min(24, t.length)));
    });
    if (revealed) continue;
    if (el.closest('table, [data-viewport], .app-nav-menu, #app-pinned, .ui-wordmark-own, .ui-combobox-display, .ui-multi-chip, .ui-colour-chip')) continue;
    if (el.classList.contains('truncate') || [...el.classList].some(c => c.startsWith('line-clamp'))) continue;
    if (s.textOverflow === 'ellipsis' && s.whiteSpace === 'nowrap') continue;
    add('cut-off', `"${t.slice(0, 60)}" is cut off (${el.clientWidth}px shown of ${el.scrollWidth}px)`);
  }

  // Sizes from DESIGN.md Compact scale, Lists and Record pages.
  const minimum = el => {
    if (el.matches('input[type="checkbox"], input[type="radio"]')) return null;
    const headerIcon = el.matches('[data-page-header-actions] :is(.ui-icon-button, .nav-icon-button)') && el.querySelector('[data-icon-label]');
    const rowLink = el.matches('.flex-table [data-viewport] > table > tbody > tr > td :is(a[href]:not(.ui-button), [data-record-select])');
    if ((coarse || narrow) && (headerIcon || rowLink)) return [44, 44];
    if (!coarse) {
      if (el.matches('.ui-button, .ui-icon-button, .ui-touch-target, .ui-choice-target')) return [24, 24];
      return null;
    }
    if (el.matches('.ui-button') && !el.matches('.ui-icon-button, .ui-touch-target')) return [24, 24];
    if (el.matches('.ui-icon-button, .ui-touch-target, .ui-choice-target, .ui-tab-scroll, [data-tab], [data-pagination] button')) return [40, 40];
    if (el.matches('[data-pagination] select, .ui-field')) return [24, 40];
    if (el.matches('label') && el.querySelector('input[type="checkbox"], input[type="radio"]')) return [24, 40];
    if (el.matches('.ui-menu-item')) return [24, 40];
    if (el.matches('button, [role="button"], summary, [role="tab"]')) return [40, 40];
    if (el.matches('input:not([type="hidden"]), select, textarea')) return [24, 40];
    return null;
  };
  for (const el of controls) {
    const min = minimum(el);
    if (!min) continue;
    const cardLink = el.matches('.flex-table [data-viewport] > table > tbody > tr:not([data-phone-row~="opens"]) > td [data-related-record] a[data-record-link]')
      && getComputedStyle(el, '::after').position === 'absolute';
    const factTrigger = el.matches('[data-fact] > dd > [data-hook^="Inline"] [data-role="trigger"]')
      && getComputedStyle(el, '::before').position === 'absolute';
    const fieldLink = el.matches('.flex-table [data-viewport] > table > tbody > tr[data-phone-row~="opens"] > td[data-phone-slot~="pill"] [data-related-record] a[data-record-link]')
      && getComputedStyle(el, '::after').position === 'absolute';
    const target = cardLink ? (el.closest('tr') || el) : fieldLink ? el.closest('td') : factTrigger ? (el.closest('[data-fact]') || el) : el;
    const r = target.getBoundingClientRect();
    const w = Math.round(r.width), h = Math.round(r.height);
    if (w < 1 || h < 1) continue;
    if (w < min[0] || h < min[1]) add('touch', `${nameOf(el)} is ${w}×${h}px; minimum ${min[0]}×${min[1]}px`);
  }

  for (const el of [...root.querySelectorAll('button,[role=button],a[href]')].filter(shown)) {
    if (accessibleTextOf(el)) continue;
    if ((el.getAttribute('aria-label') || '').trim() || (el.getAttribute('title') || '').trim()) continue;
    const labelled = (el.getAttribute('aria-labelledby') || '').trim();
    if (labelled && labelled.split(/\s+/).some(id => {
      const ref = document.getElementById(id);
      return ref && accessibleTextOf(ref, true);
    })) continue;
    if (!el.querySelector('svg,img')) continue;
    add('unnamed', `icon-only ${el.tagName.toLowerCase()}${el.id ? '#' + el.id : ''} has no name or tooltip`);
  }

  // A hidden editor contains its own copy of a fact. Compare only read text.
  const visible = selector => [...root.querySelectorAll(selector)].filter(el => !el.closest('details:not([open])') && shown(el));
  const readText = el => el.innerText.trim().replace(/\s+/g, ' ');
  for (const grid of visible('[data-facts]')) {
    const facts = [...grid.querySelectorAll(':scope > dl > [data-fact]')].filter(shown);
    const blanks = facts.filter(fact => {
      const value = fact.querySelector('dd');
      if (!value || !shown(value) || readText(value) !== '—') return false;
      const rect = value.getBoundingClientRect();
      return rect.top < vh && rect.bottom > 0;
    });
    if (facts.length > 10 || blanks.length >= 6) {
      add('facts', `${grid.querySelector('dl')?.id || 'Facts'}: ${facts.length} fields, ${blanks.length} visible dashes above the fold`);
    }
  }
  const labelKey = el => readText(el).toLowerCase();
  const badges = new Set(visible('[data-page-header] [data-badge]').map(labelKey));
  const statuses = new Set(visible('[data-fact] > dd')
    .filter(dd => dd.previousElementSibling?.matches('dt') && /^status$/i.test(readText(dd.previousElementSibling)))
    .map(labelKey));
  for (const status of statuses) {
    if (status && status !== '—' && badges.has(status)) add('echo', 'Header badge repeats the status fact');
  }
  for (const subtitle of visible('[data-page-header] > div:first-child > p')) {
    const text = labelKey(subtitle);
    if (text && (badges.has(text) || statuses.has(text))) add('echo', 'Page subtitle repeats the status');
  }
  const headings = visible('h2, h3, [role="heading"]');
  for (const tab of visible('[data-tab][aria-current="page"]')) {
    const heading = headings.find(h => tab.compareDocumentPosition(h) & Node.DOCUMENT_POSITION_FOLLOWING);
    const count = tab.querySelector(':scope > span.tabular-nums');
    const label = count ? readText(tab).slice(0, -readText(count).length).trim() : readText(tab);
    if (heading && label.toLowerCase() === labelKey(heading)) {
      add('echo', `Active tab${tab.id ? ' ' + tab.id : ''} repeats the next heading`);
    }
  }
  // A summary must be readable in place, even when an ellipsis is intentional elsewhere.
  for (const value of visible('[data-stat-value]')) {
    if (value.scrollWidth > value.clientWidth + 1) {
      add('cut-off', `${value.closest('[data-card]')?.id || 'Stat strip'} has a value wider than its tile`);
    }
  }
  // A table notch needs its own clearance. Other cards start at the grid line.
  for (const card of visible('[data-page] > * > [data-card]:not([data-opens-table])')) {
    if (!getComputedStyle(card.parentElement).display.endsWith('grid')) continue;
    const margin = parseFloat(getComputedStyle(card).marginTop);
    if (margin > 0) add('card-gap', `${card.id || 'Card'} adds a ${margin}px top margin in a grid`);
  }
  const cards = visible('[data-card]');
  for (const empty of visible('[data-empty-state]')) {
    const card = empty.closest('[data-card]');
    if (!card || card === cards[0]) continue;
    if (![...card.querySelectorAll('a[href], button:enabled, input:enabled, [role="button"]')].some(shown)) {
      add('empty-card', `${card.id || empty.id || 'Secondary card'} is open and empty with no action`);
    }
  }

  return {viewport: {width: vw, height: vh, coarse}, issues};
}

const profile = mkdtempSync(join(tmpdir(), 'bilibi-page-checks-'));
const chrome = process.env.WALKTHROUGH_CHROMIUM || 'chromium';
const child = spawn(chrome, [
  '--headless', '--remote-debugging-pipe', '--no-first-run', '--no-default-browser-check',
  '--disable-background-networking', '--disable-extensions', '--disable-sync',
  '--disable-dev-shm-usage', '--disable-gpu', '--ignore-certificate-errors',
  `--user-data-dir=${profile}`, 'about:blank',
], {stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe']});
let serial = 0, buffer = '', session, pending = new Map(), exited = false, loadWaiter = null;
const wakeLoad = () => {
  if (!loadWaiter) return;
  const done = loadWaiter;
  loadWaiter = null;
  done();
};
child.on('close', () => {
  exited = true;
  wakeLoad();
  for (const p of pending.values()) { clearTimeout(p.timer); p.reject(new Error('Browser exited unexpectedly')); }
  pending.clear();
});
const redact = s => {
  const text = String(s).replace(/[\r\n]+/g, ' ');
  return password ? text.split(password).join('[redacted]') : text;
};
child.stdio[4].on('data', chunk => {
  buffer += chunk.toString();
  let end;
  while ((end = buffer.indexOf('\0')) !== -1) {
    const message = JSON.parse(buffer.slice(0, end)); buffer = buffer.slice(end + 1);
    if (message.id && pending.has(message.id)) {
      const {resolve, reject, timer} = pending.get(message.id); clearTimeout(timer); pending.delete(message.id);
      message.error ? reject(new Error(message.error.message)) : resolve(message.result);
    } else if (message.method === 'Page.loadEventFired' && message.sessionId === session) {
      wakeLoad();
    }
  }
});
child.on('error', e => {
  exited = true;
  wakeLoad();
  for (const p of pending.values()) { clearTimeout(p.timer); p.reject(e); }
  pending.clear();
});
function call(method, params = {}, withSession = true) {
  if (exited) return Promise.reject(new Error('Browser exited unexpectedly'));
  const id = ++serial;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { pending.delete(id); reject(new Error(`Timed out: ${method}`)); }, 30000);
    pending.set(id, {resolve, reject, timer});
    child.stdio[3].write(JSON.stringify({id, method, params, ...(withSession && session ? {sessionId: session} : {})}) + '\0');
  });
}
async function evaluate(expression) {
  const result = await call('Runtime.evaluate', {expression, returnByValue: true, awaitPromise: true});
  if (result.exceptionDetails) throw new Error('Page evaluation failed');
  return result.result.value;
}
async function tryEvaluate(expression) {
  try {
    return await evaluate(expression);
  } catch (error) {
    if (exited) throw error;
    return undefined;
  }
}
const sleep = ms => new Promise(r => setTimeout(r, ms));
async function waitFor(expression) {
  for (let i = 0; i < 100; i++) {
    if (await tryEvaluate(expression)) return;
    await sleep(200);
  }
  throw new Error('Page did not become ready');
}
async function navigate(url) {
  await tryEvaluate('window.__bilibiLeaving = true');
  let onLoad, timer;
  const loaded = new Promise(resolve => {
    timer = setTimeout(resolve, 20000);
    onLoad = () => { clearTimeout(timer); resolve(); };
  });
  loadWaiter = onLoad;
  try {
    const result = await call('Page.navigate', {url});
    if (result.errorText) throw new Error(`Navigation failed: ${result.errorText}`);
    if (!result.loaderId) await call('Page.reload');
    await loaded;
  } finally {
    clearTimeout(timer);
    if (loadWaiter === onLoad) loadWaiter = null;
  }
  await waitFor("!window.__bilibiLeaving && document.readyState === 'complete'");
  await tryEvaluate('document.fonts ? document.fonts.ready.then(() => true) : true');
  await tryEvaluate('new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(true))))');
  await sleep(300);
}

let failed = false;
const warnings = [];
try {
  const target = await call('Target.createTarget', {url: 'about:blank'}, false);
  session = (await call('Target.attachToTarget', {targetId: target.targetId, flatten: true}, false)).sessionId;
  await call('Page.enable'); await call('Runtime.enable');
  console.log('rendered-page-checks: warnings only. This command does not fail a build.');
  console.log(`Origin: ${origin.origin}`);
  if (options['--email']) {
    await navigate(origin.origin + '/login');
    await waitFor("!!document.querySelector('#login-form input[type=email]')");
    await evaluate(`document.querySelector('#login-form input[type=email]').value = ${JSON.stringify(options['--email'])}; document.querySelector('#login-form input[type=password]').value = ${JSON.stringify(password)}; document.querySelector('#login-submit').click()`);
    await waitFor("location.pathname !== '/login' && document.readyState === 'complete'");
  }
  for (const [mode, width, height, mobile] of [['desktop', 1280, 900, false], ['phone', 390, 844, true]]) {
    await call('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor: 1, mobile});
    await call('Emulation.setTouchEmulationEnabled', mobile ? {enabled: true, maxTouchPoints: 1} : {enabled: false});
    await call('Emulation.setEmulatedMedia', {features: [
      {name: 'pointer', value: mobile ? 'coarse' : 'fine'},
      {name: 'hover', value: mobile ? 'none' : 'hover'},
    ]});
    for (const path of pages) {
      const url = new URL(path, origin);
      if (url.origin !== origin.origin) throw new Error('Pages must be same-origin paths');
      await navigate(url.href);
      const current = await evaluate('location.href');
      if (new URL(current).origin !== origin.origin) throw new Error(`Page left the local origin: ${path}`);
      if (options['--email'] && new URL(current).pathname === '/login') throw new Error(`Page returned to sign-in: ${path}`);
      const measured = await evaluate(`(${measurePage.toString()})()`);
      const pointer = measured.viewport.coarse ? 'coarse pointer' : 'fine pointer';
      console.log(`\n${mode} ${path} (${measured.viewport.width}×${measured.viewport.height}, ${pointer})`);
      if (!measured.issues.length) console.log('  no warnings');
      for (const issue of measured.issues) {
        console.log(`  ${issue.check}: ${issue.detail}`);
        warnings.push(`${mode} ${path}: ${issue.check}: ${issue.detail}`);
      }
    }
  }
  console.log(`\nrendered-page-checks: ${warnings.length} warning(s).`);
} catch (error) {
  failed = true;
  console.error(redact(error && error.message ? error.message : error));
} finally {
  child.kill();
  await new Promise(resolve => { if (exited || child.exitCode !== null || child.signalCode !== null) resolve(); else child.once('close', resolve); });
  rmSync(profile, {recursive: true, force: true});
}
process.exit(failed ? 1 : 0);
