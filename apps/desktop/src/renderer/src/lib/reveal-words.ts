import type { SupportedPlatform } from "@ai-sidekicks/contracts/platform";

/** Name the operating system’s file explorer on a reveal action. */
export const REVEAL_WORDS: Readonly<Record<SupportedPlatform, string>> = {
  darwin: "Show in Finder",
  win32: "Show in File Explorer",
  linux: "Show in Folder",
};
