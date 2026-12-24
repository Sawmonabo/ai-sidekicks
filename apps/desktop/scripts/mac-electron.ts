// The Dock reopens the bundle without the app path the terminal passed to Electron.
// Keep Electron's executable name so this copy still uses the development profile and service.

import { execFileSync } from "node:child_process";
import { hash } from "node:crypto";
import { constants } from "node:fs";
import { access, cp, mkdir, mkdtemp, rename, rm } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { APP_BUNDLE_IDENTIFIER, APP_DISPLAY_NAME } from "@ai-sidekicks/contracts/app-identity";
import manifest from "../package.json" with { type: "json" };
import { writeCheckoutLauncher } from "./checkout.ts";

if (process.platform !== "darwin") throw new Error("The Dock launcher requires macOS.");

const desktop = path.resolve(import.meta.dirname, "..");
const output = path.resolve(desktop, "../../.cache/mac");
const bundle = path.join(output, `${APP_DISPLAY_NAME}.app`);
const checkout = hash("sha256", desktop).slice(0, 12);
const electron = path.dirname(fileURLToPath(import.meta.resolve("electron/package.json")));

// A Dock launch without the development server needs the built renderer.
await access(path.join(desktop, manifest.main));
await access(path.join(desktop, "out/renderer/index.html"));
await mkdir(output, { recursive: true });
const scratch = await mkdtemp(path.join(output, "staging-"));
try {
  const staged = path.join(scratch, path.basename(bundle));
  await cp(path.join(electron, "dist/Electron.app"), staged, {
    recursive: true,
    verbatimSymlinks: true,
    mode: constants.COPYFILE_FICLONE,
  });
  const contents = path.join(staged, "Contents");
  const properties = path.join(contents, "Info.plist");
  for (const [key, value] of Object.entries({
    CFBundleName: APP_DISPLAY_NAME,
    CFBundleDisplayName: APP_DISPLAY_NAME,
    CFBundleIdentifier: `${APP_BUNDLE_IDENTIFIER}.development.${checkout}`,
  })) {
    execFileSync("/usr/bin/plutil", ["-replace", key, "-string", value, properties]);
  }

  await writeCheckoutLauncher(
    path.join(contents, "Resources"),
    path.relative(path.join(bundle, "Contents/Resources/app"), desktop),
  );

  // The Dock reads the icon from the bundle even while the app is closed.
  const iconSet = path.join(scratch, "dock.iconset");
  await mkdir(iconSet);
  const artwork = path.join(desktop, "resources/dock-icon.png");
  for (const points of [16, 32, 128, 256, 512]) {
    for (const scale of [1, 2]) {
      const name = `icon_${points}x${points}${scale === 1 ? "" : "@2x"}.png`;
      const file = path.join(iconSet, name);
      const pixels = String(points * scale);
      execFileSync("/usr/bin/sips", ["-z", pixels, pixels, artwork, "--out", file]);
    }
  }
  const icon = path.join(scratch, "dock.icns");
  execFileSync("/usr/bin/iconutil", ["-c", "icns", "-o", icon, iconSet]);
  await rename(icon, path.join(contents, "Resources/electron.icns"));
  // Electron's development archive can include unsigned helpers. Sign this copy locally.
  execFileSync("/usr/bin/codesign", ["--force", "--deep", "--sign", "-", staged]);
  execFileSync("/usr/bin/codesign", ["--verify", "--deep", "--strict", staged]);
  await rm(bundle, { recursive: true, force: true });
  await rename(staged, bundle);
  process.stdout.write(`${bundle}\n`);
} finally {
  await rm(scratch, { recursive: true, force: true });
}
