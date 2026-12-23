// Development only. An installed desktop ships its native programs and needs no compiler.
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { parseArgs } from "node:util";

const { values } = parseArgs({
  options: {
    build: { type: "boolean" },
    "accept-microsoft-license": { type: "boolean" },
  },
});

function run(program, ...args) {
  execFileSync(program, args, { stdio: "inherit" });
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
// Turbo and the Node-API generator also invoke Cargo through PATH.
const { checks } = JSON.parse(execFileSync("mbx", ["doctor", "--json"], { encoding: "utf8" }));
const shim = checks.find((check) => check.name === "setup");
if (shim?.severity !== "pass") {
  throw new Error(
    `${shim?.detail ?? "Cannot verify the mbx Cargo shim."} Run mbx setup and reopen your shell.`,
  );
}
console.log(shim.detail);
if (values.build && !existsSync("node_modules/.modules.yaml")) {
  run(process.execPath, process.env.npm_execpath, "install", "--frozen-lockfile");
}
if (process.platform === "win32") {
  prepareNativeTools();
  if (values.build) run(process.execPath, process.env.npm_execpath, "build");
} else {
  run(
    "bash",
    "tools/windows/from-wsl.sh",
    values.build ? "build" : "setup",
    values["accept-microsoft-license"] ? "yes" : "no",
  );
}
