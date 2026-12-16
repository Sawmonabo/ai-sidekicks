import { session } from "electron";
import type { MainOperatingSystem } from "../operating-system/contract.js";
import type { OpenWindows } from "./registry.js";
import { classifyNavigation, inWindowOrigins } from "./navigation.js";

/** Only the top-level console document can capture, and only its audio request can prompt. */
export function installMicrophonePermission(
  windows: Pick<OpenWindows, "isConsoleDocument">,
  system: Pick<MainOperatingSystem, "requestMicrophone">,
): void {
  const consoleOrigin = (url: string): boolean =>
    classifyNavigation(url, inWindowOrigins()).kind === "in-window";
  const partition = session.defaultSession;
  partition.setPermissionCheckHandler(
    (document, permission, origin, details) =>
      permission === "media" &&
      details.mediaType === "audio" &&
      details.isMainFrame &&
      document !== null &&
      windows.isConsoleDocument(document) &&
      consoleOrigin(origin) &&
      (details.securityOrigin === undefined || consoleOrigin(details.securityOrigin)),
  );
  partition.setPermissionRequestHandler((document, permission, answer, details) => {
    if (
      permission !== "media" ||
      !details.isMainFrame ||
      !windows.isConsoleDocument(document) ||
      !consoleOrigin(details.requestingUrl) ||
      !("mediaTypes" in details) ||
      (details.securityOrigin !== undefined && !consoleOrigin(details.securityOrigin)) ||
      details.mediaTypes?.length !== 1 ||
      details.mediaTypes[0] !== "audio"
    ) {
      answer(false);
      return;
    }
    if (system.requestMicrophone === undefined) {
      answer(true);
      return;
    }
    // A denial, including failure to show the prompt, surfaces in the composer's refusal line.
    void system.requestMicrophone().then(
      (granted) => answer(granted && windows.isConsoleDocument(document)),
      () => answer(false),
    );
  });
}
