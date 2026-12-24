# Rust crates and bindings

Use the [root rules](../AGENTS.md) and the relevant crate instructions. Read the sections below that match the change, including for reviews. Paths in the guides start at the repository root unless a crate is named.

- [Wire contracts and generation](sidekicks-contracts/AGENTS.md)
- [Native operations](sidekicks-platforms/AGENTS.md)
- [CLI behavior](sidekicks-cli/AGENTS.md)
- [Control plane](sidekicks-control-plane/AGENTS.md)

## Layout and names

Each Rust crate lives in `crates/<crate-name>/`. Keep TypeScript bindings in the owning crate's `js/` package. Use [file and TypeScript conventions](../docs/operations/development/typescript.md) for bindings. Rust files and module folders use `snake_case`. Use `name.rs` beside `name/`, including for tests. Never use `name/mod.rs`. Follow [topic ownership](../AGENTS.md#folders-by-topic). Count comments and blank lines toward the 900-line cap. Keep Rust source within 100 columns.

## Ownership

- Before adding or moving a responsibility, check the [crate map and dependency order](../docs/operations/development/rust/workspace.md). Extend the domain owner. Keep the daemon responsible for coordination and IPC handlers. Share domain-free primitives in `sidekicks-std` only when they fit its remit.
- Consumers use the existing public interface. When exposing shared behavior, migrate all direct callers, including internal users and alternate paths, even if their current code still builds. Check that the CLI, service and bindings agree on the result and that only one layer retries or commits an effect.
- Only `sidekicks-platforms` selects native APIs and OS-specific `cfg`. Request a capability, operation or value there. Keep shared Unix behavior in `posix`. Use `PathRules` for paths. Keep the native host and a WSL target distinct.
- Drivers describe their capabilities through `sidekicks-provider`. Shared code never selects behavior by provider or model. Register drivers in the daemon's one provider table. Keep contracts in Rust and generate TypeScript centrally during validation.

## Read when applicable

- **Writing Rust.** Follow [file order, types, errors, visibility and safety](../docs/operations/development/rust/code.md). Read its sections on async work, locking, memory, service lifecycle and Node-API when relevant.
- **Native behavior.** Use [platform instructions](sidekicks-platforms/AGENTS.md) for processes, terminals, paths, sockets, credential stores, networking or system services.
- **Toolchain, dependencies or build changes.** Read [workspace rules](../docs/operations/development/rust/workspace.md#toolchain-and-manifests).
- **Validation or cleanup.** Follow [Rust checks](../docs/operations/development/rust/checks.md) within the [authorized phase](../docs/operations/development/review.md#validation). Route every development Cargo invocation through mbx.
