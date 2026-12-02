# ADR-0043: Async host calls — handlers suspend instead of pinning blocking threads

**Status:** Accepted (2026-11-30, after the two spikes confirmed the mechanism at engine fidelity; slice 1 merged as #121, slice 2 merged as #122 — engine imports/exports are async bindings, store ops hand off to spawn_blocking)

## Context

Every mock request runs its handler inside `tokio::task::spawn_blocking` (`crates/wm-host/src/server.rs`), and `host.sleep` is `block_in_place(|| std::thread::sleep(..))` (`host_state.rs`) — on a blocking-pool thread `block_in_place` frees nothing, so each sleeping handler pins one blocking thread for the whole sleep. The pool size is `max_blocking_threads` (tokio default 512; now configurable via `WM_MAX_BLOCKING_THREADS`, shipped as #120). Measured with a 2 s-sleep stub under closed-loop load: 600 open requests gave 247 req/s with queueing errors at the default cap, 282 req/s with zero errors at 4096; hosted, the wall shows up as a collapse between 450 and 500 open requests.

The goal: a sleeping handler should not limit how many requests can be open at once. The open-request ceiling should be memory (one wasmtime `Store` per call) plus the fuel/epoch budget, not the blocking thread pool.

### Spike results (2026-11-30, wasmtime 48; spike crates kept out of the repo)

Two spikes. (1) A toy component guest (plain `wasm-tools component new`, no async lowering) under `call_async` with an async host import: 2000 concurrent 200 ms sleeps with `max_blocking_threads = 8` finished in ~0.29 s wall — an async host function holds no blocking thread, and guests need no async ABI for plain async host imports.

(2) Engine-fidelity spike against the real componentize-js `js-engine.wasm`, with the engine world wired from wm-host's own generated bindings and `clock.sleep` replaced by an async (`tokio::time::sleep`) host import, dispatched via `instantiate_async` / `call_async`:

- single 200 ms `host.sleep` from JS: 200 OK in 205 ms;
- **1000 concurrent 200 ms sleeps with a blocking pool of 8: all 1000 completed in 480 ms wall** (the sync model would take ~25 s at that pool size) — the win holds at real-engine fidelity;
- an infinite-loop handler **trapped via the epoch deadline in ~4 s** — the runaway backstop still works under async calls.

Also found: in wasmtime 48 `Config::async_support` is deprecated ("no longer has any effect") — async is always available, no engine flag is needed. And `bindgen!` supports `imports: { default: async | trappable }` / `exports: { default: async }`, so the host bindings can be regenerated async rather than hand-written.


## Decision

Decided (implemented as #121 + #122): the engine world's imports are regenerated as async host functions (`imports: { default: async | trappable }`, `exports: { default: async }`) and the engine is dispatched with `instantiate_async` + async `call_handle` on the tokio runtime instead of `spawn_blocking`. No engine config change is needed — wasmtime 48 has async support always on (`Config::async_support` is a deprecated no-op); regenerate the host bindings with bindgen's `async` option (`imports: { default: async | trappable }`) so the world's `call_handle_async` exists.

Migration slices, cheapest first:

1. **Clock/sleep** — `host.sleep` becomes `tokio::time::sleep`. This alone removes the thread-per-sleeping-handler model; it is the whole win for latency-simulation stubs.
2. **Store bucket ops** — blocking Valkey I/O (pooled per #111) either stays on short `spawn_blocking` handoffs inside the async host fn, or moves to a multiplexed async client. Store ops are short, so the handoff is fine; decide during implementation.
3. **Streaming/callbacks** — the response-stream sink (oneshot/mpsc across the boundary) and callback draining get async variants.

Invariants to re-verify in each slice: fuel still bounds CPU, the memory limiter still caps each `Store`, and the handler WIT (`wit/wiremirage.wit`) is unchanged — guests see no API change. Spike item closed by spike (2): the epoch-deadline ticker still interrupts async calls (infinite loop trapped in ~4 s at 600 ticks x 5 ms). The `MAX_SLEEP_MS` clamp in `host_state.rs` stays as a second backstop. `WM_MAX_BLOCKING_THREADS` remains as the knob for the genuinely blocking leftovers (transpile, sync store handoffs, file I/O).

Gate: the load ramp from the 2026-11-30 field writeup (kept in the repo-side notes, not this workspace) — 350/450/600 open, 2 s sleep — 600 open must give >= 270 req/s with zero errors and p95 overhead < 0.5 s, and 350 open must stay ~175 req/s error-free.

## Consequences

- Sleeping handlers hold no thread; the open-request ceiling becomes memory + fuel/epoch instead of 512 (or whatever `WM_MAX_BLOCKING_THREADS` is set to).
- `Store` send/sync bounds change under `async_support`; tracing spans and the streaming sink must be made await-safe.
- Risk: componentize-js engine internals interacting with async host calls beyond the smoke test above (streams/futures in the engine world) — covered by the slice-1 spike against the real `js-engine.wasm` before merging.

## Alternatives Considered

- **`WM_MAX_BLOCKING_THREADS` only** (shipped, #120): raises the ceiling but keeps one-thread-per-sleeping-handler; ~2 MiB virtual stack per thread makes very large pools impractical.
- **More replicas / bigger CPU request**: multiplies aggregate capacity but the per-replica 512 cap remains.
- **Do nothing**: the ~500-open cliff stays for latency-simulation workloads.

## See also

- [0020-shared-wasm-engine-for-interpreted-languages.md](0020-shared-wasm-engine-for-interpreted-languages.md) (engine world), [0021-time-primitives-in-handler-wit.md](0021-time-primitives-in-handler-wit.md) (sleep semantics), [0022-streaming-http-responses.md](0022-streaming-http-responses.md) (streaming sink), #120 (`WM_MAX_BLOCKING_THREADS`).
