# Client Performance Benchmark Results (`607533ca` vs. `HEAD`)

> Automated before-vs-after Chrome DevTools Protocol (`Performance.enable` + `Performance.getMetrics`) benchmark comparing pre-Phase 2 baseline commit `607533ca` against the current working tree (Phases 2, 3A, 3B, and 4 applied).  
> Script: [tools/bench/client-bench.mjs](tools/bench/client-bench.mjs)

## Methodology & Isolation

- **Iterations:** 1 warmup (discarded) + 5 measured iterations per scenario. Reported values are **medians** (plus **P95** for Wall Time).
- **Baseline:** Pre-Phase 2 commit `607533ca` checked out into a detached `git worktree` (`/tmp/vtt-bench-baseline`).
- **HEAD:** Current working tree with Phases 2, 3A, 3B, and 4 applied.
- **Server:** Both runs executed against the same release binary (`./server/target/release/virtualtabletop-server`) on ephemeral ports with isolated temp `save` directories.
- **Bundle injection:** Each side's exact `room.html` bundle (including `containerQueryFallback.js` on baseline and omitting it on `HEAD`) was assembled in-memory and fulfilled via CDP `Fetch.fulfillRequest` (`requestStage: 'Response'`) with a read-only `window.__bench` handle exposing `{ widgets, receiveDelta, batchStart, batchEnd, resetZoomAndPan, setScale }` so Scenario 4 could call `w.get(...)` directly without modifying any `client/` or `server/` files.
- **Chrome 158 note:** Launched `/usr/bin/google-chrome` with `--disable-features=LocalNetworkAccessChecks` because `Fetch.fulfillRequest` omits `remoteIPAddress`, which otherwise triggered `net::ERR_BLOCKED_BY_LOCAL_NETWORK_ACCESS_CHECKS` on `ws://localhost`.
- **Page errors:** Baseline **0** | HEAD **0**.
- **Cleanup:** Temporary `git worktree`, temp directories, Chrome instances, and benchmark server processes were removed after execution.

---

## 1. Bulk Reparent (80 cards) — `A19`

| Metric | Baseline (`607533ca`) | HEAD | Δ % |
| --- | ---: | ---: | ---: |
| Wall Time median (ms) | 30.62 | 15.03 | **-50.9%** |
| Wall Time P95 (ms) | 35.05 | 15.82 | **-54.9%** |
| ΔLayoutCount | 239 | 2 | **-99.2%** |
| ΔLayoutDuration (ms) | 10.97 | 0.96 | **-91.3%** |
| ΔRecalcStyleCount | 240 | 2 | **-99.2%** |
| ΔRecalcStyleDuration (ms) | 6.06 | 1.57 | **-74.1%** |
| ΔScriptDuration (ms) | 0.00 | 0.01 | +200.0% |
| ΔTaskDuration (ms) | 31.38 | 9.28 | **-70.4%** |

## 2. Drag Across 40 Drop Targets — `A20`, `A11`, `A18`

| Metric | Baseline (`607533ca`) | HEAD | Δ % |
| --- | ---: | ---: | ---: |
| Wall Time median (ms) | 33.47 | 31.86 | -4.8% |
| Wall Time P95 (ms) | 35.60 | 31.97 | -10.2% |
| ΔLayoutCount | 64 | 2 | **-96.9%** |
| ΔLayoutDuration (ms) | 1.15 | 0.14 | **-88.2%** |
| ΔRecalcStyleCount | 70 | 8 | **-88.6%** |
| ΔRecalcStyleDuration (ms) | 0.97 | 0.43 | **-55.5%** |
| ΔScriptDuration (ms) | 1.04 | 0.95 | -8.5% |
| ΔTaskDuration (ms) | 13.86 | 5.22 | **-62.3%** |

## 3. Zoom & Pan Sweep (100 widgets) — `A17`, `A18`

| Metric | Baseline (`607533ca`) | HEAD | Δ % |
| --- | ---: | ---: | ---: |
| Wall Time median (ms) | 62.61 | 31.38 | **-49.9%** |
| Wall Time P95 (ms) | 68.80 | 31.81 | **-53.8%** |
| ΔLayoutCount | 32 | 1 | **-96.9%** |
| ΔLayoutDuration (ms) | 1.09 | 0.07 | **-93.4%** |
| ΔRecalcStyleCount | 377 | 25 | **-93.4%** |
| ΔRecalcStyleDuration (ms) | 37.75 | 3.56 | **-90.6%** |
| ΔScriptDuration (ms) | 9.16 | 1.95 | **-78.7%** |
| ΔTaskDuration (ms) | 50.95 | 7.69 | **-84.9%** |

## 4. Inherit & Geom Read Storm (1,000 reads) — `A28`

| Metric | Baseline (`607533ca`) | HEAD | Δ % |
| --- | ---: | ---: | ---: |
| Wall Time median (ms) | 45.97 | 6.05 | **-86.8%** |
| Wall Time P95 (ms) | 48.28 | 6.55 | **-86.4%** |
| ΔLayoutCount | 1 | 0 | **-100.0%** |
| ΔLayoutDuration (ms) | 0.45 | 0.00 | **-100.0%** |
| ΔRecalcStyleCount | 1 | 0 | **-100.0%** |
| ΔRecalcStyleDuration (ms) | 0.40 | 0.00 | **-100.0%** |
| ΔScriptDuration (ms) | 0.00 | 0.00 | 0.0% |
| ΔTaskDuration (ms) | 45.54 | 4.70 | **-89.7%** |

## 5. Canvas Full Redraw (250×250) — `A24`

| Metric | Baseline (`607533ca`) | HEAD | Δ % |
| --- | ---: | ---: | ---: |
| Wall Time median (ms) | 31.94 | 31.87 | -0.2% |
| Wall Time P95 (ms) | 33.30 | 32.15 | -3.5% |
| ΔLayoutCount | 0 | 0 | 0.0% |
| ΔLayoutDuration (ms) | 0.00 | 0.00 | 0.0% |
| ΔRecalcStyleCount | 1 | 1 | 0.0% |
| ΔRecalcStyleDuration (ms) | 0.05 | 0.09 | +69.8% |
| ΔScriptDuration (ms) | 0.05 | 0.09 | +80.4% |
| ΔTaskDuration (ms) | 21.62 | 3.80 | **-82.4%** |

## 6. Viewport Resize & Toolbar (6 steps) — `A21`, `A30`

| Metric | Baseline (`607533ca`) | HEAD | Δ % |
| --- | ---: | ---: | ---: |
| Wall Time median (ms) | 198.70 | 198.53 | -0.1% |
| Wall Time P95 (ms) | 199.12 | 198.78 | -0.2% |
| ΔLayoutCount | 25 | 23 | -8.0% |
| ΔLayoutDuration (ms) | 2.99 | 2.72 | -9.1% |
| ΔRecalcStyleCount | 65 | 63 | -3.1% |
| ΔRecalcStyleDuration (ms) | 7.80 | 7.09 | -9.1% |
| ΔScriptDuration (ms) | 5.22 | 4.15 | **-20.6%** |
| ΔTaskDuration (ms) | 27.71 | 26.34 | -5.0% |

---

## Summary & Notes

### Biggest Wins
- **Bulk Reparent (`A19`):** Layouts collapsed **239 → 2 (-99.2%)**, style recalcs **240 → 2 (-99.2%)**, task time **-70.4%**, wall time **-50.9%** (remaining ~15 ms is mostly the single 16 ms `requestAnimationFrame` wait).
- **Inheritance & Geometry Read Storm (`A28`):** Wall time dropped **45.97 ms → 6.05 ms (-86.8%)** and task time **-89.7%** with **0 layouts and 0 style recalcs** (`-100%`).
- **Zoom & Pan Sweep (`A17`, `A18`):** Style recalcs dropped **377 → 25 (-93.4%)**, style recalc duration **37.75 ms → 3.56 ms (-90.6%)**, layouts **32 → 1 (-96.9%)**, task time **50.95 ms → 7.69 ms (-84.9%)**, wall time **-49.9%**.
- **Drag Across 40 Drop Targets (`A20`, `A11`, `A18`):** Layouts dropped **64 → 2 (-96.9%)**, layout duration **-88.2%**, style recalcs **70 → 8 (-88.6%)**, task time **-62.3%**.
- **Canvas Full Redraw (`A24`):** Task time fell **21.62 ms → 3.80 ms (-82.4%)**; wall time sits at the ~32 ms floor of the 2× `requestAnimationFrame` wait.
- **Viewport Resize & Toolbar (`A21`, `A30`):** Consistent incremental gains (`ΔScriptDuration` **-20.6%**, `ΔLayoutDuration` **-9.1%**, `ΔRecalcStyleDuration` **-9.1%**); wall time is bounded by 12× 16.6 ms `rAF` waits (~199 ms).

### Regressions / Noise
- No meaningful regressions observed. The only positive percentage deltas are sub-millisecond counter noise (`0.00 → 0.01 ms` in Scenario 1 `ΔScriptDuration`, and `0.05 → 0.09 ms` in Scenario 5 `ΔScriptDuration`/`ΔRecalcStyleDuration` where total task time fell **-82.4%**).

### Reproducing
```bash
git worktree add --detach /tmp/vtt-bench-baseline 607533ca
ln -s "$PWD/node_modules" /tmp/vtt-bench-baseline/node_modules
node tools/bench/client-bench.mjs
```
*(The script removes `/tmp/vtt-bench-baseline` automatically on exit or error.)*
