// What each standing notice draws under the session header: the crash loop's four forms, the
// ignored-settings banner's shapes, a lost folder's two, the restart that takes a crash loop's
// banner away until the next loop, and the re-attach that ends a lost folder's.

import { describe, expect, it } from "vitest";

import { eventOfKind } from "#test/helpers/session/events.js";
import type { FilePathRef } from "#shared/preload-api.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";

import { foldSessionNoticeBanners } from "./notices.js";

const SESSION_ID = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
const CONFIG_FILE = "/Users/me/.codex/config.toml";
const CONFIG_FILE_REF = "file-ref-config" as FilePathRef;

function notice(
  sequence: number,
  payload: Readonly<Record<string, unknown>>,
  fileRefs?: ProjectedSessionEvent["fileRefs"],
): ProjectedSessionEvent {
  const event = eventOfKind(SESSION_ID, "session.notice.posted", sequence, {
    sessionId: SESSION_ID,
    ...payload,
  });
  return fileRefs === undefined ? event : { ...event, fileRefs };
}

describe("the banners a session's standing notices raise", () => {
  it("opens the file by the token the frame carried for its full path, and none without one", () => {
    const ignoredFile = { kind: "settingsIgnored", provider: "codex", file: CONFIG_FILE };
    const [byFile] = foldSessionNoticeBanners([
      notice(1, ignoredFile, { [CONFIG_FILE]: CONFIG_FILE_REF }),
    ]);
    const [unminted] = foldSessionNoticeBanners([notice(1, ignoredFile)]);
    expect(byFile?.kind === "settingsIgnored" ? byFile.fileRef : "none").toBe(CONFIG_FILE_REF);
    expect(unminted?.kind === "settingsIgnored" ? unminted.fileRef : "none").toBeUndefined();
  });
});
