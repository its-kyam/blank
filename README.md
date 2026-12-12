# Blank, the web framework

![CI](https://img.shields.io/github/actions/workflow/status/its-kyam/blank/ci.yml?branch=master&style=plastic&logo=github&label=CI)
![Blazing Fast](https://img.shields.io/badge/Blazing-Fast-orange?style=plastic&logo=rocket)
![Super Simple](https://img.shields.io/badge/Super-Simple-blue?style=plastic&logo=sparkles)
![Crazily Small](https://img.shields.io/badge/Crazily-Small-brightgreen?style=plastic&logo=feather)

Blank is a lightweight, cross-platform web framework written in Rust.

```rust
use blank::Blank;

fn main() {
    let mut server = Blank::new();

    server.route_func("/", |_rq, out| {
        out.text("Hello, world!");
    });

    server.serve().unwrap();
}
```

### Contribute

```bash
git clone https://github.com/its-kyam/blank

cd blank
cargo test
```

### Install

```bash
cargo add blank-web@latest
```

### About

Blank provides both a legacy blocking server and an early runtime-backed server mode.
The blocking server uses a `TcpListener` and a bounded pool of operating-system worker
threads (up to 1,024 active connections). It handles one request per connection and
closes the connection after the response. `serve_async()` runs that same blocking
server on a background OS thread; despite its name, it is not the async runtime.
The blocking server and Linux `serve_rt()` support HTTP/1.1 keep-alive and ordered
pipelined requests, close connections on request, and cap each connection at 100
requests with a 15-second idle timeout. HTTP/1.0 connections close by default and
persist only when requested.

The runtime uses Rust's stackless `async`/`await` futures with Blank's own configurable,
multi-threaded executor, work stealing, timers, and blocking-work pool. On Linux,
`Blank::serve_rt()` uses the epoll-backed TCP runtime and can dispatch async handlers.
The kqueue and Windows IOCP reactor backends are present, but their socket drivers and
`serve_rt()` integration are not yet available; `serve_rt()` returns an unsupported
runtime error on those platforms. Runtime APIs and async handler registration are still
evolving.

Synchronous handlers run on runtime worker threads in `serve_rt()`. Keep them short;
move long blocking or CPU-heavy work to `blank_web::spawn_blocking` from an async
handler. The core framework has no third-party runtime dependency.

DX is **delightful**, and amazing, try it out and see!

### Platform support

- Blocking server: Linux, macOS, and Windows.
- Runtime-backed `serve_rt()`: Linux only.
- macOS/BSD kqueue and Windows IOCP reactor backends: compile-time foundation only;
  runtime socket integration is not yet available.

### License

MIT OR Apache-2.0
