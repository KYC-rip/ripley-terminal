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
        if (
          full === join(dir, 'linux') ||
          full === join(dir, 'monero')
        ) {
          continue;
        }
        stack.push(full);
      } else {
        if (
          full.includes(`${join('dist', 'linux')}`) ||
          full.includes(`${join('dist', 'monero')}`) ||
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
        // Exclude browser-only WASM Linux rootfs/kernel (~16.5 MB; loaded on demand via
        // SHA-256-verified fallback) and browser WebLLM (~12 MB; native uses llama.cpp).
        // Keep `./assets/react-globe.gl-*.js` (~450 KB compressed) so Network Globe works
        // natively on `ros://local`, and keep `./assets/i18n-*.js` for offline localization.
        '--exclude=./linux',
        '--exclude=./linux/*',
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

function main() {
  if (skip) {
    const sha = verifyFallbackPin();
    console.log(`[ros-fallback] skipped sync; verified pinned bundle (${sha.slice(0, 12)})`);
    return;
  }

  if (!existsSync(join(ROS_DIR, 'package.json'))) {
    const sha = verifyFallbackPin();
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

main();
