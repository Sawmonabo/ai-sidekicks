// Lays out the package's WebAssembly half of `dist/` from a Cargo build of
// `crates/sidekicks-contracts`' workflow checks, whose JSON messages arrive on standard input:
// `wasm-bindgen` links the module and writes its JavaScript glue, and `dist/` takes the module as
// `workflow-check.wasm`, the glue as `workflow-check.js` and `workflow-check.d.ts`, and the
// notices of the crates compiled into it.
// The glue's format belongs to the `wasm-bindgen` crate the workspace locks, so the tool must be
// that crate's release; a lock bump without its matching tool stops here.

import { execFileSync } from "node:child_process";
import path from "node:path";
import { locateWasmBindgen, writeWasmDist } from "../../../tools/wasm-dist.ts";

/** The name `wasm-bindgen` gives what it writes, and the module's and glue's names in `dist/`. */
const OUTPUT_NAME = "workflow-check";

writeWasmDist({
  packageDirectory: import.meta.dirname,
  crateLibraryName: "sidekicks_contracts",
  moduleFile: `${OUTPUT_NAME}.wasm`,
  link(cargoModulePath, linkDirectory) {
    const bindgen = locateWasmBindgen();
    if (!bindgen.installed) {
      throw new Error(
        `Install the locked CLI with \`mbx binstall wasm-bindgen-cli --version ${bindgen.version}\``,
      );
    }

    // The page hands the glue a module the markdown worker compiled, so the glue never fetches one;
    // the reset function lets the page start a new instance after a trap without awaiting anything.
    execFileSync(
      bindgen.program,
      [
        cargoModulePath,
        "--out-dir",
        linkDirectory,
        "--out-name",
        OUTPUT_NAME,
        "--target",
        "web",
        "--omit-default-module-path",
        "--experimental-reset-state-function",
        "--remove-name-section",
        "--remove-producers-section",
      ],
      { stdio: "inherit" },
    );
    return {
      modulePath: path.join(linkDirectory, `${OUTPUT_NAME}_bg.wasm`),
      glueFiles: [
        path.join(linkDirectory, `${OUTPUT_NAME}.js`),
        path.join(linkDirectory, `${OUTPUT_NAME}.d.ts`),
      ],
    };
  },
});
