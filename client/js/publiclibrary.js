// Client-side cache for the split Public Library catalog (capability: plSplit: 1).
// Stores the static catalog keyed by SHA-256 plHash in memory and IndexedDB (with
// automatic memory-only fallback when IndexedDB is unavailable or blocked), overlaid
// with sparse volatile stats (stars, timePlayed) versioned by statsVersion.

const PL_DB_NAME = 'vtt-cache';
const PL_DB_VERSION = 2;
const PL_STORE_NAME = 'publicLibrary';
const SNAPSHOT_STORE_NAME = 'roomSnapshots';
const PL_RECORD_KEY = 'current';

let plCatalog = {};
let plCatalogHash = null;
let plStats = {};
let plStatsVersion = 0;

let plLoadingHash = null;
let plFetchGen = 0;
let statsLoadingVersion = 0;
let statsFetchGen = 0;

let plUpdatedCallbacks = [];
let dbPromise = null;

function openCacheDB() {
  if(dbPromise)
    return dbPromise;
  if(typeof indexedDB === 'undefined')
    return Promise.resolve(null);
  dbPromise = new Promise(resolve => {
    try {
      const req = indexedDB.open(PL_DB_NAME, PL_DB_VERSION);
      req.onupgradeneeded = () => {
        const db = req.result;
        if(!db.objectStoreNames.contains(PL_STORE_NAME))
          db.createObjectStore(PL_STORE_NAME);
        if(!db.objectStoreNames.contains(SNAPSHOT_STORE_NAME))
          db.createObjectStore(SNAPSHOT_STORE_NAME, { keyPath: 'roomID' });
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
      req.onblocked = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  return dbPromise;
}

async function readPlFromIDB() {
  const db = await openCacheDB();
  if(!db)
    return null;
  return new Promise(resolve => {
    try {
      const tx = db.transaction(PL_STORE_NAME, 'readonly');
      const req = tx.objectStore(PL_STORE_NAME).get(PL_RECORD_KEY);
      req.onsuccess = () => resolve(req.result || null);
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

async function writePlToIDB(plHash, games) {
  const db = await openCacheDB();
  if(!db)
    return;
  try {
    await new Promise(resolve => {
      const tx = db.transaction(PL_STORE_NAME, 'readwrite');
      tx.objectStore(PL_STORE_NAME).put({ plHash, games }, PL_RECORD_KEY);
      tx.oncomplete = () => resolve();
      tx.onerror = () => resolve();
      tx.onabort = () => resolve();
    });
  } catch {
    // Ignore storage quota or private-browsing errors; memory cache remains valid.
  }
}

function notifyPlUpdated() {
  for(const cb of plUpdatedCallbacks)
    cb();
}

export function onPublicLibraryUpdated(cb) {
  plUpdatedCallbacks.push(cb);
}

async function loadPlCatalog(targetHash) {
  if(!targetHash || targetHash === plCatalogHash || targetHash === plLoadingHash)
    return;

  const gen = ++plFetchGen;
  plLoadingHash = targetHash;

  try {
    // 1. Try IndexedDB first (zero network transfer on matching plHash).
    const cached = await readPlFromIDB();
    if(gen !== plFetchGen)
      return;
    if(cached && cached.plHash === targetHash && cached.games && typeof cached.games === 'object') {
      plCatalog = cached.games;
      plCatalogHash = cached.plHash;
      plLoadingHash = null;
      notifyPlUpdated();
      return;
    }

    // 2. Fetch authoritative catalog from server (revalidated via ETag / no-cache).
    const urlPrefix = (typeof config !== 'undefined' && config.urlPrefix) ? config.urlPrefix : '';
    const response = await fetch(`${urlPrefix}/api/publicLibrary`, { cache: 'no-cache' });
    if(!response.ok || gen !== plFetchGen)
      return;
    const data = await response.json();
    if(gen !== plFetchGen)
      return;
    if(!data || typeof data.games !== 'object' || !data.plHash)
      return;
    // Only apply if response matches the hash we asked for (prevents stale overwrites).
    if(data.plHash !== targetHash)
      return;

    plCatalog = data.games;
    plCatalogHash = data.plHash;
    plLoadingHash = null;
    await writePlToIDB(data.plHash, data.games);
    if(gen === plFetchGen)
      notifyPlUpdated();
  } catch(err) {
    if(gen === plFetchGen) {
      plLoadingHash = null;
      console.error('Could not load public library catalog.', err);
    }
  }
}

async function fetchPlStats(targetVersion) {
  if(targetVersion <= plStatsVersion || targetVersion === statsLoadingVersion)
    return;

  const gen = ++statsFetchGen;
  statsLoadingVersion = targetVersion;

  try {
    const urlPrefix = (typeof config !== 'undefined' && config.urlPrefix) ? config.urlPrefix : '';
    const response = await fetch(`${urlPrefix}/api/publicLibrary/stats`, { cache: 'no-cache' });
    if(!response.ok || gen !== statsFetchGen)
      return;
    const data = await response.json();
    if(gen !== statsFetchGen)
      return;
    if(!data || typeof data.statsVersion !== 'number' || !data.stats || typeof data.stats !== 'object')
      return;
    if(data.statsVersion < plStatsVersion)
      return;

    plStats = data.stats;
    plStatsVersion = data.statsVersion;
    statsLoadingVersion = 0;
    notifyPlUpdated();
  } catch(err) {
    if(gen === statsFetchGen) {
      statsLoadingVersion = 0;
      console.error('Could not load public library stats.', err);
    }
  }
}

export function handlePlStatsMessage(args) {
  if(!args || typeof args.statsVersion !== 'number')
    return;
  if(args.statsVersion <= plStatsVersion)
    return;
  if(args.statsVersion === plStatsVersion + 1 && args.delta && typeof args.delta === 'object') {
    for(const [ plPath, pair ] of Object.entries(args.delta)) {
      if(Array.isArray(pair) && pair.length >= 2)
        plStats[plPath] = pair;
    }
    plStatsVersion = args.statsVersion;
    // Do not force a redundant rebuild here when meta arrives right after with the same statsVersion.
    return;
  }
  fetchPlStats(args.statsVersion);
}

export function syncPublicLibraryFromMeta(args) {
  if(!args || !args.plHash)
    return false;
  if(args.plHash !== plCatalogHash)
    loadPlCatalog(args.plHash);
  if(typeof args.plStatsVersion === 'number' && args.plStatsVersion > plStatsVersion)
    fetchPlStats(args.plStatsVersion);
  return true;
}

export function getMergedStates(roomStates) {
  const local = roomStates || {};
  if(!plCatalogHash)
    return local;
  const merged = {};
  for(const [ id, entry ] of Object.entries(plCatalog)) {
    const stat = plStats[entry.publicLibrary];
    merged[id] = Object.assign({}, entry, {
      stars: stat ? stat[0] : 0,
      timePlayed: stat ? stat[1] : 0
    });
  }
  for(const [ id, entry ] of Object.entries(local))
    merged[id] = entry;
  return merged;
}

export function mergeMetaArgs(args) {
  if(!args || !args.plHash || !args.meta)
    return args;
  return Object.assign({}, args, {
    meta: Object.assign({}, args.meta, {
      states: getMergedStates(args.meta.states)
    })
  });
}

// Exposed for unit testing only.
export function __resetPublicLibraryCacheForTest() {
  plCatalog = {};
  plCatalogHash = null;
  plStats = {};
  plStatsVersion = 0;
  plLoadingHash = null;
  plFetchGen = 0;
  statsLoadingVersion = 0;
  statsFetchGen = 0;
  plUpdatedCallbacks = [];
}
