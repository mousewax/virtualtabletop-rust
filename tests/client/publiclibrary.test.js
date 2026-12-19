import { jest } from '@jest/globals';
import {
  getMergedStates,
  handlePlStatsMessage,
  mergeMetaArgs,
  onPublicLibraryUpdated,
  syncPublicLibraryFromMeta,
  __resetPublicLibraryCacheForTest
} from '../../client/js/publiclibrary.js';

describe('publiclibrary.js split cache', () => {
  beforeEach(() => {
    __resetPublicLibraryCacheForTest();
    global.config = { urlPrefix: '' };
  });

  afterEach(() => {
    jest.restoreAllMocks();
    delete global.fetch;
  });

  test('passes room states through untouched when plHash is absent (legacy mode)', () => {
    const roomStates = { local1: { name: 'Local' } };
    expect(getMergedStates(roomStates)).toBe(roomStates);
    const legacyMeta = { meta: { states: roomStates }, activePlayers: [], sessions: [] };
    expect(mergeMetaArgs(legacyMeta)).toBe(legacyMeta);
  });

  test('fetches catalog and stats, merges deterministically, and applies contiguous plStats deltas', async () => {
    const fetchMock = jest.fn(async (url) => {
      if (url.endsWith('/api/publicLibrary')) {
        return {
          ok: true,
          json: async () => ({
            plHash: 'hash1',
            games: {
              'PL:games:Alpha': { name: 'Alpha', publicLibrary: 'games/Alpha' },
              'PL:games:Beta': { name: 'Beta', publicLibrary: 'games/Beta' }
            }
          })
        };
      }
      if (url.endsWith('/api/publicLibrary/stats')) {
        return {
          ok: true,
          json: async () => ({
            statsVersion: 3,
            stats: { 'games/Alpha': [ 2, 10 ] }
          })
        };
      }
      throw new Error(`unexpected fetch ${url}`);
    });
    global.fetch = fetchMock;

    let updates = 0;
    onPublicLibraryUpdated(() => { updates++; });

    syncPublicLibraryFromMeta({ plHash: 'hash1', plStatsVersion: 3, meta: { states: {} } });
    await new Promise(r => setTimeout(r, 10));

    expect(updates).toBe(2);
    const merged = getMergedStates({ shelf1: { name: 'Custom' } });
    expect(merged['PL:games:Alpha'].stars).toBe(2);
    expect(merged['PL:games:Alpha'].timePlayed).toBe(10);
    expect(merged['PL:games:Beta'].stars).toBe(0);
    expect(merged.shelf1.name).toBe('Custom');

    // Contiguous delta (statsVersion 4 === 3 + 1) updates in place without refetching.
    const callsBefore = fetchMock.mock.calls.length;
    handlePlStatsMessage({ statsVersion: 4, delta: { 'games/Beta': [ 5, 20 ] } });
    expect(fetchMock.mock.calls.length).toBe(callsBefore);
    expect(getMergedStates({})['PL:games:Beta'].stars).toBe(5);
    expect(getMergedStates({})['PL:games:Beta'].timePlayed).toBe(20);

    // Out-of-order / stale delta is ignored.
    handlePlStatsMessage({ statsVersion: 2, delta: { 'games/Beta': [ 99, 99 ] } });
    expect(getMergedStates({})['PL:games:Beta'].stars).toBe(5);

    // Gap triggers authoritative refetch.
    handlePlStatsMessage({ statsVersion: 10, delta: { 'games/Beta': [ 1, 1 ] } });
    await new Promise(r => setTimeout(r, 10));
    expect(fetchMock.mock.calls.length).toBe(callsBefore + 1);
  });

  test('ignores stale in-flight catalog response when plHash changes mid-fetch', async () => {
    let resolveFirst;
    let catalogCall = 0;
    global.fetch = jest.fn((url) => {
      if (url.endsWith('/api/publicLibrary')) {
        catalogCall++;
        if (catalogCall === 1) {
          return new Promise(res => { resolveFirst = res; });
        }
        return Promise.resolve({
          ok: true,
          json: async () => ({
            plHash: 'hash2',
            games: { 'PL:games:New': { name: 'New', publicLibrary: 'games/New' } }
          })
        });
      }
      return Promise.resolve({ ok: true, json: async () => ({ statsVersion: 1, stats: {} }) });
    });

    syncPublicLibraryFromMeta({ plHash: 'hash1', meta: { states: {} } });
    // Flush microtasks so the hash1 fetch is actually in flight before hash2 supersedes it.
    await new Promise(r => setTimeout(r, 5));
    expect(resolveFirst).toBeDefined();

    syncPublicLibraryFromMeta({ plHash: 'hash2', meta: { states: {} } });
    await new Promise(r => setTimeout(r, 10));

    // Now the stale hash1 response finally resolves; it must NOT clobber hash2.
    resolveFirst({
      ok: true,
      json: async () => ({
        plHash: 'hash1',
        games: { 'PL:games:Old': { name: 'Old', publicLibrary: 'games/Old' } }
      })
    });
    await new Promise(r => setTimeout(r, 10));

    const merged = getMergedStates({});
    expect(merged['PL:games:New']).toBeDefined();
    expect(merged['PL:games:Old']).toBeUndefined();
  });
});
