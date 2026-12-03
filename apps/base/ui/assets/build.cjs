// One-shot build of the Tailwind stylesheet. The launcher and direct Cargo
// builds choose their own output paths. Node is only needed at build time.
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { createHash } = require('node:crypto');
const { execFileSync } = require('node:child_process');

const args = process.argv.slice(2);
const check = args[0] === '--check';
const outputArgs = check ? args.slice(1) : args;
const explicitOutput = outputArgs.length === 2 && outputArgs[0] === '--output' && outputArgs[1] && !outputArgs[1].startsWith('-');
if (outputArgs.length && !explicitOutput) {
  throw new Error('Usage: build-assets.sh [--check] [--output <path>]');
}

// Tailwind skips gitignored mounts even under a listed directory. Scan each
// container explicitly. --check still requires its utilities to be supplied by
// the Platform's components or pinned candidates: Domains own no CSS.
const apps = path.join(__dirname, '../../..');
const mounted = ['domains', 'extensions'].flatMap(layer => {
  const root = path.join(apps, layer);
  return fs.readdirSync(root, { withFileTypes: true })
    .filter(entry => entry.isDirectory() && !entry.name.startsWith('.')
      && fs.existsSync(path.join(root, entry.name, 'bilibi.container.toml')))
    .map(entry => path.join(root, entry.name)).sort();
});
const root = path.dirname(apps);
const artifact = explicitOutput ? path.resolve(outputArgs[1]) : path.join(__dirname, 'app.css');

function sourceFiles(repo, scope) {
  if (!fs.existsSync(path.join(repo, '.git'))) return null;
  return execFileSync('git', [
    '-c', `core.excludesFile=${os.devNull}`,
    'ls-files', '-z', '--cached', '--others', '--exclude-standard', '--', scope,
  ], {
    cwd: repo, maxBuffer: 16 * 1024 * 1024,
  }).toString().split('\0').filter(Boolean).map(file => path.join(repo, file));
}

function fileStamp(file) {
  const stat = fs.statSync(file, { bigint: true, throwIfNoEntry: false });
  return stat ? [stat.dev, stat.ino, stat.size, stat.mtimeNs, stat.ctimeNs].join(':') : '';
}

function inputStamp() {
  try {
    const sources = [sourceFiles(root, 'apps'), ...mounted.map(dir => sourceFiles(dir, '.'))];
    if (sources.includes(null)) return null;
    const controls = [
      'scripts/build-assets.sh', 'apps/base/ui/assets/build.cjs',
      'apps/base/ui/assets/package.json', 'apps/base/ui/assets/package-lock.json',
      'apps/base/ui/assets/node_modules/.bilibi-package-lock.json',
    ].map(file => path.join(root, file));
    const files = sources.flat();
    const directories = new Set([root]);
    for (const source of [apps, ...mounted, ...files.map(file => path.dirname(file))]) {
      for (let dir = source; !directories.has(dir); dir = path.dirname(dir)) {
        directories.add(dir);
      }
    }
    for (const repo of [root, ...mounted]) {
      const localExclude = execFileSync('git', ['rev-parse', '--git-path', 'info/exclude'], {
        cwd: repo, encoding: 'utf8',
      }).trimEnd();
      controls.push(path.resolve(repo, localExclude));
    }
    for (const dir of directories) controls.push(path.join(dir, '.ignore'), path.join(dir, '.gitignore'));
    const hash = createHash('sha256').update(process.version).update(JSON.stringify(mounted));
    for (const file of [...new Set([...files, ...controls])].sort()) {
      if (file !== artifact) hash.update(JSON.stringify([file, fileStamp(file)]));
    }
    return hash.digest('hex');
  } catch {
    return null;
  }
}

const stamp = path.join(root, '.local/assets', createHash('sha256').update(artifact).digest('hex'));
const inputs = check ? null : inputStamp();
if (inputs && fs.existsSync(stamp) && fs.existsSync(artifact)
  && fs.readFileSync(stamp, 'utf8') === JSON.stringify([inputs, fileStamp(artifact)])) {
  process.exit(0);
}

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'bilibi-css-'));
try {
  const entry = path.join(directory, 'input.css');
  const output = path.join(directory, 'app.css');
  function compile(containers) {
    fs.writeFileSync(entry, [
      `@import ${JSON.stringify(path.join(__dirname, 'css/app.css'))};`,
      ...containers.map(dir => `@source ${JSON.stringify(dir)};`),
    ].join('\n') + '\n');
    execFileSync(process.execPath, [
      path.join(__dirname, 'node_modules/@tailwindcss/cli/dist/index.mjs'),
      '--input', entry,
      '--output', output,
      '--minify',
    ], { cwd: __dirname, stdio: 'inherit' });
    return fs.readFileSync(output);
  }
  const compiled = compile(mounted);
  if (check) {
    // A fresh checkout has no artifact to compare. Build twice instead: this
    // proves reproducibility and, with mounts, also checks Platform coverage.
    if (!compiled.equals(compile([]))) {
      console.error('UI CSS differs between builds. A utility used only by a mounted container belongs in a Platform component or assets/domain-candidates.txt. Commit source changes only; Domains own no CSS.');
      process.exitCode = 1;
    }
  }
  if (!process.exitCode && (!check || explicitOutput)) {
    fs.mkdirSync(path.dirname(artifact), { recursive: true });
    // Leave identical bytes untouched, avoiding unnecessary Rust rebuilds.
    if (!fs.existsSync(artifact) || !compiled.equals(fs.readFileSync(artifact))) {
      // Rust may be reading the previous stylesheet in another process.
      const staging = fs.mkdtempSync(path.join(path.dirname(artifact), '.bilibi-css-'));
      try {
        const next = path.join(staging, 'app.css');
        fs.writeFileSync(next, compiled);
        fs.renameSync(next, artifact);
      } finally {
        fs.rmSync(staging, { recursive: true, force: true });
      }
    }
    if (inputs && inputs === inputStamp()) {
      fs.mkdirSync(path.dirname(stamp), { recursive: true });
      fs.writeFileSync(stamp, JSON.stringify([inputs, fileStamp(artifact)]));
    }
  }
} finally {
  fs.rmSync(directory, { recursive: true, force: true });
}
