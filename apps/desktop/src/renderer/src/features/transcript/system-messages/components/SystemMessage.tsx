import { CONVERSION_NOTE_LABEL } from "@ai-sidekicks/contracts/transcript/search";
import { ConversionFiles } from "./ConversionFiles.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { OpenSettingsFile } from "#renderer/components/OpenSettingsFile/OpenSettingsFile.js";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useRelatedSession } from "#renderer/registries/screens/hooks/useRelatedSessions.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { useContext, useId, useState } from "react";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";

import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import { WaitingRowsContext } from "../../queue/waiting-rows.js";
import { ReviewerDecision } from "../../rows/ReviewerDecision.js";
import { RequestLink } from "../../rows/RequestLink.js";
import { LowerCreditActions } from "./LowerCreditActions.js";
import { UsageActions } from "./UsageActions.js";
import { LimitAction } from "./LimitAction.js";
import { TurnRetry } from "./TurnRetry.js";
import { ForkPrompt } from "../../rows/ForkPrompt.js";
import { ForkedFrom } from "./ForkedFrom.js";
import { GitCommitReference } from "./GitCommitReference.js";
import { SweptWorktree } from "./SweptWorktree.js";
import { FolderRecovery } from "./FolderRecovery.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useVisibleFlowHeight } from "#renderer/components/TranscriptBodyViewport/hooks/useVisibleFlowHeight.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { TranscriptRowLayout } from "../../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { TranscriptTime } from "../../components/TranscriptTime/TranscriptTime.js";
import { flowCutHeightPx } from "../../rows/bodies/flow-cut.js";
import { FullBody } from "../../rows/bodies/FullBody.js";
import { briefSummaryKey, hasSummary } from "../content.js";
import { SYSTEM_MESSAGE_BINDINGS } from "../kinds.js";
import { type SystemMessageReading } from "../classifier.js";

import "./SystemMessage.css";

/** Props for `SystemMessage`. */
export interface SystemMessageProps {
  readonly systemMessage: SystemMessageReading;
  readonly failures?: SentMessages;
  /** Whether the row's summary is open under it; held by the feed, so it outlives the row. */
  readonly isSummaryOpen: boolean;
  readonly isBriefOpen?: boolean;
  /** Opens or closes the row's summary, by the row's id. */
  readonly onToggleSummary: (rowId: string, summaryKey?: string) => void;
}

/** A conversation event with its explanation, file action or expandable summary. */
export function SystemMessage(props: SystemMessageProps): React.JSX.Element {
  const { openInEditor } = usePlatformBridge().native;
  const { systemMessage, onToggleSummary } = props;
  const waiting = useContext(WaitingRowsContext);
  const sessionStore = waiting?.sessionStore;
  const messages = props.failures ?? sessionStore?.sentMessages;
  const failure =
    systemMessage.kind === "send-failed"
      ? messages?.snapshot().find((entry) => entry.key === systemMessage.rowId)
      : undefined;
  const binding = SYSTEM_MESSAGE_BINDINGS[systemMessage.kind];
  const labelId = useId();
  const summaryId = useId();
  const { summary, conversion } = systemMessage;
  const expandable = hasSummary(systemMessage);
  const isSummaryOpen = expandable && props.isSummaryOpen;
  return (
    <TranscriptRowLayout>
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
      <div className="meridian-system-message__line">
        <div
          className="meridian-system-message"
          data-tone={systemMessage.failed ? "caution" : binding.tone}
        >
          {systemMessage.block !== undefined ? (
            <ReviewerDecision block={systemMessage.block} />
          ) : systemMessage.parent !== undefined ? (
            <ForkedFrom
              sessionId={sessionStore?.sessionId}
              parent={systemMessage.parent}
              label={systemMessage.label}
            />
          ) : systemMessage.request !== undefined ? (
            <RequestLink request={systemMessage.request} label={systemMessage.label} />
          ) : !expandable ? (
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
            <OpenFreshSession
              sessionId={sessionStore?.sessionId}
              freshSessionId={systemMessage.freshSessionId}
            />
          )}
          {systemMessage.sweptFrom === undefined ? null : (
            <SweptWorktree worktreeId={systemMessage.sweptFrom} />
          )}
          {systemMessage.limit === undefined ? null : (
            <LimitAction limit={systemMessage.limit} session={sessionStore} />
          )}
          {systemMessage.retry && sessionStore && waiting ? (
            <TurnRetry
              key={systemMessage.rowId}
              retry={systemMessage.retry}
              session={sessionStore}
              waiting={waiting}
            />
          ) : null}
          {systemMessage.commit === undefined ? null : (
            <GitCommitReference commit={systemMessage.commit} />
          )}
          {systemMessage.command === undefined ? null : (
            <OpenProviderCommand request={systemMessage.command} />
          )}
          {systemMessage.signInAccount === undefined ? null : (
            <SignInAgain accountId={systemMessage.signInAccount} />
          )}
          {systemMessage.file === undefined ? null : (
            <OpenSettingsFile
              openInEditor={openInEditor}
              file={systemMessage.file.ref}
              line={systemMessage.file.line}
            />
          )}
          {failure?.kind === "failed" && failure.folder !== undefined && messages !== undefined ? (
            <FolderRecovery
              rowKey={failure.key}
              folder={failure.folder}
              sessionStore={sessionStore}
              messages={messages}
            />
          ) : null}{" "}
          <TranscriptTime instant={systemMessage.timestamp} />
        </div>
      </div>
      {systemMessage.aside === undefined ? null : <SideQuestion {...systemMessage.aside} />}
      {systemMessage.detail === undefined ? null : (
        <div className="meridian-system-message__detail">{systemMessage.detail}</div>
      )}
      {systemMessage.lowerCredit && (
        <LowerCreditActions key={systemMessage.rowId} offer={systemMessage.lowerCredit} />
      )}
      {systemMessage.usage && (
        <UsageActions key={systemMessage.rowId} event={systemMessage.usage} />
      )}
      {systemMessage.lastLines === undefined ? null : (
        <pre className="meridian-system-message__last-lines">{systemMessage.lastLines}</pre>
      )}
      {isSummaryOpen && (
        <SystemMessageSummary id={summaryId} labelId={labelId}>
          {conversion ? (
            <ConversionFiles key={systemMessage.rowId} sessionId={conversion.sessionId} />
          ) : (
            <span>{summary}</span>
          )}
        </SystemMessageSummary>
      )}
      {conversion?.note !== undefined && (
        <>
          <div className="meridian-system-message__line">
            <div className="meridian-system-message" data-tone="quiet">
              <span className="meridian-system-message__label">{CONVERSION_NOTE_LABEL}</span>
            </div>
          </div>
          <div className="meridian-system-message__detail">{conversion.note}</div>
        </>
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
      data-copy-as-text=""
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
          <FullBody rowId={props.rowId} name="hand-over brief">
            {(summary) => (
              <SystemMessageSummary labelId={labelId}>
                <span>{summary}</span>
              </SystemMessageSummary>
            )}
          </FullBody>
        </div>
      ) : null}
    </>
  );
}

function OpenFreshSession({
  sessionId,
  freshSessionId,
}: {
  readonly sessionId: string | undefined;
  readonly freshSessionId: string;
}): React.JSX.Element | null {
  const { open } = useRelatedSession(sessionId, freshSessionId);
  if (!open) return null;
  return (
    <button type="button" className="meridian-clickable-word" onClick={open}>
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
  const locked = useConversationLock() !== undefined;
  const copy = useClipboardCopy({ text: answer });
  const [fork, setFork] = useState(false);
  return (
    <>
      <div className="meridian-system-message__aside">
        <div>{question}</div>
        <div>{answer}</div>
        <div className="meridian-system-message__actions">
          <CopyButton look="action" label="Copy" clipboardCopy={copy} />
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={locked}
            onClick={() => setFork(true)}
          >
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
 * The disclosure contents, as plain text with its line breaks kept, in a panel cut
 * at the share of the visible flow a call's output is cut at, which scrolls inside itself.
 */
function SystemMessageSummary(props: {
  readonly id?: string;
  readonly labelId: string;
  readonly children: React.JSX.Element;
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
      {props.children}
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
  const destinations = useSessionDestinations();
  return (
    <TryAgainButton
      word="Sign in again"
      onPress={() => destinations.openProviderSignIn(accountId)}
    />
  );
}

function OpenProviderCommand({
  request,
}: {
  readonly request: ProviderPlaceRequest;
}): React.JSX.Element {
  const destinations = useSessionDestinations();
  const { place } = request;
  return (
    <button
      className="meridian-clickable-word"
      type="button"
      onClick={() => destinations.openProviderCommand(request)}
    >
      {place === undefined
        ? "Install"
        : place === "windows"
          ? "Install on Windows"
          : `Install in ${place.distro}`}
    </button>
  );
}
