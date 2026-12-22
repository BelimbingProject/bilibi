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
  const nameOf = el => (el.getAttribute('aria-label') || textOf(el) || el.getAttribute('title') || el.getAttribute('name') || el.id || el.tagName).slice(0, 60);
  const root = document.querySelector('dialog[open]') || document.querySelector('main') || document.body;

  // The page content scrolls in <main>, not in the menu. A wide grid scrolls inside the table
  // frame (DESIGN.md, Wide grids) and must not count as the page scrolling sideways.
  const scrollables = [...document.querySelectorAll('main, [role="main"]')].filter(el => {
    if (!shown(el) || el.closest('nav, [role="navigation"]')) return false;
    const s = getComputedStyle(el);
    return /(auto|scroll)/.test(s.overflowY) && el.scrollHeight > el.clientHeight + 20;
  });
  scrollables.sort((a, b) => (b.scrollHeight - b.clientHeight) - (a.scrollHeight - a.clientHeight));
  const scroller = scrollables[0] || document.scrollingElement || document.documentElement;
  const de = document.documentElement;
  if (de.scrollWidth > vw + 1) add('sideways', `page is ${de.scrollWidth}px wide in a ${vw}px window`);
  if (scroller !== de && scroller.scrollWidth > scroller.clientWidth + 1) {
    add('sideways', `${scroller.tagName.toLowerCase()} scrolls sideways: ${scroller.scrollWidth}px in ${scroller.clientWidth}px`);
  }

  const controlSel = 'a[href],button,input:not([type=hidden]),select,textarea,summary,[role=button],[role=tab],[role=link]';
  const controls = [...root.querySelectorAll(controlSel)].filter(shown);

  const maxY = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
  const stops = [...new Set([0, maxY / 2, maxY].map(y => Math.round(y)))];
  for (const y of stops) {
    if (scroller === de || scroller === document.body) window.scrollTo(0, y); else scroller.scrollTop = y;
    for (const el of controls) {
      const r = el.getBoundingClientRect();
      if (r.bottom < 0 || r.top > vh || r.right < 0 || r.left > vw) continue;
      const x = Math.min(Math.max(r.left + r.width / 2, 0), vw - 1);
      const yy = Math.min(Math.max(r.top + r.height / 2, 0), vh - 1);
      const hit = document.elementFromPoint(x, yy);
      if (!hit || hit === el || el.contains(hit) || hit.contains(el)) continue;
      if (el.labels && [...el.labels].some(label => label.contains(hit))) continue;
      const wrapper = el.closest('label,td,tr,li');
      if (wrapper && wrapper.contains(hit)) continue;
      const cover = hit.getBoundingClientRect();
      const overlapH = Math.max(0, Math.min(r.bottom, cover.bottom) - Math.max(r.top, cover.top));
      // A sticky or fixed bar that only grazes a control at one scroll stop is not a covered control.
      const placed = getComputedStyle(hit).position;
      if ((placed === 'sticky' || placed === 'fixed') && r.height - overlapH >= 24) continue;
      const where = hit.tagName.toLowerCase() + (hit.id ? '#' + hit.id : '');
      add('covered', `${nameOf(el)} is covered by ${where}`);
    }
  }
  if (scroller === de || scroller === document.body) window.scrollTo(0, 0); else scroller.scrollTop = 0;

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
    const rowLink = el.matches('a[href], [data-record-select]') && el.closest('.flex-table [data-viewport]');
    if ((coarse || narrow) && (headerIcon || rowLink)) return [44, 44];
    if (!coarse) {
      if (el.matches('.ui-button, .ui-icon-button, .ui-touch-target')) return [24, 24];
      return null;
    }
    if (el.matches('.ui-button') && !el.matches('.ui-icon-button, .ui-touch-target')) return [24, 24];
    if (el.matches('.ui-icon-button, .ui-touch-target, .ui-choice-target, .ui-tab-scroll, [data-tab], [data-pagination] button')) return [40, 40];
    if (el.matches('[data-pagination] select, .ui-field')) return [24, 40];
    if (el.matches('label') && el.querySelector('input[type="checkbox"], input[type="radio"]')) return [40, 40];
    if (el.matches('.ui-menu-item')) return [24, 40];
    if (el.matches('button, [role="button"], summary, [role="tab"]')) return [40, 40];
    if (el.matches('input:not([type="hidden"]), select, textarea')) return [24, 40];
    return null;
  };
  for (const el of controls) {
    const min = minimum(el);
    if (!min) continue;
    const r = el.getBoundingClientRect();
    const w = Math.round(r.width), h = Math.round(r.height);
    if (w < 1 || h < 1) continue;
    if (w < min[0] || h < min[1]) add('touch', `${nameOf(el)} is ${w}×${h}px; minimum ${min[0]}×${min[1]}px`);
  }

  for (const el of [...root.querySelectorAll('button,[role=button],a[href]')].filter(shown)) {
    if (textOf(el)) continue;
    if (el.getAttribute('aria-label') || el.getAttribute('title')) continue;
    const labelled = el.getAttribute('aria-labelledby');
    if (labelled && labelled.split(/\s+/).some(id => textOf(document.getElementById(id) || document.createElement('i')))) continue;
    if (el.querySelector('img[alt]:not([alt=""])')) continue;
    if (!el.querySelector('svg,img')) continue;
    add('unnamed', `icon-only ${el.tagName.toLowerCase()}${el.id ? '#' + el.id : ''} has no name or tooltip`);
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
let serial = 0, buffer = '', session, pending = new Map(), exited = false;
child.on('close', () => { exited = true; });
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
    }
  }
});
child.on('error', e => { for (const p of pending.values()) p.reject(e); pending.clear(); });
function call(method, params = {}, withSession = true) {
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
const sleep = ms => new Promise(r => setTimeout(r, ms));
async function waitFor(expression) {
  for (let i = 0; i < 100; i++) { if (await evaluate(expression)) return; await sleep(200); }
  throw new Error('Page did not become ready');
}
async function navigate(url) {
  const result = await call('Page.navigate', {url});
  if (result.errorText) throw new Error(`Navigation failed: ${result.errorText}`);
  await waitFor("document.readyState === 'complete'");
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
    await waitFor("location.pathname !== '/login'");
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
