// Development runs need default_app.asar and the name electron.exe. Electron treats another
// name as an installed app, which would select the installed profile and service.

import { copyFile, mkdtemp, rename, rm } from "node:fs/promises";
import path from "node:path";

import { Arch, Packager, Platform, WinPackager } from "electron-builder";
import { writeLauncherIcon } from "../build/launcher-icon.ts";
import { writeCheckoutLauncher } from "./checkout.ts";

const distribution = process.argv[2];
const checkout = process.argv[3];
if (!distribution || !path.isAbsolute(distribution) || !checkout || !path.isAbsolute(checkout)) {
  throw new Error("Pass absolute paths to Windows Electron and the desktop app.");
}
const executable = path.join(distribution, "electron.exe");
const shortcutIcon = path.join(distribution, "icon.ico");

// Apply the same icon and version information as the installer, without packing or signing.
class DevelopmentPackager extends WinPackager {
  public override async pack(outDir: string, arch: Arch): Promise<void> {
    const icon = await this.getIconPath();
    if (!icon) throw new Error("The Windows app icon is missing.");
    const staged = path.join(outDir, "electron.exe");
    // The staged tree can be hard-linked to the verified download. Replace the link atomically.
    await copyFile(executable, staged);
    await this.signAndEditResources(staged, arch, outDir, this.appInfo.productName);
    await copyFile(icon, shortcutIcon);
    await rename(staged, executable);
  }
}

const output = await mkdtemp(path.join(distribution, "resources-"));
try {
  await new Packager({
    targets: Platform.WINDOWS.createTarget("dir", Arch.x64),
    config: {
      electronDist: distribution,
      directories: { output },
      win: { icon: await writeLauncherIcon(), signExecutable: false },
    },
    platformPackagerFactory: (info) => new DevelopmentPackager(info),
  }).build();
  const resources = path.join(distribution, "resources");
  await writeCheckoutLauncher(resources, path.relative(path.join(resources, "app"), checkout));
} finally {
  await rm(output, { recursive: true, force: true });
}
