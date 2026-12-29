// One key of the viewport's list, dispatched to what it is: a run group header, an edge of a long
// run's window, a system message, a row the window no longer holds, or a projected row for the
// registered row renderer.

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import {
  readRunWindowEdgeKey,
  type RunCallWindows,
  type RunWindowEdge as RunWindowEdgeName,
} from "../../runs/call-window.js";
import { ReadStretchRow } from "../../runs/components/ReadStretchRow.js";
import { RunGroupHeader } from "../../runs/components/RunGroupHeader.js";
import { RunWindowEdge } from "../../runs/components/RunWindowEdge.js";
import { type RunGroup } from "../../runs/groups.js";
import { SystemMessage } from "../../system-messages/components/SystemMessage.js";
import { briefSummaryKey } from "../../system-messages/content.js";
import { type ViewportRow } from "../../viewport/snapshot.js";
import { type TranscriptWindowModel } from "../../window/transcript-window.js";
import { type TranscriptRowBody } from "../../rows/renderer.js";
import { densityFor } from "../fold-state.js";
import { TranscriptFeedRow } from "./TranscriptFeedRow.js";

/** Everything the dispatch reads beyond the key itself. */
export interface TranscriptRowDispatchOptions {
  readonly transcriptWindow: TranscriptWindowModel;
  readonly changingRowIds: ReadonlySet<string>;
  readonly foldedRunGroupKeys: ReadonlySet<string>;
  readonly foldedCallRowIds: ReadonlySet<string>;
  /** The calls whose output a person opened whole. */
  readonly openedOutputRowIds: ReadonlySet<string>;
  /** The system messages whose summary a person opened. */
  readonly openedSummaryRowIds: ReadonlySet<string>;
  /** Fold or open a run group, holding its header where it stands. */
  readonly toggleRunGroup: (runGroupKey: string) => void;
  /** Open or close a system message's summary, holding its row where it stands. */
  readonly toggleSummary: (rowId: string, summaryKey?: string | readonly string[]) => void;
  /** The windows of the session's long runs, which an edge line counts the calls beyond. */
  readonly runCallWindows: RunCallWindows;
  /** Open the next stretch of a long run beyond `edge`, holding the reading position. */
  readonly openRunStretch: (runGroup: RunGroup, edge: RunWindowEdgeName) => void;
  /** The registered row renderer's body. STABLE across renders, or the row memo moves with it. */
  readonly renderTranscriptRow: TranscriptRowBody;
  readonly renderDispatch: (rowId: string) => React.JSX.Element | undefined;
}

/** The props of one dispatched key: the viewport row and the options it is looked up in. */
export interface TranscriptRowDispatchProps extends TranscriptRowDispatchOptions {
  readonly row: ViewportRow;
}

/** Draws one key of the viewport's list as the thing it names. */
export function TranscriptRowDispatch(props: TranscriptRowDispatchProps): React.JSX.Element {
  const { transcriptWindow } = props;
  const reads = transcriptWindow.reads?.byKey.get(props.row.key);
  if (reads) {
    return (
      <div className="meridian-transcript-run-member">
        <ReadStretchRow
          stretch={reads}
          changingRowIds={props.changingRowIds}
          onToggle={() =>
            props.toggleSummary(reads.key, reads.openedKeys.length ? reads.openedKeys : reads.key)
          }
        />
      </div>
    );
  }
  const label = transcriptWindow.disclosures?.labelByKey.get(props.row.key);
  if (label !== undefined) {
    const isOpen = props.openedSummaryRowIds.has(props.row.key);
    return (
      <button
        type="button"
        className="meridian-disclosure-trigger"
        aria-expanded={isOpen}
        onClick={() => props.toggleSummary(props.row.key)}
      >
        <Glyph name={isOpen ? "chevron-down" : "chevron-right"} />
        {label}
      </button>
    );
  }
  // A run group header is a row of the list keyed by the group it heads, with no projected row
  // behind it, so it is dispatched before the body lookup.
  const runGroup = transcriptWindow.runGroupByHeaderKey.get(props.row.key);
  if (runGroup !== undefined) {
    return (
      <RunGroupHeader
        runGroup={runGroup}
        isOpen={!props.foldedRunGroupKeys.has(runGroup.key)}
        onToggle={props.toggleRunGroup}
      />
    );
  }
  const edgeRow = readRunWindowEdgeKey(props.row.key, transcriptWindow.runGroupByHeaderKey);
  const edgeWindow =
    edgeRow === undefined ? undefined : props.runCallWindows.resolvedWindowOf(edgeRow.runGroup.key);
  if (edgeRow !== undefined && edgeWindow !== undefined) {
    return (
      <div className="meridian-transcript-run-member">
        <RunWindowEdge
          runGroup={edgeRow.runGroup}
          edge={edgeRow.edge}
          count={edgeRow.edge === "earlier" ? edgeWindow.earlierCount : edgeWindow.laterCount}
          onOpen={props.openRunStretch}
        />
      </div>
    );
  }
  const projected = transcriptWindow.rowsByKey.get(props.row.key);
  if (projected === undefined) {
    // The window moved under the viewport between its reconcile and this paint. Named rather
    // than left blank: a vanished row is a fact about the cap, not the session.
    return <Nothing kind="not-loaded" placement="inline" title="This entry is no longer loaded" />;
  }
  const dispatch = props.renderDispatch(projected.id);
  if (dispatch !== undefined) {
    return transcriptWindow.runGroupKeyByRowId.has(projected.id) ? (
      <div className="meridian-transcript-run-member">{dispatch}</div>
    ) : (
      dispatch
    );
  }
  const isSuperseded = transcriptWindow.supersededRowIds.has(projected.id);
  // A system message is the transcript's own row, drawn before the row renderer is asked: it has
  // no body, being a change in the run's condition laid on one line. Delegating it would render
  // it as an ordinary receipt.
  const systemMessage = transcriptWindow.systemMessageByRowId.get(projected.id);
  const content =
    systemMessage !== undefined ? (
      <SystemMessage
        systemMessage={systemMessage}
        // Read from the session's folds, not the row, so an opened summary stays open when its
        // row scrolls out of the drawn window and back.
        isSummaryOpen={props.openedSummaryRowIds.has(projected.id)}
        isBriefOpen={
          systemMessage.briefBy !== undefined &&
          props.openedSummaryRowIds.has(briefSummaryKey(projected.id))
        }
        onToggleSummary={props.toggleSummary}
      />
    ) : (
      <TranscriptFeedRow
        row={projected}
        isChanging={props.changingRowIds.has(projected.id)}
        isSuperseded={isSuperseded}
        // Read from the session's folds, not the row, so a folded call stays folded when it
        // scrolls out of the drawn window and back.
        density={densityFor(projected.id, props.foldedCallRowIds)}
        isOutputOpened={props.openedOutputRowIds.has(projected.id)}
        replyRowIds={transcriptWindow.replyRowIdsByFootRowId.get(projected.id)}
        renderTranscriptRow={props.renderTranscriptRow}
      />
    );
  const member = transcriptWindow.runGroupKeyByRowId.has(projected.id) ? (
    <div className="meridian-transcript-run-member">{content}</div>
  ) : (
    content
  );
  if (projected.kind !== "general" && projected.unseen !== undefined) {
    return (
      <>
        {member}
        <div className="meridian-transcript-feed__unseen">not in the agent's context</div>
      </>
    );
  }
  return member;
}
