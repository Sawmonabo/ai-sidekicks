# Writing Rust

## File contents and order

Use this order in every first-party Rust source, including build scripts, examples, tests and fuzz targets. Within each group, keep related declarations together.

1. Start with module documentation and inner attributes, then imports, child module declarations and explicit re-exports. Follow the [three import groups](checks.md#format-and-lints).
2. Put file-wide constants and statics before the related types, errors and traits. Keep a value used by a single operation close to its first use.
3. Put constructors and primary operations first in the implementation, followed by related trait implementations and private helpers. Keep a type’s constructor and primary methods together. Identify the primary operation by its responsibility, including when it is private.
4. Put the optional unit-test module last. In a dedicated test file, the behavior under test is the primary operation.

Keep attributes, documentation and explanatory comments attached to their declarations. Preserve macro definition and expansion order where it matters, native field layout, enum and wire ordering, and the order of registration tables. Review declaration order by reading the module.

Count comments and blank lines toward the 900-line file limit. Keep each source line within 100 columns, including comments, attributes and literals. When wrapping a script, SQL statement, wire sample or documentation a generator exports, preserve the bytes and line breaks its consumer reads.

## Code

- **Errors:** a library crate defines its errors with `thiserror`; only `main` and the command line's top level use `anyhow`, with context. No `unwrap`, `panic!`, `todo!`, `unimplemented!` or `process::exit` in product code, except the `shell` mode's Windows middle process's one `process::exit`, which passes on the shell's 32-bit exit code that `ExitCode` cannot hold; `expect("why this holds")` states a proven invariant. `let _ =` never drops a `Result`, and `map_err(|_| …)` never drops a cause. A driver puts the provider's own words for a failure in the failure's chain as `sidekicks-provider`'s `ProviderFailureWords`; a refusal's `providerFailureDetail` and a failed queue item's words are read only from it (`read_provider_failure_words`).

- **Types:** an ID is a newtype. A closed set is an `enum`, the discriminated union the [closed-sets rule](../typescript.md#closed-sets-of-values) asks for; a `match` names every variant. No `#[non_exhaustive]` and no `#[deprecated]` on workspace types.
- **Async and logs:** tokio's multi-thread runtime with two workers (`worker_threads(2)`); blocking work goes through `spawn_blocking`, except a child's spawn, which goes to the [spawner thread](platforms.md#child-lifecycle); `tokio::sync` and `tokio::process` in async code. Logs go through `tracing` with typed fields; no `println!` outside the command line's output writer. An error is logged as `error = &error as &(dyn Error + 'static)`, which the fmt layer prints with its causes (`error.sources=[…]`), never `%error` or `?error`, which print only its top message or its debug form. The daemon's service log is one `tracing-subscriber` fmt layer writing to standard error and to flexi_logger's `FileLogWriter`: `logs/service-<local time begun, to the millisecond>.log`, a new file at each start, each day and at 16 MiB, flexi_logger's own cleanup off. The service's scheduler deletes a file last written longer ago than `Keep diagnostic logs for`, never the one being written. tokio's clock stops while the machine sleeps, so a wall-clock instant is armed on the operating system's wall-clock timer through `sidekicks-platforms`, which fires at that time across sleep and any clock change, and re-armed from its durable row at start; sleep, wake and clock changes reach the scheduler as the operating system's events, and nothing looks at the clock on a timer.

- **Keyed locks:** a lock that code its holder calls can take again is `KeyedLock` (`sidekicks_std::keyed_lock`), never a bare mutex. Taking the lock returns a hold, and code the holder calls takes that hold as an argument instead of locking again, so the type system rules out a nested call waiting on its own holder, and a spawned task carries the hold it was given; no task-local carries it.
- **Visibility:** private by default, `pub(crate)` when the crate shares an item, `pub` only for the crate's API.
- **Doc comments, beyond the [general documentation rule](../conventions.md#comments-and-docstrings):** every `pub` and `pub(crate)` item carries one, with its error contract in the sentence, and every crate root has a `//!` doc.
- **Unsafe:** a crate that binds a C interface allows it at its root with a reason, and every `unsafe` block carries a `// SAFETY:` comment. Where a library's trait or an export form demands `unsafe` in another crate, that one item carries `#[expect(unsafe_code, reason = "…")]`, and an `unsafe impl` or block in it its `// SAFETY:` comment: `sidekicks-provider-codex`'s `ProvidesStaticType` impl that hands `starlark`'s builtins their context, and the matcher's WebAssembly exports in `sidekicks-search`.

## Identifiers and signatures

- **Every stored row id and event id is minted by the one `mint_uuid_v7`:** `clippy.toml`'s `disallowed-methods` lists `uuid::Uuid::new_v4`, `uuid::Uuid::new_v7` and `uuid::Uuid::now_v7`; `mint_uuid_v7` and each ephemeral token no row or event stores (a scratch file name, a subscription id, a terminal handle) carry `#[expect(clippy::disallowed_methods, reason = "…")]` at the call.

- **Signatures:** an Ed25519 signature is checked with `ed25519-dalek`'s `VerifyingKey::verify_strict`, and an imported key is refused when `is_weak()`; never `verify`, which accepts a small-order forgery. `pasetors` keeps its own `ed25519-compact`. A secret is compared with `subtle`'s `ConstantTimeEq`.

## One crate's rules

### `sidekicks-daemon`

- **The daemon's stop and crash:** the stop request comes from `sidekicks-platforms` behind its one interface: on macOS and Linux SIGTERM and Ctrl-C; on Windows Ctrl-C and `WM_ENDSESSION` at the daemon's hidden top-level window, which answers `WM_QUERYENDSESSION` `TRUE` at once and returns from `WM_ENDSESSION` within about 4 s, inside the 5 s Windows gives a program with no visible window. `main` takes it before the start as the stop request every start step watches, and no code outside the platforms crate names a signal API. `main` also installs a `std::panic::set_hook` that writes the panic, its location and its backtrace to the service log and into the crash reports folder, flushes the file writer and calls `std::process::abort()`, so a panic in any task ends the service and the supervisor restarts it. The hook is the one place product code ends the process (`abort` is not `exit`); it keeps the workspace's `panic = "unwind"`, which the client addon needs. In the WSL server (`sidekicks-daemon wsl`) the end of the `h2` channel (`Connection::accept` returning `None` once standard input ends) or a failed write to standard output (`EPIPE`; Rust ignores `SIGPIPE`, so the write returns the error) is the same stop request SIGTERM raises, so a killed `wsl.exe`, which sends no signal, ends the server within a second.

### `sidekicks-client-addon`

- **Node-API:** the client's addon, `sidekicks-client-addon`, builds with `panic = "unwind"` and puts `#[napi(catch_unwind)]` on every sync export, so a panic becomes a JavaScript error; its reader task fails every pending call and ends every stream when it stops.

## Memory

Memory is why the service is in Rust; each of these holds by default:

- The global allocator is mimalloc on macOS and Linux and the system allocator on Windows, supplied by `sidekicks-platforms` as `GlobalAllocator` and `GLOBAL_ALLOCATOR` and declared once, in the daemon's `main.rs`, so the command line and the client's Node addon keep the system allocator, with the call that hands freed memory back (`mi_collect(true)`, a no-op on Windows until the allocator switch), which the daemon makes once its work has been quiet for 10 seconds, from a one-shot timer that new work resets. On Linux the daemon turns transparent huge pages off for itself at start and clears that in each child before exec.
- JSON is read with `from_slice` into typed structs, except a message a server receives, which takes the shape check ([`sidekicks-contracts/AGENTS.md`](../../../../crates/sidekicks-contracts/AGENTS.md#wire-contracts-sidekicks-contracts)); a payload the service only relays and never hashes stays a `&RawValue` (`serde_json`'s `raw_value` feature).
- Each SQLite connection sets its `cache_size`, the connections are counted, and `prepare_cached` is sized to the statement set.
- `reqwest` clients cap `pool_max_idle_per_host`.
- File watching goes through the one file watch every owner shares, `sidekicks-workspace`'s `file_watch`, and its one bounded handler. Where the backend watches a tree (FSEvents, `ReadDirectoryChangesW`) it watches the root; inotify watches one folder at a time, so on Linux only the folders an ignore walk keeps are watched.
- The search index writes with one indexing thread and the smallest budget that keeps up.
- No queue drops a log line silently: a non-blocking writer either blocks or reports each dropped line.
