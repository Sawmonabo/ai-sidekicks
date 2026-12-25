import type { SupportedPlatform } from "@ai-sidekicks/contracts/platform";
import type { KeyboardConvention } from "./contract.js";
import { LINUX_KEYBOARD_CONVENTION } from "./linux.js";
import { MAC_KEYBOARD_CONVENTION } from "./mac.js";
import { WINDOWS_KEYBOARD_CONVENTION } from "./windows.js";

/** The keyboard used to match, print and speak shortcuts on the supplied platform. */
export function selectKeyboardConvention(platform: SupportedPlatform): KeyboardConvention {
  switch (platform) {
    case "darwin":
      return MAC_KEYBOARD_CONVENTION;
    case "linux":
      return LINUX_KEYBOARD_CONVENTION;
    case "win32":
      return WINDOWS_KEYBOARD_CONVENTION;
  }
}
