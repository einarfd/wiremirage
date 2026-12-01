use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config, Engine, Result, Store};

use crate::bindings::Handler;
use crate::host_state::{HandlerLimits, HostState};
use crate::store::{Bucket, Storage};

/// Per-call fuel budget (~1 instruction per unit). Calibrated for
/// componentize-js handlers, where SpiderMonkey embed startup alone
/// burns tens of millions of units before the handler runs. 10 B
/// fuel ≈ 1-2 s of pure CPU on aarch64 — generous for legitimate
/// mocks, strict enough that a `while(true)` traps with `out of
/// fuel` in bounded wall-clock time. Combined with the epoch
/// deadline below, whichever limit fires first wins.
pub const HANDLER_FUEL: u64 = 10_000_000_000;

/// Maximum linear-memory bytes per handler instance. componentize-js
/// components carry a full SpiderMonkey + steady-state ~16-32 MiB;
/// 64 MiB caps the abusable headroom without strangling legitimate
/// JSON-heavy handlers. wasm32 is 32-bit linear memory so the
/// architectural ceiling is 4 GiB regardless — this picks a
/// meaningful floor.
pub const HANDLER_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Wall-clock deadline expressed in epoch ticks. With
/// `EPOCH_TICK_INTERVAL_MS = 10`, 100 ticks ≈ 1s. The deadline is
/// a backstop for handlers that consume fuel slowly (heavy I/O via
/// host imports doesn't burn fuel) or use SIMD operations that have
/// a low fuel cost relative to their wall time.
pub const HANDLER_EPOCH_TICKS: u64 = 100;

/// Period between `Engine::increment_epoch()` calls from the
/// background ticker. 10 ms is the standard cadence for
/// epoch-interruption-based deadlines.
pub const EPOCH_TICK_INTERVAL_MS: u64 = 10;

/// Per-call resource budget for shared-engine (interpreted-language)
/// routes per ADR-0020's resource-limits section. The engine
/// instantiates and parses source inside the request budget, so the
/// numbers are an order of magnitude wider than the
/// per-route-component path's:
///
/// * `ENGINE_FUEL = u64::MAX` — fuel is effectively disabled. The
///   epoch deadline is the runaway-loop backstop. We can't turn
///   `consume_fuel` off per call (it's an engine-config flag), so
///   we set the per-call budget to the maximum and accept the
///   per-instruction accounting overhead.
/// * `ENGINE_EPOCH_TICKS = 3000` — ~30 s wall clock at the 10 ms
///   tick cadence. Long enough that "engine boots, parses 500 LoC,
///   runs the handler, returns" never trips it on a non-pathological
///   route; short enough that a `while(true)` dies in 30 s.
/// * `ENGINE_MAX_MEMORY_BYTES = 256 MiB` — comfortably fits a
///   SpiderMonkey instance plus a generous handler heap plus state.
pub const ENGINE_FUEL: u64 = u64::MAX;
pub const ENGINE_EPOCH_TICKS: u64 = 3000;
pub const ENGINE_MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;
/// Max wall-clock a *streaming* engine handler may run (ADR-0022). A
/// buffered handler is capped at `ENGINE_EPOCH_TICKS` (~30 s); once a
/// handler streams, the epoch deadline is re-extended until this
/// budget, then it traps. 5 min comfortably covers SSE / LLM streams
/// and MCP long-polls without letting a stuck stream pin a thread
/// forever.
pub const ENGINE_STREAM_MAX: Duration = Duration::from_secs(300);

/// Wraps a wasmtime `Engine`, a `Linker` configured with all WireMirage
/// host imports, and the `Storage` backend that mints per-request buckets.
/// One `Runtime` is shared across requests; per-request state lives in
/// `HostState` instances created via `instantiate`.
pub struct Runtime {
    engine: Engine,
    linker: Linker<HostState>,
    storage: Storage,
    /// Per-call fuel budget applied in `instantiate_with_buckets`.
    /// Configurable via the test-only `with_handler_fuel` constructor;
    /// production code uses [`HANDLER_FUEL`].
    fuel: u64,
    /// Per-call epoch-tick deadline. Same story as `fuel` — defaults
    /// to [`HANDLER_EPOCH_TICKS`], overridable in tests.
    epoch_ticks: u64,
    /// Per-instance linear-memory cap. Defaults to
    /// [`HANDLER_MAX_MEMORY_BYTES`].
    max_memory_bytes: usize,
    /// Optional shared JS engine component + linker for the
    /// interpreted-language path (ADR-0020). `None` when no engine
    /// is wired in (tests that don't need it; pre-slice-57
    /// configurations). Loaded once via `with_js_engine`; the
    /// `Arc<Component>` is cheap to clone across requests.
    js_engine: Option<JsEngine>,
    /// Engine-path epoch deadline (ADR-0020). For a buffered handler
    /// this is the hard wall-clock cap; for a streaming handler
    /// (ADR-0022) it's the *extension granularity* — the
    /// epoch-deadline callback re-extends by this much while the
    /// handler is streaming, up to `engine_stream_max`.
    engine_epoch_ticks: u64,
    /// Max wall-clock a streaming engine handler may run (ADR-0022).
    /// Once a handler has called `response-stream.start`, the epoch
    /// deadline stops being the ~30s buffered cap and is re-extended
    /// until this budget is reached, then the handler traps.
    engine_stream_max: Duration,
    /// Count of `Component`s built by this runtime, for the invariant
    /// that the engine component is built **once** and then reused for
    /// every request (ADR-0020). Compiling is the dominant cost on the
    /// engine path, so a change that rebuilds per request would be a
    /// severe regression that still passes every behavioural test.
    ///
    /// **Every `Component` construction in this file must increment
    /// this** — `components_built` is only meaningful as a total, and a
    /// new construction site that skips it makes the guard silently
    /// blind.
    components_built: Arc<AtomicU64>,
}

struct JsEngine {
    component: Arc<Component>,
    linker: Linker<HostState>,
}

/// Process-global memo of the precompiled engine artifact:
/// `(engine-bytes hash, serialized cwasm)`. See [`Runtime::engine_component`].
type EngineCwasmCache = Mutex<Option<(u64, Arc<Vec<u8>>)>>;

impl Runtime {
    pub fn new(storage: Storage) -> Result<Self> {
        Self::with_limits(
            storage,
            HANDLER_FUEL,
            HANDLER_EPOCH_TICKS,
            HANDLER_MAX_MEMORY_BYTES,
        )
    }

    /// Test-only constructor that lets the caller override the
    /// per-call limits. Production code uses [`Runtime::new`].
    /// Public because the host's integration-test crate is a
    /// separate target.
    pub fn with_limits(
        storage: Storage,
        fuel: u64,
        epoch_ticks: u64,
        max_memory_bytes: usize,
    ) -> Result<Self> {
        let mut config = Config::new();
        // Both flags must be on at engine-construction time —
        // toggling them on a live engine isn't supported. The matching
        // `Store::set_fuel` / `Store::set_epoch_deadline` calls in
        // `instantiate_with_buckets` make them effective per call.
        config.consume_fuel(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let mut linker: Linker<HostState> = Linker::new(&engine);
        Handler::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
        Ok(Self {
            engine,
            linker,
            storage,
            fuel,
            epoch_ticks,
            max_memory_bytes,
            js_engine: None,
            engine_epoch_ticks: ENGINE_EPOCH_TICKS,
            engine_stream_max: ENGINE_STREAM_MAX,
            components_built: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Test-only override for the engine-path streaming budget so
    /// streaming-deadline behaviour can be exercised without 30 s+
    /// tests. `epoch_ticks` is the buffered/extension granularity;
    /// `stream_max` is the total a streaming handler may run.
    pub fn with_engine_stream_limits(mut self, epoch_ticks: u64, stream_max: Duration) -> Self {
        self.engine_epoch_ticks = epoch_ticks;
        self.engine_stream_max = stream_max;
        self
    }

    /// Load the shared JS engine component from `path` and prepare
    /// a dedicated linker for it (with the `engine-host` import
    /// wired in addition to the usual store/log/http). Idempotent:
    /// a second call replaces the previous engine.
    ///
    /// Failure cases: file missing → returns Err; file isn't a
    /// component → returns Err; linker setup fails (rare, type
    /// mismatch with the wit) → returns Err. Each is a startup-
    /// time bug from the operator's POV.
    pub fn with_js_engine(mut self, path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        let component = self.engine_component(&bytes)?;
        self.attach_engine(component);
        Ok(self)
    }

    /// Same as `with_js_engine` but takes the component bytes
    /// directly. The host binary `include_bytes!`-embeds the
    /// vendored `js-engine.wasm` and feeds it through here so the
    /// runtime has no on-disk filesystem dependency.
    pub fn with_js_engine_bytes(mut self, bytes: &[u8]) -> Result<Self> {
        let component = self.engine_component(bytes)?;
        self.attach_engine(component);
        Ok(self)
    }

    /// Build the engine `Component` while Cranelift-compiling the ~12 MB
    /// StarlingMonkey wasm **at most once per machine**, not once per
    /// `Runtime`. The compile is the dominant cost on the engine path
    /// (~30 s in debug); every fresh `Runtime` (each test makes one)
    /// would otherwise recompile from scratch — that's what made the
    /// engine-backed test suite slow.
    ///
    /// Memoized at two levels, both keyed by a hash of the engine bytes
    /// (so a changed engine recompiles rather than loading stale code).
    /// In-process (`ENGINE_CWASM`): the first `Runtime` precompiles to a
    /// serialized artifact and the rest reuse those bytes. Cross-process:
    /// the first process to need the engine writes a `.cwasm` to the temp
    /// dir, and every other process — the next test binary, a restarted
    /// host — reads + `deserialize`s it, skipping the compile entirely.
    /// The read is a plain file load (lock-free), avoiding the per-entry
    /// lock contention that made wasmtime's built-in on-disk cache
    /// *slower* under parallel tests.
    ///
    /// Every `Runtime` builds its `Engine` from the same `Config`
    /// (`with_limits`), so an artifact precompiled by one loads in any
    /// other. A stale on-disk artifact (e.g. after a wasmtime upgrade)
    /// fails `deserialize` and is transparently recompiled + rewritten,
    /// so the cache is self-healing and needs no manual invalidation.
    fn engine_component(&self, bytes: &[u8]) -> Result<Component> {
        static ENGINE_CWASM: OnceLock<EngineCwasmCache> = OnceLock::new();
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            bytes.hash(&mut h);
            h.finish()
        };
        let slot = ENGINE_CWASM.get_or_init(|| Mutex::new(None));
        let mut guard = slot.lock().expect("poisoned");
        if let Some((h, cwasm)) = guard.as_ref()
            && *h == hash
        {
            // In-process hit: deserialize the memoized bytes for this
            // `Runtime`'s engine. (Each `Runtime` has its own `Engine`,
            // so the Component can't be shared — only the bytes.)
            let cwasm = cwasm.clone();
            drop(guard);
            // SAFETY: produced by `precompile_component` on an `Engine`
            // with the identical `Config` + wasmtime version.
            self.components_built.fetch_add(1, Ordering::Relaxed);
            return unsafe { Component::deserialize(&self.engine, cwasm.as_slice()) };
        }
        let (component, cwasm) = self.load_or_precompile_engine(bytes, hash)?;
        *guard = Some((hash, cwasm));
        Ok(component)
    }

    /// Cross-process layer behind [`Self::engine_component`]: load the
    /// precompiled artifact from the temp-dir cache, or compile it and
    /// write it there for the next process. Returns the `Component` for
    /// *this* `Runtime` plus the serialized bytes to memoize for sibling
    /// `Runtime`s in the same process.
    fn load_or_precompile_engine(
        &self,
        bytes: &[u8],
        hash: u64,
    ) -> Result<(Component, Arc<Vec<u8>>)> {
        let cache_path =
            std::env::temp_dir().join(format!("wiremirage-engine-v1-{hash:016x}.cwasm"));

        // Cache hit: read + deserialize. A read miss, a stale artifact
        // that fails to deserialize (wasmtime upgrade, config drift), or
        // a file whose open-fd metadata says someone else could have
        // written it (finding #8) simply falls through to a recompile
        // below.
        let cached = read_trusted_cache_file(&cache_path);
        if let Some(cached) = cached {
            // SAFETY: see `engine_component`. An incompatible artifact
            // returns Err here rather than misbehaving, and we recompile.
            self.components_built.fetch_add(1, Ordering::Relaxed);
            if let Ok(component) = unsafe { Component::deserialize(&self.engine, &cached) } {
                return Ok((component, Arc::new(cached)));
            }
        }

        let compiled = self.engine.precompile_component(bytes)?;
        // SAFETY: just produced by this engine's `precompile_component`.
        self.components_built.fetch_add(1, Ordering::Relaxed);
        let component = unsafe { Component::deserialize(&self.engine, &compiled)? };
        // Publish for other processes. Write to a unique temp path then
        // rename so a concurrent reader never sees a half-written file;
        // best-effort — a failed cache write just means the next process
        // recompiles.
        let tmp = cache_path.with_extension(format!("tmp.{}", std::process::id()));
        if write_cache_file(&tmp, &compiled).is_ok() {
            let _ = std::fs::rename(&tmp, &cache_path);
        }
        Ok((component, Arc::new(compiled)))
    }

    fn attach_engine(&mut self, component: Component) {
        use crate::bindings::engine_bindings as eb;
        let mut linker: Linker<HostState> = Linker::new(&self.engine);
        // ADR-0043 slice 1: `clock.sleep` is an async host import
        // (tokio::time::sleep), so a sleeping handler suspends instead of
        // pinning a blocking thread. Every other engine-world import keeps
        // the generated sync wiring (they are short; wasmtime runs sync
        // host fns inline when the call is driven by call_async).
        eb::wiremirage::handler::store::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)
            .expect("engine store linker");
        eb::wiremirage::handler::log::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)
            .expect("engine log linker");
        eb::wiremirage::handler::engine_host::add_to_linker::<_, HasSelf<HostState>>(
            &mut linker,
            |s| s,
        )
        .expect("engine-host linker");
        eb::wiremirage::handler::callback::add_to_linker::<_, HasSelf<HostState>>(
            &mut linker,
            |s| s,
        )
        .expect("callback linker");
        let mut clock = linker
            .instance("wiremirage:handler/clock@0.1.0")
            .expect("clock instance");
        clock
            .func_wrap("wall-time-ms", |_s, ()| {
                Ok((crate::host_state::wall_now_ms(),))
            })
            .expect("wall-time-ms");
        clock
            .func_wrap("monotonic-ms", |_s, ()| {
                Ok((crate::host_state::monotonic_now_ms(),))
            })
            .expect("monotonic-ms");
        clock
            .func_wrap_async("sleep", |_s, (ms,): (u64,)| {
                Box::new(async move {
                    // Same MAX_SLEEP_MS clamp as the sync path: the epoch
                    // interrupter cannot trap a suspended wasm, so the
                    // clamp is what bounds a single sleep.
                    let dur =
                        std::time::Duration::from_millis(ms.min(crate::host_state::MAX_SLEEP_MS));
                    if !dur.is_zero() {
                        tokio::time::sleep(dur).await;
                    }
                    Ok(())
                })
            })
            .expect("sleep");
        // response-stream is wired manually too: `write-chunk` must be
        // an async host import (ADR-0043 slice 1) — the engine runs under
        // `call_async` on a runtime worker thread, where the sync
        // `blocking_send` would panic. `start`/`finish` are sync: the
        // oneshot send is non-blocking and finish just drops the sender.
        let mut rs = linker
            .instance("wiremirage:handler/response-stream@0.1.0")
            .expect("response-stream instance");
        rs.func_wrap(
            "start",
            |mut ctx, (status, headers): (u16, Vec<(String, String)>)| {
                ctx.data_mut().stream_start(status, headers);
                Ok(())
            },
        )
        .expect("start");
        rs.func_wrap_async("write-chunk", |mut ctx, (bytes,): (Vec<u8>,)| {
            Box::new(async move {
                let ok = ctx.data_mut().stream_write_chunk(bytes).await;
                Ok((ok,))
            })
        })
        .expect("write-chunk");
        rs.func_wrap("finish", |mut ctx, ()| {
            ctx.data_mut().stream_finish();
            Ok(())
        })
        .expect("finish");
        self.js_engine = Some(JsEngine {
            component: Arc::new(component),
            linker,
        });
    }

    /// How many `Component`s this runtime has built. The engine
    /// component is built once at startup and shared across requests
    /// (ADR-0020); `tests/js_engine_reuse.rs` asserts this does not
    /// grow while requests are served, which is the reuse invariant
    /// stated as a fact rather than inferred from a stopwatch.
    pub fn components_built(&self) -> u64 {
        self.components_built.load(Ordering::Relaxed)
    }

    /// The shared engine `Component`, when one is wired in.
    ///
    /// Public so a test can drive the engine world with its own linker
    /// and host-import implementations while still obtaining the
    /// component through the cached path. Building one with
    /// `Component::from_file` instead Cranelift-compiles the ~12 MB
    /// engine from scratch — ~40 s locally and over 240 s on a CI
    /// runner, per test process. The `Engine` from [`Self::engine`]
    /// pairs with it: a precompiled artifact only deserializes on an
    /// `Engine` whose `Config` matches the one that produced it, which
    /// is why a test that builds its own `Config` cannot share the
    /// cache.
    pub fn js_engine_component(&self) -> Option<Arc<Component>> {
        self.js_engine.as_ref().map(|e| Arc::clone(&e.component))
    }

    /// True when `with_js_engine` has been called successfully and
    /// shared-engine dispatch is available.
    pub fn has_js_engine(&self) -> bool {
        self.js_engine.is_some()
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    pub fn handler_fuel(&self) -> u64 {
        self.fuel
    }

    /// Spawn a background tokio task that advances the engine's
    /// epoch on a fixed cadence. Required when
    /// `epoch_interruption(true)` is set on the engine config —
    /// without it, `Store::set_epoch_deadline` is configured but
    /// the deadline never fires. Returns the spawn handle; production
    /// code drops it (the task lives for the engine's lifetime).
    /// Tests can hold it if they want to verify shutdown behavior.
    pub fn spawn_epoch_ticker(&self) -> tokio::task::JoinHandle<()> {
        let engine = self.engine.clone();
        let interval = Duration::from_millis(EPOCH_TICK_INTERVAL_MS);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                engine.increment_epoch();
            }
        })
    }

    /// Compile a component from a file (typically a `.component.wasm`
    /// produced by `wasm-tools component new`).
    pub fn load_component(&self, path: &Path) -> Result<Component> {
        self.components_built.fetch_add(1, Ordering::Relaxed);
        Component::from_file(&self.engine, path)
    }

    /// Instantiate the component with fresh buckets for the given
    /// `(group, route)` scope. Returns the `Handler`, the wasmtime `Store`
    /// (which owns the state and resource handles), and the bucket
    /// resources to pass to `call_handle`.
    pub fn instantiate(
        &self,
        component: &Component,
        group_ulid: &str,
        route_ulid: &str,
    ) -> Result<(Handler, Store<HostState>, BucketHandles)> {
        let route_bucket = self
            .storage
            .route_bucket(group_ulid, route_ulid)
            .map_err(|e| wasmtime::Error::msg(format!("open route bucket: {e}")))?;
        let group_bucket = self
            .storage
            .group_bucket(group_ulid)
            .map_err(|e| wasmtime::Error::msg(format!("open group bucket: {e}")))?;
        self.instantiate_with_buckets(component, route_bucket, group_bucket)
    }

    /// Lower-level entry point used by tests that want to construct buckets
    /// explicitly (e.g., to seed state before instantiation).
    pub fn instantiate_with_buckets(
        &self,
        component: &Component,
        route_bucket: Bucket,
        group_bucket: Bucket,
    ) -> Result<(Handler, Store<HostState>, BucketHandles)> {
        let mut store = Store::new(
            &self.engine,
            HostState::new(HandlerLimits::new(self.max_memory_bytes)),
        );
        // Fuel + epoch deadline + memory limiter must all be set
        // before the handler runs. Skipping any of them silently
        // drops back to "no limit" behavior — that's why these live
        // here rather than at the call site.
        store.set_fuel(self.fuel)?;
        store.set_epoch_deadline(self.epoch_ticks);
        store.limiter(|state| &mut state.limits);

        let route = store.data_mut().push_bucket(route_bucket)?;
        let group = store.data_mut().push_bucket(group_bucket)?;
        let handler = Handler::instantiate(&mut store, component, &self.linker)?;
        Ok((handler, store, BucketHandles { route, group }))
    }

    /// Instantiate the shared JS engine for `(group, route)` with
    /// `source` as the per-request handler bytes. Async (ADR-0043 slice 1):
    /// `instantiate_async` + `call_async`, so a handler that awaits an async
    /// host import (e.g. `host.sleep`) suspends instead of pinning a
    /// blocking thread. Returns the typed `handle` export, the wasmtime
    /// store, and the bucket resources. Errors out if `with_js_engine`
    /// hasn't been called yet.
    pub async fn instantiate_engine(
        &self,
        group_ulid: &str,
        route_ulid: &str,
        source: String,
        callouts_allowed: bool,
    ) -> Result<(EngineHandle, Store<HostState>, BucketHandles)> {
        let route_bucket = self
            .storage
            .route_bucket(group_ulid, route_ulid)
            .map_err(|e| wasmtime::Error::msg(format!("open route bucket: {e}")))?;
        let group_bucket = self
            .storage
            .group_bucket(group_ulid)
            .map_err(|e| wasmtime::Error::msg(format!("open group bucket: {e}")))?;
        self.instantiate_engine_with_buckets(source, route_bucket, group_bucket, callouts_allowed)
            .await
    }

    pub async fn instantiate_engine_with_buckets(
        &self,
        source: String,
        route_bucket: Bucket,
        group_bucket: Bucket,
        callouts_allowed: bool,
    ) -> Result<(EngineHandle, Store<HostState>, BucketHandles)> {
        let Some(engine) = &self.js_engine else {
            return Err(wasmtime::Error::msg(
                "shared JS engine not configured (call Runtime::with_js_engine on startup)",
            ));
        };
        let mut state = HostState::new(HandlerLimits::new(ENGINE_MAX_MEMORY_BYTES));
        state.set_current_source(source);
        // ADR-0034: only when the dispatch path says this group may call out.
        state.set_callouts_allowed(callouts_allowed);
        let mut store = Store::new(&self.engine, state);
        // Wider per-call budget for the interpreted path. Fuel is
        // effectively disabled (set to max); epoch is the
        // runaway-loop backstop.
        store.set_fuel(ENGINE_FUEL)?;
        store.set_epoch_deadline(self.engine_epoch_ticks);
        // ADR-0022 streaming budget: when the deadline fires, a handler
        // that has switched to streaming mode gets its deadline
        // re-extended (up to `engine_stream_max`) so a long SSE stream
        // isn't killed at the ~30 s buffered cap; a non-streaming
        // handler that ran this long is a runaway and traps.
        let epoch_ticks = self.engine_epoch_ticks;
        let stream_max = self.engine_stream_max;
        store.epoch_deadline_callback(move |ctx| {
            use wasmtime::UpdateDeadline;
            let st = ctx.data();
            match st.streaming_elapsed() {
                Some(elapsed) if elapsed < stream_max => Ok(UpdateDeadline::Continue(epoch_ticks)),
                // Not streaming, or the stream budget is spent → trap.
                _ => Ok(UpdateDeadline::Interrupt),
            }
        });
        store.limiter(|state| &mut state.limits);

        let route = store.data_mut().push_bucket(route_bucket)?;
        let group = store.data_mut().push_bucket(group_bucket)?;
        let instance = engine
            .linker
            .instantiate_async(&mut store, &engine.component)
            .await?;
        let func = instance
            .get_func(&mut store, "handle")
            .ok_or_else(|| wasmtime::Error::msg("engine component exports no `handle`"))?;
        let handle = func.typed::<EngineHandleParams, (EngineResponse,)>(&store)?;
        Ok((handle, store, BucketHandles { route, group }))
    }
}

/// The engine world's `handle` export signature, for `typed()` +
/// `call_async` (ADR-0043 slice 1).
pub type EngineHandleParams = (
    crate::bindings::engine_bindings::wiremirage::handler::http::Request,
    wasmtime::component::Resource<Bucket>,
    wasmtime::component::Resource<Bucket>,
);
pub type EngineResponse = crate::bindings::engine_bindings::wiremirage::handler::http::Response;
pub type EngineHandle = wasmtime::component::TypedFunc<EngineHandleParams, (EngineResponse,)>;

/// Resource handles returned alongside an instantiated `Handler` so the
/// caller can pass them as the `route-store` / `group-store` arguments to
/// `call_handle`.
pub struct BucketHandles {
    pub route: wasmtime::component::Resource<Bucket>,
    pub group: wasmtime::component::Resource<Bucket>,
}

/// Write a cwasm cache artifact with owner-only permissions (0600) on
/// unix. The cache lives in the world-writable temp dir, so a looser
/// mode would let other local users read — and on a non-sticky temp
/// dir, replace — the artifact we later `Component::deserialize`
/// (security-audit finding #8).
#[cfg(unix)]
fn write_cache_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

#[cfg(not(unix))]
fn write_cache_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// A cached artifact is trusted only when it has no group/other
/// permission bits AND is owned by this process's effective user
/// (finding #8, plus the root edge case: a root process can read anyone's
/// 0600 file, so mode bits alone don't prove we wrote it). In a sticky
/// temp dir only the owner can replace the file, so an owner-only file
/// owned by us is one we wrote. Anything else (e.g. a world-readable
/// file an attacker pre-created) is ignored and recompiled.
#[cfg(unix)]
fn cache_file_trusted(md: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    cache_trust_bits(md.permissions().mode(), md.uid(), current_euid())
}

/// Split out for testing: mode/uid/euid in, verdict out.
#[cfg(unix)]
fn cache_trust_bits(mode: u32, uid: u32, euid: u32) -> bool {
    mode & 0o077 == 0 && uid == euid
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

#[cfg(not(unix))]
fn cache_file_trusted(_md: &std::fs::Metadata) -> bool {
    true
}

/// Open the cache artifact once and check the *open file's* metadata
/// before reading (finding #8 follow-up): stat-then-read is a TOCTOU —
/// on a non-sticky temp dir the file could be swapped between the two
/// syscalls. Returns `None` for a missing, untrusted, or unreadable
/// artifact; the caller falls through to a recompile.
#[cfg(unix)]
fn read_trusted_cache_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::OpenOptions::new().read(true).open(path).ok()?;
    let md = file.metadata().ok()?;
    if !cache_file_trusted(&md) {
        return None;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    Some(buf)
}

#[cfg(not(unix))]
fn read_trusted_cache_file(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn cache_file_trusted_rejects_group_or_other_bits() {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = std::env::temp_dir();
        let path = dir.join(format!("wm-cwasm-test-{}-{{}}", std::process::id()));
        for (mode, expected) in [
            (0o600, true),
            (0o400, true),
            (0o644, false),
            (0o604, false),
            (0o666, false),
        ] {
            let p = path.with_extension(format!("{mode:o}"));
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(mode)
                .open(&p)
                .unwrap();
            let md = std::fs::metadata(&p).unwrap();
            assert_eq!(cache_file_trusted(&md), expected, "mode {mode:o}");
            let _ = std::fs::remove_file(&p);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_cache_file_creates_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let path =
            std::env::temp_dir().join(format!("wm-cwasm-write-test-{}.cwasm", std::process::id()));
        write_cache_file(&path, b"fake").unwrap();
        let md = std::fs::metadata(&path).unwrap();
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
        assert!(cache_file_trusted(&md));
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn cache_trust_bits_rejects_foreign_owner_even_at_0600() {
        // Root edge case: mode bits alone don't prove we wrote the file,
        // because a root process can read anyone's 0600 file.
        let euid = current_euid();
        assert!(cache_trust_bits(0o600, euid, euid));
        assert!(!cache_trust_bits(0o600, euid.wrapping_add(1), euid));
        assert!(!cache_trust_bits(0o644, euid, euid));
    }

    #[cfg(unix)]
    #[test]
    fn read_trusted_cache_file_reads_own_0600_and_rejects_group_bits() {
        use std::os::unix::fs::PermissionsExt;
        let path =
            std::env::temp_dir().join(format!("wm-cwasm-read-test-{}.cwasm", std::process::id()));
        write_cache_file(&path, b"artifact").unwrap();
        assert_eq!(
            read_trusted_cache_file(&path).as_deref(),
            Some(b"artifact".as_slice())
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_trusted_cache_file(&path), None);

        let _ = std::fs::remove_file(&path);
        assert_eq!(read_trusted_cache_file(&path), None);
    }
}
