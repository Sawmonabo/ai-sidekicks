import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { SessionNoticePostedPayload } from "@ai-sidekicks/contracts/session/controls/events";
import { providerSentences } from "#renderer/lib/code-words.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { formatCount } from "#renderer/lib/wire/figures.js";

/** The folders a settings file can be shown relative to. */
export interface SettingsFilePlaces {
  readonly sessionFolders: readonly string[];
  readonly homeFolder?: string;
}

/** A line number names the file by its basename. A key or file error shows the path. */
export function settingsIgnoredWords(
  notice: Extract<SessionNoticePostedPayload, { kind: "settingsIgnored" }>,
  provider: ProviderSection,
  places: SettingsFilePlaces | undefined,
): string {
  const { name, settingsFileWord } = provider;
  const { file, line, key, text } = notice;
  if (line !== undefined) {
    return `${name} ignored its ${settingsFileWord} · line ${formatCount(line)} of ${lastPathSegment(file)}`;
  }
  const subject = file === undefined ? `its ${settingsFileWord}` : shownSettingsPath(file, places);
  const cause = key ?? (text === undefined ? undefined : providerSentences(text));
  const label = `${name} ignored ${subject}`;
  return cause === undefined || cause === "" ? label : `${label} · ${cause}`;
}

/** A path inside the home folder starts at `~`. Other paths keep their full spelling. */
export function homeRelativePath(path: string, homeFolder: string | undefined): string {
  const inHome = pathInside(path, homeFolder);
  return inHome === undefined ? path : `~${inHome.separator}${inHome.rest}`;
}

function shownSettingsPath(file: string, places: SettingsFilePlaces | undefined): string {
  for (const sessionFolder of places?.sessionFolders ?? []) {
    const inSession = pathInside(file, sessionFolder);
    if (inSession !== undefined) {
      return inSession.rest;
    }
  }
  return homeRelativePath(file, places?.homeFolder);
}

// The part of `path` past `folder` and the separator after it, or `undefined` outside it.
function pathInside(
  path: string,
  folder: string | undefined,
): { readonly separator: string; readonly rest: string } | undefined {
  if (folder === undefined) {
    return undefined;
  }
  const root = folder.replace(/[/\\]+$/, "");
  const separator = path.charAt(root.length);
  return path.startsWith(root) && (separator === "/" || separator === "\\")
    ? { separator, rest: path.slice(root.length + 1) }
    : undefined;
}
