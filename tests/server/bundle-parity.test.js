import { execFileSync } from 'child_process';
import fs from 'fs';
import path from 'path';

const REPO_ROOT = path.resolve('.');
const BUNDLE_RS_PATH = path.join(REPO_ROOT, 'server/src/bundle.rs');
const MINIFY_MJS_PATH = path.join(REPO_ROOT, 'server/minify.mjs');
const SYNC_COMMIT_PATH = path.join(REPO_ROOT, 'server/UPSTREAM_SYNC_COMMIT');

const ASSET_LIST_NAMES = [ 'CLIENT_JS', 'CLIENT_CSS', 'EDITOR_JS', 'EDITOR_CSS' ];

// Files intentionally retired from the Rust client bundle (and removed from client/).
// Each entry must explain why it is allowed to exist in upstream server/minify.mjs
// without appearing in server/src/bundle.rs.
const RETIRED_ALLOWLIST = new Map([
  [
    'client/js/containerQueryFallback.js',
    'Retired in Phase 4 client modernization (Baseline Widely Available browsers support CSS container queries natively).'
  ]
]);

// Files intentionally added by our modernized server/client architecture (not yet in upstream minify.mjs).
const MODERNIZED_ADDITIONS = new Map([
  [
    'client/js/publiclibrary.js',
    'Added in Phase B transfer/caching optimization for capability-negotiated Public Library split (plSplit: 1).'
  ],
  [
    'client/js/statecache.js',
    'Added in Phase C transfer/caching optimization for capability-negotiated Room State Resume (stateResume: 1).'
  ]
]);

/**
 * Parse a named string-array constant from Rust (`const NAME: &[&str] = &[ ... ];`).
 */
function parseRustAssetList(source, name) {
  const re = new RegExp(`const\\s+${name}\\s*:\\s*&\\[&str\\]\\s*=\\s*&\\[([\\s\\S]*?)\\];`);
  const match = source.match(re);
  if (!match) {
    throw new Error(`Could not find const ${name}: &[&str] = &[...]; in server/src/bundle.rs`);
  }
  return Array.from(match[1].matchAll(/"([^"]+)"/g), m => m[1]);
}

/**
 * Parse a named string-array constant from JS (`const NAME = [ ... ];`).
 */
function parseJsAssetList(source, name) {
  const re = new RegExp(`const\\s+${name}\\s*=\\s*\\[([\\s\\S]*?)\\];`);
  const match = source.match(re);
  if (!match) {
    throw new Error(`Could not find const ${name} = [...]; in server/minify.mjs`);
  }
  return Array.from(match[1].matchAll(/['"]([^'"]+)['"]/g), m => m[1]);
}

/**
 * Load upstream/Node server/minify.mjs from the working tree when present,
 * otherwise from git at UPSTREAM_SYNC_COMMIT (falling back to upstream/main).
 */
function loadMinifySource() {
  if (fs.existsSync(MINIFY_MJS_PATH)) {
    return {
      source: fs.readFileSync(MINIFY_MJS_PATH, 'utf8'),
      origin: 'server/minify.mjs'
    };
  }

  const refs = [];
  if (fs.existsSync(SYNC_COMMIT_PATH)) {
    const sha = fs.readFileSync(SYNC_COMMIT_PATH, 'utf8').trim();
    if (/^[0-9a-f]{40}$/i.test(sha)) {
      refs.push(sha);
    }
  }
  refs.push('upstream/main');

  for (const ref of refs) {
    try {
      const source = execFileSync('git', [ 'show', `${ref}:server/minify.mjs` ], {
        cwd: REPO_ROOT,
        encoding: 'utf8',
        stdio: [ 'ignore', 'pipe', 'ignore' ]
      });
      return { source, origin: `${ref}:server/minify.mjs` };
    } catch {
      // Ref may not exist in shallow clones or without an upstream remote.
    }
  }

  return null;
}

describe('bundle asset list parity (server/minify.mjs <-> server/src/bundle.rs)', () => {
  const bundleRsSource = fs.readFileSync(BUNDLE_RS_PATH, 'utf8');
  const minifyInfo = loadMinifySource();

  test('server/UPSTREAM_SYNC_COMMIT contains a valid 40-char SHA', () => {
    expect(fs.existsSync(SYNC_COMMIT_PATH)).toBe(true);
    const sha = fs.readFileSync(SYNC_COMMIT_PATH, 'utf8').trim();
    expect(sha).toMatch(/^[0-9a-f]{40}$/);
  });

  test.each(ASSET_LIST_NAMES)('bundle.rs %s entries exist on disk without duplicates', listName => {
    const rustList = parseRustAssetList(bundleRsSource, listName);
    expect(rustList.length).toBeGreaterThan(0);

    const seen = new Set();
    const duplicates = [];
    const missing = [];
    for (const relPath of rustList) {
      if (seen.has(relPath)) {
        duplicates.push(relPath);
      }
      seen.add(relPath);
      if (!fs.existsSync(path.join(REPO_ROOT, relPath))) {
        missing.push(relPath);
      }
    }

    expect(duplicates).toEqual([]);
    expect(missing).toEqual([]);
  });

  test.each(ASSET_LIST_NAMES)('bundle.rs %s does not reintroduce retired files', listName => {
    const rustList = parseRustAssetList(bundleRsSource, listName);
    const reintroduced = rustList.filter(file => RETIRED_ALLOWLIST.has(file));
    expect(reintroduced).toEqual([]);
  });

  if (!minifyInfo) {
    test.skip('minify.mjs <-> bundle.rs parity skipped (no server/minify.mjs or git ref available)', () => {});
  } else {
    test.each(ASSET_LIST_NAMES)(`%s matches ${minifyInfo.origin} in content and order`, listName => {
      const rustList = parseRustAssetList(bundleRsSource, listName)
        .filter(file => !MODERNIZED_ADDITIONS.has(file));
      const minifyList = parseJsAssetList(minifyInfo.source, listName);
      const expected = minifyList.filter(file => !RETIRED_ALLOWLIST.has(file));

      expect(rustList).toEqual(expected);
    });
  }
});
