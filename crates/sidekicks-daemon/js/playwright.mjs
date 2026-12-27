// Expose the pinned package's generated assets in this build only. The core bundle exports
// the tool server directly but leaves its scripts and browser tables internal.
import { createHash } from "node:crypto";
import { readFileSync, mkdirSync, writeFileSync } from "node:fs";
import { createRequire, registerHooks } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";

// The lockfile pins the incoming package. These SHA-256 digests pin the bytes
// Chromium and the tool server consume after extraction from playwright-core 1.64.1.
const PLAYWRIGHT_DIGESTS = {
  "chromiumSwitches.json": "e19c43bd126a32e045b35399de3cc27a00aadd42b6535cc5157057ef540dffd6",
  "injectedScript.js": "eb3989ca4b6385ab6683e4bf5ab253f8c478d0d7d2c7aa2e0392b723c14d646a",
  "macEditingCommands.json": "639f3faa5b12f845eb915ca38563ac4f58cf098126d392c38213b332cc6534b6",
  "nativeDeps.json": "62bcda3f6ebd949ae82140d6c4a61d543d6115c7dac43bd931df66bc5051c5b7",
  "notices.txt": "6f2fe3ab6a363a191031d4279e3c62651c9f8d58ee1fde6f94f9608ffd73299c",
  "storageScript.js": "4deca1b0cf200c901d2e422ae90756105938bee4c14d51deef3419df836724cc",
  "tools.json": "f8a60b03e795ff3b74c7f42b5cbb23fc1e46448da5beec5ee40fde271eb5dc28",
  "usKeyboardLayout.json": "63db268a7f9eb80f268668454ebbd85148436e967a8df5642ca202ad65d051b0",
};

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
  const pending = new Map(Object.entries(PLAYWRIGHT_DIGESTS));
  const put = (file, text) => {
    const digest = createHash("sha256").update(text).digest("hex");
    if (digest !== pending.get(file)) {
      throw new Error(`Unexpected Playwright asset ${file} with SHA-256 ${digest}`);
    }
    pending.delete(file);
    writeFileSync(path.join(folder, file), text);
  };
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
  if (pending.size > 0)
    throw new Error(`Missing Playwright assets ${[...pending.keys()].join(", ")}`);
}
