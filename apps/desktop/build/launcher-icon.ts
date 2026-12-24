import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { PNG } from "pngjs";

/** Export the square artwork without the transparent margin macOS reserves for the Dock. */
export async function writeLauncherIcon(): Promise<string> {
  const dock = PNG.sync.read(await readFile(new URL("../resources/dock-icon.png", import.meta.url)));
  const firstPixel = dock.data.findIndex((value, index) => index % 4 === 3 && value !== 0);
  if (firstPixel < 0 || dock.width !== dock.height) {
    throw new Error("The Dock icon must contain square artwork.");
  }
  const inset = Math.floor(firstPixel / (4 * dock.width));
  const size = dock.width - 2 * inset;
  const icon = new PNG({ width: size, height: size });
  PNG.bitblt(dock, icon, inset, inset, size, size, 0, 0);
  const file = path.resolve(import.meta.dirname, "../out/launcher.png");
  await mkdir(path.dirname(file), { recursive: true });
  await writeFile(file, PNG.sync.write(icon));
  return file;
}
