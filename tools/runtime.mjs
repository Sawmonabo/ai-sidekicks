// Stage the libraries loaded by a local service. A Linux build can also supply a Windows
// checkout with an offline WSL runtime, using the exact files staged beside the service.

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import {
  copyFile,
  lstat,
  mkdir,
  mkdtemp,
  readFile,
  readdir,
  rename,
  rm,
  writeFile,
} from "node:fs/promises";
import path from "node:path";
import { pipeline } from "node:stream/promises";
import { parseArgs } from "node:util";
import { create, extract } from "tar";

// The builds without V8. Verify the complete archive before opening a single entry.
const PDFIUM_REVISION = "chromium/8206";
const PDFIUM_HASHES = new Map([
  ["linux-x64", "d9a0530e58ba813240eb699ad47c1c699e4dd6f967941b4a76ca1e9e61f38d89"],
  ["linux-arm64", "f45c3e58b3d1a478533ac19fd8a508e19c6bb847a98de6b320c0e51b14628971"],
  ["linux-musl-x64", "aa1999f6906661087c09d5c00b4d97ecdf53c7de7415674673e0ef6deb9b6f06"],
  ["linux-musl-arm64", "26fba0e32550a3e6b176f8945b27b583c05a410e7fc0ed2b9011bcc491f49efb"],
  ["win-x64", "6b24b1d1247e2471ef90042546ec8500bffc3d6948b03c367bc148e87dd45489"],
  ["win-arm64", "3cc5480ae11832940b54d974b7f1030fb42503361ae8d9ffd235673d3c6cf93d"],
]);
const NOTICES = "pdfium-notices.txt";
const UNWIND_LIBRARY = "libgcc_s.so.1";

const { values } = parseArgs({
  options: {
    folder: { type: "string", default: "target/debug" },
    target: { type: "string" },
    pdfium: { type: "string" },
    libgcc: { type: "string" },
    "wsl-output": { type: "string" },
  },
});

function hostTarget() {
  if (process.platform === "win32") return "win-" + process.arch;
  if (process.platform !== "linux") return undefined;
  process.report.excludeEnv = true;
  const glibc = process.report.getReport().header.glibcVersionRuntime;
  return (glibc ? "linux-" : "linux-musl-") + process.arch;
}

async function withStaging(folder, action) {
  const temporary = await mkdtemp(path.join(folder, ".sidekicks-"));
  try {
    await action(temporary);
  } finally {
    await rm(temporary, { recursive: true, force: true });
  }
}

async function sha256(file) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}

async function fetchPdfium(target, destination) {
  const revision = encodeURIComponent(PDFIUM_REVISION);
  const url =
    "https://github.com/bblanchon/pdfium-binaries/releases/download/" +
    revision +
    "/pdfium-" +
    target +
    ".tgz";
  const response = await fetch(url, { signal: AbortSignal.timeout(60_000) });
  if (!response.ok || !response.body) {
    throw new Error("PDFium download failed for " + target + " (HTTP " + response.status + ")");
  }
  await pipeline(response.body, createWriteStream(destination, { flags: "wx" }));
}

async function stagePdfium(target, folder, temporary) {
  const archive = path.join(temporary, "pdfium.tgz");
  if (values.pdfium) await copyFile(values.pdfium, archive);
  else await fetchPdfium(target, archive);
  if ((await sha256(archive)) !== PDFIUM_HASHES.get(target)) {
    throw new Error("PDFium archive failed its SHA-256 check for " + target);
  }
  const library = target.startsWith("win-") ? "bin/pdfium.dll" : "lib/libpdfium.so";
  await extract({
    file: archive,
    cwd: temporary,
    strict: true,
    filter: (name, entry) =>
      entry.type === "File" &&
      (name === library || name === "LICENSE" || /^licenses\/[^/\\]+$/u.test(name)),
  });
  const licenses = await readdir(path.join(temporary, "licenses"));
  const notices = [await readFile(path.join(temporary, "LICENSE"), "utf8")];
  for (const file of licenses.sort()) {
    notices.push(file, await readFile(path.join(temporary, "licenses", file), "utf8"));
  }
  await writeFile(path.join(temporary, NOTICES), notices.join("\n\n"));
  await rename(path.join(temporary, NOTICES), path.join(folder, NOTICES));
  await rename(path.join(temporary, library), path.join(folder, path.basename(library)));
}

async function stageUnwinder(target, folder, temporary) {
  if (!values.libgcc && target !== hostTarget()) {
    throw new Error("Supply the target's libgcc_s.so.1 with --libgcc when cross-compiling");
  }
  const source =
    values.libgcc ??
    execFileSync("gcc", ["-print-file-name=" + UNWIND_LIBRARY], { encoding: "utf8" }).trim();
  if (source === UNWIND_LIBRARY) throw new Error("Supply the musl libgcc file with --libgcc");
  await copyFile(source, path.join(temporary, UNWIND_LIBRARY));
  await rename(path.join(temporary, UNWIND_LIBRARY), path.join(folder, UNWIND_LIBRARY));
}

// A successful static musl link still leaves a daemon unable to load PDFium.
function checkLinuxBuild(folder, name, architecture, musl) {
  const elf = execFileSync("readelf", ["-Whld", path.join(folder, name)], {
    encoding: "utf8",
    env: { ...process.env, LC_ALL: "C" },
  });
  const machine = architecture === "arm64" ? "AArch64" : "Advanced Micro Devices X86-64";
  if (
    !elf
      .split("\n")
      .some((line) => line.trimStart().startsWith("Machine:") && line.endsWith(machine))
  ) {
    throw new Error(name + " is not built for " + architecture);
  }
  if (musl && name === "sidekicks") {
    if (elf.includes("INTERP") || elf.includes("(NEEDED)")) {
      throw new Error("Build the musl CLI with static linking");
    }
  } else if (name === "sidekicks-daemon" || (name === "sidekicks" && elf.includes("INTERP"))) {
    if (!elf.includes(musl ? "/ld-musl-" : "/ld-linux-")) {
      throw new Error("Build " + name + " with the target's dynamic loader");
    }
    if (musl && !/\((?:RPATH|RUNPATH)\).*\[\$ORIGIN\]/u.test(elf)) {
      throw new Error("The musl daemon needs $ORIGIN as its library path");
    }
  }
}

async function archiveRuntime(target, folder, staging, output) {
  const architecture = target.split("-").at(-1);
  const musl = target.startsWith("linux-musl-");
  const files = ["sidekicks", "sidekicks-daemon", "libpdfium.so", NOTICES];
  if (musl) files.push(UNWIND_LIBRARY);
  const name = "linux-" + architecture + (musl ? "-musl" : "-glibc") + ".tar.gz";
  await mkdir(output, { recursive: true });
  await withStaging(output, async (temporary) => {
    // Check and archive the same bytes even if a new build replaces the originals.
    for (const entry of files) {
      const source = path.join(folder, entry);
      const snapshot = path.join(staging, entry);
      const metadata = await lstat(source);
      if (!metadata.isFile() || metadata.size === 0) {
        throw new Error("Invalid runtime file " + entry);
      }
      await copyFile(source, snapshot);
      if (entry !== NOTICES) checkLinuxBuild(staging, entry, architecture, musl);
      if (entry.startsWith("sidekicks") && ((await lstat(snapshot)).mode & 0o100) === 0) {
        throw new Error("The runtime program is not executable: " + entry);
      }
    }
    const file = path.join(temporary, name);
    await create(
      {
        file,
        cwd: staging,
        prefix: "bin",
        gzip: true,
        portable: true,
        mtime: new Date(0),
        strict: true,
      },
      files,
    );
    const digest = name + ".sha256";
    await writeFile(path.join(temporary, digest), (await sha256(file)) + "  " + name + "\n");
    await rename(file, path.join(output, name));
    await rename(path.join(temporary, digest), path.join(output, digest));
  });
}

async function stageRuntime() {
  const target = values.target ?? hostTarget();
  if (target === undefined) return;
  if (!PDFIUM_HASHES.has(target)) throw new Error("Unsupported runtime target " + target);
  if (values["wsl-output"] && (!target.startsWith("linux-") || process.platform !== "linux")) {
    throw new Error("Create a WSL runtime from its Linux build on Linux");
  }
  if (values.libgcc && !target.startsWith("linux-musl-")) {
    throw new Error("--libgcc is only used with a musl target");
  }
  const folder = path.resolve(values.folder);
  await withStaging(folder, async (temporary) => {
    await stagePdfium(target, folder, temporary);
    if (target.startsWith("linux-musl-")) await stageUnwinder(target, folder, temporary);
    if (values["wsl-output"]) {
      await archiveRuntime(target, folder, temporary, path.resolve(values["wsl-output"]));
    }
  });
}

await stageRuntime();
