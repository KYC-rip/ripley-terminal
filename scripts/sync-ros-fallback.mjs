#!/usr/bin/env node
// Synchronize `src-tauri/resources/ros-fallback.tar.zst` and its pinned
// `FALLBACK_SHA256` in `src-tauri/src/updater/ota.rs` from the sibling
// `../ripley-os/dist` build before building Ripley Terminal.
//
// Behaviour:
// - When `ROS_SKIP_FALLBACK_SYNC=1`: exits immediately after verifying the pin.
// - When the sibling `../ripley-os` checkout is absent (CI, F-Droid, standalone
//   clone): leaves the committed `ros-fallback.tar.zst` untouched and verifies
//   its SHA-256 against `FALLBACK_SHA256` (compatible with Node 20+ on all OSes).
// - When `../ripley-os` is present locally:
//     * runs `npm run build` in `ripley-os` if `dist/index.html` is missing or
//       `--build` / `ROS_FALLBACK_BUILD=1` is set
//     * repacks `dist/` (excluding `.DS_Store`, SEO-only `-512`/`-maskable`
//       icons, and optional on-demand `linux/toolbox.erofs*` chunks) whenever
//       `dist/` is newer than `ros-fallback.tar.zst` (or `--force` is passed)
//     * updates `FALLBACK_SHA256` in `src-tauri/src/updater/ota.rs` in lockstep.

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import * as zlib from 'node:zlib';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const FALLBACK_PATH = join(ROOT, 'src-tauri', 'resources', 'ros-fallback.tar.zst');
const LINUX_RES_DIR = join(ROOT, 'src-tauri', 'resources', 'linux');
const OTA_RS_PATH = join(ROOT, 'src-tauri', 'src', 'updater', 'ota.rs');
const ROS_DIR = resolve(process.env.ROS_DIR || join(ROOT, '..', 'ripley-os'));

const args = new Set(process.argv.slice(2));
const force = args.has('--force') || process.env.ROS_FALLBACK_FORCE === '1';
const forceBuild = args.has('--build') || process.env.ROS_FALLBACK_BUILD === '1';
const skip = process.env.ROS_SKIP_FALLBACK_SYNC === '1';

const SHA_RE = /(pub const FALLBACK_SHA256:\s*&str\s*=\s*\n?\s*")([0-9a-f]{64})(")/;

function sha256File(path) {
  const hash = createHash('sha256');
  hash.update(readFileSync(path));
  return hash.digest('hex');
}

function readPinnedSha() {
  const src = readFileSync(OTA_RS_PATH, 'utf8');
  const m = SHA_RE.exec(src);
  if (!m) {
    throw new Error(`Could not locate FALLBACK_SHA256 in ${OTA_RS_PATH}`);
  }
  return { src, sha: m[2] };
}

function writePinnedSha(sha) {
  const { src, sha: prev } = readPinnedSha();
  if (prev === sha) return false;
  const next = src.replace(SHA_RE, `$1${sha}$3`);
  writeFileSync(OTA_RS_PATH, next, 'utf8');
  return true;
}

function newestMtimeMs(dir) {
  let latest = 0;
  const stack = [dir];
  while (stack.length > 0) {
    const cur = stack.pop();
    for (const ent of readdirSync(cur, { withFileTypes: true })) {
      if (ent.name === '.DS_Store') continue;
      const full = join(cur, ent.name);
      if (ent.isDirectory()) {
        if (full === join(dir, 'monero')) {
          continue;
        }
        stack.push(full);
      } else {
        if (
          full.includes(`${join('dist', 'monero')}`) ||
          (full.includes(`${join('dist', 'linux')}`) &&
            (ent.name.endsWith('.wasm') || /\.erofs(?:\.\d+)?$/.test(ent.name))) ||
          ent.name.startsWith('xmrlab') ||
          ent.name.startsWith('linuxlab') ||
          (cur.endsWith(join('dist', 'assets')) &&
            /^webllm(\.worker)?-.*\.js$/.test(ent.name)) ||
          (cur.endsWith(join('dist', 'm')) &&
            (ent.name.endsWith('-512.png') || ent.name.endsWith('-maskable.png') || ent.name.endsWith('.svg')))
        ) {
          continue;
        }
        const t = statSync(full).mtimeMs;
        if (t > latest) latest = t;
      }
    }
  }
  return latest;
}

function verifyFallbackPin() {
  if (!existsSync(FALLBACK_PATH)) {
    throw new Error(`Missing ROS fallback bundle: ${FALLBACK_PATH}`);
  }
  const actual = sha256File(FALLBACK_PATH);
  const { sha: pinned } = readPinnedSha();
  if (actual !== pinned) {
    throw new Error(
      `ros-fallback.tar.zst SHA-256 mismatch:\n  disk:   ${actual}\n  ota.rs: ${pinned}\nRun 'npm run sync:ros-fallback -- --force' to refresh.`
    );
  }
  return actual;
}

function detectTarOwnerFlags() {
  try {
    const ver = execFileSync('tar', ['--version'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
    if (/bsdtar/i.test(ver)) {
      return ['--no-xattrs', '--no-mac-metadata', '--uid', '0', '--gid', '0', '--uname', '', '--gname', ''];
    }
    if (/GNU tar/i.test(ver)) {
      return ['--no-xattrs', '--owner=0', '--group=0', '--numeric-owner'];
    }
  } catch { /* minimal tar */ }
  return [];
}

function compressTarZst(distDir, outPath) {
  mkdirSync(dirname(outPath), { recursive: true });
  const tmp = mkdtempSync(join(tmpdir(), 'ros-fallback-'));
  const tarPath = join(tmp, 'bundle.tar');
  try {
    execFileSync(
      'tar',
      [
        '-C',
        distDir,
        ...detectTarOwnerFlags(),
        '--exclude=.DS_Store',
        '--exclude=._*',
        '--exclude=./m/*-512.png',
        '--exclude=./m/*-maskable.png',
        '--exclude=./m/*.svg',
        '--exclude=./monero',
        '--exclude=./monero/*',
        '--exclude=./xmrlab*',
        '--exclude=./linuxlab*',
        // Exclude multi-MB WASM Linux kernel/rootfs images (~15 MB + 20 MB toolbox; loaded on
        // demand via SHA-256-verified fallback and cached in IndexedDB) and browser WebLLM (~12 MB;
        // native uses llama.cpp), while keeping `./linux/web.mjs`, `./linux/_chunks/*`, and
        // `./linux/*.json` (~310 KB compressed) so `/linux-worker.mjs` boots cleanly on `ros://local`.
        '--exclude=./linux/*.wasm',
        '--exclude=./linux/*.erofs',
        '--exclude=./linux/*.erofs.*',
        '--exclude=./assets/webllm-*.js',
        '--exclude=./assets/webllm.worker-*.js',
        '-cf',
        tarPath,
        '.',
      ],
      { stdio: 'inherit', env: { ...process.env, COPYFILE_DISABLE: '1' } }
    );
    try {
      execFileSync('zstd', ['-q', '-f', '-19', tarPath, '-o', outPath], { stdio: 'inherit' });
    } catch {
      if (typeof zlib.zstdCompressSync !== 'function') {
        throw new Error('zstd CLI not found and Node zlib.zstdCompressSync unavailable');
      }
      writeFileSync(outPath, zlib.zstdCompressSync(readFileSync(tarPath)));
    }
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

const PINNED_LINUX_IMAGES = [
  ['unkernel.wasm', '820bc1d4e6d38f09b4e258de42278f5e02d3bb4ab694961163f8dffc9e4e9f12'],
  ['alpine.erofs', '9d6c94d4bede21d514c1648d82a148b9033445de5e9cf2016ac1ba272b8ce961'],
  ['toolbox.erofs.00', '7b327bc0cb8abe3dd51cde01269ef454cc6782507dc042a730978fb5c3d0f316'],
  ['toolbox.erofs.01', '9c1b8d549c1a1049a15d05f6de2a01b6262fa3283c2133b62ca2f7520dbe393b'],
  ['toolbox.erofs.02', '25ee11a38f8be24507f2eb38799db93ebbc006aabd1eebdc4fd214ac3d7bd55b'],
  ['toolbox.erofs.03', '2f44857d73d0f8306d2892cafd99c2ff466f8ea953b3ccb8139840e01950ec5e'],
  ['toolbox.erofs.04', '39030af660c30982e5f48e7b0cdad9d6b114f5528400376f53ecb08a61cae970'],
  ['toolbox.erofs.05', '5f30a37ca8151eddd56b3da076610afae8c5b6e0e5446041aa61d151b88bc3cb'],
];

function ensureLinuxResDir() {
  mkdirSync(LINUX_RES_DIR, { recursive: true });
  const readme = join(LINUX_RES_DIR, 'README.txt');
  if (!existsSync(readme)) {
    writeFileSync(
      readme,
      'On-demand SHA-256-verified Linux VM assets for Desktop (unkernel.wasm, alpine.erofs, toolbox.erofs.*).\n'
    );
  }
}

function syncDesktopLinuxResources(distDir) {
  ensureLinuxResDir();
  const srcLinux = join(distDir, 'linux');
  if (!existsSync(srcLinux)) return 0;
  let copied = 0;
  for (const ent of readdirSync(srcLinux, { withFileTypes: true })) {
    if (!ent.isFile()) continue;
    if (!(ent.name.endsWith('.wasm') || /\.erofs(?:\.\d+)?$/.test(ent.name))) continue;
    const src = join(srcLinux, ent.name);
    const dst = join(LINUX_RES_DIR, ent.name);
    const srcStat = statSync(src);
    if (existsSync(dst)) {
      const dstStat = statSync(dst);
      if (dstStat.size === srcStat.size && dstStat.mtimeMs >= srcStat.mtimeMs) continue;
    }
    copyFileSync(src, dst);
    copied += 1;
  }
  return copied;
}

async function fetchStandaloneLinuxResources() {
  ensureLinuxResDir();
  if (process.env.ROS_SKIP_LINUX_FETCH === '1') return;
  let fetched = 0;
  for (const [name, expectedSha] of PINNED_LINUX_IMAGES) {
    const dst = join(LINUX_RES_DIR, name);
    if (existsSync(dst) && sha256File(dst) === expectedSha) continue;
    const url = `https://app.ros.rip/linux/${name}`;
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(45_000) });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const buf = Buffer.from(await res.arrayBuffer());
      const actual = createHash('sha256').update(buf).digest('hex');
      if (actual !== expectedSha) {
        throw new Error(`SHA-256 mismatch for ${name}: got ${actual}, expected ${expectedSha}`);
      }
      writeFileSync(dst, buf);
      fetched += 1;
    } catch (err) {
      console.warn(`[ros-fallback] optional offline Linux image ${name} not pre-bundled (${err.message}); app will fetch on demand`);
      return;
    }
  }
  if (fetched > 0) {
    console.log(`[ros-fallback] fetched & SHA-256-verified ${fetched} desktop Linux runtime image(s)`);
  }
}

async function main() {
  if (skip) {
    const sha = verifyFallbackPin();
    console.log(`[ros-fallback] skipped sync; verified pinned bundle (${sha.slice(0, 12)})`);
    return;
  }

  if (!existsSync(join(ROS_DIR, 'package.json'))) {
    const sha = verifyFallbackPin();
    await fetchStandaloneLinuxResources();
    console.log(`[ros-fallback] standalone build; verified committed bundle (${sha.slice(0, 12)})`);
    return;
  }

  const distDir = join(ROS_DIR, 'dist');
  const distIndex = join(distDir, 'index.html');
  if (forceBuild || !existsSync(distIndex)) {
    console.log(`[ros-fallback] building RipleyOS in ${ROS_DIR}...`);
    execFileSync('npm', ['run', 'build'], { cwd: ROS_DIR, stdio: 'inherit' });
  }

  if (!existsSync(distIndex)) {
    throw new Error(`RipleyOS dist missing after build: ${distIndex}`);
  }

  const copiedLinux = syncDesktopLinuxResources(distDir);
  if (copiedLinux > 0) {
    console.log(`[ros-fallback] synced ${copiedLinux} desktop Linux runtime image(s) -> ${LINUX_RES_DIR}`);
  }

  const fallbackExists = existsSync(FALLBACK_PATH);
  const needsPack =
    force ||
    !fallbackExists ||
    newestMtimeMs(distDir) > statSync(FALLBACK_PATH).mtimeMs;

  if (!needsPack) {
    const actual = sha256File(FALLBACK_PATH);
    const updated = writePinnedSha(actual);
    console.log(
      `[ros-fallback] up to date (${(statSync(FALLBACK_PATH).size / (1024 * 1024)).toFixed(1)} MiB, sha256=${actual.slice(0, 12)}${updated ? ', updated ota.rs pin' : ''})`
    );
    return;
  }

  console.log(`[ros-fallback] packaging ${distDir} -> ${FALLBACK_PATH}`);
  compressTarZst(distDir, FALLBACK_PATH);
  const sha = sha256File(FALLBACK_PATH);
  const updated = writePinnedSha(sha);
  const mb = (statSync(FALLBACK_PATH).size / (1024 * 1024)).toFixed(1);
  console.log(
    `[ros-fallback] packaged ${mb} MiB (sha256=${sha}${updated ? ', updated ota.rs' : ''})`
  );
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
