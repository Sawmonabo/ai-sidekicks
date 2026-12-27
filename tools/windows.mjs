// Development only. An installed desktop ships its native programs and needs no compiler.
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
} from "node:fs";
import path from "node:path";
import { parseArgs } from "node:util";

import { locateWasmBindgen } from "./wasm-dist.ts";

const { values } = parseArgs({
  options: {
    build: { type: "boolean" },
    "accept-microsoft-license": { type: "boolean" },
  },
});

function run(program, ...args) {
  execFileSync(program, args, { stdio: "inherit" });
}

function runPnpm(...args) {
  const pnpm = process.env.npm_execpath;
  if (!pnpm) throw new Error("Run this command through pnpm windows:build.");
  if (pnpm.toLowerCase().endsWith(".exe")) run(pnpm, ...args);
  else run(process.execPath, pnpm, ...args);
}

// The workflow checker needs a host tool even when the service targets another OS.
function prepareWasmBindgen() {
  const { version, program, installed } = locateWasmBindgen();
  if (!installed) {
    const host =
      process.platform === "win32" ? "x86_64-pc-windows-msvc" : "x86_64-unknown-linux-musl";
    const release = `wasm-bindgen-${version}-${host}`;
    const digest = new Map([
      [
        "wasm-bindgen-0.2.129-x86_64-pc-windows-msvc",
        "79e348c169d0c10c0b287647f1e753d0985353ca96800bc29be8f4261baf13e6",
      ],
      [
        "wasm-bindgen-0.2.129-x86_64-unknown-linux-musl",
        "82d12bb940e2d4e72e0d5605387fc1b8ca179044e012b620f0ce4e7440e8320e",
      ],
    ]).get(release);
    if (!digest)
      throw new Error(`Record the published SHA-256 for ${release} in tools/windows.mjs.`);
    const folder = path.dirname(program);
    mkdirSync(folder, { recursive: true });
    const temporary = mkdtempSync(path.join(folder, "bindgen-"));
    try {
      const archive = path.join(temporary, "tool.tar.gz");
      const url = `https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${version}/${release}.tar.gz`;
      run("curl", "-qfsSL", "--retry", "3", "-o", archive, url);
      if (createHash("sha256").update(readFileSync(archive)).digest("hex") !== digest) {
        throw new Error(`Invalid checksum for ${release}.`);
      }
      const executable = path.basename(program);
      run("tar", "-xzf", archive, "-C", temporary, `${release}/${executable}`);
      renameSync(path.join(temporary, release, executable), program);
    } finally {
      rmSync(temporary, { recursive: true, force: true });
    }
    if (!locateWasmBindgen().installed) throw new Error(`Expected wasm-bindgen ${version}.`);
  }
  console.log(`Using wasm-bindgen ${version} for workflow checks.`);
}

// Let Visual Studio choose compatible versions and display its own license and elevation prompts.
function prepareNativeTools() {
  const host = execFileSync("rustc", ["-vV"], { encoding: "utf8" });
  if (!host.split(/\r?\n/u).includes("host: x86_64-pc-windows-msvc")) {
    throw new Error("Use the x86_64-pc-windows-msvc Rust host for this native Windows checkout.");
  }
  const installer = path.join(
    process.env["ProgramFiles(x86)"],
    "Microsoft Visual Studio",
    "Installer",
  );
  const config = path.resolve("tools/windows/development.vsconfig");
  const { components } = JSON.parse(readFileSync(config, "utf8"));
  // An existing IDE may have a different SDK release or the desktop workload instead.
  const required = components.map((component) =>
    component.startsWith("Microsoft.VisualStudio.Component.Windows11SDK.")
      ? "Microsoft.VisualStudio.Component.Windows*SDK.*"
      : component,
  );
  const vswhere = path.join(installer, "vswhere.exe");
  function locate(...requirements) {
    if (!existsSync(vswhere)) return "";
    return execFileSync(
      vswhere,
      [
        "-latest",
        "-utf8",
        "-products",
        "*",
        "-version",
        "[17.0,)",
        "-property",
        "installationPath",
        ...requirements,
      ],
      { encoding: "utf8" },
    ).trim();
  }

  if (!locate("-requires", ...required)) {
    const existing = locate();
    if (existing) {
      run(
        path.join(installer, "setup.exe"),
        "modify",
        "--installPath",
        existing,
        "--config",
        config,
      );
    } else {
      run(
        "winget.exe",
        "install",
        "--exact",
        "--id",
        "Microsoft.VisualStudio.BuildTools",
        "--source",
        "winget",
        "--interactive",
        "--override",
        `--wait --add Microsoft.VisualStudio.Workload.VCTools --config "${config}"`,
      );
    }
    if (!locate("-requires", ...required)) {
      throw new Error(
        `Finish installing the C++ components in ${config}, then rerun this command.`,
      );
    }
  }
  // The Rust TLS dependency assembles its x64 sources with NASM. WinGet installers can
  // leave PATH unchanged until the next terminal opens.
  const nasm = [
    path.join(process.env.ProgramFiles, "NASM"),
    path.join(process.env.LOCALAPPDATA, "bin", "NASM"),
  ];
  process.env.PATH = [process.env.PATH, ...nasm].join(path.delimiter);
  if (spawnSync("nasm.exe", ["-v"], { stdio: "ignore" }).error?.code === "ENOENT") {
    run(
      "winget.exe",
      "install",
      "--exact",
      "--id",
      "NASM.NASM",
      "--source",
      "winget",
      "--interactive",
    );
  }
  run("nasm.exe", "-v");
}

if (process.arch !== "x64" || !["linux", "win32"].includes(process.platform)) {
  throw new Error("Windows development setup supports x64 Windows and x64 Linux.");
}
if (process.platform === "win32") {
  const mbx = path.join(process.env.LOCALAPPDATA, "mbx");
  if (existsSync(path.join(mbx, "bin", "cargo.exe"))) {
    process.env.PATH = [path.join(mbx, "bin"), process.env.PATH, mbx].join(path.delimiter);
  }
}
// The WebAssembly packages and the Node-API generator invoke Cargo through PATH.
const doctor = spawnSync("mbx", ["doctor", "--json"], { encoding: "utf8" });
if (doctor.error) {
  throw new Error("Install mbx and run mbx setup before building. See CONTRIBUTING.md.", {
    cause: doctor.error,
  });
}
if (!doctor.stdout) throw new Error(doctor.stderr || "mbx doctor did not return a report.");
const { checks } = JSON.parse(doctor.stdout);
const shim = checks.find((check) => check.name === "setup");
if (shim?.severity !== "pass") {
  throw new Error(
    `${shim?.detail ?? "Cannot verify the mbx Cargo shim."} Run mbx setup and reopen your shell.`,
  );
}
if (doctor.status !== 0) {
  const failures = checks.filter((check) => check.severity === "fail");
  throw new Error(
    failures.map((check) => check.detail).join("\n") || "Run mbx doctor for details.",
  );
}
console.log(shim.detail);
if (process.platform === "win32") prepareNativeTools();
prepareWasmBindgen();
if (values.build && !existsSync("node_modules/.modules.yaml")) {
  runPnpm("install", "--frozen-lockfile");
}
if (process.platform === "win32") {
  if (values.build) {
    runPnpm("run", "build:desktop");
    runPnpm("run", "runtime");
    const distribution = path.resolve(".cache/windows/desktop/electron");
    cpSync("apps/desktop/node_modules/electron/dist", distribution, { recursive: true });
    runPnpm(
      "--filter",
      "@ai-sidekicks/desktop",
      "windows:electron",
      distribution,
      path.resolve("apps/desktop"),
    );
  }
} else {
  run(
    "bash",
    "tools/windows/from-wsl.sh",
    values.build ? "build" : "setup",
    values["accept-microsoft-license"] ? "yes" : "no",
  );
}
