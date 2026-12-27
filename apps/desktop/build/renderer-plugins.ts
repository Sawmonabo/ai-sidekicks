// The page parser and Web Workers use the same browser package builds on both hosts.
import { readFile } from "node:fs/promises";
import path from "node:path";
import type { Plugin } from "vite";

/**
 * The worker Sätteri's browser build names for work it runs off its caller's thread. The markdown
 * worker and the page's parser run every parse on their own thread and never start one, so it is
 * built as one line that throws (`parserThreadWorkerPlugin`) rather than the 202 kB the parser's
 * thread runtime takes, in the page's bundle as in the workers'.
 */
export const PARSER_THREAD_WORKER_ENTRY: string = "@bruits/satteri-wasm32-wasi/wasi-worker-browser.mjs";

/**
 * Packages whose `browser` build reaches for the document as it loads and which publish a `worker`
 * build without it. A worker's bundle is resolved by the page's conditions, which pick the
 * `browser` build, and a worker has no document: `decode-named-character-reference`, which the
 * markdown worker's markdown writer imports, makes an element as it loads.
 */
const PACKAGES_WITH_WORKER_BUILDS: readonly string[] = ["decode-named-character-reference"];

/**
 * Resolves each package `PACKAGES_WITH_WORKER_BUILDS` names to its `worker` export, for a worker's
 * bundle. Throws for a package that publishes none.
 */
export function workerPackageBuildsPlugin(): Plugin {
  return {
    name: "worker-package-builds",
    enforce: "pre",
    async resolveId(source, importer, options) {
      if (!PACKAGES_WITH_WORKER_BUILDS.includes(source)) {
        return null;
      }
      const browserBuild = await this.resolve(source, importer, { ...options, skipSelf: true });
      if (browserBuild === null) {
        return null;
      }
      // The package's builds sit beside its `package.json`, which its exports do not name.
      const packageDirectory = path.dirname(browserBuild.id);
      const manifest = JSON.parse(
        await readFile(path.join(packageDirectory, "package.json"), "utf8"),
      ) as { readonly exports?: { readonly worker?: string } };
      const workerBuild = manifest.exports?.worker;
      if (workerBuild === undefined) {
        throw new Error(`${source} publishes no worker build beside ${browserBuild.id}`);
      }
      return path.join(packageDirectory, workerBuild);
    },
  };
}

/**
 * Builds Sätteri's thread worker as a module that throws as it loads, so a parse that ever started
 * a thread fails the parse and reaches its parser's error path instead of waiting on a worker that
 * never answers.
 */
export function parserThreadWorkerPlugin(): Plugin {
  return {
    name: "markdown-parser-thread-worker",
    enforce: "pre",
    load(id) {
      return id.endsWith(`/node_modules/${PARSER_THREAD_WORKER_ENTRY}`)
        ? 'throw new Error("The markdown parser started a thread, which the app never asks for");'
        : null;
    },
  };
}
