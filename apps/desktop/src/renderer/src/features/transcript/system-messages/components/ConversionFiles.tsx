import { useContext, useEffect, useState } from "react";
import type {
  SessionConversionSkippedFileListResponse,
  SessionConvertSkippedFileCursor,
  SessionConvertSkipReason,
} from "@ai-sidekicks/contracts/session/convert";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { ChildNavigationContext } from "#renderer/registries/transcript/child.js";
import { unavailableFile } from "#renderer/services/daemon/session/open-changes.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { ConversationArtifacts } from "../../rows/ConversationFiles.js";

const REASONS: Record<SessionConvertSkipReason, string> = {
  repositoryHasFile: "the repository already has this file",
  repositoryPathNotAFolder: "part of this path isn't a folder in the repository",
  link: "this is a link",
  specialFile: "this isn't a regular file",
};

/** Only an expanded receipt reads the files. Keep the cursors, never the preceding pages. */
export function ConversionFiles({
  sessionId,
}: {
  readonly sessionId: SessionId;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const open = useContext(ConversationArtifacts);
  const canOpenPanes = useContext(ChildNavigationContext);
  const [cursors, setCursors] = useState<readonly SessionConvertSkippedFileCursor[]>([]);
  const afterCursor = cursors.at(-1);
  const [unavailable, setUnavailable] = useState<number>();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([sessionId, afterCursor]),
    () =>
      new PushDrivenRead<SessionConversionSkippedFileListResponse>({
        clock,
        origin: "session.conversion.skippedFile.list",
        shouldRetryFailedReads: true,
        subscribe: () => () => undefined,
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(
              bridge,
              "session.conversion.skippedFile.list",
              { sessionId, limit: 24, ...(afterCursor === undefined ? {} : { afterCursor }) },
              { signal },
            ),
          ),
      }),
  );
  const refresh = (): void => read.refresh("user-request");
  // A file watch can finish publishing a version after conversion. Only a deliberate retry
  // may open it. A reconnect can refresh the row, but never takes over the person's pane.
  const [retryAt, setRetryAt] = useState<SessionConversionSkippedFileListResponse>();
  useEffect(() => {
    if (!retryAt || (state.kind === "loaded" && state.value === retryAt)) return;
    setRetryAt(undefined);
    if (!open || !canOpenPanes || unavailable === undefined || state.kind !== "loaded") return;
    const file = state.value.files[unavailable];
    if (file?.artifactId && file.path === retryAt.files[unavailable]?.path) {
      setUnavailable(undefined);
      open({ sessionId, artifactId: file.artifactId, name: file.path }, "file");
    }
  }, [state, retryAt, unavailable, open, canOpenPanes, sessionId]);
  if (state.kind === "failed") {
    return (
      <InlineRefusal
        isQuiet
        code={state.refusal.code}
        detail="Couldn't load skipped files"
        onTryAgain={state.retryStanding === "spent" ? refresh : undefined}
      />
    );
  }
  if (state.kind === "not-loaded") {
    return <LoadingNotice clock={clock} title="Loading…" placement="block" />;
  }
  const page = state.value;
  return (
    <div className="meridian-system-message__files">
      {page.files.map((file, index) => (
        <div key={index}>
          <button
            type="button"
            className="meridian-clickable-word"
            data-copy-as-text=""
            disabled={!canOpenPanes || !open}
            onClick={() => {
              setRetryAt(undefined);
              if (!file.artifactId || !open) {
                setUnavailable(index);
                return;
              }
              setUnavailable(undefined);
              open({ sessionId, artifactId: file.artifactId, name: file.path }, "file");
            }}
          >
            <WireFigure value={file.path} /> · {REASONS[file.reason]}
          </button>
          {unavailable === index && !file.artifactId && canOpenPanes && open && (
            <InlineRefusal
              isQuiet
              code={unavailableFile().code}
              detail="Couldn't load file"
              onTryAgain={() => {
                setRetryAt(page);
                refresh();
              }}
            />
          )}
        </div>
      ))}
      {(afterCursor !== undefined || page.hasMore) && (
        <div className="meridian-system-message__actions">
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={afterCursor === undefined}
            onClick={() => {
              setUnavailable(undefined);
              setCursors(cursors.slice(0, -1));
            }}
          >
            Previous
          </button>
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={!page.hasMore}
            onClick={() => {
              setUnavailable(undefined);
              if (page.hasMore) setCursors([...cursors, page.nextCursor]);
            }}
          >
            Next
          </button>
        </div>
      )}
    </div>
  );
}
