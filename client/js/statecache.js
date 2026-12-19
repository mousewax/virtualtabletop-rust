// Client-side snapshot cache for capability-negotiated Room State Resume (stateResume: 1).
// Tracks the last server-confirmed (stateEpoch, deltaID) in memory for zero-teardown same-tab
// reconnects, plus debounced IndexedDB persistence with an LRU cap (10 rooms / 20 MB).
//
// Never-stale invariants:
// 1. Never send `resume` if there are unconfirmed local optimistic deltas (`hasPending === true`).
// 2. Never render a cached snapshot on page load until the server replies with `resumeOk`.
// 3. Always overwrite or discard the cached snapshot on full `state` or any error.

const STATE_CACHE_DB_NAME = 'vtt-cache';
const STATE_CACHE_DB_VERSION = 2;
const STATE_PL_STORE_NAME = 'publicLibrary';
const STATE_SNAPSHOT_STORE_NAME = 'roomSnapshots';
export const MAX_SNAPSHOT_ROOMS = 10;
export const MAX_SNAPSHOT_BYTES = 20 * 1024 * 1024;
const SNAPSHOT_SAVE_DEBOUNCE_MS = 2000;

let stateEpoch = 0;
let confirmedDeltaID = 0;
let hasInMemoryState = false;
let preloadedSnapshot = null;
let preloadedForRoom = null;
let preloadPromise = null;
let saveTimer = 0;
let stateDbPromise = null;

function openStateCacheDB() {
  if(stateDbPromise)
    return stateDbPromise;
  if(typeof indexedDB === 'undefined')
    return Promise.resolve(null);
  stateDbPromise = new Promise(resolve => {
    try {
      const req = indexedDB.open(STATE_CACHE_DB_NAME, STATE_CACHE_DB_VERSION);
      req.onupgradeneeded = () => {
        const db = req.result;
        if(!db.objectStoreNames.contains(STATE_PL_STORE_NAME))
          db.createObjectStore(STATE_PL_STORE_NAME);
        if(!db.objectStoreNames.contains(STATE_SNAPSHOT_STORE_NAME))
          db.createObjectStore(STATE_SNAPSHOT_STORE_NAME, { keyPath: 'roomID' });
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
      req.onblocked = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  return stateDbPromise;
}

/**
 * Compute which roomIDs to evict to satisfy the LRU room-count and byte caps.
 * Pure function so it can be unit tested independently of IndexedDB.
 */
export function pruneSnapshotsLRU(records, maxRooms = MAX_SNAPSHOT_ROOMS, maxBytes = MAX_SNAPSHOT_BYTES) {
  const sorted = [ ...records ].sort((a, b) => (b.savedAt || 0) - (a.savedAt || 0));
  const evict = [];
  let keptCount = 0;
  let keptBytes = 0;
  for(const rec of sorted) {
    const size = Math.max(0, Number(rec.approxBytes) || 0);
    if(keptCount < maxRooms && keptBytes + size <= maxBytes) {
      keptCount++;
      keptBytes += size;
    } else if(keptCount === 0 && size <= maxBytes) {
      keptCount++;
      keptBytes += size;
    } else {
      evict.push(rec.roomID);
    }
  }
  return evict;
}

export async function preloadRoomSnapshot(targetRoomID) {
  if(!targetRoomID)
    return null;
  if(preloadedForRoom === targetRoomID && preloadPromise)
    return preloadPromise;
  preloadedForRoom = targetRoomID;
  preloadPromise = (async () => {
    const db = await openStateCacheDB();
    if(!db)
      return null;
    return new Promise(resolve => {
      try {
        const tx = db.transaction(STATE_SNAPSHOT_STORE_NAME, 'readonly');
        const req = tx.objectStore(STATE_SNAPSHOT_STORE_NAME).get(targetRoomID);
        req.onsuccess = () => {
          const rec = req.result || null;
          if(rec && rec.roomID === targetRoomID && rec.stateEpoch > 0 && rec.widgets && typeof rec.widgets === 'object') {
            preloadedSnapshot = rec;
            resolve(rec);
          } else {
            preloadedSnapshot = null;
            resolve(null);
          }
        };
        req.onerror = () => {
          preloadedSnapshot = null;
          resolve(null);
        };
      } catch {
        preloadedSnapshot = null;
        resolve(null);
      }
    });
  })();
  return preloadPromise;
}

export function hasInMemoryRoomState() {
  return hasInMemoryState;
}

export function getConfirmedEpoch() {
  return stateEpoch;
}

export function getConfirmedDeltaID() {
  return confirmedDeltaID;
}

export function markStateConfirmed(epoch, deltaID) {
  if(typeof epoch === 'number' && epoch > 0)
    stateEpoch = epoch;
  if(typeof deltaID === 'number')
    confirmedDeltaID = deltaID;
  hasInMemoryState = true;
}

export function markDeltaConfirmed(deltaID) {
  if(typeof deltaID === 'number')
    confirmedDeltaID = deltaID;
}

export function getPreloadedSnapshot(expectedEpoch) {
  if(!preloadedSnapshot)
    return null;
  if(typeof expectedEpoch === 'number' && preloadedSnapshot.stateEpoch !== expectedEpoch)
    return null;
  return preloadedSnapshot;
}

/**
 * Build the optional `resume` payload for the `room` join message.
 * Always returns `null` when `hasPending` is true (never resume onto optimistic state).
 */
export function getResumeRequest(targetRoomID, hasPending) {
  if(hasPending)
    return null;
  if(hasInMemoryState && stateEpoch > 0) {
    return { stateEpoch, deltaID: confirmedDeltaID };
  }
  if(preloadedSnapshot && preloadedSnapshot.roomID === targetRoomID && preloadedSnapshot.stateEpoch > 0) {
    return {
      stateEpoch: preloadedSnapshot.stateEpoch,
      deltaID: preloadedSnapshot.deltaID || 0
    };
  }
  return null;
}

async function writeSnapshotRecord(record) {
  const db = await openStateCacheDB();
  if(!db)
    return;
  try {
    await new Promise(resolve => {
      const tx = db.transaction(STATE_SNAPSHOT_STORE_NAME, 'readwrite');
      const store = tx.objectStore(STATE_SNAPSHOT_STORE_NAME);
      store.put(record);
      const getAllReq = store.getAll();
      getAllReq.onsuccess = () => {
        const all = (getAllReq.result || []).map(r => ({
          roomID: r.roomID,
          savedAt: r.savedAt,
          approxBytes: r.approxBytes
        }));
        for(const dropID of pruneSnapshotsLRU(all, MAX_SNAPSHOT_ROOMS, MAX_SNAPSHOT_BYTES))
          store.delete(dropID);
      };
      tx.oncomplete = () => resolve();
      tx.onerror = () => resolve();
      tx.onabort = () => resolve();
    });
  } catch {
    // Ignore quota or private-browsing errors; memory cache stays valid.
  }
}

export function flushSnapshotSave(targetRoomID, hasPendingFn, buildSnapshotFn) {
  if(saveTimer) {
    clearTimeout(saveTimer);
    saveTimer = 0;
  }
  if(!targetRoomID || !hasInMemoryState || stateEpoch <= 0)
    return;
  if(hasPendingFn && hasPendingFn())
    return;
  const built = buildSnapshotFn ? buildSnapshotFn() : null;
  if(!built || typeof built.widgets !== 'object')
    return;
  const serialized = JSON.stringify(built.widgets);
  const record = {
    roomID: targetRoomID,
    stateEpoch,
    deltaID: confirmedDeltaID,
    widgets: built.widgets,
    gameSettings: built.gameSettings || {},
    savedAt: Date.now(),
    approxBytes: serialized.length * 2
  };
  preloadedSnapshot = record;
  preloadedForRoom = targetRoomID;
  writeSnapshotRecord(record);
}

export function scheduleSnapshotSave(targetRoomID, hasPendingFn, buildSnapshotFn) {
  if(!targetRoomID || !hasInMemoryState || stateEpoch <= 0)
    return;
  if(saveTimer)
    clearTimeout(saveTimer);
  saveTimer = setTimeout(() => {
    saveTimer = 0;
    flushSnapshotSave(targetRoomID, hasPendingFn, buildSnapshotFn);
  }, SNAPSHOT_SAVE_DEBOUNCE_MS);
}

// Exposed for unit testing only.
export function __resetStateCacheForTest() {
  if(saveTimer) {
    clearTimeout(saveTimer);
    saveTimer = 0;
  }
  stateEpoch = 0;
  confirmedDeltaID = 0;
  hasInMemoryState = false;
  preloadedSnapshot = null;
  preloadedForRoom = null;
  preloadPromise = null;
}
