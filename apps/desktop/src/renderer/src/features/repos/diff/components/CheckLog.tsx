import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type {
  ChangeRequestCheck,
  GitCheckLogReadResponse,
} from "@ai-sidekicks/contracts/git/hosting";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { formatByteQuantity } from "#renderer/lib/wire/figures.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useDiffRowHeightPx } from "../hooks/useDiffRowHeightPx.js";
import { DIFF_WINDOW_OVERSCAN_ROWS } from "../measures.js";
import type { HostedReview } from "../review.js";
import { HostingLink } from "./HostingLink.js";
import { SendToAgent } from "./SendToAgent.js";

/** Read only the failed check whose log was opened. */
export function CheckLog({
  review,
  check,
}: {
  readonly review: HostedReview;
  readonly check: ChangeRequestCheck;
}): React.JSX.Element {
  const { bridge, sessionId, request } = review;
  const clock = useClock();
  const [revision, retry] = useState(0);
  type Reply = DaemonReply<GitCheckLogReadResponse>;
  const { value } = useSubjectRead<Reply, Reply | undefined>(
    bridge,
    JSON.stringify([
      sessionId,
      request.url,
      request.headCommitId,
      request.reviewContext,
      check.checkId,
    ]),
    (_key, signal) =>
      callDaemon(
        bridge,
        "git.checkLog.read",
        {
          sessionId,
          changeRequestNumber: request.number,
          requestUrl: request.url,
          headCommitId: request.headCommitId,
          reviewContext: request.reviewContext,
          checkId: check.checkId,
        },
        { signal },
      ),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  if (!value) return <LoadingNotice clock={clock} title="Loading…" />;
  if (value.status === "refused")
    return (
      <>
        Couldn't load check log <TryAgainButton onPress={() => retry((current) => current + 1)} />
        <InlineRefusal {...value.refusal} />
        <HostingLink label="Open in browser" url={check.runUrl} />
      </>
    );
  const log = value.value;
  return (
    <>
      {log.truncated && (
        <div>Showing the last part of a {formatByteQuantity(log.totalBytes).text} log</div>
      )}
      <LogLines text={log.text} />
      <div className="meridian-review__line">
        <SendToAgent
          review={review}
          label="Send failure to the Sidekick"
          content={() => `Check failed · ${check.name}\n${log.text}`}
        />
        <HostingLink label="Open in browser" url={log.runUrl ?? check.runUrl} />
      </div>
    </>
  );
}

function LogLines({ text }: { readonly text: string }): React.JSX.Element {
  const clock = useClock();
  const scroller = useRef<HTMLDivElement>(null);
  const lines = useMemo(() => text.split(/\r?\n/u), [text]);
  const height = useDiffRowHeightPx();
  const { virtualizer, revealRow } = useRowWindow({
    rowCount: lines.length,
    getScrollElement: () => scroller.current,
    clock,
    estimateRowHeightPx: () => height,
    overscanRows: DIFF_WINDOW_OVERSCAN_ROWS,
    initialOffsetPx: Math.max(0, (lines.length - 1) * height),
  });
  useLayoutEffect(() => revealRow(lines.length - 1), [revealRow, lines]);
  return (
    <div
      className="meridian-review__log"
      ref={scroller}
      tabIndex={0}
      role="group"
      aria-label="Check log"
    >
      <div style={{ blockSize: virtualizer.getTotalSize(), position: "relative" }}>
        {virtualizer.getVirtualItems().map((row) => (
          <div
            key={row.key}
            data-index={row.index}
            ref={virtualizer.measureElement}
            style={{
              position: "absolute",
              inlineSize: "100%",
              transform: `translateY(${row.start}px)`,
            }}
          >
            {lines[row.index] || "\n"}
          </div>
        ))}
      </div>
    </div>
  );
}
