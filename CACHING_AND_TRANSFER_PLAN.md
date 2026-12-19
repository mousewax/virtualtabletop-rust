# Transfer & Caching Optimization Plan (`CACHING_AND_TRANSFER_PLAN.md`)

> **Status:** Phase 1 Audit Complete — **awaiting review & approval before any code changes.**  
> **Scope:** Rust server (`server/`) and modernized browser client (`client/`).  
> **Hard Constraints:** Never stale (deterministic invalidation only), strictly backward compatible (protocol changes opt-in via capability negotiation on `room` join), preserves actor-per-room (`server/AGENTS.md`) and client compute-on-`set` / `rAF` / Baseline Widely Available invariants.

---

## Executive Summary

Measured against the release binary (`server/target/release/virtualtabletop-server`) serving realistic room `5b8f` (430 widgets, 74,781 B on disk) with the full repository Public Library loaded (**425 `PL:*` entries**):

1. **99.98% of every WS `meta` message is the static Public Library (`PL:*`).** Every player join, leave, rename, color change, or star toggle broadcasts **1,432,960–1,433,013 bytes raw (~394 KB gzip / ~328 KB br)** to *every* player in the room.
2. **Every joining player receives the entire Public Library *twice*** — once in `meta` (**1,432,895 B**) and again inside `state._meta.states` (**1,432,787 B**, 95.06% of `state`). Total initial WS payload is **2,940,291 B (2.80 MB raw)** when the actual room widgets are only **74,504 B raw (9,314 B gzip-9)**.
3. **All JSON HTTP endpoints are sent uncompressed with no `ETag` or `Cache-Control`.** `/api/library/decks` sends **315,330 B raw** on every request (vs. **20,629 B gzip-9**, **-93.5%**). `/api/emojiVariants`, `/api/widgets`, `/state/:room`, and `/fonts.css` likewise lack compression and `ETag`.
4. **Mouse movement generates avoidable echo + 60 Hz traffic.** In 5 s of active movement, one sender sends **307 packets (33,568 B)** and the server broadcasts **44,313 B to the sender itself** (which `client/js/overlays/players.js` immediately discards because `args.player == playerName`) plus **44,313 B** to each other player.
5. **Pre-existing invalidation gap discovered:** `RoomState::save_current_state_write` (`server/src/room/archives.rs:808-818`) writes updated `PL:*` variants to disk without calling `notify_public_library_updated()`, which must be fixed as part of the Public Library split.

---

## 1. Baseline Bandwidth Measurements

### Measurement Setup
- **Binary:** `./server/target/release/virtualtabletop-server` on an ephemeral port with isolated temp `VTT_SAVE_DIR` (seeded with copies of `save/rooms/5b8f.json` and `save/statistics.json`, read-only symlink to `save/minify-cache`).
- **Library:** Full repo `library/` (**360 game dirs, 69 tutorial dirs → 425 `PL:*` entries**).
- **Room `5b8f`:** 430 widgets, 0 custom shelf/saved games (`nonPlCount = 0`), 74,781 B on disk.
- **Compression reference:** Node `zlib.gzipSync(..., level: 9)` / `level: 6` and `zlib.brotliCompressSync(..., quality: 6)` (for planning comparisons; actual wire bytes reported separately).

### 1.1 HTTP Endpoints

| Endpoint | Raw (B) | Actual Wire (`Accept-Encoding: gzip, br`) | `Content-Encoding` | Gzip-9 (B) | Brotli-6 (B) | `Cache-Control` | `ETag` | Notes |
| --- | ---: | ---: | --- | ---: | ---: | --- | --- | --- |
| `/5b8f` (`room.html`) | 1,085,173 | 277,848 | `gzip` | 278,051 | 254,264 | *(none)* | *(none)* | `Vary: Accept-Encoding`; unminified JS/CSS (`minifyJavascript: false`) |
| `/edit.js` | 2,131,826 | 523,835 | `gzip` | 524,551 | 466,694 | *(none)* | *(none)* | `Vary: Accept-Encoding`; sends `x-server-start` |
| `/i/fonts/symbols.json` | 2,063,471 | 419,126 | `gzip` | 413,324 | 380,838 | *(none)* | *(none)* | `Vary: Accept-Encoding`; pre-gzipped in `Bundles` |
| `/scripts/fflate` | 34,293 | 13,193 | `gzip` | 13,238 | 12,867 | *(none)* | *(none)* | `Vary: Accept-Encoding`; pre-gzipped in `Bundles` |
| `/fonts.css` | 25,566 | **25,566** | *(none)* | 6,476 | 6,230 | `public, max-age=300` | *(none)* | Missing compression & `ETag` |
| `/api/library/decks` (1,271 entries) | 315,330 | **315,330** | *(none)* | 20,629 | 19,706 | *(none)* | *(none)* | Cold: **559.8 ms**, Warm: **2.31 ms** |
| `/api/library/decks/games/2036%20Daimyo/0.json/hat1` | 339 | **339** | *(none)* | 218 | 184 | *(none)* | *(none)* | Sample single deck |
| `/api/emojiVariants` | 51,296 | **51,296** | *(none)* | 6,981 | 7,832 | *(none)* | *(none)* | Static per server boot |
| `/api/widgets` | 63,005 | **63,005** | *(none)* | 9,242 | 7,872 | *(none)* | *(none)* | Mutable only via `PUT /api/widgets` |
| `/state/5b8f` (pretty-printed) | 110,209 | **110,209** | *(none)* | 10,254 | 8,803 | *(none)* | *(none)* | Cold: **516.3 ms** (includes room load) |
| `/state/5b8f/false` | 110,011 | **110,011** | *(none)* | 10,158 | 8,717 | *(none)* | *(none)* | No `_meta` |
| `/assets/-129257013_39200` | 39,200 | 39,200 | *(none)* | *(image/webp)* | *(image/webp)* | `public, max-age=30000000` | *(none)* | Missing `immutable` directive |
| `/i/branding/android-512.png` | 9,888 | 9,888 | *(none)* | *(image/png)* | *(image/png)* | *(none)* | *(none)* | `ServeDir` sets `Last-Modified` only |

> **Combined initial HTTP page + editor load (compressed wire):** `room.html` (277.8 KB) + `edit.js` (523.8 KB, lazy on edit) + `fonts.css` (25.6 KB, uncompressed) = **827.2 KB**. With Brotli-6 on bundles + gzip on `fonts.css`, cold load drops to **~727.4 KB** (-12.1%); warm reload with `ETag`/`304` drops to **0 B body**.

### 1.2 WebSocket Payloads (Room `5b8f`, 425 `PL:*` Entries, 430 Widgets)

> Note: WebSocket frames are currently **uncompressed** (`permessage-deflate` is not enabled). Gzip/Brotli columns show hypothetical compression sizes only.

| Event / Message | Raw Wire (B) | Gzip-9 (B) | Brotli-6 (B) | Notes |
| --- | ---: | ---: | ---: | --- |
| `serverStart` | 43 | 63 | 47 | Sent on connect |
| `sessionID` | 29 | 49 | 33 | Sent on `room` join |
| Initial `meta` (1st player) | **1,432,895** | 393,668 | 328,304 | **99.98% is `PL:*`** |
| Initial `state` (1st player) | **1,507,324** | 403,126 | 336,400 | **95.06% is `_meta` (`PL:*`)** |
| **Total initial WS connect** | **2,940,291** | **796,906** | **664,784** | **`PL:*` sent twice per join** |
| `meta` broadcast on 2nd player join (each client) | **1,432,960** | 393,693 | 328,332 | Sent to *both* existing & joining clients |
| `state` sent to joining 2nd player | **1,507,344** | 403,147 | 336,413 | Includes full `_meta.states` (`PL:*`) |
| `meta` broadcast on `rename` (each client) | **1,432,983** | 393,707 | 328,347 | Client sent 103 B; `rename` ack was 35 B |
| `meta` broadcast on `toggleStateStar` (each client) | **1,433,013** | 393,728 | 328,360 | Client sent 62 B (`games/French Military Game`) |

#### Anatomy of `meta` and `state`

| Component | Raw (B) | % of Parent | Gzip-9 (B) | Brotli-6 (B) |
| --- | ---: | ---: | ---: | ---: |
| `meta.states` (`PL:*`, 425 entries) | 1,432,502 | **99.98%** of `_meta` | 393,469 | 328,241 |
| `meta.states` (`PL:*` with `stars`/`timePlayed` stripped) | 1,421,877 | 99.26% of `PL:*` | 392,996 | 328,078 |
| Sparse volatile stats (non-zero entries only: 1 game) | 47 | 0.003% of `PL:*` | 67 | — |
| `_meta` **without** `PL:*` (players, starred, gameSettings, etc.) | **287** | **0.02%** of `_meta` | **218** | — |
| `state` widgets only (430 widgets, no `_meta`) | **74,504** | **4.94%** of `state` | **9,314** | **7,853** |
| `state._meta` (full copy including `PL:*`) | 1,432,787 | **95.06%** of `state` | 393,620 | 328,328 |

#### Top Fields Inside Public Library `_meta.info` (425 entries scanned from `library/{games,tutorials}/*/0.json`, 1,304,973 B raw)

| Field | Raw (B) | % of Info | Used by library filter (`#filterByText`)? |
| --- | ---: | ---: | --- |
| `ruleText` | 439,869 | **33.7%** | **No** (only shown in State Details overlay) |
| `helpText` | 335,412 | **25.7%** | Yes |
| `attribution` | 258,142 | **19.8%** | Yes |
| `description` | 50,285 | 3.9% | Yes |
| `similarAwards` | 26,832 | 2.1% | Yes |
| `bgg` / `image` / `rules` / `name` / other | 194,433 | 14.9% | Various |

> **Scaling impact (4-player room, current protocol):**
> - 4th player joining triggers: `4 × meta` (5.73 MB) + `1 × state` (1.51 MB) = **7.24 MB server egress**.
> - Single `toggleStateStar` or `rename` triggers: `4 × meta` = **5.73 MB server egress**.

### 1.3 Active Mouse Movement (5 Seconds at 60 Hz `rAF` Flush)

Sample payloads:
- Client → Server (`109 B` avg): `{"func":"mouse","args":{"x":800,"y":800,"pressed":false,"target":null,"activeOverlay":null,"editMode":false}}`
- Server → Client (`144 B` avg): `{"func":"mouse","args":{"player":"AuditOne","mouseState":{"x":800,"y":800,"pressed":false,"target":null,"activeOverlay":null,"editMode":false}}}`

| Direction | Packets (5 s) | Bytes (5 s) | Avg Rate (B/s) |
| --- | ---: | ---: | ---: |
| Client → Server | 307 | 33,568 | 6,713.6 |
| Server → **Sender echo** *(unused!)* | 307 | **44,313** | **8,862.6** |
| Server → Other client (per peer) | 307 | 44,313 | 8,862.6 |
| **Total wire (2 players, 1 moving)** | **921** | **122,194** | **24,438.8** |

In a 4-player room with 2 players actively moving cursors: `2 × (6.7 + 4 × 8.9) = 84.6 KB/s` (≈ **5.1 MB/min**).

---

## 2. Tier 1 — Zero-Protocol-Change Wins

All items below preserve the exact HTTP JSON schemas and WebSocket wire protocol for every existing client.

### 2.1 HTTP `gzip`/`br` Compression + `ETag` / `If-None-Match` (`304 Not Modified`)

**Server files:** `server/Cargo.toml`, `server/src/bundle.rs`, `server/src/http/mod.rs`, `server/src/http/static_routes.rs`, `server/src/http/api.rs`, `server/src/http/state.rs`, `server/src/http/util.rs`

1. **Dynamic HTTP compression (`tower-http`):**
   - `tower-http 0.6.11` (already in `Cargo.lock`) supports `compression-gzip` and `compression-br` features (currently disabled; `server/Cargo.toml` enables only `["fs", "cors", "trace"]`).
   - Add `CompressionLayer::new().br(true).gzip(true)` **only** around compressible HTTP routes (or globally with a predicate skipping already-encoded `Content-Encoding` responses and WebSocket upgrades, and setting minimum body size e.g. 512 B).
   - Skip compression on already-compressed media (`image/png`, `image/webp`, `image/jpeg`, `application/zip`, `/dl/*`, `/s/*`, `/assets/*` unless `image/svg+xml`).
   - **Precompressed bundles (`server/src/bundle.rs`):** Add precomputed `*_br` (`brotli` quality 6–9) alongside existing `*_gz` for `room.html`, `edit.js`, `fflate.js`, and `symbols.json` (cache format bump `CACHE_FORMAT: 1 → 2` in `save/minify-cache/`). Saves **~8–11% additional bytes** on cold loads with zero per-request CPU cost (`edit.js`: 523.8 KB → 466.7 KB; `room.html`: 277.8 KB → 254.3 KB; `symbols.json`: 419.1 KB → 380.8 KB).
   - **Expected savings on uncompressed JSON endpoints:**
     - `/api/library/decks`: 315,330 B → **20,629 B gz / 19,706 B br (-93.5% / -93.8%)**
     - `/api/emojiVariants`: 51,296 B → **6,981 B gz (-86.4%)**
     - `/api/widgets`: 63,005 B → **9,242 B gz / 7,872 B br (-85.3% / -87.5%)**
     - `/state/5b8f`: 110,209 B → **10,254 B gz / 8,803 B br (-90.7% / -92.0%)**
     - `/fonts.css`: 25,566 B → **6,476 B gz / 6,230 B br (-74.7% / -75.6%)**

2. **Deterministic `ETag` / `If-None-Match` (`304 Not Modified`) helper in `server/src/http/mod.rs`:**
   - Implement a small helper handling comma-separated `If-None-Match` lists, `*`, and weak comparison (`W/"..."`).
   - For negotiated `Vary: Accept-Encoding` endpoints, use weak ETags derived from content hash (`W/"<sha256-16>"`) or representation-suffixed strong ETags (`"<sha256-16>-gz"`, `"-br"`, `"-raw"`). Always emit `Vary: Accept-Encoding`, `ETag`, and `Cache-Control` on `304` responses (RFC 9110 §15.4.5).
   - **Exact ETag sources (proof of zero staleness):**
     | Endpoint | ETag / Cache Key | `Cache-Control` | Invalidation Proof |
     | --- | --- | --- | --- |
     | `room.html` (`/:room`, `/game/*`, `/tutorial/*`, `/library/*`) | Precomputed SHA-256 of final HTML bytes in `Bundles` | `no-cache` | Changes whenever HTML/JS/CSS or `client_config` changes |
     | `/edit.js` (with optional `?serverStart=`) | Precomputed SHA-256 of final JS bytes in `Bundles` | `no-cache` | **Check `serverStart` mismatch → `409 Conflict` *before* evaluating `If-None-Match`!** Always emit `x-server-start` on `304` so `checkForServerRestart()` (`HEAD edit.js`, `cache: 'no-store'`) stays exact |
     | `/scripts/fflate` | Precomputed SHA-256 of `fflate.js` | `no-cache` | Changes on bundle rebuild |
     | `/i/fonts/symbols.json` | Precomputed SHA-256 of `symbols.json` | `no-cache` | Changes on file edit / restart |
     | `/api/emojiVariants` | Precomputed SHA-256 at `AppState::initialize` | `no-cache` | Immutable for process lifetime |
     | `/api/widgets` | Atomic `widgets_etag` updated inside `put_widgets` under write lock | `no-cache` | Changes on every `PUT /api/widgets` |
     | `/api/library/decks` | Hash of `(decks_cache_version, stats_version)` (see §3.2) | `no-cache` | Changes on any PL edit or stats mutation |
     | `/api/library/decks/{lib}/{game}/{file}/{deck}` | SHA-256 of serialized deck response (or `(pl_version, key)`) | `no-cache` | Changes on any PL invalidation |
     | `/state/{room}` & `/state/{room}/false` | Hash of serialized response bytes | `no-store` or `no-cache` | Always fresh against current actor state |

### 2.2 Content-Addressed `/assets/:name` (`immutable`) & Static `/i/*` Caching

- **`server/src/http/assets.rs:19,82`:**
  - Assets under `/assets/:name` are strictly content-addressed by signed CRC32 + byte length (`{crc32}_{size}`).
  - Change `Cache-Control: public, max-age=30000000` to `Cache-Control: public, max-age=31536000, immutable`.
  - Prevents conditional revalidation round-trips on browser reload (zero staleness risk: any byte change produces a new filename).
  - Also emit `ETag: "<name>"` so forced reloads / proxies without `immutable` support still get `304 Not Modified`.
  - *(Note: `GET /assets/{name}` currently reads from disk synchronously via `std::fs::read`; out of scope for transfer size, though offloading large reads or `ServeFile` is a minor follow-up.)*
- **`server/src/http/mod.rs:88` (`/i` via `ServeDir`):**
  - Wrap `/i` static files with `Cache-Control: public, max-age=300, must-revalidate` (matching `/fonts.css`) plus `ServeDir`'s existing `Last-Modified` / `If-Modified-Since` (and add `ETag` via a thin middleware or `axum` response header layer). Avoid blind long TTLs because `/i/*` filenames are not content-hashed.

### 2.3 WebSocket Compression (`permessage-deflate`, RFC 7692) Feasibility

**Finding (verified in `Cargo.lock` & crate sources):**
- `axum 0.8.9`, `tokio-tungstenite 0.29.0`, and `tungstenite 0.29.0` **do NOT implement `permessage-deflate` (RFC 7692)**. `tungstenite-0.29.0/Cargo.toml` has no deflate or extension negotiation feature flags.
- **Options:**
  1. **Recommended — Reverse proxy termination (Nginx / Caddy / Cloudflare):** Zero Rust complexity; proxy negotiates `permessage-deflate` only with supporting clients. Still yields **3–8×** compression on large `state` and `delta` frames when needed.
  2. **Defer in-process implementation:** Enabling `permessage-deflate` inside Rust requires replacing `axum::extract::ws` with a lower-level WS crate supporting RFC 7692 (e.g., `fastwebsockets` or a custom fork) — high maintenance & risk relative to existing `axum` actor architecture.
  3. **Memory / CPU trade-off:**
     - With default `window_bits = 15` and sliding context takeover, zlib consumes **~256–300 KB RAM *per connection* direction** (**~500–600 KB/connection**), i.e., **~50–60 MB per 100 concurrent sockets** just for compressor state, plus per-frame CPU overhead.
     - With `no_context_takeover` and `window_bits = 12`, memory drops to ~32 KB/connection, **but** small JSON deltas (100–250 B) barely compress or expand (+2–8 B framing overhead, as shown by `serverStart`: 43 B raw → 63 B gzip!).
     - **Conclusion:** Once Tier 2 removes `PL:*` from `meta`/`state`, remaining WS payloads are tiny (`meta`: ~287 B; `state`: ~74 KB raw / ~9 KB gz on join; deltas: ~100–500 B). In-process `permessage-deflate` becomes **low ROI** for Rust server code. If desired for large `state` snapshots (>10 KB), document reverse-proxy config or selectively consider an application-level gzip binary frame later behind a capability flag.

### 2.4 Mouse Packet Suppression, Throttling & Deduplication

1. **Server-side sender-echo elimination (`server/src/room/state.rs:1073`) — Zero protocol change:**
   - Currently `self.broadcast("mouse", ..., None)` echoes every mouse packet back to the originating session.
   - Verified in `client/js/overlays/players.js:322`: `if (args.player != playerName && playerCursors[args.player])` unconditionally discards all packets matching `playerName` (even on a second tab of the same player), and `mouse` is never written to traces (`room/state.rs:696`).
   - Change `except_session` from `None` to `Some(session_id)`.
   - **Immediate savings:** Eliminates **100% of sender-echo traffic** — **44,313 B per 5 s** (36.3% of total 2-player mouse traffic; 50% of server egress in 2-player rooms, 25% in 4-player rooms). Zero client changes required.

2. **Client-side throttle + deduplication (`client/js/mousehandling.js:12-27,302-318`) — Zero protocol change:**
   - Keep `#clientPointer.style.transform` updating at **full 60 fps** inside `flushPointerUpdate()` (`rAF`).
   - Add a **50 ms (20 Hz)** minimum send interval (`MOUSE_SEND_INTERVAL_MS = 50`) with a trailing `setTimeout` flush so the final resting cursor coordinate is always delivered accurately.
   - Deduplicate against the last sent payload (`x`, `y`, `pressed`, `target`, `hidden`, `activeOverlay`, `editMode`).
   - Bypass throttle (flush immediately) on discrete state transitions: `mousedown`, `mouseup`, `touchstart`, `touchend`, `touchcancel`, `hidden` flip, `pressed` flip, `target` change, `activeOverlay` change, `editMode` change.
   - Add `transition: transform 50ms linear;` to `.cursor.active` in `client/css/overlays/players.css` (Baseline Widely Available CSS transition; GPU-composited `transform` only; preserves instant opacity snap when `.active`). Matches `--cursorActiveDuration: 100` ms (2× update interval) so cursors never flicker.
   - **Expected savings (combined with echo removal, 5 s active movement in a 2-player room):**
     - Client → Server: 307 pkts (33.6 KB) → **~100 pkts (~10.9 KB, -67%)**
     - Server → Other peer: 307 pkts (44.3 KB) → **~100 pkts (~14.4 KB, -67%)**
     - Server → Sender echo: 307 pkts (44.3 KB) → **0 pkts (0 B, -100%)**
     - **Total 2-player wire (5 s):** 122,194 B → **~25,300 B (-79.3%)**
     - Stationary cursor hovering: **0 B/s** (deduped).

3. **Server-side broadcast pre-serialization bonus (`server/src/ws/mod.rs:82`):**
   - Today `writer_task` calls `serde_json::to_string(&msg)` once *per recipient*. Passing `Arc<str>` (or `Bytes` pre-serialized JSON) inside `OutboundMessage` serializes once per broadcast instead of `N` times — pure CPU win with zero wire change.

---

## 3. Tier 2 — Capability-Negotiated Wins

### 3.1 Capability Negotiation Contract

On WebSocket join, capable clients add an optional `capabilities` object to the existing `room` message (`client/js/connection.js:27`, `server/src/ws/mod.rs:145`):

```json
{
  "func": "room",
  "args": {
    "roomID": "5b8f",
    "playerName": "Alice",
    "capabilities": {
      "plSplit": 1,
      "stateResume": 1
    },
    "resume": {
      "stateEpoch": 1734650000123,
      "deltaID": 42
    }
  }
}
```

- `PlayerSession` stores `pub caps: ClientCapabilities` (defaults to all `false`/`0` when absent).
- **Backward compatibility guarantee:** Legacy/stock clients omit `capabilities` → server sends exact unmodified `meta` and `state` including all `PL:*` entries and ignores resume logic.
- Capability negotiation is strictly **per-session**, so legacy and modern clients can coexist in the same room seamlessly!
- Optional server confirmation on `sessionID` (or new `caps` message sent before `meta`/`state`) — Wait: keep `sessionID` as a bare integer for legacy compatibility; send a new `{ "func": "serverCaps", "args": { "plSplit": 1, "stateResume": 1 } }` **only** to clients that advertised `capabilities`. That guarantees zero breakage to `client/js/overlays/players.js:308`.

---

### 3.2 Public Library Split (`plSplit: 1`)

#### Problem
Every `meta` broadcast carries **1,432,502 B** of `PL:*` entries, and every `state` carries a second copy (**1,432,787 B**).

#### HTTP Endpoints (both gzip/br compressed + ETag)
1. **`GET /api/publicLibrary`**
   - Returns `{ "plHash": "<sha256-16>", "games": { "PL:...": { /* static metadata, NO stars, NO timePlayed */ } } }`.
   - Headers: `ETag: "<plHash>"`, `Cache-Control: no-cache` (always revalidate; `304 Not Modified` costs ~200 B headers and 0 B body).
   - Server caches the pre-serialized JSON + pre-gzipped + pre-brotli'd `Bytes` + `plHash` inside `PublicLibrary` (computed once on scan, rebuilt only on `invalidate()`).
2. **`GET /api/publicLibrary/stats`**
   - Returns `{ "statsVersion": <u64>, "stats": { "<publicLibrary path>": [stars, timePlayed] } }` containing **only non-zero entries** (in current repo stats: **~47 B raw** vs 10,625 B repeating `0` across 425 games!).
   - Headers: `ETag: "stats-<statsVersion>"`, `Cache-Control: no-cache`.
   - Backed by a new `version: AtomicU64` (initialized to 1, incremented on every `toggle_state_star` and `update_time_statistics`) in `server/src/statistics.rs`.

#### WebSocket Protocol Changes (only when `caps.plSplit >= 1`)
- **`meta` message:**
  - `meta.states` contains **only non-`PL:` entries** (custom shelf games, saved games, linked games).
  - Top-level sibling fields on `meta` args:
    ```json
    {
      "meta": { /* _meta with room-only states */ },
      "activePlayers": [...],
      "sessions": [...],
      "plHash": "<sha256-16>",
      "plStatsVersion": 7
    }
    ```
  - **Size on room `5b8f`:** **1,432,895 B → ~350 B raw (-99.98%)**!
- **`state` message:**
  - `state._meta.states` omits `PL:*` entries (same room-only states as `meta`), keeping `plHash` and `plStatsVersion`.
  - **Size on room `5b8f`:** **1,507,324 B → ~74,800 B raw / ~9,500 B gzip (-95.0% raw)**!
- **`plStats` push on `toggleStateStar` (optional lightweight push, or carried on `meta`):**
  - When a star toggles in a room, instead of forcing clients to refetch `/api/publicLibrary/stats`, send `{ "func": "plStats", "args": { "statsVersion": 8, "delta": { "games/French Military Game": [stars, timePlayed] } } }` to `plSplit` clients in that room (and bump `statsVersion` so other rooms detect the update on their next `meta` / `reconnect` and revalidate `/api/publicLibrary/stats`).
  - Wait: keeping `plStatsVersion` strictly monotonic guarantees **no staleness across rooms**: if client sees `args.plStatsVersion !== cachedStatsVersion`, it fetches `GET /api/publicLibrary/stats` with `If-None-Match`.
  - **Critical ordering note:** Check `server/src/room/state.rs:555` — currently `send_meta_update()` runs *before* inserting `deltaID` into `_meta`. Keep `plHash` and `plStatsVersion` read atomically from `PublicLibrary` / `Statistics` when building `meta` and `state`.

#### Client-Side Architecture (`client/js/publiclibrary.js` + minimal hooks)
- Maintain an in-memory map `plCatalog = {}` (static entries) + `plStats = {}` (sparse `[stars, timePlayed]`), `plHash`, `plStatsVersion`.
- Persist `{ plHash, games }` in **IndexedDB** (`vtt-cache` DB, object store `publicLibrary`, single record keyed by `'current'`, wrapped in `try/catch` so private browsing / disabled IDB degrades cleanly to memory-only).
- On receiving `meta` or `state` with `plHash`:
  1. If `plHash === cachedPlHash`, use memory immediately (**0 bytes transferred**).
  2. Else check IndexedDB for matching `plHash` (**0 bytes transferred** even across full page reloads!).
  3. Else `fetch('api/publicLibrary', { cache: 'no-cache' })` (browser may still get `304` if HTTP cache matches), verify returned `plHash` matches the server's announced `plHash`, store in memory + IndexedDB.
- Same exact check for `plStatsVersion` → fetch `/api/publicLibrary/stats` only on mismatch (or apply monotonic `plStats` delta when `delta.statsVersion === cachedStatsVersion + 1`).
- **Single merge point for full client compatibility:** Build the merged `states` view (`{ ...plCatalogWithLiveStats, ...roomMeta.states }`) in `overlays/states.js` before calling `fillStatesList(...)` and exposing `currentMetaData` to `editor/toolbar/save.js` and `overlays/welcome.js`. No editor module needs to know the library was split!
  - **Edge case (stale `meta` ordering):** If a `plHash` fetch is in flight and a newer `meta` arrives with a *different* `plHash`, abort/ignore the obsolete response (generation counter check).
  - **Edge case (`addSharedGame` in `client/js/overlays/welcome.js:117`):** Already checks `args.meta.states[stateID]`; updating it to check the merged `states` map handles `PL:*` shares transparently.
  - **Edge case (`fillStatesList` performance):** Guard against rebuilding all 425 library DOM tiles when *only* players/sessions changed (secondary CPU win, optional).

#### Complete Server-Side Invalidation Audit (`allowPublicLibraryEdits`)
Every mutation path that alters Public Library files on disk **must** call `self.notify_public_library_updated(old_id, new_id)`, which invalidates `public_library.games_cache`, `public_library.decks_cache`, `config.public_library_assets`, computes a fresh `plHash`, and broadcasts `RoomCommand::ReloadPublicLibrary` to every active room actor:

| # | Mutation Path | Location | Currently Invalidates? | Action Needed |
| --- | --- | --- | --- | --- |
| 1 | Edit `PL:*` metadata/variants | `room/state.rs:2042` (`write_public_library_meta_to_fs`) | Yes (line 2439) | None (recomputes `plHash`) |
| 2 | Delete `PL:*` game | `room/state.rs:2081` (`remove_state`) | Yes | None |
| 3 | Add room state to Public Library | `room/state.rs:2340` (`add_state_to_public_library`) | Yes *(calls `invalidate()` twice)* | Deduplicate redundant call |
| 4 | Move game between PL categories | `room/state.rs:2402` (`move_state_within_public_library`) | Yes | None |
| 5 | Upload/overwrite `PL:*` via `addState` | `room/archives.rs:372` (`add_state`) | Yes | None |
| 6 | **Overwrite/add `PL:*` variant via `saveCurrentState`** | **`room/archives.rs:808-818` (`save_current_state_write`)** | **NO (existing bug!)** | **Call `self.notify_public_library_updated(None, None)` when `state_id.starts_with("PL:")`** |
| 7 | `toggleStateStar` (stats only) | `room/state.rs:1723` | N/A (stats) | Bump `statistics.version` + push `plStats` / updated `plStatsVersion` |
| 8 | 60 s `update_time_statistics` (stats only) | `room/state.rs:2784` | N/A (stats) | Bump `statistics.version` *(note: only visible on next `meta` / reload unless pushed)* |

> **Proof of Never Stale:** A client's displayed Public Library is keyed by exact SHA-256 `plHash` pushed directly by `RoomActor` on every `meta`/`state` and on every `ReloadPublicLibrary` broadcast. Any disk mutation through all 6 paths atomically invalidates the cache, recomputes `plHash`, and pushes the new hash to every room — clients immediately mismatch and re-fetch.

> **Optional Future Sub-split (not required in initial Phase B):** `ruleText` (440 KB raw, 33.7%) is never searched by `#filterByText` and is only rendered inside State Details. If cold-cache `/api/publicLibrary` size (~393 KB gz / ~328 KB br) ever matters, `ruleText` can be lazy-fetched per game via `/api/publicLibrary/rules/{folder}/{game}` with `ETag`.

---

### 3.3 Room State Resume (`stateResume: 1`)

#### Problem
Every reconnect (Wi-Fi blip, mobile tab background, laptop wake) or page reload re-downloads the entire room `state` (**74,504 B raw** even *after* PL split; **1.5 MB raw** before PL split) and destroys/rebuilds all 430 widget DOM nodes, even if only 0–3 deltas happened while away.

#### Server Design (`RoomState` inside `server/src/room/state.rs`, strictly actor-local — zero locks!)
- Add two fields to `RoomState`:
  ```rust
  pub state_epoch: u64, // initialized to random non-zero u64 (or server_start ^ actor_id); bumped on ANY non-delta full state replacement!
  delta_history: VecDeque<BufferedDelta>, // bounded by MAX_DELTAS = 256 AND MAX_BYTES = 1 * 1024 * 1024
  delta_history_bytes: usize,
  ```
  where `BufferedDelta { id: u64, payload: Arc<str> /* serialized delta JSON */, byte_len: usize }`.
- **When `state_epoch` MUST bump + `delta_history.clear()`:**
  1. Room actor spawned / loaded from disk (`load_from_disk`) — handles server restart and room unload/reload automatically!
  2. `set_state` (including `PUT /state/:room`, `loadState`, `receive_state`).
  3. `set_game_settings` when `legacyModes` changes (line 1684 broadcasts full `state`).
  4. `set_legacy_mode` (line 1709 broadcasts full `state`).
  5. `receive_invalid_delta` (conflict recovery — line 1005 sends full `state` and increments `delta_id`; bumping `state_epoch` or pushing a synthetic marker ensures no client resumes past a conflict recovery!).
- **When a delta is appended to `delta_history`:**
  1. `apply_and_broadcast_delta` (normal gameplay deltas).
  2. `rename_player_in_widgets` (line 1196 — broadcasts a `delta` and increments `delta_id`).
  3. Evict from front while `delta_history.len() > 256 || delta_history_bytes > 1_048_576`.
- **Resume Verification Logic (in `RoomState::add_player` when `caps.state_resume >= 1` and `resume` is provided):**
  Let `(c_epoch, c_delta_id) = (resume.state_epoch, resume.delta_id)`.
  - **Safe resume succeeds iff ALL hold:**
    1. `c_epoch == self.state_epoch` (and `self.state_epoch != 0`),
    2. `c_delta_id <= self.delta_id`,
    3. Either:
       - `c_delta_id == self.delta_id` (0 missed deltas — **exact up-to-date!**), OR
       - `!delta_history.is_empty()` AND `delta_history.front().id <= c_delta_id + 1` (contiguous tail covers every single missed delta `(c_delta_id + 1)..=self.delta_id`).
  - **On success:**
    - Do **NOT** send full `state`.
    - Send missed deltas in order (or a single `resumeOk: { stateEpoch, deltaID, deltas: [...] }`, keeping the client's `pendingDeltas` rollback logic exact!).
    - Still send `meta` (without `PL:*`) and `mouse` snapshots.
    - **Size when 0 deltas missed:** **~48 B raw** (vs **74,504 B** widgets / **1,507,324 B** legacy — **-99.94% / -99.997%**!).
  - **On ANY mismatch** (different epoch, evicted delta, `c_delta_id > self.delta_id`, room was unloaded/reloaded, server restarted, missing fields):
    - Fall back unconditionally to sending full `state` (with `_meta.stateEpoch` and `_meta.deltaID`).
  - **Unconfirmed client deltas caveat:** Before resuming, if the client had unconfirmed local optimistic deltas when disconnected, **do NOT resume onto optimistic state**! Keep a clean snapshot of the last *server-confirmed* state (or simply skip `resume` if `pendingDeltas.length > 0` at reconnect time, forcing a clean full `state` so reverted optimistic edits can never linger!). That guarantees 100% never-stale state even across write conflicts!

#### Client Snapshot Cache (`client/js/statecache.js` + `connection.js` + `serverstate.js`)
- **In-memory (always on for reconnects in same tab):**
  - Track `stateEpoch` and `deltaID` alongside last server-confirmed state.
  - Because `widgets` already lives in memory during a same-tab WS reconnect, if `!pendingDeltas.length` (no unconfirmed local mutations) and `stateEpoch`/`deltaID` match, reconnect sends `resume: { stateEpoch, deltaID }` with **zero DOM teardown**!
- **IndexedDB (optional persistence across full page reloads, capped LRU):**
  - Store snapshots in `vtt-cache` DB, object store `roomSnapshots`, keyed by `roomID`:
    `{ roomID, stateEpoch, deltaID, widgets, gameSettings, savedAt, approxBytes }`.
  - **LRU cap:** max **10 rooms** and max **20 MB** total; evict oldest `savedAt` entries on write.
  - **Write throttling:** Debounce IDB persistence (e.g., 2 s idle or `visibilitychange` / `pagehide`) — never write on every 60 Hz drag delta!
  - **No `pendingDeltas`:** Never persist unconfirmed optimistic deltas into the snapshot.
  - **Always verify with server:** On page load, render normally *only after* the server replies with `resumeOk` (apply cached snapshot + missed deltas in one batch) OR full `state` (overwrite cache). Never display cached room state before server epoch confirmation (prevents flashing stale state).
  - **Baseline / error safety:** Wrap IDB in `try/catch`; silently fall back to memory-only if quota exceeded or private mode blocks IDB.

> **Proof of Never Stale:** A client can only reuse cached state when `(roomID, stateEpoch, deltaID)` matches the live `RoomActor` AND no unconfirmed optimistic deltas exist AND the actor holds every single contiguous delta `(deltaID + 1)..=current`. Any restart, unload, state load, `legacyModes` change, conflict recovery, or ring-buffer eviction breaks equality and forces an authoritative full `state`.

---

### 3.4 Scoped `meta` Updates Evaluation (`scopedMeta: 1`)

**Question:** Once `PL:*` is decoupled via `plSplit: 1`, is it worth adding separate `players`/`sessions` or `meta` diff messages?

**Measured comparison (room `5b8f`, 425 `PL:*` games, 0 custom shelf games):**

| Event | Legacy `meta` (raw) | `meta` w/ `plSplit` (raw) | Hypothetical `players` msg (raw) | Marginal Delta |
| --- | ---: | ---: | ---: | ---: |
| Join / leave / rename / color | 1,432,983 B | **~350 B** (218 B gz) | **223 B** (147 B gz) | **-127 B (-36% of tiny payload)** |
| `toggleStateStar` | 1,433,013 B | **~350 B** (218 B gz) | `plStats`: **83 B** (100 B gz) | **-267 B** (saves refetching stats!) |

**Verdict:**
- **`players` / `sessions` scoped messages:** **DEFER / LOW ROI** for standard rooms — once `PL:*` is split out, `meta` drops from **1.43 MB → ~350 B**, saving 99.98% of bytes already! Adding a separate `players`/`sessions` patch protocol introduces split-brain edge cases across 6 `onMessage('meta', ...)` handlers (`players.js`, `states.js`, `legacymodes.js`, `serverstate.js`, `welcome.js`, `main.js`) and `editor/layout.js` for only ~127 B saved per rare event.
  - *Exception to revisit later:* Heavy custom servers where individual rooms accumulate >50 non-`PL:` custom shelf/saved games (~50+ KB in `meta.states`).
- **`plStats` push (part of `plSplit`):** **INCLUDE** — tiny (~83 B), prevents an extra HTTP round-trip to `/api/publicLibrary/stats` on every star click, and directly carries `statsVersion`.

---

## 4. Prioritized Implementation Plan

### Impact & Risk Ranking

| Rank | Item | Tier | Expected Reduction | Staleness Risk | Proof of Invalidation | Complexity |
| ---: | --- | --- | --- | --- | --- | --- |
| **1** | Public Library Split (`plSplit: 1` + `/api/publicLibrary` + `/stats` + IDB + `archives.rs` fix) | Tier 2 | **-99.98%** `meta` (1.43 MB → 350 B); **-95.0%** initial `state` (1.51 MB → 75 KB); **-99.99%** warm reload | Low *(after fixing `archives.rs:809`)* | SHA-256 `plHash` + monotonic `statsVersion` pushed by `RoomActor` on every mutation | Medium |
| **2** | HTTP `gzip`/`br` compression + precompressed `br` bundles | Tier 1 | **-85% to -94%** JSON APIs (`/api/library/decks`: 315 KB → 20 KB); **-8–11%** extra on `room.html`/`edit.js`/`symbols.json` | None | Per-response compression of live body | Low |
| **3** | HTTP `ETag` / `If-None-Match` (`304`) + `Cache-Control: no-cache` | Tier 1 | **-100%** body on unchanged reloads (`room.html`, `edit.js`, `symbols.json`, `/api/*`, `/fonts.css`) | None | Content SHA-256 / atomic version; `409` checked before `304` on `edit.js` | Low |
| **4** | Mouse sender-echo removal + 50 ms throttle/dedup + 50 ms CSS transition | Tier 1 | **-79.3%** total 2-player mouse traffic (122 KB → 25 KB / 5 s); **0 B/s** idle | None | Immediate flush on discrete transitions + trailing flush | Low |
| **5** | Room State Resume (`stateResume: 1` + `stateEpoch` + ring buffer + IDB LRU) | Tier 2 | **-99.94%** on reconnect/reload w/ 0 missed deltas (74.5 KB → ~48 B); avoids DOM rebuild | Low *(guard `pendingDeltas`!)* | Strict `(stateEpoch, deltaID)` + contiguous ring buffer; fallback to full `state` | Medium |
| **6** | `/assets/:name` `immutable` + `/i/*` `Cache-Control` & `ETag` | Tier 1 | Eliminates conditional round-trips on content-addressed assets | None | Assets named by `{crc32}_{size}` (immutable by construction) | Trivial |
| **7** | Broadcast pre-serialization (`Arc<str>` in `OutboundMessage`) | Tier 1 | CPU only (`N×` → `1×` JSON encode per broadcast) | None | Exact same wire bytes | Trivial |
| **8** | `plStats` lightweight WS push | Tier 2 | Avoids HTTP refetch on `toggleStateStar` (~83 B) | None | Monotonic `statsVersion` check falls back to `/api/publicLibrary/stats` | Low |
| **9** | Scoped `players`/`sessions` `meta` diffs | Tier 2 | ~127 B/event after Rank 1 (negligible) | Medium | Multi-handler sync complexity | **Deferred** |
| **10** | In-process WS `permessage-deflate` | Tier 1 | Low ROI after Ranks 1 & 5 (~500 KB RAM/socket) | None | Not supported in `tungstenite 0.29` | **Deferred** (use proxy) |
| **11** | Lazy `ruleText` split (`/api/publicLibrary/rules/...`) | Future | -33.7% cold `/api/publicLibrary` raw (440 KB) | None | Keyed by `plHash` | **Optional** |

---

### Safe, Reviewable Delivery Phases

#### Phase A — Tier 1 Zero-Protocol-Change Quick Wins
- Enable `compression-gzip` + `compression-br` in `server/Cargo.toml` and wire `CompressionLayer` cleanly (skipping WS upgrades & binary media).
- Add precompressed Brotli bundles in `server/src/bundle.rs` (bump `CACHE_FORMAT` to `2`) + precomputed SHA-256 ETags.
- Add `ETag` / `If-None-Match` (`304`) helper in `server/src/http/mod.rs` and apply to `room.html`, `edit.js` (checking `serverStart` `409` *first*, preserving `x-server-start` on `304`/`HEAD`), `fflate`, `symbols.json`, `fonts.css`, `/api/library/decks`, `/api/library/decks/*`, `/api/emojiVariants`, `/api/widgets`.
- Add `immutable` to `/assets/:name` (`server/src/http/assets.rs`) and `Cache-Control: public, max-age=300, must-revalidate` to `/i/*`.
- Drop sender echo on `mouse` (`except_session: Some(session_id)` in `server/src/room/state.rs`).
- Add 50 ms throttle + dedup + trailing flush + immediate discrete flush in `client/js/mousehandling.js` and `transition: transform 50ms linear` in `client/css/overlays/players.css`.
- Pre-serialize broadcast `OutboundMessage` once per broadcast (`Arc<str>`).
- **Verification:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, parity test suite, client Jest suite, re-run baseline measurement script confirming byte drops & `304` responses.

#### Phase B — Capability Negotiation + Public Library Split (`plSplit: 1`)
- Add `ClientCapabilities` on `PlayerSession` parsed from `room` join args; send `serverCaps` only to capable clients.
- Fix missing invalidation in `server/src/room/archives.rs:809` (`save_current_state_write` calls `notify_public_library_updated` when `state_id.starts_with("PL:")`) and remove duplicate `invalidate()` in `add_state_to_public_library`.
- Add `pl_hash`, pre-serialized/pre-compressed static catalog bytes, and `decks_cache_version` in `server/src/public_library.rs`; add `version: AtomicU64` + sparse export in `server/src/statistics.rs`.
- Add `GET /api/publicLibrary` and `GET /api/publicLibrary/stats` with `ETag` + `no-cache`.
- Strip `PL:*` from `meta` and `state` only for `caps.pl_split >= 1`; attach `plHash` & `plStatsVersion`; emit `plStats` delta on `toggleStateStar`.
- Add `client/js/publiclibrary.js` (IndexedDB cache + memory fallback + generation-guarded fetch + merge helper for `states.js`, `welcome.js`, `editor/toolbar/save.js`).
- **Verification:** Unit/integration tests proving legacy client receives full `PL:*` while capable client receives `plHash` + room-only states, mixed room coexistence works, all 6 `allowPublicLibraryEdits` mutation paths bump `plHash` and push updates, `toggleStateStar` updates both client types, and E2E browser check confirms library overlay renders identically across cold load, warm reload (`0 B` catalog body), and live PL edit.

#### Phase C — Room State Resume (`stateResume: 1`)
- Add `state_epoch` + bounded `VecDeque<BufferedDelta>` (256 deltas / 1 MiB cap) to `RoomState`.
- Bump `state_epoch` + clear ring buffer on `load_from_disk`, `set_state`, `legacyModes` change, `set_legacy_mode`, and `receive_invalid_delta`.
- Append deltas to ring buffer in `apply_and_broadcast_delta` and `rename_player_in_widgets`.
- Implement `resume` verification in `RoomState::add_player` returning `resumeOk` (with missed deltas) or falling back to full `state`.
- Add `client/js/statecache.js` (in-memory last confirmed state + optional debounced IndexedDB LRU snapshot cache capped at 10 rooms / 20 MB); skip `resume` whenever `pendingDeltas.length > 0`.
- **Verification:** Integration tests covering: 0 missed deltas, 5 missed deltas, evicted delta fallback, bumped `stateEpoch` after `loadState`/`legacyModes`/restart fallback, `pendingDeltas` conflict fallback, `rename_player_in_widgets` replay, and LRU eviction.

#### Phase D — Deferred / Optional Follow-Ups (Only If Needed)
- Lazy `/api/publicLibrary/rules/{folder}/{game}` split for `ruleText` (saves 440 KB raw / ~33.7% on cold catalog fetch).
- Reverse-proxy `permessage-deflate` snippet for `deploy/` docs (zero Rust runtime cost).
- Re-evaluate `scopedMeta` only if rooms with >50 custom non-`PL:` games are observed in practice.

---

## Stop Point

No files in `server/` or `client/` have been modified. Please review and confirm:
1. Approve proceeding with **Phase A** first (or Phases A → B → C sequentially with review between each)?
2. Preferred `stateResume` ring buffer limits (**256 deltas / 1 MiB** per room) and client IndexedDB LRU cap (**10 rooms / 20 MB**)?
3. Confirm keeping `mouse` throttle at **50 ms (20 Hz)** with 50 ms CSS transform transition (vs. e.g. 33 ms / 30 Hz)?
4. Confirm deferring in-process `permessage-deflate` and `scopedMeta` `players`/`sessions` diffs?
