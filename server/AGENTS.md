# AGENTS.md — `virtualtabletop.io` Rust Server (`server/`)

## Scope & Architecture
- The server lives in `server/` as a Rust crate (`virtualtabletop-server`).
- The browser client lives in `client/`, static assets in `assets/`, public library games in `library/`, and validation tooling in `validator/`.
- Keep diffs minimal: change only the lines required for the current task. Never reformat unrelated code, whitespace, or line endings.

## Wire-Protocol & Disk Parity
- Preserve exact compatibility with existing `config.json` (including dynamic library folders), saved room files, `.vtt` ZIP archives, and asset storage layouts.
- When matching a legacy Node.js quirk (e.g., loose JSON typing, legacy fallback paths), keep it documented with a `// PARITY:` comment rather than silently changing behavior.
- Never silently stub, drop, or simplify features. Flag any gap explicitly.

## Concurrency Architecture (Actor-per-Room)
- Each active room runs as an isolated `tokio` task (actor) owning its mutable room state exclusively—no shared `Arc<Mutex<Room>>` or nested `RwLock` trees.
- Clients communicate with a room actor via bounded `tokio::sync::mpsc` command channels; the actor broadcasts state deltas via `tokio::sync::broadcast` or per-client `mpsc` channels.
- A lightweight room registry (e.g., `DashMap<RoomId, mpsc::Sender<RoomCommand>>`) handles lookup, creation, and idle-room teardown.
- Never hold locks across `.await` points. Keep disk I/O (saving rooms, reading `.vtt` archives) off the hot broadcast path or offloaded via `tokio::task::spawn_blocking` for CPU-bound ZIP work.

## Idiomatic Rust Standards
- **Stack:** `tokio`, `axum`, `tower-http`, `serde` / `serde_json`, `tracing`, `thiserror` / `anyhow`.
- **Error Handling:** No `.unwrap()` or `.expect()` in request or WebSocket handlers. Return typed errors that map cleanly to HTTP status codes and error payloads.
- **Types:** Use strongly typed structs/enums for known protocol messages; use `serde_json::Value` only where VTT room/widget state is genuinely dynamic.
- **Formatting & Linting:** Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` inside `server/` after every change. Do not leave warnings unresolved.

## Verification
- Run `cargo test` inside `server/` for unit and integration tests.
- To compare against an external reference Node.js server container, run `NODE_URL=http://<host>:<port> node server/parity-tests/run.mjs`.
