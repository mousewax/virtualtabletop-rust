# VirtualTabletop.io — Node.js to Rust Migration Plan

This document is the Phase 1 codebase audit and architecture specification for the drop-in Rust server replacement in `server-rust/`. Every route, WebSocket event, disk layout, and behavioral quirk below was audited directly against `server.mjs`, `server/*.mjs`, and the client modules they import (`client/js/color.js`, `client/js/calculateLayout.js`, `client/js/legacymoderegistry.js`).

---

## 1. Complete HTTP Route Inventory

All HTTP routes are mounted under `Config.get('urlPrefix')` (default `""`). Route precedence matches Express registration order in `server.mjs`.

### 1.1 Static Assets, Client Bundles & Discovery

| # | Method | Path | Query / Body | Response Status, Headers & Format | Notes / Parity Quirks |
|---|--------|------|--------------|-----------------------------------|-----------------------|
| 1 | `GET`/`HEAD` | `/*` (mounted first) | — | Static files from `<cwd>/client` | Express serves `client/` before dynamic routes, so static files in `client/` shadow `/:room`. |
| 2 | `GET` | `<config.adminURL>` | — | `200 text/html`: `<h1>Active rooms</h1>` + `<p><b><a href='{id}'>{id}</a></b> playing {game}: {players} ({deltaID} deltas transmitted)</p>` | Registered **only** when `config.adminURL` is truthy. |
| 3 | `GET` | `/fonts.css` | — | `200 text/css`, `Cache-Control: public, max-age=300`, `Expires: <+5m>` | Serves `client/css/fonts.css` at root so relative font URLs work inside card HTML iframes. |
| 4 | `GET` | `/i/fonts/` | — | Sets `Cache-Control: public, max-age=300`, `Expires: <+5m>`, then falls through to `/i` static | **PARITY:** Express `router.get('/i/fonts/', cache5m)` only sets headers on exact `/i/fonts/` (falls through to static). |
| 5 | `GET` | `/i/fonts/symbols.json` | Header `Accept-Encoding` | `Vary: Accept-Encoding`; if `\bgzip\b`: `200 application/json`, `Content-Encoding: gzip` (startup-compressed buffer); else falls through to `/i` static | Pre-gzipped at startup (`Z_BEST_COMPRESSION`). |
| 6 | `GET`/`HEAD` | `/i/*` | — | Static files from `<cwd>/assets` | Icons, cards, audio, fonts, noto-emoji, branding, etc. |
| 7 | `GET` | `/scripts/:name` | Header `Accept-Encoding` | Only handles `name == "fflate"` (else falls through → `404`). `200 application/javascript`, `Vary: Accept-Encoding`, gzipped or raw `node_modules/fflate/umd/index.js` | Loaded on demand by client `loadZipLibrary()`. |
| 8 | `GET`/`HEAD` | `/edit.js` | Query `serverStart` (optional), `retry` (ignored) | `Content-Type: text/javascript`, `X-Server-Start: <epoch_ms>`, `Vary: Accept-Encoding`. If `serverStart` query is present and `!= serverStart`: `409` with JS comment `// this server is running build <ms> ...`. Else `200` with minified/gzipped editor bundle. | Client calls `HEAD /edit.js` in `checkForServerRestart()` to inspect `X-Server-Start`. |
| 9 | `GET` | `/` | — | `302 Found` redirect to `<emptyRoomID>` | Relative redirect to a random 4-char base36 room ID (`Math.random().toString(36).substring(3, 7)`) not present in `save/rooms/<id>.json`. |
| 10 | `GET` | `/:room`<br>`/game/:plName`<br>`/game/:shareID/:name`<br>`/tutorial/:plName`<br>`/game/:shareID/:name/ROOM\::roomInPath`<br>`/tutorial/:plName/ROOM\::roomInPath`<br>`/library/:folder/:plName` | Header `User-Agent`, `Accept-Encoding` | **Normal browser:** `200 text/html`, `Vary: Accept-Encoding`, bundled `room.html` (gzipped or plain).<br>**Invalid room chars** (not `/^[A-Za-z0-9_-]+$/`): `200` text `'Invalid characters in room ID.'`.<br>**Bot `User-Agent`** (matches `crawler-user-agents.json` excluding `HeadlessChrome`): `200 text/html` OpenGraph `<meta property="og:...">` + fallback `<p>`. | If `!roomNamesCaseSensitive`, `roomID` is lowercased. **PARITY QUIRK:** See §6.3 regarding `String(req.params.room)` on `/game/*` routes. |

### 1.2 Assets (Content-Addressed Storage)

| # | Method | Path | Query / Body | Response Status, Headers & Format | Notes / Parity Quirks |
|---|--------|------|--------------|-----------------------------------|-----------------------|
| 11 | `POST` | `/assetcheck` | JSON array of strings (limit `10mb`) | `200 application/json`: `{ "<asset>": true \| false }` | Only keys matching `/^[0-9_-]+$/` are checked via `Config.resolveAsset()`. Non-array body returns `{}`. |
| 12 | `GET` | `/assets/:name` | — | `200` raw bytes; `Content-Type` sniffed via magic bytes (`AssetType.contentType`, omitted/octet-stream if unknown); `Cache-Control: public, max-age=30000000`, `Expires: <+30,000,000s>`. Invalid name or missing file → `404`. | Checks public library assets first, then `save/assets/<name>`. |
| 13 | `PUT` | `/asset` | Raw binary body (limit `10mb`) | `200 text/html` (Express default string): `/assets/<crc32>_<len>` | Computes **signed** 32-bit CRC32 (`i32`) + byte length. Deduplicates via `Config.resolveAsset()` before atomic write. |
| 14 | `PUT` | `/asset/:link` | Path param `link` (URL-encoded external URL) | `200`: `/assets/<crc32>_<len>`, or `404`: `'Downloading external asset failed.'` | Fetches external URL server-side, stores deduplicated asset. |

### 1.3 Room State, Downloads, Uploads & Server Migration

| # | Method | Path | Query / Body | Response Status, Headers & Format | Notes / Parity Quirks |
|---|--------|------|--------------|-----------------------------------|-----------------------|
| 15 | `OPTIONS` | `/state/:room` | — | `200 OK`, `Access-Control-Allow-Origin: *`, `Access-Control-Allow-Methods: GET,PUT,OPTIONS`, `Access-Control-Allow-Headers: Content-Type` | CORS preflight (`allowCORS`). |
| 16 | `GET` | `/state/:room` | — | `200 application/json`, `Access-Control-Allow-Origin: *`, pretty-printed (`  ` indent) room state with `_meta: { version, gameSettings }`. Invalid room ID → `404` `'Invalid room.'`. | Loads room if not active. |
| 17 | `GET` | `/state/:room/false` | — | Same as above, but `_meta` is completely omitted. | Used by tools/integrations requesting raw widgets only. |
| 18 | `PUT` | `/state/:room` | JSON object (limit `10mb`) | `Access-Control-Allow-Origin: *`. Valid object & room → `200` `'OK'` (calls `room.setState`). Invalid room → `404` `'Invalid room.'`. Non-object body → `200` `'not a valid JSON object'`. | Note: Express `typeof req.body == 'object'` is also true for JSON `null` / arrays unless guarded; we will match safely. |
| 19 | `PUT` | `/setLegacyMode/:room/:name/:value` | — | `200` `'OK'` | Sets `gameSettings.legacyModes[name] = (value === 'true')`, broadcasts `meta` + `state`. |
| 20 | `GET` | `/dl/:room`<br>`/dl/:room/:state`<br>`/dl/:room/:state/:variant` | — | `200 application/zip`, `Content-Disposition: attachment; filename="<sanitized>"`, ZIP bytes. Missing state/variant → `404` `UserError`. | No `state`: `.vttc` (uncompressed ZIP of each state's `.vtt`/`.vtts`). With `state`: `.vtt` (or `.vtts` if `savePlayers`), deflated ZIP with `<vID>.json` + `assets/*`. Filename sanitized via `/[^A-Za-z0-9._-]/g -> '_'`. |
| 21 | `GET` | `/createTempState/:room` | — | `200` plain text `<filenameSuffix>` (`<epoch_ms><4-char-base36>`) | Snapshots current room state into `save/states/<room>--TEMPSTATE--<suffix>--0.json`. |
| 22 | `PUT` | `/createTempState/:room/:tempID` | Raw ZIP/VTT/PCIO/TTS body (limit `500mb`), `tempID` matches `/^[a-z0-9]{8}$/` | `200` plain text `<tempID>` | Parses uploaded archive via `FileLoader.readStatesFromBuffer` and writes temp state JSON files. |
| 23 | `PUT` | `/addState/:room/:id/:type/:name`<br>`/addState/:room/:id/:type/:name/:addAsVariant` | Raw body (limit `500mb`) | Validates `id` and `addAsVariant` against `/^[A-Za-z0-9.: _-]+$/` (else `403` `'Invalid characters in parameters'`). Returns `200` `'OK'` (or `403`/`404` `UserError`). | `type` is `'file'`, `'link'`, `'state'`, or `'room'`. For `'link'`, body is UTF-8 URL string. |
| 24 | `GET` | `/saveCurrentState/:room/:mode/:name` | — | Validates `mode` against `/^[A-Za-z0-9.: _-]+$/` (else `403`). Returns `200` `'OK'`. | `mode` ∈ `activeVariant`, `addVariant`, `addState`, `quickSave`. |
| 25 | `PUT` | `/moveServer/:room/:returnServer/:returnState` | Raw ZIP body (limit `500mb`) | `200` `'OK'` | Receives room transfer from another VTT server (`returnServer` is URL-encoded origin or `'RETURN'`; `returnState` is `'true'`/`'false'`). |

### 1.4 Sharing, Library Catalog, Custom Widgets & Utility Endpoints

| # | Method | Path | Query / Body | Response Status, Headers & Format | Notes / Parity Quirks |
|---|--------|------|--------------|-----------------------------------|-----------------------|
| 26 | `GET` | `/share/:room/:state` | — | `200` string: `<urlPrefix>/game/<8-char-id>` | Reuses existing share target `/dl/<room>/<state>` in `shares.json` if present; otherwise flushes room to disk, creates `/s/<8-char>`, persists `shares.json`. |
| 27 | `GET` | `/s/:link/:junk` | — | Delegates to `downloadState` (`200 application/zip`), or `404` `'Invalid share.'` | Resolves `/s/<link>` via `shares.json`. |
| 28 | `OPTIONS` & `GET` | `/api/addShareToRoom/:room/:share` | — | CORS `*`. Unknown share → `404`. Invalid room → `404` `'Invalid room.'`. Success → `200` string `<newStateID>`. | `PL:<cat>:<name>` stars the public library game; share ID adds a linked state pointing to `${externalURL}/s/${share}/name.vtt`. |
| 29 | `OPTIONS` & `GET` | `/api/shareDetails/:share` | — | CORS `*`, `200 application/json`: state metadata merged with `{ emptyRoomID }` (or `null`), or `404` `'Invalid share.'`. | Loads `'dummy'` room for `PL:*` shares, or target room for `/s/*` shares. |
| 30 | `GET` | `/api/library/decks` | — | `200 application/json`: array of deck summary entries enriched with live `stars` & `timePlayed` | Lazily built on first request, invalidated on public library edits. Filters out standard 52-card French decks and duplicates within a game. |
| 31 | `GET` | `/api/library/decks/:library/:game/:file/:deck` | — | `200 application/json`: `{ deck, cards }` (context properties stripped), or `404` | Context properties stripped: `id`, `parent`, `fixedParent`, `owner`, `x`, `y`, `z`, `inheritFrom`, `linkedToSeat`, `onlyVisibleForSeat`. |
| 32 | `GET` | `/api/emojiVariants` | — | `200 application/json`: array of hex codepoint strings (e.g. `"1f44d_1f3fb"`) | Scanned once at startup from `assets/noto-emoji/emoji_u*.svg` containing skin-tone modifiers `1f3fb`–`1f3ff`. |
| 33 | `GET` | `/api/widgets` | — | `200 application/json`: `{ widgets: [...], groups: [...] }` | Loaded at startup from `assets/widgets.json` (defaults to `{ widgets: [], groups: [] }`). |
| 34 | `PUT` | `/api/widgets` | JSON `{ widgets, groups }` (limit `10mb`) | If `!allowPublicLibraryEdits`: `403` `'Public library edits are disabled.'`. Else updates in-memory state, atomically writes `assets/widgets.json` (2-space indent), returns `200` `'OK'`. | |
| 35 | `POST` | `/api/decksFromLink` | JSON `{ link }` (limit `1mb`) | `200 application/json`: `[{ deck, cardCounts, source }]`. Missing/non-HTTP or non-TTS link → `400` `UserError`. Load failure → `404` `UserError`. | Strict SSRF guard: only allows Steam Workshop TTS links (`?id=[0-9]+`). Runs `FileUpdater` on each variant and counts only `cardTypes` registered on each deck. |
| 36 | `PUT` | `/clientError` | JSON body (limit `50mb`) | Rate-limited when `body.type == 'feedback'` (15s per IP; returns `200` `'Please wait a few seconds before sending more feedback.'`). Otherwise saves `save/errors/<8-char>.json` (2-space indent) and returns `200` `<errorID>`. Non-object → `200` `'not a valid JSON object'`. | Evicts expired IP entries when cooldown map exceeds 1000 entries. |
| 37 | `POST` | `/heapsnapshot` | — | **Node/V8-specific** (`v8.getHeapSnapshot()` → `memory.heapsnapshot`; never writes an HTTP response in Node). | **FLAGGED FOR REVIEW:** See §6.6. |
| 38 | `POST` | `/quit` | — | Terminates server process (`process.exit()`). | Triggers graceful room unload + statistics save via shutdown handler. |

### 1.5 Error Response Format (`server/logging.mjs`)

- **Body Too Large (`413`)**:
  - Known size: `The file is <size> - the limit is <limit>.`
  - Unknown size: `The file is bigger - the limit is <limit>.`
  - Formatting: `>= 1048576` bytes → `+(bytes / 1048576).toFixed(1) + " MiB"` (strips trailing `.0`), else `Math.ceil(bytes / 1024) + " KiB"`.
- **`UserError`**: HTTP status `err.code`, plain text `err.message`.
- **Unhandled errors**: Logs `ERROR - URL <originalUrl> - <err>` to stdout; returns `500` `'Internal Server Error'`.

---

## 2. Complete WebSocket Protocol Inventory

### 2.1 Transport & Connection Handshake

- **Upgrade matching:** `server/websocket.mjs` intercepts HTTP `Upgrade: websocket` on **any URL path** (because the client connects to `location.href.replace(/\/[^\/]*$/, '').replace(/^http/, 'ws')`, which varies across `/`, `/<urlPrefix>`, `/game/<shareID>`, `/library/<folder>`, etc.).
- **Frame format:** Every message in both directions is a UTF-8 JSON text frame:
  ```json
  { "func": "<eventName>", "args": <payload> }
  ```
- **On connect:** Server immediately sends `{ "func": "serverStart", "args": <unix_epoch_ms> }`.
- **On join:** Client sends `{ "func": "room", "args": { "playerName": "...", "roomID": "..." } }`. Server loads the room (if not already active), assigns a globally unique monotonic `sessionID` (`u64`, starting at `1`), adds the player, sends `sessionID`, broadcasts `meta` to the room, and sends either `redirect` (if `redirectTo` is set) or `state` (with `_meta.deltaID = room.deltaID`) + inactive `mouse` snapshots for all other players, plus `tracing: "enable"` if tracing is enabled.
- **On JSON parse error / unhandled WebSocket exception:** Server sends `{ "func": "internal_error", "args": "<func_or_unknown>" }` and immediately closes the WebSocket.
- **On `UserError` inside handler:** Server sends `{ "func": "error", "args": "<code > - <message>" }` and keeps the connection open.
- **Simulated lag:** When `config.simulateServerLag > 0`, outbound player messages are delayed by `simulateServerLag` ms (`tokio::time::sleep` in the per-connection writer or delayed task — preserving FIFO ordering per connection!).

### 2.2 Client → Server Events

| Event (`func`) | `args` Schema | Handler Behavior & Broadcast Side Effects |
|----------------|---------------|-------------------------------------------|
| `room` | `{ playerName: string, roomID: string }` | Handled by connection layer before room attachment. Validates `roomID` (`/^[A-Za-z0-9_-]+$/`), loads room, spawns/joins `Player`. |
| `delta` | `{ id: number, s: { [widgetID]: null \| { [prop]: val \| null } }, deltaSendId?: any }` | Runs conflict detection (§2.4). If valid, applies delta in-place to `room.state`, increments `room.deltaID`, sends `deltaConfirm` (if `deltaSendId` present) to sender, and broadcasts `delta` to all **other** players (or broadcasts full `state` + `meta` if sender was `waitingForDeltaFromPlayer`). |
| `confirm` | *(omitted)* | Clears `player.waitingForStateConfirmation = false` (acknowledges resync after conflict). |
| `mouse` | `{ x?, y?, pressed?, target?, hidden?, inactive?, editMode?, activeOverlay?, ... }` | Stores in `room.lastMouseState[player]` and broadcasts `mouse: { player: player.name, mouseState }` to **all** players (including sender). |
| `audio` | `{ players: string[], ... }` | Forwards `audio` event verbatim to all players if `players.length === 0`, or only players whose `name` is in `args.players`. |
| `rename` | `{ oldName: string, newName: string, updateWidgets?: boolean, sessionID?: number }` | Trims `newName`; rejects empty/same or taking name of a connected player referenced in widgets (`owner`/`player`/`artist`). Updates `_meta.players`, sends `rename` to matching session(s), cleans up old name (or abandoned Guest), optionally emits widget `delta` via `renamePlayerInWidgets`, broadcasts `meta`. |
| `playerColor` | `{ player: string, color: string }` | Sets `_meta.players[player] = color`, broadcasts `meta`. |
| `addLocalPlayer` | `{ player: string }` | Trims name; if non-empty and not in `_meta.players`, assigns `randomHue(_meta.players)` color, broadcasts `meta`. |
| `removeLocalPlayer` | `{ player: string }` | Ignored if any active session has that name; else deletes `_meta.players[player]`, broadcasts `meta`. |
| `loadState` | `{ stateID: string, variantID: number\|string, linkSourceStateID?: string, delayForGameStartRoutine?: boolean }` | Loads variant from link or filesystem, runs `FileUpdater`, normalizes `gameSettings`, updates `_meta.activeState`, broadcasts `state` (or delays for `gameStartRoutine` if requested) and `meta`. |
| `editState` | `{ id: string, meta: object, variantInput: object, variantOperationQueue: Op[] }` | Processes variant ops (`create`, `save`, `newLink`, `up`, `down`, `delete`) with atomic temp-file swaps. If 0 variants remain, calls `removeState`. Merges `variantInput` and `meta`, persists public library meta if `PL:*`, broadcasts `meta`. |
| `removeState` | `stateID: string` | Guarded by `allowPublicLibraryEdits` for `PL:*`. Deletes variant files (and PL game directory), removes `_meta.states[stateID]`, refreshes PL across all rooms or broadcasts `meta`. |
| `saveState` | `{ players: string, updateCurrentSave?: boolean }` | If `updateCurrentSave`: overwrites active `saveStateID` variant 0 and updates `saveDate`. Else creates a new 4-char save state cloning current room state and sets `activeState.saveStateID`. Broadcasts `meta`. |
| `unlinkState` | `stateID: string` | Downloads every linked variant into local `save/states/`, removes `link` properties from variants and state, broadcasts `meta`. |
| `toggleStateStar` | `publicLibraryName: string` | Toggles `_meta.starred[name]` (`1` / deleted), updates global `Statistics.starsPerState`, adjusts `state.stars` in room, broadcasts `meta`. |
| `addStateToPublicLibrary` | `string \| { id: string, library: string, category: string }` | Guarded by `allowPublicLibraryEdits`. Verifies all referenced assets exist, writes variant JSONs + copies assets to `library/<folder>/<sanitizedName>/`, invalidates PL cache and reloads all active rooms, removes original room state. |
| `moveStateWithinPublicLibrary` | `{ id: string, newLibrary: string, newCategory: string }` | Guarded by `allowPublicLibraryEdits`. Moves game directory on disk, invalidates `Config.publicLibraryAssets` & `Room.publicLibrary`, reloads all active rooms updating `activeState`, `saveState`, `saveLinkState`, and `plStateID` references. |
| `setGameSettings` | `gameSettings: object` | Normalizes `boardSize` (sending `error` to player if clamped/invalid), stores `_meta.gameSettings`, broadcasts `meta`; if `legacyModes` JSON changed, also broadcasts full `state`. |
| `setRedirect` | `target: string` | Looks up `betaServers[target]` / `legacyServers[target]` (or `returnServer` when `'return'`), calls remote `/assetcheck`, builds ZIP of state + missing assets, `PUT /moveServer/...`, sets `_meta.redirectTo`, broadcasts `redirect`. On failure sends `error` to player. |
| `trace` | `{ type, ... }` (or string) | If `!traceIsEnabled()` and `type == 'enable'`, enables tracing, opens `.trace` file with `init` record, broadcasts `tracing: "enable"`. Appends timestamped JSON record to trace file. |
| `requestInput` | `{ sessionID, widgetID, overlay, overlaysByTarget?, variables, collections, collectionsByTarget?, targets: string[] }` | Deduplicates `targets`, resolves to connected `Player`s. If any target is unreachable, replies `inputResult: { sessionID, cancelled: true }`. Otherwise tracks session by connection and sends `showInput` to each target. |
| `inputResult` | `{ sessionID, cancelled, variables?, collections? }` | Forwards to initiator with original target name. If `cancelled`, sends `hideInput` to remaining targets and deletes session. Else removes responder from remaining list and calls `removeFromInputBlock`. |
| `abortInput` | `{ sessionID }` | Only allowed by session initiator; sends `hideInput` to all remaining targets and deletes session. |
| `cancelInput` | `{ blockID }` | Looks up `inputBlocks[blockID]` and sends `inputCancelled: { sessionID: blockID }` to its initiator. |
| `inputBlock` | `{ blockID, show: boolean, waitingFor?: string[], header?: string }` | If `show`: stores block and sends `inputBlock` to all players NOT in `waitingFor`. If `!show`: deletes block and broadcasts `{ blockID, show: false }` to all players. |
| `inputBlockAnswered` | `{ sessionID }` | Removes `player.name` from `inputBlocks[sessionID].waitingFor` and refreshes `inputBlock` for non-waiting players. |
| *(ignored)* `enableTrace` | *(none)* | Sent by `client/js/connection.js` when `?trace` URL param is set, but not handled in `Player.messageReceived` (ignored without error). |

### 2.3 Server → Client Events

| Event (`func`) | `args` Schema | Recipients |
|----------------|---------------|------------|
| `serverStart` | `number` (epoch ms) | Newly connected client |
| `sessionID` | `number` (monotonic u64) | Joining player |
| `meta` | `{ meta: _meta, activePlayers: string[], sessions: { sessionID, player }[] }` | All players in room |
| `state` | Full room state object (with `_meta.deltaID`) | Joining player, conflicting player, gameStartRoutine initiator, or all players |
| `delta` | `{ id: number, s: { ... } }` | All players except sender (or all players on `renamePlayerInWidgets`) |
| `deltaConfirm` | `{ id: any }` | Sender of delta with `deltaSendId` |
| `mouse` | `{ player: string, mouseState: object }` | All players in room (or joining player for initial inactive snapshots) |
| `audio` | Passthrough `args` | All or targeted players |
| `rename` | `string` (`newName`) | Renamed player session(s) |
| `redirect` | `string` (`<url>/<roomID>`) | Joining player or all players |
| `tracing` | `'enable'` | Joining player or all players |
| `showInput` | `{ sessionID, widgetID, overlay, variables, collections }` | Each target player |
| `hideInput` | `{ sessionID }` | Remaining targets on cancel/abort/disconnect |
| `inputResult` | `{ sessionID, player?, cancelled, variables?, collections? }` | Input session initiator |
| `inputCancelled` | `{ sessionID }` | Input block initiator |
| `inputBlock` | `{ blockID, show: true, waitingFor, header }` or `{ blockID, show: false }` | Non-waiting players (show) / all players (hide) |
| `error` | `string` | Requesting player |
| `internal_error` | `string` (`func` or `'unknown'`) | Failing player (immediately followed by WS close) |

### 2.4 Real-Time Delta Application, Conflict Detection & Broadcast Semantics

1. **Per-player conflict tracking (`Player`):**
   - Tracks `latestDeltaIDbyDifferentPlayer` (initialized to `room.deltaID`), `waitingForStateConfirmation: bool`, and `possiblyConflictingDeltas: Vec<Delta>` (every `delta` sent *to* this player since their last accepted delta).
   - While `waitingForStateConfirmation == true`, incoming `delta` messages are silently dropped until the client sends `confirm`.
2. **Conflict rules (checked when `delta.id < player.latestDeltaIDbyDifferentPlayer`):**
   - Iterates `conflictDelta` in `possiblyConflictingDeltas` where `conflictDelta.id > delta.id`:
     - Both delete same widget (`null` & `null`) → OK.
     - One deletes widget and the other modifies/creates it → **conflict** (`<deletion>`).
     - Both modify the same property of the same widget to **different values** (`!==` JS strict inequality) → **conflict** (`key`).
     - Either sets `parent` or `deck` to a widget ID deleted by the other delta → **conflict** (`<parentDeletion>` / `<deckDeletion>`).
3. **Missing-widget guard:**
   - For each `widgetID` in `delta.s`: if `!room.state[widgetID]` and `delta.s[widgetID]` is truthy (non-null object) and `!delta.s[widgetID].id` → client is trying to patch a non-existent widget → sets `waitingForStateConfirmation = true` and triggers `receiveInvalidDelta(..., '<modification>')`.
4. **Conflict resolution (`receiveInvalidDelta`):**
   - Scans `room.state` for any widget with `dropShadowOwner == player.name`, deletes it and clears `dropShadowWidget: null` on its `clonedFrom` widget via an internal `receiveDelta`.
   - Increments `room.deltaID`, sets `state._meta.deltaID = room.deltaID`, and sends full `state` to the offending player.
5. **Applying valid deltas (`receiveDelta`):**
   - Clears `player.possiblyConflictingDeltas`.
   - Applies shallow-per-widget merge: `delta.s[w] === null` deletes widget; missing widget sets `state[w] = delta.s[w]`; existing widget iterates keys where `null` deletes property and non-null sets property.
   - Assigns `delta.id = ++room.deltaID`.
   - If `delta.deltaSendId` is truthy: sends `deltaConfirm: { id: delta.deltaSendId }` to sender and removes `deltaSendId` before broadcasting.
   - If `room.waitingForDeltaFromPlayer == player` (from `loadState` with `delayForGameStartRoutine`): clears the flag, broadcasts full `state` to all other players, and broadcasts `meta`. Otherwise broadcasts `delta` to all other players.
6. **Undo / Redo:**
   - **Audit finding:** Undo/redo history is **100% client-side** (`client/js/editor/sidebar/undo.js` and `toolbar/undo.js`), sending standard `delta` messages over WebSocket. No special server-side undo state exists.

---

## 3. Disk Persistence, Caching & State Lifecycle

### 3.1 Configuration (`config.json` & `config.template.json`)

- **First-start bootstrap:**
  - If `<cwd>/config.json` does not exist, atomically copies `config.template.json` → `config.json`.
  - If `<cwd>/client/css/custom.css` does not exist, atomically copies `client/css/custom_template.css` → `client/css/custom.css`.
- **Loading & precedence:**
  - Reads `config.template.json`, shallow-merges `config.json` on top.
  - `Config.get(key)`: checks `process.env[key.toUpperCase()]` first (returns raw string override if set), otherwise `config[key]`.
  - `Config.directory(index)`: if `VTT_SAVE_DIR` env var is set, overrides `'save'` (`$VTT_SAVE_DIR`) and `'assets'` (`$VTT_SAVE_DIR/assets`). Otherwise resolves absolute paths verbatim or joins relative paths to `<cwd>`.
- **Client config projection (`getClientConfig()`):**
  - Strictly allowlisted to 7 keys injected into `room.html`: `allowPublicLibraryEdits`, `betaServers`, `customTab`, `libraries`, `roomNamesCaseSensitive`, `serverName`, `urlPrefix`. Server-only keys (`adminURL`, `directories`, `legacyServers`, `port`, etc.) are never exposed.
- **Startup directory creation:** Ensures `assetsdir`, `savedir/rooms`, `savedir/states`, `savedir/links`, and `savedir/errors` exist (`mkdir -p`).

### 3.2 Filesystem Layout & Atomic Writes

All persistent writes use `FileWriter` semantics: write to `<target>.tmp` in the same directory and `rename` atomically over `<target>` (cleaning up `.tmp` on failure). Room autosaves use `<roomFile>.tmp-<pid>-<seq>` with a generation token so a stale async autosave can never overwrite a newer synchronous save or a deleted empty room.

| Path | Format | Read / Write Lifecycle |
|------|--------|------------------------|
| `save/rooms/<roomID>.json` | Compact JSON (`_meta.states` stripped of `PL:*` keys) | Loaded on room join/HTTP access; autosaved asynchronously every 60s; synchronously saved on `/share`, unload, and process shutdown (`SIGINT`/`SIGTERM`). Unlinked on unload if room is empty (only `_meta`, no non-PL games, no stars, no `redirectTo`/`returnServer`). |
| `save/states/<roomID>-<sanitizedStateID>-<sanitizedVariantID>.json` | Pretty JSON (`  `), `_meta: { version, gameSettings }` | Created on `addState`, `saveCurrentState`, `saveState`, `unlinkState`, `editState` (temp-file promote/reorder). Sanitization: `[^a-z0-9]` → `_`. |
| `save/states/<roomID>--TEMPSTATE--<suffix>--<i>.json` | Compact JSON | Created by `GET/PUT /createTempState`, promoted & moved into regular variant files by `editState` (`create`/`save` ops). |
| `save/assets/<crc32>_<bytes>` | Raw binary (no extension) | Content-addressed using signed `i32` CRC32 + byte length. Deduplicated against both public library assets and `save/assets/`. |
| `save/shares.json` | JSON map `{ "/s/<8char>": "/dl/<room>/<state>" }` | Loaded once at startup; written synchronously on new `/share/:room/:state`. |
| `save/statistics.json` | Pretty JSON `{ starsPerState: {}, timePerState: {} }` | Loaded at startup; updated in memory on `toggleStateStar` and every 60s for active PL rooms with delta activity; written every 60s and on graceful shutdown (only if server successfully bound its port!). |
| `save/links.json` & `save/links/<6char>` | JSON index `{ [url]: { filename, time, status, etag } }` + cached parsed states JSON | 2-hour TTL (or infinite if `etag === null`); uses `If-None-Match` conditional GETs. Bypasses network for self-hosted share URLs (`checkForLinkToOwnServer`). |
| `save/errors/<id>.json` & `save/errors/<4char>` | Pretty JSON (client errors) / raw buffer (failed uploads) | Written by `PUT /clientError` and failed `addState` loads. |
| `save/<roomID>-<epoch_ms>.trace` | JSON array written incrementally (`[\n  {...},\n ... \n]`) | Opened when tracing enabled; appended synchronously per traced event; closed with `\n]` on `unload`. |
| `save/minify-cache/<sha256>/` | `entry.json` + 7 bundle files (`room.html`, `.gz`, `edit.js`, `.gz`, `fflate.js`, `.gz`, `symbols.json.gz`) | LRU-pruned to 5 entries + cleans `.tmp-*` older than 1h. |
| `library/<category>/<game>/<0..n>.json` & `.../assets/<file>` | Pretty JSON + raw assets | Recursively scanned for directories containing `[0-9]+.json`. Cached in memory (`Room.publicLibrary`, `Config.publicLibraryAssets`, `LibraryDecks` cache); invalidated when `allowPublicLibraryEdits` mutations occur. |
| `assets/widgets.json` | Pretty JSON `{ widgets: [], groups: [] }` | Read at startup; written on `PUT /api/widgets`. |
| `assets/noto-emoji/emoji_u*.svg` | SVG files | Directory scanned once at startup for `/api/emojiVariants`. |

### 3.3 `.vtt` / `.vttc` / `.pcio` / TTS Archive Handling & Limits

- **Archive detection (`FileLoader.readStatesFromBuffer`):**
  1. Lists ZIP entries **without decompressing** (`Zip.list`).
  2. `WorkshopUpload` present → TTS ZIP (`TTS.fromZIP`).
  3. `widgets.json` present → PlayingCards.io (`PCIO` importer).
  4. Top-level `[^/]+\.json` present → VTT archive (`{ VTT: variants[] }`, optionally recording `_variantNameList` for `#state/variant` links).
  5. Otherwise scans for `*.vtt` / `*.pcio` nested archives (`.vttc` collection).
- **Decompression size limits (checked on ZIP index before inflating):**
  - Nested `.vtt`/`.pcio` inside `.vttc`: `< 100 MiB` (`104_857_600` bytes), else `403` `UserError`.
  - Variant JSON file: `< 20 MiB` (`20_971_520` bytes), else `403` `UserError`.
  - Asset file (`^/?assets` or `^/?userassets`): `< 10 MiB` (`10_485_760` bytes), else `403` `UserError` (or warning in PCIO).
- **Version check:** Variant `_meta.version` must be a number in `0..=24` (`VERSION = 24`), else `403` `UserError`.
- **Schema migrations (`FileUpdater` v1 → v24 + `LEGACY_MODES`):**
  - Runs automatically on room load, `setState`, and `POST /api/decksFromLink`.
  - Includes all 24 version upgrades (`v2`–`v24`) and all 4 legacy mode detectors (`convertNumericVarParametersToNumbers`, `useOneAsDefaultForVarParameters`, `useIframeForHtmlCards`, `disableHolderImageWidget`).
  - Room load also runs `migrateOldPublicLibraryLinks` (`metaVersion` `undefined` → `1`) and `migrateBrokenSaveWithoutVersion` (`metaVersion` `< 2` → `2`), plus `updateLinkedStates`, `removeInvalidPublicLibraryLinks`, `removeStatesWithoutVariants`, and `normalizeGameSettings`.

### 3.4 Room Lifecycle & Idle Cleanup

- **Creation / loading:** Triggered on-demand by HTTP routes or WebSocket `room` join. Starts a **5-second unload timer** immediately upon construction.
- **Loading guard:** If the 5s timer fires while `isLoading == true` (e.g., slow remote linked states), the timer reschedules for another 5s rather than unloading a half-loaded room.
- **Player join:** Cancels unload timer.
- **Player leave:** Removes player, cleans up `lastMouseState`, runs `cleanupInputForPlayer` (cancels/hides active input sessions & blocks), deletes `Guest*` entry from `_meta.players` if no other session shares the name and no widget references it, broadcasts `meta`. If `players.isEmpty()`, immediately calls `unload()`.
- **Autosave loop:** Single 60s timer (non-overlapping) iterates active rooms, calls `updateTimeStatistics()` and `writeToFilesystemAsync()`, then flushes `statistics.json`.
- **Graceful shutdown (`SIGINT`, `SIGTERM`):** Only if HTTP listener bound successfully, unloads all active rooms synchronously and writes `statistics.json`.

---

## 4. Proposed Rust Architecture & Crate Structure

### 4.1 Cargo Workspace / Crate Layout (`server-rust/`)

```
server-rust/
├── Cargo.toml
├── MIGRATION_PLAN.md
├── AGENTS.md
├── src/
│   ├── main.rs                  # CLI/env bootstrap, graceful shutdown, autosave task, server bind
│   ├── lib.rs                   # App builder (reusable by integration tests)
│   ├── config.rs                # config.json + template bootstrap, env overrides, asset resolution
│   ├── error.rs                 # AppError / UserError -> exact HTTP status/text & WS error mapping
│   ├── logging.rs               # tracing setup + Node-compatible fatal/startup error messages
│   ├── file_writer.rs           # Atomic write-through-temp & copy-through-temp helpers
│   ├── asset_type.rs            # Magic-byte + safe SVG Content-Type sniffer (exact parity)
│   ├── color.rs                 # randomHue() & hex/RGB helpers (from client/js/color.js)
│   ├── layout.rs                # MIN/MAX_BOARD_SIZE & normalizeBoardSize()
│   ├── statistics.rs            # Thread-safe Statistics store + persistence
│   ├── shares.rs                # Thread-safe sharedLinks store (shares.json)
│   ├── emoji_variants.rs        # Startup scan of assets/noto-emoji
│   ├── crawlers.rs              # crawler-user-agents.json loader & matcher
│   ├── zip_util.rs              # Blocking-pool ZIP list/read/create helpers
│   ├── bundle/
│   │   ├── mod.rs               # Startup client/editor bundle assembly, gzip, minify-cache
│   │   └── minify.rs            # JS/CSS/HTML bundling & optional minification
│   ├── http/
│   │   ├── mod.rs               # Axum router mounted at urlPrefix + WS upgrade interceptor
│   │   ├── static_routes.rs     # client/, /i/, /fonts.css, /scripts/fflate, /edit.js, room HTML
│   │   ├── assets.rs            # GET /assets/:name, POST /assetcheck, PUT /asset, PUT /asset/:link
│   │   ├── state.rs             # /state/:room, /setLegacyMode, /dl/*, /createTempState, /addState, /saveCurrentState, /moveServer
│   │   ├── api.rs               # /api/library/decks*, /api/widgets, /api/emojiVariants, /api/shareDetails, /api/addShareToRoom, /api/decksFromLink, /share, /s
│   │   └── util.rs              # /clientError (with IP cooldown), /adminURL, /quit, /heapsnapshot
│   ├── ws/
│   │   ├── mod.rs               # Any-path WebSocket upgrade handler & connection loop
│   │   └── protocol.rs          # Typed envelopes, incoming/outgoing WS message enums
│   ├── room/
│   │   ├── mod.rs               # RoomRegistry (DashMap<RoomId, RoomHandle>) + global PL reload
│   │   ├── actor.rs             # Actor-per-room tokio task, event loop, 5s unload timer, autosave
│   │   ├── state.rs             # RoomState, delta conflict detection, input sessions/blocks, tracing
│   │   ├── persistence.rs       # Room/variant/PL disk read/write, migrations, downloads, redirects
│   │   └── public_library.rs    # Shared cached PublicLibrary index + LibraryDecks catalog
│   ├── updater/
│   │   ├── mod.rs               # FileUpdater (v1 -> v24)
│   │   └── legacy_modes.rs      # LEGACY_MODES registry & detectors
│   └── importers/
│       ├── mod.rs               # FileLoader (ZIP/link dispatch, link cache, self-link fast path)
│       ├── pcio.rs              # PlayingCards.io (.pcio) importer
│       └── tts.rs               # Tabletop Simulator (.zip / Steam Workshop BSON) importer
├── tests/                       # Rust unit & integration tests (HTTP, WS, FileUpdater, importers)
└── parity-tests/                # Node-vs-Rust black-box differential parity harness
```

### 4.2 Concurrency Model: Actor-per-Room

Per `server-rust/AGENTS.md`, we adopt an **Actor-per-Room** architecture:

1. **Registry (`RoomRegistry`):**
   - Backed by `DashMap<String, RoomEntry>` where `RoomEntry` holds a bounded `tokio::sync::mpsc::Sender<RoomCommand>` (e.g., capacity 256) and a `tokio::sync::watch` or `OnceCell` load barrier so concurrent requests for the same room never spawn duplicate actors.
   - Lock discipline: `DashMap` guards are only held for microsecond map lookups/inserts and **never held across `.await` points**.
2. **Room Actor (`RoomActor`):**
   - Each active room is a dedicated `tokio::spawn` task that **exclusively owns** its mutable `Room` struct (widget state `serde_json::Map<String, Value>`, `deltaID`, connected `Player` handles, `lastMouseState`, `inputRequests`, `inputBlocks`, `waitingForDeltaFromPlayer`, trace file handle, and pending autosave generation ID).
   - Zero `Arc<Mutex<Room>>` or nested `RwLock` trees → impossible to deadlock and eliminates lock contention across rooms.
   - Uses `tokio::select!` over:
     - `cmd_rx.recv()` (HTTP commands with `oneshot::Sender` replies, player join/leave, incoming WS messages, autosave tick, PL reload notifications)
     - 5-second idle unload timer (armed on startup when 0 players; cancelled on player join; re-armed if `isLoading`)
3. **Per-Client WebSocket Tasks:**
   - Each accepted WS connection splits into a **reader task** (parses JSON frames, sends `RoomCommand::ClientMessage` to the room actor via bounded `mpsc`) and a **writer task** (drains a per-client bounded `mpsc::Receiver<OutboundMessage>`, applying `simulateServerLag` if configured, and writes text frames to the socket).
   - Per-client `mpsc` channels (rather than a single `broadcast` channel) are ideal here because many messages are targeted (`delta` excludes sender, `deltaConfirm`/`state`/`error`/`showInput`/`inputResult` go to specific players, `audio` filters by player list, and `Player::send` must record `possiblyConflictingDeltas` deterministically in actor order).
4. **Blocking & Network I/O Offloading:**
   - CPU-bound ZIP compression/decompression, `bson` parsing, and synchronous atomic disk writes run via `tokio::task::spawn_blocking`.
   - Long-running async network operations (`addState` from remote link, `loadState` from remote link, `setRedirect` remote `fetch`) are carefully structured so they do not starve other rooms; within a single room, `isLoading` is tracked identically to Node so the unload timer does not tear down a room mid-load.
5. **Shared Read-Mostly State:**
   - `PublicLibrary` cache, `LibraryDecks` cache, `Config::publicLibraryAssets`, `Statistics`, `SharedLinks`, `CustomWidgets`, and `feedbackCooldowns` live in dedicated lightweight structs on `AppState` protected by `parking_lot::RwLock` / `DashMap` (short, non-async critical sections only).

### 4.3 Recommended Crates & Stack Additions

In addition to the core stack (`tokio`, `axum` with `ws`, `tower-http`, `serde`, `serde_json`, `tracing`, `tracing-subscriber`, `anyhow`, `thiserror`), VTT features require:

| Crate | Purpose |
|-------|---------|
| `dashmap` | Lock-free-sharded `RoomRegistry` and cooldown maps |
| `parking_lot` | Fast non-poisoning short-lived sync `RwLock`/`Mutex` for shared caches/stats |
| `crc32fast` | Exact IEEE CRC-32 (`hash(bytes) as i32`) matching `crc-32` npm package |
| `zip` + `flate2` | `.vtt`/`.vttc`/`.pcio`/TTS ZIP index inspection, streaming deflate, and gzip for bundles |
| `reqwest` (with `rustls-tls`) | Outbound HTTP for `PUT /asset/:link`, remote `.vtt`/`.pcio` links, Steam Workshop API, TTS image size probing, and `setRedirect` server-to-server transfers |
| `bson` | Deserializing Tabletop Simulator Steam Workshop `.bson` files |
| `regex` + `fancy-regex` | Validation regexes, `FileUpdater`/`AssetType` regexes, and JS-compatible crawler UA patterns |
| `sha2` + `hex` | `minify-cache` SHA-256 cache key computation |
| `rand` | Room IDs, state IDs, share IDs, error IDs, `randomHue` |
| `chrono` / `httpdate` | ISO-8601 dates (`.vtts` filenames, `quickSave` labels, logs) and RFC-7231 `Expires` headers |
| `bytes` | Zero-copy buffers for pre-gzipped bundles and binary uploads |
| `lightningcss` + `minify-html` + `oxc` *(see §5.1)* | Optional pure-Rust minification when `minifyJavascript: true` |

---

## 5. Tricky Node-Specific Behaviors & Parity Quirks

The following Node.js behaviors require explicit parity handling (annotated with `// PARITY:` in code):

1. **Client Bundle Assembly & Minification (`server/minify.mjs`):**
   - `server.mjs` does **not** serve `client/room.html` statically; at startup it concatenates 28 CSS files + 44 JS files (stripping `import` and `export` statements via regex), injects `TITLE`, `EXTERNAL_URL`, `URL_PREFIX`, `CSS`, `CONFIG`, `JS` into `room.html`, and assembles `edit.js` from 15 CSS + 53 JS files + `editor.html` (keeping exports).
   - **When `minifyJavascript: false` (default):** Pure-Rust concatenation + template substitution + regex import/export stripping + `flate2` gzip is fast (<200ms) and has zero Node dependency.
   - **When `minifyJavascript: true`:** Node runs `clean-css` (level 2), `terser` (`module: true, passes: 2`), and `html-minifier-terser`.
   - **Proposal:** Implement pure-Rust bundling + gzip + disk cache (`minify-cache/`) natively. For `minifyJavascript: true`, use pure-Rust `oxc` (minifier) + `lightningcss` + `minify-html` (with a distinct Rust cache key tag so it never collides with Node's `minify-cache` entries, while keeping the exact same `minify-cache` directory layout and pruning behavior). *(Alternative: invoke `oxc`/`swc` or allow reading a prebuilt Node cache—please confirm your preference below!)*

2. **Signed 32-Bit CRC32 Asset Filenames:**
   - Node's `CRC32.buf(buffer)` returns a **signed** `i32` (e.g., `-123456789_4096`).
   - In Rust, `crc32fast::hash(bytes) as i32` yields the exact same signed integer, preserving 100% asset deduplication parity with existing `save/assets/` and `library/**/assets/` directories.

3. **Express `gameRoomHandler` Quirk on `/game/*`, `/tutorial/*`, `/library/*`:**
   - In `server.mjs:494`, `let roomID = String(req.params.room);` turns `undefined` into `"undefined"` on `/game/:plName`, `/tutorial/:plName`, etc. That makes `if(roomID)` truthy even for `/game/*` bot requests (preventing the `else` OpenGraph share-lookup branch from running in Node).
   - For normal browsers, all 7 routes simply serve the bundled `room.html` and the client parses `location.pathname` itself.
   - **Question for review:** For bot User-Agents on `/game/*` / `/tutorial/*` / `/library/*`, should we match Node's literal bug (`roomID = "undefined"`) or execute the intended `else` branch (OpenGraph tags for the shared/library game)?

4. **Any-Path WebSocket Upgrades:**
   - Node's `ws` library upgrades any path via `http.Server`'s `'upgrade'` event. The client connects to the parent path of `location.href` (e.g., `ws://host/` for `/myroom`, `ws://host/game/abc` for `/game/abc/chess`).
   - In Axum, we will wrap the router in a tower service/middleware (or handle `Upgrade: websocket` before route matching) so **every** path with `Upgrade: websocket` is accepted identically to Node.

5. **Dynamic JSON Patching & JS Loose Typing:**
   - Room widget state is arbitrary JSON (`serde_json::Map<String, Value>`).
   - Delta patches delete keys on `Value::Null` and overwrite otherwise; conflict checks use strict equality (`a != b`) on JSON values.
   - `FileUpdater` (v1→v24), `PCIO` importer, and `TTS` importer rely on JS truthiness (`!x`, `x || default`, `Number(x)`, `Math.round` half-towards-+∞ vs Rust's round-half-away-from-zero for negative numbers). We will add small helper functions (e.g., `js_round`, `js_truthy`, `js_to_number`) with `// PARITY:` comments and verify against the existing Jest fixtures.

6. **Node-Specific Endpoints (`POST /heapsnapshot`, `POST /quit`):**
   - `POST /heapsnapshot` calls `v8.getHeapSnapshot()` (and in Node hangs without sending a response). Since Rust has no V8 heap, we propose registering `POST /heapsnapshot` and returning `501 Not Implemented` with a clear message (flagged explicitly rather than silently dropped).
   - `POST /quit` will trigger graceful shutdown (unloading active rooms + saving statistics) and exit with code 0.

7. **Startup Port Error Messages (`tests/server/startup.test.js`):**
   - When binding the port fails (`AddrInUse` / `PermissionDenied`), Node writes a human-readable diagnostic naming either `the PORT environment variable` or `"port" in config.json` to **stderr**, does **not** touch `statistics.json`, and exits with status `1`. Rust will replicate this exact behavior.

8. **Crawler User-Agents (`crawler-user-agents.json`):**
   - Optional dependency loaded from `node_modules/crawler-user-agents/crawler-user-agents.json` if present (else matches nothing). Because some crawler regexes use JS regex features (e.g. lookahead), we will compile individual patterns with `fancy-regex` (skipping any unparseable pattern with a warning) and exclude `HeadlessChrome`.

9. **Environment Prerequisite (Important):**
   - During Phase 1 inspection, `rustc` and `cargo` were **not found** in the current environment (`node` v24.22.1 is installed). Before beginning Phase 2, Rust (`rustup` / stable toolchain with `clippy` and `rustfmt`) will need to be installed.

---

## 6. Verification & Phased Implementation Roadmap

- **Phase 2 (Scaffold, Config & Static/HTTP Core):**
  - Initialize `server-rust/Cargo.toml` and core modules (`config`, `error`, `logging`, `file_writer`, `asset_type`, `emoji_variants`, `crawlers`, `statistics`, `shares`, `bundle`, `public_library`).
  - Implement static serving, `room.html` & `/edit.js` bundling, `/fonts.css`, `/i/*`, `/scripts/fflate`, `/assets/:name`, `/assetcheck`, `/api/library/decks*`, `/api/emojiVariants`, `/api/widgets`, `/api/shareDetails`, and read-only `/state/:room*`.
  - Verify frontend loads cleanly in a headless browser against the Rust server.
  - Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
- **Phase 3 (WebSocket Engine & Room State Sync):**
  - Implement `RoomRegistry`, `RoomActor` (actor-per-room), per-client WS tasks, all 26 client→server events, all 18 server→client events, delta conflict detection & recovery, `FileUpdater` (v1→v24) + `LEGACY_MODES`, player colors (`randomHue`), board size normalization, interactive input sessions/blocks, tracing, 5s idle unload, 60s async autosave, and graceful shutdown.
  - Add concurrency & multi-client delta sync integration tests.
- **Phase 4 (Uploads, `.vtt`/`.pcio`/TTS Archives & Parity Harness):**
  - Implement `PUT /asset`, `PUT /asset/:link`, `/dl/*`, `/createTempState/*`, `/addState/*`, `/saveCurrentState/*`, `/moveServer/*`, `/share/*`, `/s/*`, `/api/addShareToRoom/*`, `/api/decksFromLink`, `/clientError`, `setRedirect`, and full `PCIO` + `TTS` importers.
  - Build the Node-vs-Rust differential parity test suite in `server-rust/parity-tests/` covering HTTP endpoints, WebSocket flows, `.vtt`/`.pcio`/TTS imports, and `FileUpdater` fixtures.
