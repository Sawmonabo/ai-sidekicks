// The standalone console shares the renderer sources. Only this explicit build emits its
// Web Push worker at the root of the issuer, beside the installable web app.
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { defineConfig, type UserConfig } from "vite";
import { parserThreadWorkerPlugin, workerPackageBuildsPlugin } from "./build/renderer-plugins.ts";
import { iconCompilationPlugin } from "./vitest/icon-compilation.js";
import { overlayScrollbarBundlePlugin } from "./vitest/overlay-scrollbar-bundle.js";
import manifest from "./package.json" with { type: "json" };

const root = resolve(import.meta.dirname, "src/renderer/web");
// A single flat asset namespace keeps source paths and font names out of request paths.
// Worker entries have a distinct name so only their responses allow WebAssembly compilation.
const assets = {
  assetFileNames: "assets/a-[hash][extname]",
  chunkFileNames: "assets/c-[hash].js",
};
const webConfig: UserConfig = defineConfig({
  root,
  publicDir: false,
  define: { __WEB_VERSION__: JSON.stringify(manifest.version), __FIXTURE_BUILD__: "false" },
  plugins: [
    iconCompilationPlugin(),
    overlayScrollbarBundlePlugin(),
    parserThreadWorkerPlugin(),
    {
      name: "web-app-icon",
      async buildStart() {
        this.emitFile({
          type: "asset",
          fileName: "icon.png",
          source: await readFile(resolve(import.meta.dirname, "resources/dock-icon.png")),
        });
      },
    },
  ],
  worker: {
    format: "es",
    rolldownOptions: { output: { ...assets, entryFileNames: "assets/worker-[hash].js" } },
    plugins: () => [workerPackageBuildsPlugin(), parserThreadWorkerPlugin()],
  },
  build: {
    outDir: resolve(import.meta.dirname, "out/web"),
    assetsInlineLimit: 0,
    rolldownOptions: {
      input: {
        index: resolve(root, "index.html"),
        worker: resolve(root, "../src/services/web/worker.ts"),
      },
      output: {
        ...assets,
        entryFileNames: (chunk) => (chunk.name === "worker" ? "worker.js" : "assets/e-[hash].js"),
      },
    },
  },
});
export default webConfig;
