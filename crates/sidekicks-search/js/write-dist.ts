// Lays out the package's `dist/` from a Cargo build of `crates/sidekicks-search`'s matcher, whose
// JSON messages arrive on standard input: the module as `matcher.wasm`, and the notices of the
// crates compiled into it.

import { writeWasmDist } from "../../../tools/wasm-dist.ts";

writeWasmDist({
  packageDirectory: import.meta.dirname,
  crateLibraryName: "sidekicks_search",
  moduleFile: "matcher.wasm",
});
