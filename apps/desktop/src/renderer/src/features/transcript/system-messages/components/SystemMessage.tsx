import { useContext, useId, useState } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import { WaitingRowsContext } from "../../queue/waiting-rows.js";
import { LimitAction } from "./LimitAction.js";
import { ForkedFrom } from "./ForkedFrom.js";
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

/** A conversation event with its explanation, file action or expandable summary. */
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
        className="meridian-system-message"
        data-tone={binding.tone}
        data-has-detail={systemMessage.detail !== undefined || undefined}
      >
        {systemMessage.parent !== undefined ? (
          <ForkedFrom parent={systemMessage.parent} label={systemMessage.label} />
        ) : summary === undefined ? (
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
        {systemMessage.limit === undefined ? null : (
          <LimitAction limit={systemMessage.limit} session={sessionStore} />
        )}
        {systemMessage.file === undefined ? null : <OpenSettingsFile file={systemMessage.file} />}
        {failure?.kind === "failed" && failure.folder !== undefined && messages !== undefined ? (
          <FolderRecovery
            rowKey={failure.key}
            folder={failure.folder}
            sessionStore={sessionStore}
            messages={messages}
          />
        ) : null}
      </div>
      {systemMessage.detail === undefined ? null : <div>{systemMessage.detail}</div>}
      {systemMessage.lastLines === undefined ? null : (
        <pre className="meridian-system-message__last-lines">{systemMessage.lastLines}</pre>
      )}
      {openSummary === undefined ? null : (
        <SystemMessageSummary id={summaryId} labelId={labelId} summary={openSummary} />
      )}
    </TranscriptRowLayout>
  );
}

function OpenSettingsFile({
  file,
}: {
  readonly file: NonNullable<SystemMessageReading["file"]>;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const [isOpening, setIsOpening] = useState(false);
  const [failure, setFailure] = useState<string>();
  async function openFile(): Promise<void> {
    setIsOpening(true);
    setFailure(undefined);
    try {
      await bridge.native.openInEditor(file.ref, file.line);
    } catch (error) {
      const refusal = coerceToRefusal(error, "transcript", "file-not-opened");
      setFailure(refusedActWords("open the file", refusal));
    } finally {
      setIsOpening(false);
    }
  }
  return (
    <>
      {" · "}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={isOpening}
        onClick={() => void openFile()}
      >
        Open the file
      </button>
      {failure === undefined ? null : (
        <AnnouncedLine element="span" words={failure} politeness="assertive" />
      )}
    </>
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
