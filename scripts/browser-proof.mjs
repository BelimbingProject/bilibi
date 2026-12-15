#!/usr/bin/env node
// Drive Chromium over the private DevTools pipe, as the browser walkthroughs do.
import { spawn, execFileSync } from 'node:child_process';
import { constants, closeSync, mkdtempSync, mkdirSync, openSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve, sep } from 'node:path';

const usage = 'Usage: BILIBI_PROOF_PASSWORD=… node scripts/browser-proof.mjs --origin https://task.localhost --email role@example.test --out /outside/repo/proof /page [/page…]';
const args = process.argv.slice(2), options = {}, pages = [];
while (args.length) {
  const arg = args.shift();
  if (['--origin', '--email', '--out'].includes(arg)) options[arg] = args.shift();
  else if (arg.startsWith('/') && !arg.startsWith('//')) pages.push(arg);
  else { console.error(usage); process.exit(2); }
}
const password = process.env.BILIBI_PROOF_PASSWORD;
if (!options['--origin'] || !options['--email'] || !options['--out'] || !password || !pages.length) {
  console.error(usage); process.exit(2);
}
const origin = new URL(options['--origin']);
if (!['http:', 'https:'].includes(origin.protocol) || !(origin.hostname === 'localhost' || origin.hostname.endsWith('.localhost') || origin.hostname === '127.0.0.1') || origin.origin !== options['--origin']) {
  throw new Error('Origin must be the exact local disposable app origin');
}
const repo = realpathSync(execFileSync('git', ['rev-parse', '--show-toplevel'], {encoding:'utf8'}).trim());
const out = resolve(options['--out']);
if (out === repo || out.startsWith(repo + sep)) throw new Error('Output must be outside the repository');
mkdirSync(out, {recursive:true, mode:0o700});
const actualOut = realpathSync(out);
if (actualOut === repo || actualOut.startsWith(repo + sep)) throw new Error('Output must be outside the repository');
const profile = mkdtempSync(join(tmpdir(), 'bilibi-proof-'));
const chrome = process.env.WALKTHROUGH_CHROMIUM || 'chromium';
const child = spawn(chrome, ['--headless', '--remote-debugging-pipe', '--no-first-run', '--no-default-browser-check', '--disable-background-networking', '--disable-extensions', '--disable-sync', '--disable-dev-shm-usage', '--disable-gpu', '--ignore-certificate-errors', `--user-data-dir=${profile}`, 'about:blank'], {stdio:['ignore', 'ignore', 'ignore', 'pipe', 'pipe']});
let serial = 0, buffer = '', session, errors = [], pending = new Map(), exited = false, responseStatus;
child.on('close', () => { exited = true; });
const redact = s => String(s).split(password).join('[redacted]').replace(/[\r\n]+/g, ' ');
child.stdio[4].on('data', chunk => {
  buffer += chunk.toString();
  let end;
  while ((end = buffer.indexOf('\0')) !== -1) {
    const message = JSON.parse(buffer.slice(0, end)); buffer = buffer.slice(end + 1);
    if (message.id && pending.has(message.id)) {
      const {resolve, reject, timer} = pending.get(message.id); clearTimeout(timer); pending.delete(message.id);
      message.error ? reject(new Error(`${message.error.message}`)) : resolve(message.result);
    } else if (message.method === 'Runtime.exceptionThrown') errors.push(`page: ${redact(message.params.exceptionDetails.exception?.description ?? message.params.exceptionDetails.text)}`);
    else if (message.method === 'Runtime.consoleAPICalled' && message.params.type === 'error') errors.push(`console: ${redact(message.params.args.map(a => a.value ?? a.description ?? '').join(' '))}`);
    else if (message.method === 'Network.responseReceived' && message.params.type === 'Document') responseStatus = message.params.response.status;
    else if (message.method === 'Log.entryAdded' && message.params.entry.level === 'error') errors.push(`console: ${redact(message.params.entry.text)}`);
  }
});
child.on('error', e => { for (const p of pending.values()) p.reject(e); pending.clear(); });
function call(method, params = {}, withSession = true) {
  const id = ++serial;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { pending.delete(id); reject(new Error(`Timed out: ${method}`)); }, 30000);
    pending.set(id, {resolve, reject, timer});
    child.stdio[3].write(JSON.stringify({id, method, params, ...(withSession && session ? {sessionId:session} : {})}) + '\0');
  });
}
async function evaluate(expression) {
  const result = await call('Runtime.evaluate', {expression, returnByValue:true, awaitPromise:true});
  if (result.exceptionDetails) throw new Error('Page evaluation failed');
  return result.result.value;
}
const sleep = ms => new Promise(r => setTimeout(r, ms));
async function waitFor(expression) {
  for (let i = 0; i < 100; i++) { if (await evaluate(expression)) return; await sleep(200); }
  throw new Error('Page did not become ready');
}
async function navigate(url) {
  responseStatus = undefined;
  const result = await call('Page.navigate', {url});
  if (result.errorText) throw new Error(`Navigation failed: ${result.errorText}`);
  await waitFor("document.readyState === 'complete'");
  await sleep(500);
  if (responseStatus >= 400) errors.push(`HTTP ${responseStatus}`);
}
try {
  const target = await call('Target.createTarget', {url:'about:blank'}, false);
  session = (await call('Target.attachToTarget', {targetId:target.targetId, flatten:true}, false)).sessionId;
  await call('Page.enable'); await call('Runtime.enable'); await call('Log.enable'); await call('Network.enable');
  await navigate(origin.origin + '/login');
  await waitFor("!!document.querySelector('#login-form input[type=email]')");
  await evaluate(`document.querySelector('#login-form input[type=email]').value = ${JSON.stringify(options['--email'])}; document.querySelector('#login-form input[type=password]').value = ${JSON.stringify(password)}; document.querySelector('#login-submit').click()`);
  await waitFor("location.pathname !== '/login'");
  console.log('## Browser proof\n');
  console.log(`Role: ${options['--email']}  \nOrigin: ${origin.origin}\n`);
  if (errors.length) console.log(`- sign-in: ${errors.join('; ')}`);
  for (const [mode, width, height, mobile] of [['desktop',1280,900,false], ['phone',390,844,true]]) {
    await call('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor:1, mobile});
    await call('Emulation.setTouchEmulationEnabled', {enabled:mobile});
    for (const [index, path] of pages.entries()) {
      errors = [];
      const url = new URL(path, origin);
      if (url.origin !== origin.origin) throw new Error('Pages must be same-origin paths');
      await navigate(url.href);
      const current = await evaluate('location.href');
      if (new URL(current).origin !== origin.origin || new URL(current).pathname === '/login') throw new Error(`Page redirected away or to sign-in: ${path}`);
      const shot = await call('Page.captureScreenshot', {format:'png'});
      const file = join(actualOut, `${mode}-${index + 1}.png`);
      const fd = openSync(file, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
      try { writeFileSync(fd, Buffer.from(shot.data, 'base64')); } finally { closeSync(fd); }
      console.log(`- ${mode} ${path}: ${file}; ${errors.length ? errors.join('; ') : 'no console or page errors'}`);
    }
  }
  console.log('\nReview each page against DESIGN.md’s Page review checklist; screenshots alone do not complete the review.');
} finally {
  child.kill();
  await new Promise(resolve => { if (exited || child.exitCode !== null || child.signalCode !== null) resolve(); else child.once('close', resolve); });
  rmSync(profile, {recursive:true, force:true});
}
