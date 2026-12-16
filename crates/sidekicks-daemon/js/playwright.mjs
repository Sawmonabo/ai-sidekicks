// Expose the pinned package's generated assets in this build only. The core bundle exports
// the tool server directly but leaves its scripts and browser tables internal.
import { readFileSync, mkdirSync, writeFileSync } from "node:fs";
import { createRequire, registerHooks } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";

const ASSETS = `
init_injectedScriptSource();
init_storageScriptSource();
init_nativeDeps();
init_usKeyboardLayout();
init_macEditingCommands();
init_chromiumSwitches();
module.exports.browserAssets = {
  injected:source5, storage:source12, nativeDeps:deps,
  usKeyboardLayout:USKeyboardLayout, macEditingCommands, chromiumSwitches:chromiumSwitches()
};
`;

function loadBrowserTools() {
  const bundle = import.meta.resolve("playwright-core/lib/coreBundle");
  const hook = registerHooks({
    load(url, context, next) {
      const loaded = next(url, context);
      if (url !== bundle) return loaded;
      return { ...loaded, source: readFileSync(fileURLToPath(url), "utf8") + "\n" + ASSETS };
    },
  });
  try {
    return createRequire(import.meta.url)("playwright-core/lib/coreBundle");
  } finally {
    hook.deregister();
  }
}

async function listTools(tools) {
  const server = await tools.createConnection({ capabilities: ["network"] }, async () => {
    throw new Error("Listing browser tools must not launch a browser.");
  });
  const [service, caller] = InMemoryTransport.createLinkedPair();
  const client = new Client({ name: "sidekicks", version: "0" });
  try {
    await server.connect(service);
    await client.connect(caller);
    const result = await client.listTools();
    return result.tools.filter((tool) => tool.name !== "browser_run_code_unsafe");
  } finally {
    await client.close();
    await server.close();
  }
}

/** The scripts, launch tables and exact tool descriptions the browser runtime embeds. */
export async function bundlePlaywright(dist, composeNotice) {
  const {
    tools,
    browserAssets: { injected, storage, ...tables },
  } = loadBrowserTools();
  const folder = path.join(dist, "playwright");
  mkdirSync(folder, { recursive: true });
  const put = (file, text) => writeFileSync(path.join(folder, file), text);
  const packagePath = fileURLToPath(import.meta.resolve("playwright-core/package.json"));
  put("notices.txt", composeNotice(path.dirname(packagePath)));
  for (const [name, data] of Object.entries(tables)) put(`${name}.json`, JSON.stringify(data));
  put("tools.json", JSON.stringify(await listTools(tools)));
  put(
    "storageScript.js",
    `(() => {
   const module = {};
   ${storage}
   return new (module.exports.StorageScript())("chromium");
 })()`,
  );
  put(
    "injectedScript.js",
    `(frameSeq => {
   const module = {};
   ${injected}
   return new (module.exports.InjectedScript())(globalThis, {
     isUnderTest:false, sdkLanguage:"javascript", frameSeq,
     testIdAttributeName:"data-testid", stableRafCount:1, browserName:"chromium",
     shouldPrependErrorPrefix:false, isUtilityWorld:true, customEngines:[]
   });
 })`,
  );
}
