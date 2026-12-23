import { OpenSettingsFile } from "#renderer/components/OpenSettingsFile/OpenSettingsFile.js";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { useContext, useId, useMemo, useState } from "react";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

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
import { FullBodyReadsContext } from "../../rows/full-body-reads.js";
import { type AgentHueAssignment } from "#renderer/styles/agent-hue.js";
import { briefSummaryKey } from "../content.js";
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
  readonly isBriefOpen?: boolean;
  /** Opens or closes the row's summary, by the row's id. */
  readonly onToggleSummary: (rowId: string, summaryKey?: string) => void;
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
      {systemMessage.briefBy === undefined ? null : (
        <HandOverBrief
          rowId={systemMessage.rowId}
          provider={systemMessage.briefBy}
          isOpen={props.isBriefOpen === true}
          onToggle={() =>
            onToggleSummary(systemMessage.rowId, briefSummaryKey(systemMessage.rowId))
          }
        />
      )}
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
          <SummaryButton
            label={systemMessage.label}
            labelId={labelId}
            summaryId={summaryId}
            isOpen={isSummaryOpen}
            onToggle={() => onToggleSummary(systemMessage.rowId)}
          />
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
        {systemMessage.signInAccount === undefined ? null : (
          <SignInAgain accountId={systemMessage.signInAccount} />
        )}
        {systemMessage.file === undefined ? null : <SettingsFileAction file={systemMessage.file} />}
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

function SummaryButton(props: {
  readonly label: string;
  readonly labelId: string;
  readonly summaryId: string;
  readonly isOpen: boolean;
  readonly onToggle: () => void;
}): React.JSX.Element {
  return (
    <button
      type="button"
      className="meridian-system-message__disclosure"
      aria-expanded={props.isOpen}
      aria-controls={props.isOpen ? props.summaryId : undefined}
      onClick={props.onToggle}
    >
      <Glyph name={props.isOpen ? "chevron-down" : "chevron-right"} />
      <span id={props.labelId} className="meridian-system-message__label">
        {props.label}
      </span>
    </button>
  );
}

function HandOverBrief(props: {
  readonly rowId: string;
  readonly provider: string;
  readonly isOpen: boolean;
  readonly onToggle: () => void;
}): React.JSX.Element {
  const labelId = useId();
  const summaryId = useId();
  return (
    <>
      <div className="meridian-system-message">
        <SummaryButton
          label={`Hand-over brief · ${props.provider}`}
          labelId={labelId}
          summaryId={summaryId}
          isOpen={props.isOpen}
          onToggle={props.onToggle}
        />
      </div>
      {props.isOpen ? (
        <div id={summaryId}>
          <BriefBody rowId={props.rowId} labelId={labelId} />
        </div>
      ) : null}
    </>
  );
}

// Keep the brief out of the transcript's searchable text. Only its open panel holds the body.
function BriefBody({
  rowId,
  labelId,
}: {
  readonly rowId: string;
  readonly labelId: string;
}): React.JSX.Element {
  const reads = useContext(FullBodyReadsContext);
  const clock = useClock();
  const request = useMemo(
    () => reads && ((signal: AbortSignal) => reads.readFullBody(rowId, signal)),
    [reads, rowId],
  );
  const { reply, retry } = useDaemonRead(request);
  const unavailable = <span>The hand-over brief is unavailable on this device.</span>;
  if (reads === undefined) return unavailable;
  if (reply === undefined) {
    return <LoadingNotice clock={clock} placement="block" title="Loading hand-over brief…" />;
  }
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail="Couldn't load the hand-over brief"
        onTryAgain={retry}
      />
    );
  }
  return reply.value.status === "unavailable" ? (
    unavailable
  ) : (
    <SystemMessageSummary labelId={labelId} summary={reply.value.body} />
  );
}

function SettingsFileAction({
  file,
}: {
  readonly file: NonNullable<SystemMessageReading["file"]>;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  return <OpenSettingsFile onOpen={() => bridge.native.openInEditor(file.ref, file.line)} />;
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
  readonly id?: string;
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

function SignInAgain({
  accountId,
}: {
  readonly accountId: NonNullable<SystemMessageReading["signInAccount"]>;
}): React.JSX.Element {
  const owner = useOwnerWindow();
  const destinations = useSessionDestinations();
  return (
    <TryAgainButton
      word="Sign in again"
      onPress={() => destinations.openProviderSignIn(owner, accountId)}
    />
  );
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
