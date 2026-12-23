import { OpenSettingsFile } from "#renderer/components/OpenSettingsFile/OpenSettingsFile.js";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { useContext, useId, useState } from "react";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";

import { isRunSettled } from "#renderer/lib/run-state.js";
import { parseInstant } from "#renderer/lib/instant.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { useSessionChildRunLinks } from "#renderer/store/session/hooks/useSessionChildRunLinks.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import { WaitingRowsContext } from "../../queue/waiting-rows.js";
import { LimitAction } from "./LimitAction.js";
import { ForkPrompt } from "../../rows/ForkPrompt.js";
import { ForkedFrom } from "./ForkedFrom.js";
import { GitCommitReference } from "./GitCommitReference.js";
import { SweptWorktree } from "./SweptWorktree.js";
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
          <span className="meridian-system-message__label">
            {systemMessage.label}
            {systemMessage.interruptedRunId !== undefined && sessionStore !== undefined ? (
              <RunningChildren sessionStore={sessionStore} message={systemMessage} />
            ) : null}
          </span>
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
        {systemMessage.freshSessionId !== undefined && (
          <OpenFreshSession sessionId={systemMessage.freshSessionId} />
        )}
        {systemMessage.sweptFrom === undefined ? null : (
          <SweptWorktree worktreeId={systemMessage.sweptFrom} />
        )}
        {systemMessage.limit === undefined ? null : (
          <LimitAction limit={systemMessage.limit} session={sessionStore} />
        )}
        {systemMessage.commit === undefined ? null : (
          <GitCommitReference commit={systemMessage.commit} />
        )}
        {systemMessage.command === undefined ? null : (
          <OpenProviderCommand request={systemMessage.command} />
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
      {systemMessage.aside === undefined ? null : <SideQuestion {...systemMessage.aside} />}
      {systemMessage.detail === undefined ? null : (
        <div className="meridian-system-message__detail">{systemMessage.detail}</div>
      )}
      {systemMessage.lastLines === undefined ? null : (
        <pre className="meridian-system-message__last-lines">{systemMessage.lastLines}</pre>
      )}
      {openSummary === undefined ? null : (
        <SystemMessageSummary id={summaryId} labelId={labelId} summary={openSummary} />
      )}
    </TranscriptRowLayout>
  );
}

function OpenFreshSession({ sessionId }: { readonly sessionId: string }): React.JSX.Element {
  const destinations = useSessionDestinations();
  return (
    <button
      type="button"
      className="meridian-clickable-word"
      onClick={() => destinations.openSession(sessionId)}
    >
      Open
    </button>
  );
}

// Read the shared tree only for visible interruptions. Children dispatched later, or before
// this turn started, do not belong to this row.
function RunningChildren({
  sessionStore,
  message,
}: {
  readonly sessionStore: SessionStore;
  readonly message: SystemMessageReading;
}): React.JSX.Element | null {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const links = useSessionChildRunLinks(sessionStore, () =>
    createChildRunLinks(bridge, sessionStore, clock, readChildRunLinks),
  );
  const children = usePushDrivenRead(links);
  if (children.kind !== "loaded") return null;
  const end = parseInstant(message.timestamp).epochMilliseconds;
  const start =
    message.turnStartedAt === undefined
      ? undefined
      : parseInstant(message.turnStartedAt).epochMilliseconds;
  const count = children.value.children.filter((child) => {
    const parent = child.kind === "run" ? child.parentRunId : child.runId;
    if (parent !== message.interruptedRunId || isRunSettled(child.state)) return false;
    const sent = parseInstant(child.head.startedAt).epochMilliseconds;
    return (
      sent !== undefined &&
      end !== undefined &&
      sent <= end &&
      (start === undefined || sent >= start)
    );
  }).length;
  return count === 0 ? null : (
    <>
      {" "}
      · {count} {count === 1 ? "sidekick" : "sidekicks"} still running
    </>
  );
}

function SideQuestion({
  sessionId,
  anchorCursor,
  question,
  answer,
}: NonNullable<SystemMessageReading["aside"]>): React.JSX.Element {
  const copy = useClipboardCopy({ text: answer });
  const [fork, setFork] = useState(false);
  return (
    <>
      <div className="meridian-system-message__aside">
        <div>{question}</div>
        <div>{answer}</div>
        <div className="meridian-system-message__actions">
          <CopyButton label="Copy" clipboardCopy={copy} />
          <button type="button" className="meridian-clickable-word" onClick={() => setFork(true)}>
            Fork
          </button>
        </div>
      </div>
      {fork ? (
        <ForkPrompt
          sessionId={sessionId}
          anchorCursor={anchorCursor}
          onCancel={() => setFork(false)}
        />
      ) : null}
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

function OpenProviderCommand({
  request,
}: {
  readonly request: ProviderPlaceRequest;
}): React.JSX.Element {
  const owner = useOwnerWindow();
  const destinations = useSessionDestinations();
  const { place } = request;
  return (
    <button
      className="meridian-clickable-word"
      type="button"
      onClick={() => destinations.openProviderCommand(owner, request)}
    >
      {place === undefined
        ? "Install"
        : place === "windows"
          ? "Install on Windows"
          : `Install in ${place.distro}`}
    </button>
  );
}
