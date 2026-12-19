import {
  MAX_SNAPSHOT_BYTES,
  MAX_SNAPSHOT_ROOMS,
  flushSnapshotSave,
  getConfirmedDeltaID,
  getConfirmedEpoch,
  getPreloadedSnapshot,
  getResumeRequest,
  markDeltaConfirmed,
  markStateConfirmed,
  pruneSnapshotsLRU,
  __resetStateCacheForTest
} from '../../client/js/statecache.js';

describe('statecache.js room state resume cache', () => {
  beforeEach(() => {
    __resetStateCacheForTest();
  });

  test('pruneSnapshotsLRU enforces room count cap (10 rooms)', () => {
    const records = Array.from({ length: 13 }, (_, i) => ({
      roomID: `r${i}`,
      savedAt: 1000 + i,
      approxBytes: 1024
    }));
    const evicted = pruneSnapshotsLRU(records, MAX_SNAPSHOT_ROOMS, MAX_SNAPSHOT_BYTES);
    expect(evicted.sort()).toEqual([ 'r0', 'r1', 'r2' ]);
  });

  test('pruneSnapshotsLRU enforces byte budget cap (20 MB)', () => {
    const sixMb = 6 * 1024 * 1024;
    const records = [
      { roomID: 'oldest', savedAt: 100, approxBytes: sixMb },
      { roomID: 'mid1', savedAt: 200, approxBytes: sixMb },
      { roomID: 'mid2', savedAt: 300, approxBytes: sixMb },
      { roomID: 'newest', savedAt: 400, approxBytes: sixMb }
    ];
    // Total 24 MB > 20 MB cap: oldest must be evicted, keeping 3 newest (18 MB).
    const evicted = pruneSnapshotsLRU(records, MAX_SNAPSHOT_ROOMS, MAX_SNAPSHOT_BYTES);
    expect(evicted).toEqual([ 'oldest' ]);
  });

  test('getResumeRequest returns null whenever pendingDeltas exist', () => {
    markStateConfirmed(12345, 7);
    expect(getResumeRequest('roomA', false)).toEqual({ stateEpoch: 12345, deltaID: 7 });
    expect(getResumeRequest('roomA', true)).toBeNull();
  });

  test('tracks delta updates, refuses mismatched epochs, and skips dirty snapshot saves', () => {
    markStateConfirmed(999, 10);
    markDeltaConfirmed(12);
    expect(getConfirmedEpoch()).toBe(999);
    expect(getConfirmedDeltaID()).toBe(12);

    // Dirty save (hasPending = true) must be skipped.
    flushSnapshotSave('roomA', () => true, () => ({ widgets: { w1: { id: 'w1' } }, gameSettings: {} }));
    expect(getPreloadedSnapshot(999)).toBeNull();

    // Clean save stores snapshot in memory and rejects mismatched epoch.
    flushSnapshotSave('roomA', () => false, () => ({ widgets: { w1: { id: 'w1' } }, gameSettings: {} }));
    expect(getPreloadedSnapshot(999).deltaID).toBe(12);
    expect(getPreloadedSnapshot(1000)).toBeNull();
  });
});
