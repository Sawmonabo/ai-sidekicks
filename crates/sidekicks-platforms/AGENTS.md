# Platform operations

Follow the [root](../../AGENTS.md) and [crate](../AGENTS.md) instructions. This crate is the Rust boundary for native work. Expose operations, typed results and capabilities so callers can stay portable.

## Selecting an implementation

- Choose the target-specific implementation once per operation at the owning module or crate export. Use that selection inside the crate too. If `crate::pin_running_process` or `crate::read_process_arguments` already selects the implementation, call it directly. Avoid a second set of conditional imports, forwarding functions or caller-side OS checks.
- Group portable process logic under `process.rs` and `process/` by responsibility. Keep shared Linux and macOS mechanisms such as Unix group signals in `posix/process/`. Put differences in `linux/`, `macos/` or `windows/`. Avoid empty mirrors of the same directory tree.
- Host selection and execution target are distinct. Use the recorded WSL distribution and the owning WSL adapter for guest operations. Preserve identity, permissions, containment, error behavior and resource lifetimes across native implementations.
- Trace each selected operation back through all callers after adding an export or changing an adapter. Compare equivalent paths across platforms. Keep intentional native differences explicit in the review. Cover other topics the same way.

## Spawning a child

For starts, signals, exits, output or cleanup, read [child lifecycle](../../docs/operations/development/rust/platforms.md#child-lifecycle) and [native starts](../../docs/operations/development/rust/platforms.md#spawning-a-child).

## The run folder

For service location, ownership and privacy read [run folders](../../docs/operations/development/rust/platforms.md#the-run-folder). For home folders, resolution and wire spelling read [paths](../../docs/operations/development/rust/platforms.md#paths).

## The socket path

For binding and connecting read [socket path limits](../../docs/operations/development/rust/platforms.md#the-socket-path).

## Ctrl-C

For signal handling follow [CLI exit behavior](../sidekicks-cli/AGENTS.md#exit-codes-and-output). Implement handlers here.

## System services

For native storage and network events read [credentials](../../docs/operations/development/rust/platforms.md#credentials) or [network changes](../../docs/operations/development/rust/platforms.md#network-changes).
