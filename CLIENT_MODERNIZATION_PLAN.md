# VirtualTabletop.io Client Modernization Plan (Phase 1 Audit)

> **Scope:** Read-only architectural, performance, and browser-compatibility audit of `client/` (JS, CSS, `room.html`, `editor.html`) against **Baseline Widely Available** browsers (interoperable across Chrome, Edge, Firefox, and Safari on desktop and mobile for 30+ months — cutoff **June 2024** as of December 2026).  
> **Status:** Phase 1 complete. **No existing project files have been modified.** Awaiting approval before Phase 2.

---

## Executive Summary & Constraints Check

### Key Architectural Context
- **Zero Build Step (`server/src/bundle.rs`):** The Rust server concatenates `CLIENT_JS` / `CLIENT_CSS` directly into `room.html` and `EDITOR_JS` / `EDITOR_CSS` into `edit.js`. For `room.html`, it strips `import` and `export` statements via regex (`remove_import_statements`, `remove_export_statements`, lines 260–283). Notably, `minifyJavascript` is currently unimplemented in Rust and logs a warning while serving unminified gzipped bundles (`server/src/bundle.rs:195-199`). All recommendations stay plain ES modules compatible with regex stripping and zero build tooling.
- **Browser Floor Gap:** `package.json` (`browserslist`, lines 50–57) and `client/room.html:761-768` (`#unsupportedBrowserVersions`, kept in sync by `tests/browsercompat.test.js`) still target:
  - `chrome >= 88`, `edge >= 88`, `firefox >= 79`, `safari >= 14.1`, `ios_saf >= 14.5`, `samsung >= 15`
  - Raising the floor to **Baseline Widely Available** unlocks native Container Queries, `structuredClone()`, `AbortController`, unprefixed `mask-image`, `overflow: clip`, `<dialog>`, and full `requestFullscreen()` (with noted iOS exceptions). Dropping `browserslist` below those legacy versions is a **policy decision** required before removing `containerQueryFallback.js` or Safari 14.x prefixes.
- **Environment Note:** Running `npm run browsercompat` in this workspace exited with `ERR_MODULE_NOT_FOUND: Cannot find package 'browserslist'` (dependencies for `tools/browsercompat` are missing or incomplete here). This should be resolved before Phase 2 verification.
- **Preserved Compatibility Quirks (Do NOT Silently Drop):**
  - `legacyModes` (`client/js/legacymoderegistry.js`): `convertNumericVarParametersToNumbers`, `useOneAsDefaultForVarParameters`, `useIframeForHtmlCards`, and `disableHolderImageWidget` must stay intact for older `.vtt` saves.
  - `client/room.html:7` (`maximum-scale=1.0, user-scalable=0`): intentionally suppresses browser pinch-zoom because `client/js/zoom.js` implements custom room pinch/pan; removing it without testing iOS Safari double-tap and pinch conflicts would break mobile play.
  - `XMLHttpRequest` upload progress in `client/js/overlays/states.js:248,299`: `fetch()` still lacks Baseline Widely Available upload progress events.
  - `-webkit-text-stroke` in `client/css/widgets/imagewidget.css:26,31`: remains standardized only under the `-webkit-` prefix.
  - Safari/iPadOS fullscreen fallback (`client/js/main.js:1032-1046`): iPhone Safari lacks Element `requestFullscreen()` parity on arbitrary elements.

### Headline Codebase Metrics (`client/js/`)

| Pattern | Count | Notes |
| --- | ---: | --- |
| `getBoundingClientRect` | 96 | Heavily used in drag, zoom, toolbar layout, `isVisible()` |
| `JSON.parse(JSON.stringify(...))` | 64 | Across 14 files (`deckeditor.js` 17, `properties.js` 11, `widgets.js` 10, `widget.js` 8) |
| `setInterval` / `setTimeout` | 5 / 42 | Includes 2× 500ms polling intervals (`serverstate.js`, `status.js`) |
| `.substr(` | 34 | Deprecated Annex B string method |
| `getComputedStyle` | 32 | Called inside hot paths (`zoom.js`, `geometry.js`, `widget.js`, `players.js`) |
| `offsetWidth`/`Height`/`Left`/`Top` | 24 | Includes intentional `this.domElement.offsetTop` reflow per widget |
| `document.execCommand` | 11 | Deprecated rich-text/paste commands |
| `elementsFromPoint` / `elementFromPoint` | 8 | Hit-tested on **every** `mousemove`/`touchmove` |
| `AbortController` | 7 | Used in `deckeditor.js`, unused for listener teardown |
| `passive` listener options | 6 | Only in `deckeditor.js` / `selectionbar.js` |
| `requestAnimationFrame` | 5 | Used only in `containerQueryFallback.js`, `main.js`, and `selectionbar.js` |
| `XMLHttpRequest` | 2 | Both use `req.upload.onprogress` |
| `.keyCode` / `.which` | 2 | `welcome.js:136`, `jsonedit.js:2220` |
| `structuredClone` | 0 | Zero adoption so far |

---

## 1. Performance & Rendering Hotspots

### 1.1 Forced Synchronous Layouts / Layout Thrashing
1. **Intentional Reflow per Reparented Widget in Bulk Deltas** — `client/js/widgets/widget.js:264-292`
   - When `delta.parent !== undefined`, `applyDeltaToDOM` calls `getElementTransformRelativeTo(this.domElement, newParent)` (reads `getComputedStyle` + `offsetLeft`/`offsetTop` up the `offsetParent` chain), appends the node, writes `style.transform = fromTransform`, **reads `this.domElement.offsetTop`** (line 291) to force synchronous reflow, and writes `style.transform = this.targetTransform`.
   - Moving 50 cards in one delta triggers **50 serial forced layouts**.
2. **Iterative Reflow Loop in Toolbar Compaction** — `client/js/main.js:297-350`
   - `updateToolbarLayout()` removes `toolbarOverflow`, then loops `level = 0..4`, toggling `toolbarCompact1..4` on `<body>` and immediately calling `toolbarContentFits(toolbar)`, which reads `toolbar.getBoundingClientRect()`, `getComputedStyle(toolbar)`, and `getBoundingClientRect()` + `getComputedStyle(child)` for **every** toolbar child.
   - Up to 5 full style-recalc + layout cycles per resize / `setScale()`.
3. **3× Forced Layouts per Wheel/Pinch Zoom Tick** — `client/js/zoom.js:18,42-53,65-84`
   - `setZoomAroundPoint()` reads `#topSurface.getBoundingClientRect()` → calls `setZoomLevel()` (writes `--zoom` + toggles `body.zoom2x`, immediately reads `#room.getBoundingClientRect()`, calls `refreshIgnoreZoomWidgets()`) → reads `#topSurface` & `#roomArea` rects again → calls `setPan()` (writes `--roomPanX`/`--roomPanY`, immediately reads `#room.getBoundingClientRect()`, calls `refreshIgnoreZoomWidgets()` **a second time**).
4. **Forced Layout & DOM Hit-Testing Inside Drag `move()`** — `client/js/widgets/widget.js:2972-3079`
   - Calls `setPosition()` (3 separate `set()` calls), then synchronously invokes `flushDelta()` (line 2997) if `style.transform != this.cssTransform()`.
   - Immediately reads `center(this.domElement)` (`getBoundingClientRect`), calls `document.elementsFromPoint(...)` (line 3002), and in the fallback loop calls `overlap(this.domElement, t.domElement)` (2× `getBoundingClientRect`), `distance(center(t.domElement), myCenter)` (another `getBoundingClientRect`), and `t.coordGlobalInside(coordGlobal)` (`getComputedStyle` + `offsetLeft`/`offsetTop` walk) for **every** drop target on every move event.
5. **Label Reflow Thrash on Every Text/Size Delta** — `client/js/widgets/label.js:41-48`
   - Writes `height = '5px'` and `paddingTop = '0'`, reads `this.input.scrollHeight`, then writes `height`, `paddingTop`, and `overflowY` — **even when `twoRowBottomAlign` is `false`**.
6. **Binary-Linear Font Fitting Loop** — `client/js/symbols.js:710-733` (called from `client/js/widgets/holder.js:247`)
   - `holder.js` appends `this.textWrapper` and immediately reads `clientWidth`/`clientHeight`, then `setTextAndAdjustFontSize` steps `fontSize` by `1px` (from 25 down to 10 in `holder.js`), setting `style.fontSize` and reading `scrollHeight`/`scrollWidth` on every iteration (up to 16 forced synchronous layouts per holder!).
7. **Card Face Overflow Measurement** — `client/js/widgets/card.js:387-390`
   - `updateOverflowHints()` reads `scrollHeight > clientHeight` and toggles `cardFaceOverflow` in a loop after every face build, flip, property change, and keystroke.
8. **`isVisible()` Ancestor Style Walk** — `client/js/widgets/widget.js:2892-2920`
   - Walks up every ancestor calling `window.getComputedStyle(parent)`, then reads `this.domElement.getBoundingClientRect()` and `#roomArea.getBoundingClientRect()`. Called inside `moveStart()` for every line widget and on every hotkey `keydown` (`mousehandling.js:309`).
9. **Inline `getComputedStyle(document.documentElement)` on Hot Paths**:
   - `client/js/widgets/widget.js:771` (`cssTransform()` for `ignoreZoom` widgets, re-run twice per zoom/pan tick!).
   - `client/js/zoom.js:225-226,237-238,310-311` (reading `--roomPanX`/`--roomPanY` from computed style instead of JS variables).
   - `client/js/overlays/players.js:336` (reading `--cursorActiveDuration` via `getComputedStyle` on **every remote player `mouse` WebSocket packet**!).
10. **Drag Toolbar Reflow** — `client/js/editor/dragButton.js:36-56`
    - Interleaves writes (`right`, `top`) with reads (`getAvailableRoomRectangle()`, `toolbarRect`, `feedbackRect`), then writes `top` and `right` again on every drag move.

### 1.2 High-Frequency Event Listener Overhead
- **`client/js/mousehandling.js:285-299,315-318`**:
  - Attaches 8 global `window` listeners without `rAF` batching or throttling.
  - On **every** `mousemove`/`touchmove`: runs `document.elementsFromPoint(coords.clientX, coords.clientY)` (line 288) and sends a WebSocket `toServer('mouse', ...)` packet (line 295) with zero rate-limiting or `rAF` coalescing.
  - Calls `pressedScrollbar(e)` (lines 17-27) on every `mousedown` (`getComputedStyle` + `offsetWidth`/`offsetHeight`/`clientWidth`/`clientHeight`).
- **`client/js/zoom.js:176-345`**:
  - `touchmove` calls `document.elementFromPoint(...)` up to **twice per event** (line 331, `touchOnMovable`) and calls `setPan()`/`setZoomAroundPoint()` synchronously without `rAF`.
  - `wheel` throttles with `Date.now()` (`40ms`) rather than `rAF`.
  - `mousemove` during pan calls `setPan()` synchronously without `rAF`.
- **`client/js/widgets/canvas.js:34-42`**:
  - `mousemove` on canvas calls `coordLocalFromCoordClient()` (full `getScreenTransform` DOM walk + `getComputedStyle`) and writes `style.left`/`style.top` on every event without `rAF`.
- **`client/js/editor/layout.js:215-238`**:
  - `mousemove` calls `setScale()` synchronously on every pixel move with zero `rAF`.
  - **Bug/overhead on line 231-237:** A global `document` `mouseup` handler unconditionally reads, `JSON.parse`s, mutates, and writes `localStorage.setItem('editorState', ...)` on **every** click in the editor, even when the resizer wasn't dragged!
- **`client/js/editor/controls/selectionbar.js:272-360`**:
  - Global `window` `mousemove`, `touchstart`, `touchmove` listeners (capture phase on touch) run even when selection bar is idle beyond the guard; `touchstart` and `touchmove` could be `{ passive: true }` since they never call `preventDefault()`.
- **Missing `{ passive: true }`**: Non-canceling `scroll`, `touchstart`, and `touchmove` listeners lack `{ passive: true }` (e.g., `main.js:935`, `overlays/players.js`, `widgets/scoreboard.js:476`, `editor/deckeditor.js:502`, `editor/controls/selectionbar.js:328,341`). Note: `mousehandling.js:142` calls `e.preventDefault()` unconditionally, so it **cannot** be marked passive without migrating to Pointer Events + `touch-action`.

### 1.3 CSS Compositing, Paint & Style-Invalidation Bottlenecks
- **Local Cursor Animates `top`/`left`** — `client/js/mousehandling.js:285-286` writes `clientPointer.style.top` / `style.left` on every `mousemove` instead of `transform: translate3d(...)` (note: remote `playerCursors` in `client/js/overlays/players.js:319` already use `transform: translate(...)`).
- **Canvas Brush Cursor Uses `left`/`top`** — `client/js/widgets/canvas.js:40-41`.
- **Excessive Permanent GPU Layer Promotion** — `client/css/widgets/pile.css:2` sets `.pile { will-change: transform; }` unconditionally on every pile widget, consuming GPU memory even when idle.
- **Per-Pixel `fillRect` Canvas Redraw** — `client/js/widgets/canvas.js:83-94` calls `context.fillRect(x, y, 1, 1)` / `clearRect` up to `500 × 500 = 250,000` times on resolution/colorMap deltas instead of writing to an `ImageData` `Uint32Array` buffer and calling `putImageData()`.
- **Global `<style>` Thrashing on Widget CSS Updates** — `client/js/widgets/widget.js:659-757` removes `#STYLES_${this.cssScope}` from `<head>` and appends a brand-new `<style>` element on every `cssProperties()` delta, invalidating document-wide selector matching. Using `CSSStyleSheet` (`adoptedStyleSheets`) or updating `style.textContent` in place avoids DOM node churn.
- **`transition: all` / Layout Transitions**:
  - `client/css/layout.css:1638` (`.modal *:focus { transition: all 0.3s ease; }`)
  - `client/css/jsonedit.css:579,592` (`#jeCommands .key`, `::after`: `transition: all 0.25s ...`)
  - `client/css/layout.css:342` (`#showToolbarButton`: transitions `width`)
- **Expensive Multi-Shadow / Drop-Shadow Filters**:
  - `client/css/widgets/line.css:105`: double stacked `filter: drop-shadow(0 0 6px #1f5ca6) drop-shadow(0 0 6px #1f5ca6)` on highlighted lines.
  - `client/css/jsonedit.css:565`: 9-layer stacked `box-shadow` on `#jeCommands .key`.
  - `client/css/overlays/states.css:285`: 4-direction 10px blur `box-shadow` on selected/dragged states.
- **Missing CSS Containment (`contain`)**: Neither `.overlay` panels nor individual `.widget` internals (like `.scoreboard`, `.canvas`, `#statesList .roomState`) use `contain: layout style` (note: do **not** apply `contain: paint` blindly to `.widget` because child widgets and drop shadows can overflow parent bounds!).

### 1.4 Memory Leaks, Uncleaned Timers & Unnecessary DOM Rebuilds
- **Uncleaned Timers in `Widget.applyRemove()`** — `client/js/widgets/widget.js:189-205,310-325,412-425`:
  - `this.timer` (500ms `longtouch` timeout holding `this.onlongtouch.bind(this)`) is never cleared on remove.
  - `this.animateTimeouts` (holding closure refs to `this` and `this.domElement`) are never cleared on remove.
- **Leaked/Overlapping `setInterval` in `Canvas`** — `client/js/widgets/canvas.js:198-207`:
  - `mouseRaw('down')` creates `this.updateInterval = setInterval(...)` without clearing any previous interval (e.g., if `mouseup` occurred outside the window or two fingers pressed).
  - `Canvas` does **not** override `applyRemove()` to clear `this.updateInterval`.
- **Uncleaned `playerCursorsTimeout` Map** — `client/js/overlays/players.js:162,336`:
  - `refillPlayerList()` removes all `#playerCursors > .cursor` DOM nodes and recreates them, without clearing pending `playerCursorsTimeout[player]` timers or removing stale player keys.
- **Eager Hidden Overlay Rebuilds** — `client/js/overlays/players.js:304-308`:
  - Every delta deleting any widget or modifying `owner`/`player`/`artist` calls `refillPlayerList()`, tearing down and rebuilding the entire `#playersTable` and `#playerCursors` DOM even when `#playerOverlay` is closed!
- **Two Always-On 500ms Polling Intervals** — `client/js/overlays/status.js:110` (`setInterval(render, 500)`) and `client/js/serverstate.js:957` (`setInterval(..., 500)`):
  - `status.js` unconditionally writes DOM attributes/classes every 500ms even when nothing changed (no dirty check or timer scheduled for the next `expiresAt`).
- **Missing `AbortController` Teardown**: Dynamic drag listeners in `client/js/widgets/line.js:1002-1036`, `client/js/editor/deckeditor.js:27-35,1612`, `client/js/editor/controls/routine.js:2315-2362`, and `client/js/overlays/states.js` manually track and remove arrays of listeners instead of passing `{ signal }` from an `AbortController`.
- **Duplicate/Unbounded `enlarged` Cloning** — `client/js/widgets/widget.js:3454-3489`: `showEnlarged()` copies `innerHTML`, removes/recreates `<style id="enlargeStyle">`, and calls `getBoundingClientRect()` on both the widget and `clientPointer` on every hover/update.

---

## 2. Obsolete Workarounds & Legacy Code

### 2.1 CSS Vendor Prefixes Audit

| Category | Locations | Baseline Status (Dec 2026) | Recommendation |
| --- | --- | --- | --- |
| `-webkit-font-feature-settings`, `-moz-font-feature-settings`, `-ms-font-feature-settings`, `-webkit-font-variant-ligatures` | `client/css/fonts.css:312-317` | Widely Available (unprefixed `font-feature-settings` & `font-variant-ligatures`) | **Remove** prefixed lines; keep unprefixed |
| `-webkit-backface-visibility` | `client/css/widgets/dice.css:70`, `client/css/jsonedit.css:569` | Widely Available (`backface-visibility`, Safari 15.4+) | **Remove** prefixed line |
| `-webkit-mask-image`, `-webkit-mask` | `client/css/widgets/classes.css:2`, `client/css/editor/sidebarModules.css:238,423,429`, `client/css/editor/controls/popup.css:463,470` | Widely Available (Dec 2023 / June 2026) | **Replace** with standard `mask-image` / `mask` (verify `sidebarModules.css` & `popup.css` also have unprefixed declarations!) |
| `-moz-fit-content` | `client/css/editor/sidebarModules.css:761` | Widely Available (`fit-content`) | **Remove** prefixed line |
| `-webkit-appearance` / `-moz-appearance` (`none` / `auto`) | `client/css/layout.css:1734,1788-1789,1874,1901,1924`, `client/css/editor/sidebarProperties.css:175,241-242`, `client/css/overlays/players.css:101-102,107-108` | Widely Available (`appearance`) | **Remove** redundant prefixes where `appearance:` is present; keep `::-webkit-inner-spin-button` & `-moz-appearance: textfield` check for `layout.css:1986-1994` |
| `:-webkit-full-screen` | `client/css/layout.css:648-660` | Widely Available (`:fullscreen`, Safari 16.4+) | **Remove** if floor ≥ Safari 16.4 (flag iPhone Safari caveat!) |
| `-moz-user-select` / `-webkit-user-select` | `client/css/layout.css:1027`, `client/css/widgets/card.css:52` | `user-select` is **Newly Available** (2026) | Remove `-moz-user-select` (Firefox ≥ 69 unprefixed); **keep `-webkit-user-select`** for Safari! |
| `::-webkit-scrollbar*` | `client/css/layout.css:716,989-1004`, `client/css/editmode.css:337`, `client/css/editor/sidebar.css:95` | `scrollbar-width` (Dec 2024) / `scrollbar-color` (Dec 2025) are **Newly Available** | **Keep** `::-webkit-scrollbar*` as fallback alongside progressive `scrollbar-width`/`scrollbar-color` |
| `-webkit-text-stroke` | `client/css/widgets/imagewidget.css:26,31` | Widely Available only *with* prefix | **Keep** |
| `-webkit-text-size-adjust`, `-webkit-font-smoothing`, `-moz-osx-font-smoothing`, `-webkit-text-fill-color`, `::-webkit-color-swatch*`, `::-moz-color-swatch*`, `::-webkit-slider-*`, `::-moz-range-*`, `-webkit-print-color-adjust` | `client/css/fonts.css:321-322`, `layout.css:441-442,1594-1598,1677,1801-1812,1883-1973`, `jsonedit.css:190,197`, `players.css:137-148`, `deckeditor.js:825` | Non-standard / engine pseudo-elements | **Keep** (still required for consistent rendering) |

### 2.2 Manual Polyfills & Replaceable Legacy Helpers
- **`client/js/containerQueryFallback.js` (322 lines)**:
  - Splits `<style>` blocks in `<head>` and toggles `media="not all"` via `ResizeObserver` for browsers without `@container` (Chrome < 105, Safari < 16).
  - **Baseline Status:** CSS Container Queries (`@container`, `container-type`) are **Baseline Widely Available** (Feb 2023).
  - **Action:** Once `browserslist` is raised to Baseline Widely Available, this entire 322-line module (plus the `updateContainerQueryFallback()` call in `main.js:272` and the 3 entries in `tools/browsercompat/exceptions.mjs:62-73`) can be retired. **Risk:** Drops Android WebView < 105 / Safari < 16 responsive overlays — requires explicit maintainer approval.
- **`JSON.parse(JSON.stringify(...))` → `structuredClone()`** (64 occurrences across 14 files):
  - Baseline Widely Available (March 2022 / Sept 2024).
  - **High-value hot sites:** `client/js/widgets/widget.js:52,216,570,1239,1330,1496,1816,2325`, `client/js/widgets/card.js:195`, `client/js/serverstate.js:414`.
  - **Caveat:** `structuredClone()` throws on functions, DOM nodes, and Symbols, and preserves `undefined` properties (unlike JSON serialization, which strips `undefined` keys!). Must audit sites comparing JSON strings (`serverstate.js:414`, `widget.js:1330`) or relying on `undefined` stripping before replacing.
- **`.substr()` → `.slice()` / `.substring()`** (34 occurrences):
  - Examples: `client/js/main.js:159`, `client/js/expression.js:87,89`, `client/js/symbols.js:666`, `client/js/widgets/widget.js:1409,1456`, `client/js/editmode.js:1661`, `client/js/overlays/states.js:206,207,402,434,436,1343`, `client/js/jsonedit.js` (10 occurrences), `client/js/editor/deckeditor.js:4390`.
  - Pure Low-Risk mechanical replacement (watch negative-length args if any — `substr(start, len)` vs `slice(start, start + len)`).
- **`e.keyCode` / `e.which`** (2 occurrences):
  - `client/js/overlays/welcome.js:136`: `onkeypress` + `e.keyCode == 13` → `keydown` + `e.key === 'Enter'`.
  - `client/js/jsonedit.js:2220`: `e.which == 3` → redundant alongside `e.button == 2` (or `e.buttons === 2`).
- **`document.execCommand()`** (11 occurrences):
  - `client/js/widgets/card.js:188` (`insertText` on paste): replaceable with `plaintext-only` `contentEditable` (check Baseline/Safari) or Range/Selection insertion.
  - `client/js/domhelpers.js:496` (`selectAll`): replaceable with `Range` + `window.getSelection()`.
  - `client/js/symbols.js:539-628` (9 rich-text toolbar commands: `formatBlock`, `forecolor`, `inserthtml`, etc.): **no single drop-in Baseline replacement** exists for rich-text undo-stack editing; keep unless building a custom editor/library.
- **`XMLHttpRequest`** (2 occurrences — `client/js/overlays/states.js:248,299`):
  - **Do NOT migrate yet** — both rely on `req.upload.onprogress`, which `fetch()` still does not support reliably across Baseline browsers.
- **Overflow Clip Fallback** — `client/js/main.js:924-927`:
  - `CSS.supports('overflow', 'clip')` scroll-reset handler; `overflow: clip` is Widely Available (Safari 16+, Chrome 90+, FF 81+). Safe to remove *after* raising `browserslist`.

### 2.3 Deprecated / Quirky CSS & JS Workarounds
- **`@-moz-document url-prefix()`** — `client/css/layout.css:1952-1956`: Non-standard Firefox-only hack setting `margin-right: 6px` on `.inputslider input[type=range]`. Replace with standard spacing or verify if still needed in modern Firefox.
- **`@supports (-webkit-hyphens:none)`** — `client/css/widgets/scoreboard.css:80-85`: Browser-sniffing hack disabling `position: sticky; bottom: 0` on `.totalsLine` in WebKit. Safari has supported `position: sticky` on table rows/cells since Safari 13+; test on iOS/macOS Safari before removing.
- **Indirect `eval` for Routine Arithmetic** — `client/js/widgets/widget.js:1425-1434`: Strictly whitelisted to `'0123456789.() &|!*/+-'`, so safe today, **but** `client/js/expression.js` already ships a cached, zero-`eval` recursive-descent parser! Replacing `(0,eval)` removes the last `eval` in `client/`, easing strict Content Security Policy (CSP) adoption (`script-src` without `'unsafe-eval'`).
- **Fullscreen WebKit Branch** — `client/js/main.js:1039-1044`: `webkitRequestFullScreen` / `webkitFullscreenElement` / `webkitExitFullscreen`. Keep guarded until iOS Safari parity is verified.

---

## 3. Modernization Opportunities

### 3.1 Pointer Events Unification
VTT currently duplicates mouse and touch handlers across at least 6 modules (`mousehandling.js`, `zoom.js`, `widgets/widget.js`, `widgets/line.js`, `editor/dragButton.js`, `editor/deckeditor.js`, `editor/controls/selectionbar.js`). Notably, **`client/js/editor/controls/routine.js:2119,2303-2362` already uses Pointer Events (`pointerdown`/`move`/`up`/`cancel`)** — establishing an in-repo pattern!

- **Unification Targets:**
  - `client/js/widgets/line.js:1002-1036` (handle dragging) — easiest isolated win using `setPointerCapture`.
  - `client/js/editor/dragButton.js:73-74` and `client/js/editor/deckeditor.js:15-16,29-33,1564-1565,1612`.
  - `client/js/mousehandling.js:315-318` + `client/js/zoom.js:215-345` — highest payoff, highest risk.
- **Safari / iPadOS Edge Cases to Flag & Test:**
  - Multi-touch pinch-to-zoom (`zoom.js`) requires tracking active `pointerId → {x, y}` in a `Map` (since Pointer Events fire per pointer, not `e.touches[]`).
  - iOS Safari emits `pointercancel` aggressively when OS edge gestures or callouts trigger — drag state (`mouseStatus`) must clean up cleanly via `endDrag()`.
  - `touch-action: none` is already set on `.surface` and `.widget` (`layout.css:1012,1025`), which is great for Pointer Events, **but** writable card faces (`contenteditable`) and scrollable `.scoreboard` bodies need `touch-action: pan-y` / `auto` verification so scrolling and text selection still work on iPadOS.
  - Apple Pencil hover/pressure quirks (`pointerType === 'pen'`) should be treated alongside touch for long-press / `usedTouch` detection.
  - **Test risk:** Existing TestCafe tests and `mousehandling.js` event ordering must be re-run across Chromium, Firefox, and WebKit.

### 3.2 Native UI Primitives & Modern CSS
- **`<dialog>` for Modals/Overlays (Baseline Widely Available — March 2022):**
  - `client/room.html` contains **23 `<div class="overlay">` elements** (lines 55–716) managed manually by `showOverlay()` (`client/js/main.js:104`), `overlayActive` flags, manual `Escape` key dispatch (`client/js/main.js:1124-1145`), and backdrop click handlers.
  - Modal overlays like `#confirmOverlay`, `#stateAddOverlay`, `#stateSaveOverlay`, `#variantAddOverlay`, `#updateImageOverlay`, `#shareLinkOverlay`, `#buttonInputOverlay`, and `#inputBlockOverlay` are strong candidates for native `<dialog>` (`.showModal()` provides top-layer rendering, built-in `::backdrop`, focus trapping, and `cancel`/`Escape` events).
  - **Caveat:** Room-scoped overlays that sit *inside* `#roomArea` (respecting the toolbar and `@container roomArea` queries) need careful CSS review if moved to the browser top layer via `.showModal()`, because top-layer elements escape ancestor containment.
- **Popover API for Toolbar Flyouts & Floating Editors (Baseline *Newly* Available — Jan 2025):**
  - `#options` (`room.html:36`), `#zoomControls` (`room.html:39`), `#filterOverflow > div` (`room.html:227`), and `#enlarged` are natural `popover="auto"` / `popover="manual"` candidates.
  - **Constraint:** Because Popover API is **Newly Available**, it may only be used as **progressive enhancement guarded with `'showPopover' in HTMLElement.prototype`**. Keep current `.hidden` toggle logic as baseline or defer until Popover hits Widely Available (~July 2027).
- **Modern CSS Cleanup & Layout:**
  - Replace `positionToolbarPopups()` / `positionToolbarTooltip()` manual viewport clamping where safe, and adopt `contain: layout style` on overlays and self-contained widget subtrees.
  - Consolidate repeated inline `style.display = 'none'` toggles with `[hidden]` or CSS classes.
  - Note: CSS Nesting is **Newly Available** — avoid introducing native CSS nesting unless guarded or deferred, to preserve the Widely Available floor.

---

## 4. Prioritized Action Matrix

| ID | Phase | Finding | Impact | Risk | Baseline Status | File Path & Lines |
| --- | :---: | --- | :---: | :---: | --- | --- |
| A1 | 2 | Unconditional `localStorage` read/JSON parse/write on every editor `mouseup` | Medium | Low | N/A (bug/perf) | `client/js/editor/layout.js:231-237` |
| A2 | 2 | Clear `this.timer` & `animateTimeouts` in `Widget.applyRemove()` | Medium | Low | N/A (leak) | `client/js/widgets/widget.js:189-205,310-325,412-425` |
| A3 | 2 | Clear previous `updateInterval` in `Canvas.mouseRaw('down')` & override `applyRemove()` | Medium | Low | N/A (leak) | `client/js/widgets/canvas.js:198-207` |
| A4 | 2 | Clear `playerCursorsTimeout` timers in `refillPlayerList()`; skip rebuild when overlay closed | Medium | Low | N/A (leak/perf) | `client/js/overlays/players.js:162,304-308,336` |
| A5 | 2 | Replace 34 `.substr()` calls with `.slice()` | Low | Low | Widely Available | `client/js/main.js:159`, `expression.js:87,89`, `symbols.js:666`, `widget.js:1409,1456`, `states.js:206-207,402,434-436,1343`, `jsonedit.js` (×10), `deckeditor.js:4390`, `editmode.js:1661` |
| A6 | 2 | Replace `.keyCode` / `.which` (2 sites) | Low | Low | Widely Available | `client/js/overlays/welcome.js:136`, `client/js/jsonedit.js:2220` |
| A7 | 2 | Remove dead CSS vendor prefixes (`font-feature-settings`, `backface-visibility`, `fit-content`, `appearance`, `-moz-user-select`) | Low | Low | Widely Available | `client/css/fonts.css:312-317`, `dice.css:70`, `jsonedit.css:569`, `sidebarModules.css:761`, `layout.css:1027,1734,1788-1789,1874,1901,1924`, `sidebarProperties.css:175,241-242`, `players.css:101-102,107-108` |
| A8 | 2 | Unprefix `mask-image` / `mask` (verify unprefixed counterpart exists) | Low | Low | Widely Available | `client/css/widgets/classes.css:2`, `editor/sidebarModules.css:238,423,429`, `editor/controls/popup.css:463,470` |
| A9 | 2 | Add `{ passive: true }` to non-canceling `scroll`/`touchstart`/`touchmove` listeners | Low | Low | Widely Available | `client/js/main.js:935`, `widgets/scoreboard.js:476`, `editor/deckeditor.js:502`, `editor/controls/selectionbar.js:328,341` |
| A10 | 2 | Cache `--cursorActiveDuration` instead of `getComputedStyle` per remote cursor packet | Medium | Low | N/A (perf) | `client/js/overlays/players.js:336` |
| A11 | 2 | Replace `clientPointer` & `canvas.cursor` `top`/`left` writes with `transform: translate(...)` | Medium | Low | Widely Available | `client/js/mousehandling.js:285-286`, `client/js/widgets/canvas.js:40-41`, `client/css/layout.css:1083` |
| A12 | 2 | Narrow `transition: all` to explicit composited properties | Low | Low | Widely Available | `client/css/layout.css:1638`, `client/css/jsonedit.css:579,592` |
| A13 | 2 | Replace `document.execCommand('selectAll')` with Selection/Range API | Low | Low | Widely Available | `client/js/domhelpers.js:496` |
| A14 | 2 | Make `status.js` render dirty-checked / deadline-scheduled instead of unconditional 500ms DOM writes | Low | Low | N/A (perf) | `client/js/overlays/status.js:49-110` |
| A15 | 2 | Adopt `AbortController` `{ signal }` for ephemeral drag listeners (starting with `line.js`) | Low | Low | Widely Available | `client/js/widgets/line.js:1002-1036`, `editor/deckeditor.js:27-35,1612` |
| A16 | 2 | Replace indirect `eval` in `var` math with `expression.js` parser (CSP hardening) | Medium | Medium | N/A (security) | `client/js/widgets/widget.js:1425-1434`, `client/js/expression.js` |
| A17 | 3 | Eliminate 3× forced layouts in `setZoomAroundPoint()`/`setPan()` & track pan/zoom in JS state | **High** | Medium | Widely Available | `client/js/zoom.js:18,42-84,225-238,310-311`, `widget.js:771` |
| A18 | 3 | Batch `rAF` coalescing for `mousemove`/`touchmove` (pointer cursor, `toServer('mouse')`, pan, editor resize) | **High** | Medium | Widely Available | `client/js/mousehandling.js:285-299`, `zoom.js:264-345`, `canvas.js:34-42`, `editor/layout.js:215-222` |
| A19 | 3 | Eliminate per-widget `this.domElement.offsetTop` reflow loop during bulk reparent deltas (2-phase FLIP) | **High** | Medium | Widely Available | `client/js/widgets/widget.js:264-292`, `client/js/serverstate.js:353-387` |
| A20 | 3 | Replace `drag` `move()` `flushDelta()` + `elementsFromPoint` + per-target `getBoundingClientRect` with cached bounds | **High** | **High** | Widely Available | `client/js/widgets/widget.js:2972-3079`, `client/js/geometry.js:1-125` |
| A21 | 3 | Fix `updateToolbarLayout()` 5× read/write compaction loop & `dragButton.js` reflow | **High** | Medium | Widely Available | `client/js/main.js:297-350`, `client/js/editor/dragButton.js:36-56` |
| A22 | 3 | Fix `Label` `scrollHeight` thrash (skip when `!twoRowBottomAlign`; batch resize) | Medium | Low | Widely Available | `client/js/widgets/label.js:41-48` |
| A23 | 3 | Binary search `setTextAndAdjustFontSize()` (16 → 4 iterations) & avoid immediate append-then-measure | Medium | Low | Widely Available | `client/js/symbols.js:710-733`, `client/js/widgets/holder.js:247` |
| A24 | 3 | Replace per-pixel `fillRect(1,1)` canvas redraw with `ImageData` / `putImageData` | **High** | Low | Widely Available | `client/js/widgets/canvas.js:83-94` |
| A25 | 3 | Replace `#STYLES_${cssScope}` DOM remove+append with in-place `textContent` / `CSSStyleSheet` | Medium | Low | Widely Available | `client/js/widgets/widget.js:659-757` |
| A26 | 3 | Remove unconditional `.pile { will-change: transform; }` (toggle only during drag/animation) | Medium | Low | Widely Available | `client/css/widgets/pile.css:2` |
| A27 | 3 | Add `contain: layout style` to self-contained overlays & non-overflowing widgets | Medium | Medium | Widely Available | `client/css/layout.css`, `client/css/overlays/states.css`, `client/css/widgets/scoreboard.css` |
| A28 | 3 | Eager derived-property caching & `inheritFrom` cycle detection (**Compute on `set`, Not on `get`**) | **High** | **High** | N/A (arch) | `client/js/statemanaged.js:49-154`, `client/js/widgets/widget.js:115,342-405,2779-2807,3294-3308` |
| A29 | 3 | Replace hot-path `JSON.parse(JSON.stringify(...))` with `structuredClone()` (audit `undefined` semantics) | Medium | Medium | Widely Available | 14 files (64 sites); hot: `widget.js` (×8), `serverstate.js:414`, `card.js:195` |
| A30 | 4 | Raise `browserslist` & retire `containerQueryFallback.js` + `overflow: clip` fallback | Medium | Medium | Widely Available | `package.json:50-57`, `client/room.html:761-768`, `client/js/containerQueryFallback.js`, `main.js:272,924-927`, `tools/browsercompat/exceptions.mjs:62-73` |
| A31 | 4 | Remove `@-moz-document` and test/remove `@supports (-webkit-hyphens:none)` | Low | Medium | Widely Available | `client/css/layout.css:1952-1956`, `client/css/widgets/scoreboard.css:80-85` |
| A32 | 4 | Unify mouse/touch listeners onto Pointer Events (isolated commits per module; Safari/iPadOS test) | Medium | **High** | Widely Available | `mousehandling.js`, `zoom.js`, `widgets/line.js:1002-1036`, `editor/dragButton.js`, `editor/deckeditor.js` |
| A33 | 4 | Migrate modal `.overlay` elements to native `<dialog>` | Medium | **High** | Widely Available | `client/room.html:55-716`, `client/js/main.js:104,1124-1145` |
| A34 | 4 | Optional guarded Popover API for `#options`, `#zoomControls`, `#filterOverflow` | Low | Medium | **Newly Available** | `client/room.html:36,39,227`, `client/js/main.js:403-421` |
| A35 | — | Keep `XMLHttpRequest` (upload progress) & `-webkit-text-stroke` & `useIframeForHtmlCards` | — | — | Keep | `states.js:248,299`, `imagewidget.css:26,31`, `legacymoderegistry.js` |
| A36 | — | JS Scripting RFC evaluation (read-only design; no code) | **High** | **High** | N/A (RFC) | See Section 5.3 |

---

## 5. Maintainer-Specific Architectural Priorities

### 5.1 Eliminate Browser Relayouts

#### Complete DOM Read/Write Cycle Map

| Subsystem | Read Trigger | Interleaved Write | Frequency | Proposed Fix |
| --- | --- | --- | --- | --- |
| **Bulk delta reparenting** (`widget.js:264-292`, `serverstate.js:353-387`) | `getElementTransformRelativeTo()` (`getComputedStyle` + `offsetLeft`/`Top`), `this.domElement.offsetTop` | `appendChild()`, `style.transform = fromTransform`, then `style.transform = targetTransform` | Once **per reparented widget** inside delta loop | Split `receiveDelta()` into 3 phases: **(1) Read phase**: collect `fromTransform` for all reparenting widgets from pure JS geometry cache (or batch DOM reads before any mutation). **(2) Mutate phase**: `appendChild` + apply `fromTransform`. **(3) Commit phase**: **single** `requestAnimationFrame` (or single reflow read once, *not* per widget) then assign `targetTransform` for all widgets together. |
| **Zoom & Pan** (`zoom.js:18,42-84,225-238,310-311`) | `getBoundingClientRect()` on `#topSurface`, `#roomArea`, `#room` (3× per tick); `getComputedStyle(documentElement)` for `--roomPanX`/`Y` | `style.setProperty('--zoom' / '--roomPanX' / '--roomPanY')`, `classList.toggle('zoom2x')`, `refreshIgnoreZoomWidgets()` | Every wheel tick, pinch, and pan `mousemove` | Keep `panX`, `panY`, `zoomScale`, `roomAreaRect`, and `baseScale` in JS module state updated **only** by a single `ResizeObserver` on `#roomArea`. Compute `newRoomRect` mathematically (`targetWidth * scale * zoomScale`) instead of reading DOM. Coalesce `setPan`/`setZoom` writes to one `rAF` frame and pass `{ zoom, panX, panY, baseScale }` directly to `ignoreZoom` widgets (zero `getComputedStyle` reads). |
| **Drag & Drop** (`widget.js:2972-3079`, `mousehandling.js:285-299`) | `center(this.domElement)`, `document.elementsFromPoint()`, `overlap()` (2× `getBoundingClientRect`), `coordGlobalInside()`, `isVisible()` | `setPosition()`, `flushDelta()`, `classList.add/remove('droptarget')`, `clientPointer.style.top/left` | Every `mousemove` / `touchmove` | **(1)** Cache drop-target world-space AABBs/transforms once at `moveStart()` (invalidate only on `ResizeObserver` or target `x`/`y`/`width`/`height`/`rotation`/`scale`/`parent` delta). **(2)** Hit-test purely in board coordinate space using JS math (`_absoluteX`, `_absoluteY`, `_absoluteRotation`, `_absoluteScale`, `width`, `height`) — completely eliminates `flushDelta()`, `getBoundingClientRect()`, and `elementsFromPoint()` during drag! **(3)** Use `transform: translate3d(...)` for `#clientPointer`, coalesced in `rAF`. |
| **Toolbar compaction** (`main.js:297-350`) | `getClientRects()`, `getBoundingClientRect()`, `getComputedStyle()`, `clientWidth`/`scrollWidth` | `toggleClass(body, 'toolbarCompact1..4')`, `toggleClass(body, 'toolbarOverflow')` | Every resize / `setScale()` / font load | Pre-measure button widths once per orientation (and after `document.fonts.ready`) or cache compaction thresholds keyed by `{ horizontal, childCount, hiddenCount }`. Avoid looping DOM reads after toggling body classes on every resize pixel. |
| **Widget CSS & `Label`/`Holder`/`Card`** (`label.js:41-48`, `holder.js:247`, `symbols.js:710-733`, `card.js:389`) | `scrollHeight`, `scrollWidth`, `clientWidth`, `clientHeight` | `style.height`, `style.paddingTop`, `style.fontSize`, `classList.toggle` | Per widget delta / keystroke / load | `Label`: skip measurement when `!twoRowBottomAlign`. `Holder`/`symbols.js`: binary-search font size (max 4 steps vs. 16) and read parent box dimensions from widget state (`width`/`height`) rather than `clientWidth`/`clientHeight`. `Card`: defer `updateOverflowHints()` via `rAF` batched across all dirty cards. |
| **`geometry.js`** (`getElementTransform`, `getScreenTransform`, `getElementTransformRelativeTo`) | `getComputedStyle()` + `offsetLeft` + `offsetTop` up `offsetParent` chain | Paired with reparenting & `drag` | Called on drag start, reparent, canvas mousemove, line stop drag | For widgets inside `#topSurface`, the entire transform chain (`x`, `y`, `width`, `height`, `rotation`, `scale`, `parent`, `ignoreZoom`, `transformOrigin`) is **already known in JS state**! Build a pure-JS `Widget.getLocalMatrix()` / `getWorldMatrix()` using `DOMMatrix` (Baseline Widely Available) directly from cached widget geometry — reserve `getComputedStyle` only for non-widget DOM elements. |

---

### 5.2 Compute on `set`, Not on `get`

#### Current Architecture Problems
1. **`inheritFrom` has NO cache and NO cycle detection**
   - `StateManaged.getDefaultValue(key)` (`client/js/statemanaged.js:49-55`) loops over `Object.entries(this.inheritFrom())` and recursively calls `widgets.get(id).get(key)` on **every single `get()` call**.
   - A cycle (`A.inheritFrom = "B"`, `B.inheritFrom = "A"`) causes infinite recursion → `RangeError: Maximum call stack size exceeded` both in `getDefaultValue()` and in `Widget.applyInheritedValuesToDOM()` (`widget.js:393-394`).
   - `StateManaged.inheritFromUnregister()` (`statemanaged.js:102-105`) performs an `O(total widgets)` scan of every key in `StateManaged.inheritFromMapping` on every `inheritFrom` change or widget removal.
   - `Widget.applyDeltaToDOM()` (`widget.js:350`) iterates `StateManaged.inheritFromMapping[this.id]` directly without guarding against `undefined` if an ID was never registered or removed out of order.
2. **Computed geometry (`readOnlyProperties`) is recomputed on every `get()`**
   - `Widget.get(property)` (`client/js/widgets/widget.js:2779-2807`) computes 9 read-only properties lazily:
     - `_ancestor` (walks `parent` chain while `type === 'pile'`)
     - `_absoluteRotation` (recursive sum up `parent` chain)
     - `_absoluteScale` (recursive product up `parent` chain)
     - `_absoluteX`, `_absoluteY` (`coordGlobalFromCoordParent`, which triggers `getElementTransform()` → **`getComputedStyle` + `offsetLeft`/`offsetTop` DOM reads**!)
     - `_centerAbsoluteX`, `_centerAbsoluteY` (same DOM-reading transform walk)
     - `_localOriginAbsoluteX`, `_localOriginAbsoluteY` (same)
   - Every routine `SELECT`, `GET`, drag move, or expression referencing `_absoluteX` or `_centerAbsoluteY` pays full DOM layout cost!
3. **`StateManaged.set()` overhead & non-atomic `setPosition()`**
   - `statemanaged.js:111-125`: calls `JSON.stringify(value)` (and `JSON.stringify(this.getDefaultValue(property))` and `JSON.stringify(this.state[property])`) and `JSON.parse(JSONvalue)` on **every `set()`** — even for primitives (`number`, `boolean`, `string`, `null`).
   - `setPosition(x, y, z)` (`statemanaged.js:146-150`) executes 3 sequential `await this.set(...)` calls, firing 3 deltas, 3 DOM transform updates, and up to 3 `changeRoutine` / `line` updates for a single move.
4. **No centralized dependency graph for invalidation**
   - `Widget.applyDeltaToDOM()` and `serverstate.js` (`receiveDelta`, `updateWidgetId`, `removeWidget`) each manage partial ad-hoc propagation (`inheritFromMapping`, `globalUpdateListeners`, `widgetsInheritingProperty`, `updateConnectedLineEndpoints`, `applyChildZ`).

#### Proposed Dependency Graph & Eager Computation Design

```mermaid
flowchart LR
  subgraph Sources["Source Mutations (applyDelta / set)"]
    Own["Own property (w.state[k])"]
    Parent["Parent / Deck link (parent, deck)"]
    Inherit["inheritFrom map"]
    Room["Room transform (scale, zoom, pan)"]
  end

  subgraph Graph["WidgetDependencyGraph"]
    Parents["parentToChildren: Map<id, Set<id>>"]
    Inheritors["sourceToInheritors: Map<id, Set<id>>"]
    ReverseInherit["inheritorToSources: Map<id, Set<id>>"]
    ExprDeps["widgetPropDeps: Map<id, Map<prop, Set<consumer>>>"]
  end

  subgraph Cache["Per-Widget Derived Cache (w._cache)"]
    Eff["effectiveProps (resolved own -> inheritFrom -> default)"]
    Geom["worldMatrix, _absoluteX/Y, _absoluteRotation/Scale, _centerAbsoluteX/Y, _localOriginAbsoluteX/Y, _ancestor"]
    Vis["isVisible (local), inheritSeatVisibility"]
  end

  Own --> Graph
  Parent --> Graph
  Inherit --> Graph
  Graph -->|"Topological BFS (with visited Set for cycle guard)"| Cache
  Cache -->|"O(1) read"| Get["Widget.get(prop)"]
```

#### Key Rules for Eager Compute-on-`set`
1. **Effective Property Resolution (`_resolved`):**
   - Maintain `this._resolved` (plain object / null-prototype map) holding the final value for every property where `own` or `inherited` is set; fallback directly to `this.defaults[key]` on cache miss (no recursive walk!).
   - Track **inverse mapping** `this._inheritSources` (a `Set` of source IDs) so `inheritFromUnregister()` is **`O(degree)` instead of `O(N)`**.
2. **Cycle Detection & Deterministic Resolution:**
   - When `inheritFrom` changes (or a deferred source widget is created), run a topological BFS/DFS using a `visiting` `Set` (gray/black coloring).
   - If a cycle is detected: log a single structured warning naming the cycle path (`A -> B -> A`), break the back-edge deterministically, and never recurse past `visiting`.
   - Same guard for `parent` chains (already partially handled in `receiveDelta()` via `setLimbo(true)` at `serverstate.js:356-358`).
3. **Pure-JS Transform & Geometry Cache:**
   - Precompute `localMatrix` (`DOMMatrix`) from `(x, y, width, height, rotation, scale, transformOrigin)` on change to any of those 6 properties (plus `ignoreZoom`).
   - Precompute `worldMatrix = parent ? parent._worldMatrix.multiply(localMatrix) : localMatrix`.
   - Eagerly derive and store `_absoluteX`, `_absoluteY`, `_absoluteRotation`, `_absoluteScale`, `_centerAbsoluteX`, `_centerAbsoluteY`, `_localOriginAbsoluteX`, `_localOriginAbsoluteY`, and `_ancestor`.
   - When a parent's geometry or `parent` changes, run a BFS over `parentToChildren.get(id)` to recompute descendant geometry caches in topological order (parents before children).
   - **Invariant:** `Widget.get('_absoluteX')` becomes a single `O(1)` property read with zero DOM access!
4. **Lifecycle Hooks (Single Source of Truth):**
   - **Create (`addWidget`)**: register in `parentToChildren`, `sourceToInheritors`, `inheritorToSources`; resolve any *existing* widgets that already listed this `id` in `inheritFrom` (fixes out-of-order delta loading!).
   - **Mutate (`applyDelta`)**: mark changed properties dirty, propagate via BFS through `sourceToInheritors` (respecting `inheritFromIsValid` and own-property shadowing) and through `parentToChildren` (if geometry/visibility/type changed). Compute new values once and pass the merged effective delta to `applyDeltaToDOM`.
   - **Rename (`updateWidgetId`)**: migrate edges in `parentToChildren`, `sourceToInheritors`, `inheritorToSources` cleanly.
   - **Delete (`removeWidget`)**: remove all incident edges in `O(degree)`, re-resolve former inheritors so they fall back to their next `inheritFrom` entry or `defaults`.
5. **Fast Path in `StateManaged.set()`:**
   - Short-circuit primitives (`value === null || typeof value !== 'object'`) with strict `===` comparison — eliminating ~90% of `JSON.stringify`/`JSON.parse` calls.
   - Add a `setMany(patch)` method (used by `setPosition(x, y, z)`) to emit a single delta and single derived-cache recomputation.
6. **Migration Strategy:**
   - Add a debug/test-only verification mode (`assertDerivedCacheMatchesLazy()`) behind a flag during rollout, run the full Jest + TestCafe suite (including all `legacyModes` combinations), and only remove the lazy computation paths once parity is 100%.

---

### 5.3 JavaScript Scripting Feasibility RFC (Read-Only — Do NOT Implement)

#### Current Engine Snapshot
VTT's current scripting engine lives primarily in:
- **`client/js/widgets/widget.js:1190-2777`** (`evaluateRoutine`, ~1,590 LOC): interprets an array of JSON operation objects (`AUDIO`, `CALL`, `CANVAS`, `CLICK`, `CLONE`, `COUNT`, `DELAY`, `DELETE`, `FLIP`, `FOREACH`, `GET`, `IF`, `INPUT`, `LABEL`, `MOVE`, `MOVEXY`, `RECALL`, `ROTATE`, `SCORE`, `SELECT`, `SET`, `SHIFT`, `SHUFFLE`, `SORT`, `SWAPHANDS`, `TIMER`, `UPLOAD`, `TURN`, `VAR`) plus string-based `var ... = ...` statements.
- **`client/js/compute.js`** (774 LOC): implements `compute_ops` used by `var`, `SET`, `IF`, and `GET`.
- **`client/js/expression.js`** (385 LOC): infix math/comparison parser for `dragLimit` and snap grid conditions.
- **Execution model & coupling:**
  - `variables` (JSON values) and `collections` (arrays of live `Widget` instances) are scoped per routine call; `CALL` deep-clones `variables` and shallow-copies `collections` (`widget.js:1496-1499`).
  - Routines are `async` because `DELAY` (`await sleep(...)`), `INPUT` (`await runInput(...)` waiting on local or remote players), `UPLOAD`, and `SET`/`MOVE` mutate shared room state inside `batchStart()` / `batchEnd()`.
  - `updateWidgetId()` (`serverstate.js:228-286`) statically rewrites widget ID references inside JSON `*Routine` arrays.
  - **Crucial constraint:** Any client opening an untrusted `.vtt` file or public-library game executes its routines automatically (e.g., `gameStartRoutine`, `changeRoutine`, `clickRoutine`). **Untrusted code must NEVER run in the main browsing context with access to `window`, `document`, `localStorage`, `WebSocket`, or `fetch`.**

#### Sandboxing Options Comparison

| Dimension | Option A: Web Worker + RPC | Option B: Sandboxed `<iframe>` (`sandbox="allow-scripts"`) | Option C: QuickJS-in-WASM (Main Thread or Worker) |
| --- | --- | --- | --- |
| **Security Isolation** | **Medium-Weak** for untrusted code if same-origin without strict CSP/headers (still exposes `fetch`, `WebSocket`, `importScripts`, `indexedDB`!). Requires null-origin `blob:` + CSP *and* still vulnerable to Spectre/DoS without termination. | **Strong** browser-enforced opaque origin (`sandbox="allow-scripts"` without `allow-same-origin`); no cookies, `localStorage`, DOM, or parent access. Still needs CSP `connect-src 'none'` to block data exfiltration. | **Strongest** capability-based sandbox: **zero** browser APIs, no network, no DOM, no timers, no `eval` escape. Host injects *only* explicit VTT globals; supports deterministic instruction-count/fuel limits and hard memory caps (`runtime.setMemoryLimit`). |
| **Latency & Sync vs. Async** | **Async `postMessage` only.** Every `w.get('x')` would require a round-trip (`~0.1–1ms` each), making tight loops (`for` over 100 cards) painfully slow unless the *entire room state snapshot* is synced into the Worker or batched via `SharedArrayBuffer` (which requires COOP/COEP headers!). | **Async `postMessage` only** (same RPC latency problem as Worker; `SharedArrayBuffer` unusable on opaque-origin iframes without extra headers). | **Synchronous in-process calls** when running on the main thread (microsecond host calls, zero serialization overhead for `get`/`set`!) — or **zero-network-policy Worker** if long-running scripts need `worker.terminate()` responsiveness. |
| **Determinism & Replay** | Hard: `Math.random()`, `Date.now()`, host locale can drift between clients unless monkey-patched (which can be bypassed). | Hard: same as Worker. | **Excellent:** Host binds `Math.random` directly to VTT's seeded `rand()` (`domhelpers.js:111`), ensuring deterministic tests and trace replay (`tracing.js`). |
| **Interrupting Infinite Loops** | `worker.terminate()` (clean kill, instant restart). | Remove `<iframe>` (clean kill, slightly slower). | Built-in **interrupt handler / fuel limit** stops `while(true){}` safely inside the same thread with a clear error message — no Worker restart required! |
| **Bundle Size & No-Build Constraint** | **0 KB** extra. | **0 KB** extra. | **~300–550 KB gzipped** `.wasm` + JS glue (must be served as a static asset loaded lazily only when a game contains JS scripts, keeping `room.html` unaffected!). |
| **Compatibility Floor** | Baseline Widely Available. | Baseline Widely Available. | WebAssembly is Baseline Widely Available (Chrome 57+, FF 52+, Safari 11+). |

**RFC Recommendation:** **Option C (QuickJS-in-WASM)** (loaded lazily only when a game uses JS scripting), **optionally hosted in a Web Worker only for CPU-heavy background tasks** — because it is the **only** option that gives:
1. True zero-capability security without network exfiltration (`connect-src` isn't even a fallback risk when QuickJS literally has no network socket or `fetch`!).
2. Hard memory limits and instruction/fuel interruption against malicious infinite loops.
3. Synchronous `widget.get()` / `collection.filter()` semantics matching VTT's data model without COOP/COEP `SharedArrayBuffer` deployment constraints.
4. Exact determinism via VTT's seeded `rand()`.

*(Note: A hybrid fallback design — Option B sandboxed iframe with `connect-src 'none'` — is viable only if zero WASM asset weight is a hard requirement, but forces an `async` API for every widget read/write and degrades DX/performance significantly.)*

#### Multiplayer Delta Sync & Clean API Design
Scripts must **never** hold direct references to live `Widget` instances or `DOMElement`s. Instead, expose a narrow, capability-scoped `vtt` host API backed by `batchStart()` / `batchEnd()` and the existing WebSocket delta protocol (zero protocol changes!):

```js
// Illustrative host API (runs inside sandboxed runtime; zero DOM / network access)
// All mutations queue into the active VTT delta batch and flush on await/yield/exit.
const hand = vtt.holder('myHand').children();          // WidgetProxy[] (ID-backed snapshots)
const aces = hand.filter(c => c.get('rank') === 'A');
vtt.batch(() => {
  for (const card of aces) {
    card.set({ face: 0, owner: vtt.player.name });   // maps to sendPropertyUpdate()
  }
});
vtt.flush();
const choice = await vtt.input({ /* same overlay schema as INPUT op */ });
await vtt.delay(300);                                // flushes delta, suspends VM, resumes
```

- **Sync-safe multiplayer semantics:**
  - Read operations (`widget.get(prop)`, `vtt.widgets(filter)`) read from the local derived cache (Section 5.2) — fast and consistent.
  - Write operations (`widget.set(prop, val)` / `widget.set(patch)`) validate against `readOnlyProperties()`, validate `parent`/`deck` existence, emit standard `sendPropertyUpdate()`, and trigger normal `onPropertyChange` / change routines (with a recursion depth cap).
  - Async suspension points (`await vtt.delay(ms)`, `await vtt.input(...)`, `await vtt.upload(...)`) automatically call `flushDelta()` before yielding and resume cleanly — matching `evaluateRoutine`'s exact contract today.
  - Widget rename (`updateWidgetId`): unlike JSON routines, arbitrary JS cannot be reliably regex-rewritten. Encourage stable semantic widget IDs and emit editor warnings when renaming a widget referenced by a string literal in a script (plus optional AST-free cross-reference lint).
  - Undo/Redo & Tracing: every script invocation sets `delta.c = "${playerName} ran ${widgetID}.${routineName}"` and integrates with existing `undoProtocol` and `tracing.js` unchanged.

#### Backwards Compatibility Strategy: Coexistence vs. Transpilation
| Approach | Pros | Cons | Verdict |
| --- | --- | --- | --- |
| **Coexistence (Recommended)** | Zero risk to thousands of existing `.vtt` / `.pcio` games; `legacyModes` (`convertNumericVarParametersToNumbers`, `useOneAsDefaultForVarParameters`) keep working untouched; `evaluateRoutine` keeps executing JSON arrays, while a new script field/form (e.g. `clickRoutine: { lang: 'js', code: '...' }` or `"// @js"` string opt-in, *after* protocol review) dispatches to the QuickJS runner. Both can invoke each other via `CALL`. | Two engines to maintain during transition; routine editor UI needs dual mode (visual JSON builder vs. code editor). | **Recommended** |
| **Transpilation (JSON → JS)** | Single runtime engine long-term; potential speedup for complex JSON routines. | Edge-case parity with `legacyModes`, `var` regex coercion, `CALL` scoping, and `updateWidgetId` rewriting is notoriously hard to preserve 100%; breaks round-trip editing in the visual Routine Editor unless source maps/metadata are kept. | **Defer** — optional one-way "Convert to JS" editor button *after* the JS runtime matures. |

**Next Step for RFC (Not in Phase 2–4):** If the maintainer wishes to pursue JS scripting, commission a standalone spike comparing QuickJS-emscripten / quickjs-ng WASM binary size, startup latency, and `asyncify`/Promise bridging on a representative complex game routine.

---

## Phased Execution Plan (Pending Approval)

### Phase 2: Low-Risk Quick Wins & Cleanup
- Resolve `npm run browsercompat` dependency setup check.
- Apply Low-Risk items **A1–A15** (and **A16** if approved separately).
- Run `npm test` + room & editor smoke check (zero console errors).

### Phase 3: Rendering & Interaction Performance
- Implement one subsystem at a time with before/after measurements:
  1. Zoom & Pan (`A17`, `A18` pan/wheel)
  2. Canvas `ImageData` redraw (`A24`)
  3. Toolbar compaction & `dragButton.js` (`A21`)
  4. `Label` / `Holder` / `Card` / `CSSStyleSheet` / `pile.css` (`A22`, `A23`, `A25`, `A26`, `A27`)
  5. Bulk reparent FLIP batching (`A19`)
  6. Compute-on-`set` derived cache & cycle detection (`A28`) — unlocks pure-JS drag hit-testing (`A20`)!
  7. Hot-path `structuredClone()` migration (`A29`)
- Run `npm test` + room & editor verification after each subsystem.

### Phase 4: Structural & CSS Modernization
- Only after explicit approval on raising `browserslist`:
  - Retire `containerQueryFallback.js` & `overflow: clip` fallback (`A30`).
  - Clean up `@-moz-document` and verify Safari sticky scoreboard (`A31`).
  - Incremental Pointer Events migration (`A32`, starting with `line.js` and validating iPadOS/Safari).
  - Evaluate `<dialog>` migration for pure modal overlays (`A33`) and optional guarded Popover API (`A34`).

---

*Awaiting review and approval of `CLIENT_MODERNIZATION_PLAN.md` (and confirmation of which Phase 2 items to execute and whether `browserslist` may be raised to Baseline Widely Available).*
