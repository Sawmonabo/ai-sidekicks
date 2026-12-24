import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";

/** Give a staged copy of Electron a default checkout when the OS opens it without arguments. */
export async function writeCheckoutLauncher(
  resources: string,
  relativeCheckout: string,
): Promise<void> {
  const directory = path.join(resources, "app");
  await mkdir(directory, { recursive: true });
  await writeFile(path.join(directory, "package.json"), JSON.stringify({ main: "launch.mjs" }));
  // Keep the stock loader's handling of explicit paths, hot reload and app.getAppPath().
  await writeFile(
    path.join(directory, "launch.mjs"),
    `import path from "node:path";
import process from "node:process";
if (process.argv.slice(1).every(argument => argument.startsWith("-"))) {
  process.argv.push(path.resolve(import.meta.dirname, ${JSON.stringify(relativeCheckout)}));
}
await import("../default_app.asar/main.js");
`,
  );
}
