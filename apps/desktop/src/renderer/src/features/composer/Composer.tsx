// The composer host: the region, and the palette's replace question, the attachment strip, the
// draft line with Send, the command list, the toolbar with its chips and Attach, and the strip
// under it, mounted in that order. It owns the provider-command enumeration holder and hands it to
// the command list, whose enumeration is read live and never cached; it follows and saves the
// session's held draft, whose words land in the line and whose skill picks and staged files ride
// with them; it follows the session's context reading, which `/compact` waits on; it holds the one
// send controller, with the commands the line runs, which Send draws and the command list sends a
// picked row's line through; it holds the lead's run controls, which `Send now` acts through and a
// child that alone follows the lead's run contributes to the palette; and it answers Ctrl+B for its
// session.

import { useCallback, useContext, useMemo, useRef, useSyncExternalStore } from "react";

import {
  type ComposerProps,
  type DraftComposerProps,
} from "#renderer/registries/composer/registry.js";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { type SubjectScopedDisposal } from "#renderer/lib/subject-scoped/disposal.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { ComposerAttachmentStrip } from "./attachments/components/ComposerAttachmentStrip.js";
import { useComposerStaging } from "./attachments/hooks/useComposerStaging.js";
import { SessionLeadChips } from "./chips/components/SessionLeadChips.js";
import { ToolServersChip } from "./chips/components/ToolServersChip.js";
import { readComposerCommands } from "./command-list/registry-view.js";
import { ComposerStrip } from "./strip/components/ComposerStrip.js";
import { WorkspaceChip } from "./strip/components/WorkspaceChip.js";
import { ComposerToolbar } from "./components/ComposerToolbar.js";
import { CommandList } from "./command-list/components/CommandList.js";
import { useComposerCommandLineHandlers } from "./command-list/hooks/useComposerCommandLineHandlers.js";
import { ProviderCommandEnumeration } from "./command-list/provider/enumeration.js";
import { WorkflowStartPrefillQuestion } from "./command-list/workflow/components/WorkflowStartPrefillQuestion.js";
import { useWorkflowStartPrefill } from "./command-list/workflow/hooks/useWorkflowStartPrefill.js";
import { workflowStartOperationsOver } from "./command-list/workflow/start-from-line.js";
import { composerDraftKey } from "./draft-line/draft-key.js";
import { useCarryComposerChromeHeight } from "./hooks/useCarryComposerChromeHeight.js";
import { useFollowedSessionContext } from "./hooks/useFollowedSessionContext.js";
import { useHeldDraft } from "./hooks/useHeldDraft.js";
import { useMoveToBackground } from "./hooks/useMoveToBackground.js";
import { DraftLine, MessageLine } from "./draft-line/components/DraftLine.js";
import { SendButton } from "./draft-line/components/SendButton.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  draftLineCaretIn,
  useComposerSendController,
} from "./draft-line/hooks/useComposerSendController.js";
import { sendCallsOver } from "./draft-line/send/dispatch.js";
import { LeadRunControlCommands } from "./run/controls/components/LeadRunControlCommands.js";
import { useLeadRunControls } from "./run/controls/hooks/useLeadRunControls.js";
import { useServeComposerRequests } from "./hooks/useServeComposerRequests.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useComposerDraftText } from "./hooks/useComposerDraftText.js";
import { SendIconButton } from "./components/SendIconButton.js";
import { ComposerMeterStrip } from "./components/ComposerMeterStrip.js";
import {
  firstComposition,
  sendFirstMessage,
  type FirstComposition,
} from "./draft-line/send/first.js";
import { useSendOnEnter } from "./draft-line/hooks/useSendOnEnter.js";
import "./Composer.css";

/** Module-level so the resource holder is handed a stable opener. */
function openEnumeration(): ProviderCommandEnumeration {
  return new ProviderCommandEnumeration();
}

/**
 * Releases the enumeration without ending it: `close()` supersedes any outstanding read and a
 * later `open()` reads again, so there is no closed state to report. Module-level so hook
 * dependency lists see one identity.
 */
const enumerationDisposal: SubjectScopedDisposal<ProviderCommandEnumeration> = {
  release: (enumeration: ProviderCommandEnumeration): void => {
    enumeration.close();
  },
};

/** The composer for one session. */
export function MessageComposer(props: ComposerProps): React.JSX.Element {
  const regionRef = useRef<HTMLElement | null>(null);
  const draftScrollerRef = useRef<HTMLDivElement | null>(null);
  useCarryComposerChromeHeight(regionRef, draftScrollerRef);
  // One holder per addressed composer, never shared across sessions (the enumeration is not
  // cached). It survives a bridge swap under the same session: the holder's key compares the
  // bridge by identity, so a replaced bridge re-reads instead of serving the old catalog. Held as
  // a resource, not a `useMemo`: React may discard a memoized value and re-run the factory, which
  // would leave a holder with an open read that nothing ever closes.
  const { value: commandEnumeration } = useSubjectScopedResource<ProviderCommandEnumeration>(
    props.sessionStore,
    props.sessionStore.sessionId,
    openEnumeration,
    enumerationDisposal,
  );
  // The palette entry that types the command word onto this composer's line, and the question
  // it asks above the draft before replacing unsent words.
  const draftKey = composerDraftKey(props.sessionStore.sessionId);
  const prefillPrompt = useWorkflowStartPrefill({ draftStore: props.draftStore, draftKey });
  const {
    heldDraft,
    reading,
    staging: files,
  } = useHeldDraft(props.bridge, props.sessionStore, props.draftStore);
  const backgroundRefusal = useMoveToBackground(props.bridge, props.sessionStore);
  // One follow of the session's context reading for every part of the composer that reads it.
  const sessionContext = useFollowedSessionContext(props.bridge, props.sessionStore.sessionId);
  const leadRunControls = useLeadRunControls(props.bridge, props.sessionStore);
  const clock = useClock();
  const lineCaret = useMemo(() => draftLineCaretIn(regionRef, clock), [clock]);
  useServeComposerRequests(
    props.sessionStore,
    props.draftStore,
    heldDraft,
    leadRunControls.sendNow,
    lineCaret,
    files,
  );
  const sendCalls = useMemo(() => sendCallsOver(props.bridge), [props.bridge]);
  const workflowStartOperations = useMemo(
    () => workflowStartOperationsOver(props.bridge),
    [props.bridge],
  );
  const commandLineHandlers = useComposerCommandLineHandlers({
    bridge: props.bridge,
    sessionId: props.sessionStore.sessionId,
    workflowStartOperations,
    sessionContext,
  });
  const wireSessionId = readSessionId(props.sessionStore.sessionId);
  const staging = useComposerStaging(props.bridge, files, regionRef);
  const sendController = useComposerSendController({
    ...props,
    calls: sendCalls,
    staging: files,
    commandLineHandlers,
    heldDraft,
    lineCaret,
  });
  return (
    <section className="meridian-composer" aria-label="Message composer" ref={regionRef}>
      <LeadRunControlCommands
        sessionStore={props.sessionStore}
        dispatchState={leadRunControls.dispatchState}
      />
      <WorkflowStartPrefillQuestion prompt={prefillPrompt} />
      {staging === undefined ? null : (
        <ComposerAttachmentStrip
          sessionStore={props.sessionStore}
          files={reading.files}
          staging={staging.staging}
          snapshot={staging.snapshot}
          isDraggingFiles={staging.isDraggingFiles}
        />
      )}
      <DraftLine
        {...props}
        scrollerRef={draftScrollerRef}
        send={
          <SendButton
            {...props}
            hasPendingFiles={(staging?.snapshot.pending.length ?? 0) > 0}
            controller={sendController}
            heldDraft={heldDraft}
            region={regionRef}
          />
        }
      />
      {reading.saveRefusal === undefined ? null : <InlineRefusal {...reading.saveRefusal} />}
      {backgroundRefusal === undefined ? null : <InlineRefusal {...backgroundRefusal} />}
      <CommandList
        {...props}
        region={regionRef}
        commandEnumeration={commandEnumeration}
        heldDraft={heldDraft}
        commandLineHandlers={commandLineHandlers}
        sendLine={sendController.send}
      />
      {wireSessionId === undefined || staging === undefined ? (
        <ComposerToolbar {...props} sessionContext={sessionContext} />
      ) : (
        <>
          <SessionLeadChips
            sessionStore={props.sessionStore}
            bridge={props.bridge}
            sessionId={wireSessionId}
            heldDraft={heldDraft}
            frameStore={props.frameStore}
          >
            {(chips, boundPercent) => (
              <ComposerToolbar
                boundPercent={boundPercent}
                {...props}
                sessionContext={sessionContext}
                chips={
                  <>
                    {chips}
                    <ToolServersChip
                      bridge={props.bridge}
                      sessionId={wireSessionId}
                      frameStore={props.frameStore}
                    />
                  </>
                }
                attach={<AttachButton pickFiles={staging.pickFiles} />}
              />
            )}
          </SessionLeadChips>
          <ComposerStrip
            key={wireSessionId}
            bridge={props.bridge}
            sessionStore={props.sessionStore}
            sessionId={wireSessionId}
            openDetails={() => {
              readComposerCommands(props.route).invoke("paneLayout.openInspector");
            }}
            openSidekicks={() => {
              props.frameStore.paneOpenRequests.request({
                sessionId: props.sessionStore.sessionId,
                address: { kind: "agents" },
              });
            }}
          />
        </>
      )}
    </section>
  );
}

/** The composer before the first send. Only the picked view owns its files and line. */
export function DraftComposer(props: DraftComposerProps): React.JSX.Element | null {
  const composition = firstComposition(props);
  return composition === undefined ? null : <FirstMessage {...props} composition={composition} />;
}

function FirstMessage(
  props: DraftComposerProps & { readonly composition: FirstComposition },
): React.JSX.Element {
  const region = useRef<HTMLElement | null>(null);
  const scroller = useRef<HTMLDivElement | null>(null);
  useCarryComposerChromeHeight(region, scroller);
  const clock = useClock();
  const lineCaret = useMemo(() => draftLineCaretIn(region, clock), [clock]);
  const { composition, draftId, draftStore, projectName } = props;
  const { messages } = composition;
  const entries = useSyncExternalStore(messages.subscribe, messages.snapshot);
  const sending = entries.some((entry) => entry.kind === "sent");
  const staging = useComposerStaging(props.bridge, composition.staging, region);
  const sections = useContext(ProviderSectionsContext)?.state;
  const send = useCallback(
    () =>
      sendFirstMessage(props, composition, lineCaret, clock, (provider) =>
        sections?.status === "served"
          ? sections.sections.find((section) => section.provider === provider)?.name
          : undefined,
      ),
    [props, composition, lineCaret, clock, sections],
  );
  useSendOnEnter(region, send);
  const draft = useComposerDraftText(draftStore, draftId);
  return (
    <section className="meridian-composer" aria-label="Message composer" ref={region}>
      {staging === undefined ? null : <ComposerAttachmentStrip files={[]} {...staging} />}
      <MessageLine
        draftKey={draftId}
        draftStore={draftStore}
        shape={projectName === undefined ? "chat" : "project"}
        scrollerRef={scroller}
        send={
          <SendIconButton
            type="button"
            size="regular"
            isEmpty={
              draft.text.trim().length === 0 && (staging?.snapshot.pending.length ?? 0) === 0
            }
            isSending={sending}
            isDisabled={props.start === undefined}
            onPress={() => {
              void send();
            }}
          />
        }
      />
      <ComposerMeterStrip
        contextReading={undefined}
        boundPercent={props.boundPercent}
        chips={props.controls}
        attach={staging === undefined ? null : <AttachButton pickFiles={staging.pickFiles} />}
      />
      <div className="meridian-composer-strip">
        <WorkspaceChip projectName={projectName} />
      </div>
    </section>
  );
}

function AttachButton({ pickFiles }: { readonly pickFiles: () => void }): React.JSX.Element {
  return (
    <button
      type="button"
      className="meridian-composer__attach"
      aria-label="Attach"
      onClick={pickFiles}
    >
      <Glyph name="paperclip" />
    </button>
  );
}
