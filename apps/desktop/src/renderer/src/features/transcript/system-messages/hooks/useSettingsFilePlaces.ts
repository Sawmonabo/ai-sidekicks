// The places an ignored settings file is named from, read once while a notice names a file by
// path: the session's folders, through its workspaces, and the home folder, which
// `machine.folder.list` opens on when it names no folder. That listing is narrowed to the
// service's own data folder, so its reply carries the home folder's path and one entry, never the
// whole home folder.

import { useEffect, useMemo, useState } from "react";

import { DAEMON_DATA_FOLDER_NAME } from "@ai-sidekicks/contracts/daemon/data";

import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";

import { readSessionFolders } from "#renderer/services/daemon/session/workspace.js";
import type { SettingsFilePlaces } from "../settings.js";

/**
 * The session's folders and the home folder once a notice calls for them, or
 * `undefined` until then; a refused read leaves its place out, so a file there reads whole.
 */
export function useSettingsFilePlaces(
  sessionId: string,
  transcript: readonly ProjectedSessionEvent[],
): SettingsFilePlaces | undefined {
  const bridge = usePlatformBridge();
  // Held with the session they were read for, so another session's places are never shown.
  const [read, setRead] = useState<
    { readonly sessionId: string; readonly places: SettingsFilePlaces } | undefined
  >(undefined);
  const places = read?.sessionId === sessionId ? read.places : undefined;
  const isWanted = useMemo(
    () => places === undefined && transcript.some(namesPath),
    [places, transcript],
  );

  useEffect(() => {
    if (!isWanted) {
      return undefined;
    }
    const abort = new AbortController();
    void Promise.all([
      readSessionFolders(bridge, sessionId, abort.signal),
      callDaemon(
        bridge,
        "machine.folder.list",
        { filter: DAEMON_DATA_FOLDER_NAME, showHidden: true },
        { signal: abort.signal },
      ),
    ]).then(([session, home]) => {
      if (abort.signal.aborted) {
        return;
      }
      const sessionFolders = session.status === "served" ? session.value : [];
      const homeFolder =
        home.status === "served" && home.value.top === undefined ? home.value.path : undefined;
      setRead({
        sessionId,
        places: {
          sessionFolders,
          ...(homeFolder === undefined ? {} : { homeFolder }),
        },
      });
    });
    return () => {
      abort.abort();
    };
  }, [bridge, sessionId, isWanted]);

  return places;
}

function namesPath(event: ProjectedSessionEvent): boolean {
  const notice = payloadOf(event, "session.notice.posted");
  return (
    notice?.kind === "capturesLeftBehind" ||
    (notice?.kind === "settingsIgnored" && notice.file !== undefined && notice.line === undefined)
  );
}
