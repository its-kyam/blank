# Blank roadmap

The project is being advanced in small, independently validated steps. Continue from
the first unchecked item at the start of each session. A checked item means its
implementation, required validation, and commit are complete; milestones are pushed
only after all their steps are green.

## Session startup

- [x] Read `README.md`, `Cargo.toml`, `RELEASE.md`, `src/lib.rs`, `src/server.rs`,
  `src/constants.rs`, and `src/tests.rs`.
- [x] Work on the `dev` branch (it already existed and was checked out).

## Milestone 1: Housekeeping

- [x] Fix the malformed package author entry in `Cargo.toml`.
- [x] Correct the README's coroutine claim to describe the blocking listener and
  bounded OS-thread worker pool.
- [x] Convert the repository into a Cargo workspace with `blank-web`,
  `blank-macros`, `blank-orm`, `blank-redis`, and `blank-tls`; create empty,
  dependency-free crates and feature declarations in `blank-web`.

## Milestone 2: Routing and handler DX

- [x] Add method-aware `get`, `post`, `put`, `patch`, `delete`, `head`, and `options`
  route builders; preserve `route_func` as the any-method fallback. Return 405 with a
  sorted `Allow` header on method mismatch and support HEAD via GET with no body.
- [x] Add a segment trie for static paths, `:param` segments, and `*catch-all`
  segments, with static > param > catch-all precedence, percent-decoding, request
  parameter accessors, and clear panic behavior for conflicting registrations.
- [x] Store capturing, thread-safe handlers while keeping the `BlankView` function
  pointer API source-compatible.
- [x] Add typed application state through `Blank::state(T)` and `rq.state::<T>()`.
- [x] Add global and route-group before/after middleware; run hooks for 404 and 405.

## Milestone 3: Coroutine runtime

- [x] Add the reactor trait, Linux edge-triggered epoll backend, and timer wheel.
- [x] Add a configurable multi-thread executor with local queues, work stealing,
  spawning, and waking.
- [x] Add task join handles, timer-backed sleep and timeout futures, one-shot and
  unbounded MPSC channels, an async mutex, and a semaphore.
- [x] Add nonblocking runtime TCP/UDP sockets using the reactor.
- [x] Add a bounded `spawn_blocking` pool.
- [x] Support asynchronous and synchronous handlers; run synchronous handlers on the
  executor and document blocking-work guidance.
- [x] Add `Blank::serve_rt()` without changing `serve()`.
- [x] Add a kqueue reactor backend for macOS and BSD targets behind the reactor trait.
- [x] Add a Windows IOCP reactor backend behind the reactor trait.
- [x] Test concurrency, timeouts, cancellation, wake correctness, and shutdown with
  in-flight requests; run Miri on feasible non-syscall code.
- [x] Update README to describe the implemented runtime accurately.

## Milestone 4: HTTP performance and correctness

- [x] Add HTTP/1.1 keep-alive, idle timeout, per-connection request cap, and pipelining.
- [x] Parse requests using borrowed data over a reusable per-connection buffer while
  preserving public getter signatures.
- [x] Decode chunked request bodies with framing and size validation.
- [x] Add chunked streaming responses through `BlankRes::stream`.
- [x] Add Server-Sent Events.
- [x] Add static file serving with MIME types, ETag, conditional requests, dates,
  ranges, and traversal protection.
- [ ] Add gzip/deflate response compression behind a feature.
- [ ] Add graceful shutdown, body/header limits, and slowloris protection.
- [ ] Add a `ServerConfig` builder for server settings.

## Milestone 5: Sockets

- [ ] Implement runtime WebSockets with RFC 6455 handshake, framing, masking,
  fragmentation, ping/pong, close codes, and message limits.
- [ ] Add broadcast rooms/channels for WebSockets.
- [ ] Add raw TCP and UDP server helpers on the runtime.
- [ ] Add protocol conformance and focused socket tests.

## Milestone 6: Fast JSON

- [ ] Implement a std-only JSON parser and serializer, borrowed unescaped strings,
  number handling, escapes, Unicode, and surrogate pairs.
- [ ] Add ergonomic `Json` values and a `json!` macro.
- [ ] Add `ToJson`/`FromJson` and derive support in `blank-macros`.
- [ ] Add optional serde request/response helpers.
- [ ] Test JSONTestSuite cases, malformed inputs, fuzz-style cases, and benchmarks.

## Milestone 7: Compile-time ORM (SQLite first)

- [ ] Add dialect and driver abstractions in `blank-orm`, SQLite support, and
  unsupported Postgres/MySQL stubs.
- [ ] Add `Model` derive metadata, SQL constants, DDL, and row mapping.
- [ ] Add model-aware query macros with compile-time validation and diagnostics.
- [ ] Add compile-time relation joins.
- [ ] Add model and SQL-file migrations with tracking and rollback support.
- [ ] Add a SQLite driver, blocking-pool integration, connection pool, statement
  cache, WAL defaults, and rollback-on-drop transactions.
- [ ] Integrate database pools with application state and requests.
- [ ] Add SQL snapshots, CRUD, transaction, rollback, and migration tests.

## Milestone 8: Database settings and config

- [ ] Add a std-only config parser, environment overrides, and code builder with
  precedence code > environment > file > defaults.
- [ ] Add database, Redis, and server settings.
- [ ] Add dev, test, and prod profiles.
- [ ] Validate configuration at startup with clear errors.

## Milestone 9: Redis

- [ ] Add RESP2/RESP3 parsing and serialization plus async client, pooling,
  pipelining, transactions, pub/sub, typed commands, and raw commands.
- [ ] Support optional TLS through `blank-tls`.
- [ ] Add Redis sessions, rate limiter, and response-cache integrations.
- [ ] Add parser fuzz-style tests and opt-in real-server tests.
- [ ] Document Redis integration test setup.

## Milestone 10: TLS

- [ ] Add rustls HTTPS support, PEM loading, SNI, ALPN, TLS policy configuration,
  and certificate hot reload.
- [ ] Support TLS for WebSockets and Redis.
- [ ] Add HTTP-to-HTTPS redirects and HSTS middleware.
- [ ] Add TLS tests using test certificates.

## Milestone 11: Additional features

- [ ] Add typed extractors.
- [ ] Add validation derives.
- [ ] Add cookie signing/encryption and memory, SQLite, and Redis sessions.
- [ ] Add CORS, CSRF, request ID, structured logging, security headers, and rate
  limiting middleware.
- [ ] Add streamed multipart uploads.
- [ ] Add compile-time HTML templates with auto-escaping.
- [ ] Generate and serve OpenAPI from routes and extractors.
- [ ] Add Prometheus metrics and health checks.
- [ ] Add background jobs and cron scheduling.
- [ ] Add an in-process test client.
- [ ] Add development hot reload.
- [ ] Add an HTTP client on the runtime.
- [ ] Add the `cargo-blank` project/model/migration CLI.

## Milestone 12: Performance proof

- [ ] Add benchmarks for routing, HTTP parsing, JSON, RESP, and SQL generation.
- [ ] Add a load-test harness and compare threaded/runtime Blank against axum and
  actix-web; record results and machine details in `BENCHMARKS.md`.
- [ ] Profile hotspots and commit measured optimizations separately.
- [ ] Document release-profile tuning, panic-abort, and PGO.

## Milestone 13: Docs and release

- [ ] Rewrite README with verified features, quickstart, feature table, and examples.
- [ ] Add hello, REST/SQLite, WebSocket, Redis, TLS, and full-app examples.
- [ ] Add an mdBook for runtime, routing, ORM, config, Redis, TLS, and deployment.
- [ ] Add v0.3.0 or v1.0.0-alpha release notes and align workspace versions.
- [ ] Do not open a PR or publish crates; stop with release readiness reported.

## Decisions

- External dependencies are prohibited by the task's explicit workflow rule. Workspace
  members and feature flags will therefore remain dependency-free; external-crate
  integrations and features that require them must not be added unless that constraint
  is explicitly changed.
- Preserve the current blocking server and existing public API while implementing new
  capabilities alongside them.
- Clippy's strict all-target lint flags the existing eight-argument HTTP test helper;
  keep its existing test call shape and scope the lint allowance to that helper.
- The workspace and core feature flags are dependency-free scaffolding. Re-exporting
  optional crates from `blank-web` requires Cargo dependencies, so that part is
  deferred while the explicit no-dependencies constraint remains in force.
- Method-specific handlers take precedence over `route_func` fallbacks. `Allow` includes
  implicit HEAD when GET exists and is sorted lexicographically; route counts count
  registered handlers, not unique paths.
- Catch-all patterns must be terminal and match a remaining slash-separated component.
  Percent-decoding is applied to captured values only; `+` remains literal in paths,
  and malformed escapes on a matched parameter route produce 400.
- Registered handlers are stored as `Arc<dyn Fn + Send + Sync>` so cloned router
  snapshots share captures. `BlankView` remains the function-pointer alias accepted by
  route builders; registration APIs are generic over thread-safe `'static` closures.
- HTTP request-line fields, headers, and body are represented by ranges into a shared
  per-connection buffer. Header maps are materialized lazily for map-based access;
  simple header lookups scan the ranges directly. The server recovers the buffer after
  dispatch when no handler retained a request clone, and copies only pipelined bytes
  when a clone keeps the backing allocation alive.
- Chunked requests are decoded into owned payload bytes after incremental framing,
  trailer validation, and size checks. `Content-Length` cannot accompany
  `Transfer-Encoding`; only `chunked` is supported, while other transfer codings retain
  the existing 501 response. The reader stops at the terminal chunk so pipelined bytes
  remain available for the next request.
- `BlankRes::stream` accepts an owned synchronous iterator and emits each non-empty
  item as one chunk after sending headers, avoiding whole-response buffering. Empty
  items are skipped; `HEAD` sends stream headers without consuming the iterator. Shared
  iterator state preserves `BlankRes` cloning, so clones advance the same stream.
- `BlankRes::sse` is a data-only SSE convenience over the chunked stream API. Each
  iterator item is one event, embedded CR/LF boundaries become multiple `data:` lines,
  and responses set `text/event-stream; charset=utf-8` plus `Cache-Control: no-cache`.
- Static directory mounts use canonicalized root containment and reject parent or
  absolute path components. Files support an index.html fallback, extension MIME
  guessing, FNV ETags, HTTP dates, If-None-Match/If-Modified-Since, and one inclusive
  bytes range. Outside-root symlinks and unsatisfiable ranges return 404/416.
- Application state is held as `Arc<dyn Any + Send + Sync>` and cloned into each
  request context; `BlankReq::state<T>()` returns `None` when absent or requested with
  a different concrete type.
- Middleware before hooks run global-to-group and short-circuit when returning `true`;
  after hooks run group-to-global. Route-group scopes use segment-boundary prefix
  matching, and hooks apply to matching 404/405 requests as well as registered routes.
- The runtime reactor is currently internal: Linux uses edge-triggered epoll,
  macOS/BSD use kqueue, and Windows has an IOCP completion-port backend; all share a
  1 ms/256-slot timer wheel. The non-Linux socket driver and `serve_rt` integration
  remain incomplete.
- The executor uses per-worker LIFO queues, FIFO stealing from other workers,
  thread-safe task wakers backed by `Arc`, and a configurable worker count. It remains
  internal until the runtime APIs and server mode are connected.
- Runtime one-shot and unbounded MPSC channels, mutex, and semaphore use `std::sync`
  state with explicit waker registration; this avoids dependencies while keeping
  synchronous critical sections short. Sleep and timeout share the executor's timer
  wheel; dropping a pending sleep removes its timer registration.
- Linux socket readiness is driven by a dedicated epoll thread, interrupted through a
  reference-counted eventfd wake handle so queued registrations are processed without
  polling delays or dangling descriptors. TCP connect uses a nonblocking Linux socket;
  listener and UDP sockets use the standard library in nonblocking mode.
- `spawn_blocking` uses a fixed worker pool and a bounded 256-job queue. Submission
  returns `QueueFull` instead of blocking an executor worker; panics are surfaced from
  the join handle while the worker remains available for later jobs.
- Async route handlers take owned `BlankReq` and `BlankRes` values and return a
  `Send + 'static` future. This accepts async function items without borrowing request
  state across executor boundaries; `route_method_async` normalizes methods and shares
  the router's existing precedence and HEAD behavior. Async routes return 501 through
  the legacy blocking server and execute on `serve_rt`.
- `serve_rt` blocks the caller in an accept future, dispatches bounded per-connection
  tasks to the executor, and retains the legacy `serve` behavior unchanged. It is
  currently Linux-only; other targets return a named unsupported-runtime code until
  platform-specific socket drivers are integrated.
- The kqueue backend uses `EV_CLEAR` filters for edge-triggered readiness, aggregates
  read/write events, and shares the timer-wheel implementation with epoll. It is
  compile-checked for macOS; the socket driver and `serve_rt` remain Linux-only until
  platform-specific wake integration is complete.
- The IOCP backend associates handles with a completion port, reports completions via
  the shared reactor trait, and supports explicit wakeups and timer events. IOCP
  requires overlapped operations; a Windows socket driver and `serve_rt` integration
  remain outstanding, so Windows `serve_rt` is not yet available.
- Runtime lifecycle coverage includes 1,024 concurrent TCP connections, external task
  wakeups, cancellation of pending work and in-flight async requests on executor
  shutdown, and timer behavior. Miri passes for the timer-wheel and synchronization
  primitive tests; syscall and network paths are not run under Miri.
- The README distinguishes the blocking server and its background-thread wrapper from
  the Linux-only runtime-backed `serve_rt`; it does not imply runtime socket support on
  macOS/BSD or Windows before those drivers are integrated.
- Both the blocking server and Linux runtime server default to HTTP/1.1 persistence,
  a 15-second idle timeout, and a 100-request connection cap. HTTP/1.0 persistence
  requires `Connection: keep-alive`; any `close` token wins. Both readers retain
  pipelined bytes and responses are emitted in request order.
