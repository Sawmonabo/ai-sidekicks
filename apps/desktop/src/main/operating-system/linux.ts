// What main takes from Linux.

import { linuxClipboardHost } from "../bridge/native/clipboard/linux.js";
import { LinuxInstalledEditors } from "../bridge/native/editors/linux.js";
import type { MainOperatingSystem } from "./contract.js";
import { pcMainOperatingSystem } from "./pc.js";

/** Linux: what it shares with Windows, and a rename that needs its folder flushed to reach disk. */
export const LINUX_MAIN_OPERATING_SYSTEM: MainOperatingSystem = {
  ...pcMainOperatingSystem(() => new LinuxInstalledEditors()),
  platform: "linux",
  get usesNativeViewDrag() {
    const forced = process.argv.find((entry) => entry.startsWith("--ozone-platform="));
    if (forced) return forced === "--ozone-platform=wayland";
    return process.env["XDG_SESSION_TYPE"] === "wayland" || Boolean(process.env["WAYLAND_DISPLAY"]);
  },
  flushesFolderAfterRename: true,
  clipboardHost: linuxClipboardHost,
  // Linux alone keeps a selection clipboard beside the system one.
  hasPrimarySelection: true,
  // Runs under Xvfb in the test tiers, where an inactive reveal draws.
  ...(__TEST_TIER_BUILD__ ? { unobtrusiveWindows: { reveal: "inactive" } } : {}),
};
