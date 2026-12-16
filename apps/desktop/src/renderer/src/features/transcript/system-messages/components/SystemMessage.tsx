// The system message, drawn: one line across the transcript naming the act, never the actor, and
// under a turn a provider process's end cut, the last lines it printed. A row with a summary, such
// as a compaction's, is a press that opens the summary under it in a capped panel that scrolls
// inside itself, and closes it again; a row with none has nothing to press. The feed dispatches a
// system message here before the row renderer, which draws row bodies; a system message has only
// the words its classifier read.

import { useContext, useId } from "react";

import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import { WaitingRowsContext } from "../../queue/waiting-rows.js";
import { FolderRecovery } from "./FolderRecovery.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useVisibleFlowHeight } from "#renderer/components/TranscriptBodyViewport/hooks/useVisibleFlowHeight.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import {
  TranscriptRowLayout,
  hueStepOf,
} from "../../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { flowCutHeightPx } from "../../rows/bodies/flow-cut.js";
import { type AgentHueAssignment } from "#renderer/styles/agent-hue.js";
import { SYSTEM_MESSAGE_BINDINGS } from "../kinds.js";
import { type SystemMessageReading } from "../classifier.js";

import "./SystemMessage.css";

/** Props for `SystemMessage`. */
export interface SystemMessageProps {
  readonly systemMessage: SystemMessageReading;
  readonly failures?: SentMessages;
  /** The actor's allocated hue, or `undefined` on an unattributed row. */
  readonly agentHue?: AgentHueAssignment | undefined;
  /** Whether the row's summary is open under it; held by the feed, so it outlives the row. */
  readonly isSummaryOpen: boolean;
  /** Opens or closes the row's summary, by the row's id. */
  readonly onToggleSummary: (rowId: string) => void;
}

/**
 * One system message, on one line, over the last lines a dead provider process printed, or over
 * its summary once a press opened it.
 */
export function SystemMessage(props: SystemMessageProps): React.JSX.Element {
  const { systemMessage, onToggleSummary } = props;
  const sessionStore = useContext(WaitingRowsContext)?.sessionStore;
  const messages = props.failures ?? sessionStore?.sentMessages;
  const failure =
    systemMessage.kind === "send-failed"
      ? messages?.snapshot().find((entry) => entry.key === systemMessage.rowId)
      : undefined;
  const binding = SYSTEM_MESSAGE_BINDINGS[systemMessage.kind];
  const labelId = useId();
  const summaryId = useId();
  const { summary } = systemMessage;
  const openSummary = props.isSummaryOpen ? summary : undefined;
  const isSummaryOpen = openSummary !== undefined;
  return (
    <TranscriptRowLayout
      agentHueStep={hueStepOf(props.agentHue)}
      occurredAtIso={systemMessage.timestamp}
    >
      <div
        className={
          binding.isCaution
            ? "meridian-system-message meridian-system-message--caution"
            : "meridian-system-message"
        }
      >
        {summary === undefined ? (
          <span className="meridian-system-message__label">{systemMessage.label}</span>
        ) : (
          // The label is the button's name; the chevron carries no words of its own.
          <button
            type="button"
            className="meridian-system-message__disclosure"
            aria-expanded={isSummaryOpen}
            aria-controls={isSummaryOpen ? summaryId : undefined}
            onClick={() => {
              onToggleSummary(systemMessage.rowId);
            }}
          >
            <Glyph name={isSummaryOpen ? "chevron-down" : "chevron-right"} />
            <span id={labelId} className="meridian-system-message__label">
              {systemMessage.label}
            </span>
          </button>
        )}
        {failure?.kind === "failed" && failure.folder !== undefined && messages !== undefined ? (
          <FolderRecovery
            rowKey={failure.key}
            folder={failure.folder}
            sessionStore={sessionStore}
            messages={messages}
          />
        ) : null}
      </div>
      {systemMessage.lastLines === undefined ? null : (
        <pre className="meridian-system-message__last-lines">{systemMessage.lastLines}</pre>
      )}
      {openSummary === undefined ? null : (
        <SystemMessageSummary id={summaryId} labelId={labelId} summary={openSummary} />
      )}
    </TranscriptRowLayout>
  );
}

/**
 * The summary in the provider's own words, as plain text with its line breaks kept, in a panel cut
 * at the share of the visible flow a call's output is cut at, which scrolls inside itself.
 */
function SystemMessageSummary(props: {
  readonly id: string;
  readonly labelId: string;
  readonly summary: string;
}): React.JSX.Element {
  const scrollbarRef = useDrawOverlayScrollbar<HTMLDivElement>(undefined, {
    start: "on-first-interaction",
  });
  const flowHeightPx = useVisibleFlowHeight(null);
  return (
    // A tab stop named by the row's label, so a keyboard alone can scroll text that holds nothing
    // focusable; a group rather than a region, so a conversation's summaries add no landmarks.
    <div
      id={props.id}
      ref={scrollbarRef}
      className="meridian-system-message__summary meridian-focus-inset"
      style={flowHeightPx === undefined ? undefined : summaryHeightOf(flowHeightPx)}
      tabIndex={0}
      role="group"
      aria-labelledby={props.labelId}
    >
      {/* An element, not bare text: React writes a lone text child through `textContent`, which
          would delete the scrollbar drawn inside the box. */}
      <span>{props.summary}</span>
    </div>
  );
}

/** Carries the panel's cut, before it rounds down to whole lines, into its sheet. */
interface SummaryHeight extends React.CSSProperties {
  readonly "--meridian-system-message-summary-height": string;
}

function summaryHeightOf(flowHeightPx: number): SummaryHeight {
  return {
    "--meridian-system-message-summary-height": `${String(flowCutHeightPx(flowHeightPx))}px`,
  };
}
