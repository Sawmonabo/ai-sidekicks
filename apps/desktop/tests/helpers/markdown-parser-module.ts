// The renderer unit tier's first setup file: compiles the app's markdown parser from the file the
// app's markdown worker compiles, in the WebAssembly package of Sätteri that its Node build runs,
// and puts it on the global the page's loader reads, for the in-process stand-in of the worker to
// hand the page. No renderer suite reads a file, so the module is compiled here.

import { readFileSync } from "node:fs";
import { createRequire } from "node:module";

(globalThis as { satteriWasmModule?: WebAssembly.Module }).satteriWasmModule =
  new WebAssembly.Module(
    readFileSync(
      createRequire(import.meta.url).resolve(
        "@bruits/satteri-wasm32-wasi/satteri_napi.wasm32-wasi.wasm",
      ),
    ),
  );
