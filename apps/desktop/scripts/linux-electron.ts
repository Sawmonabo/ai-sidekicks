// A launcher pinned to the desktop needs the checkout argument even with no terminal open.
import { access, mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { APP_BUNDLE_IDENTIFIER, APP_DISPLAY_NAME } from "@ai-sidekicks/contracts/app-identity";
import manifest from "../package.json" with { type: "json" };
import { writeLauncherIcon } from "../build/launcher-icon.ts";

if (process.platform !== "linux") throw new Error("The desktop entry requires Linux.");

const desktop = path.resolve(import.meta.dirname, "..");
const installed = process.argv[2];
const executable = installed
  ? path.resolve(installed)
  : path.join(desktop, "node_modules/electron/dist/electron");
await access(executable);
if (!installed) {
  await access(path.join(desktop, manifest.main));
  await access(path.join(desktop, "out/renderer/index.html"));
}
const name = installed ? `${APP_BUNDLE_IDENTIFIER}.desktop` : manifest.desktopName;
const windowClass = path.basename(name, ".desktop");
const icon = installed
  ? path.join(path.dirname(executable), "resources/icon.png")
  : await writeLauncherIcon();
await access(icon);
const command = [executable, `--class=${windowClass}`];
if (process.env["WSL_INTEROP"]) command.push("--ozone-platform=x11");
if (!installed) command.push(desktop);

// Desktop entries unescape string values before parsing Exec's double-quoted arguments.
function quoteArgument(value: string): string {
  const quoted = value.replaceAll(/["`$\\]/gu, "\\$&").replaceAll("%", "%%");
  return `"${quoted.replaceAll("\\", "\\\\")}"`;
}

const output = path.resolve(desktop, "../../.cache/linux", name);
await mkdir(path.dirname(output), { recursive: true });
await writeFile(
  output,
  [
    "[Desktop Entry]",
    "Type=Application",
    `Name=${APP_DISPLAY_NAME}`,
    `Exec=${command.map(quoteArgument).join(" ")}${installed ? " %u" : ""}`,
    `Icon=${icon.replaceAll("\\", "\\\\")}`,
    `StartupWMClass=${windowClass}`,
    ...(installed ? ["MimeType=x-scheme-handler/sidekicks;"] : []),
    "",
  ].join("\n"),
);
process.stdout.write(`${output}\n`);
