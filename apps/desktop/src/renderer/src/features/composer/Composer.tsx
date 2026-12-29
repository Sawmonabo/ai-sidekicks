// Send, the command list and the draft share one controller for the addressed session.

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { terminalStatus } from "#renderer/lib/conversation-status.js";
import { isElement } from "@floating-ui/utils/dom";
import { useCallback, useContext, useMemo, useRef, useState, useSyncExternalStore } from "react";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { DraftEntry } from "#renderer/store/drafts.js";

import {
  type ComposerProps,
  type ScratchControlProps,
  type DraftComposerProps,
} from "#renderer/registries/composer/registry.js";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { type SubjectScopedDisposal } from "#renderer/lib/subject-scoped/disposal.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CloudMessageOptions } from "./cloud/CloudMessageOptions.js";
import { useCloudMessage } from "./cloud/hooks/useCloudMessage.js";
import { ComposerAttachmentStrip } from "./attachments/components/ComposerAttachmentStrip.js";
import { hasMissingFiles } from "./held-draft/files.js";
import { useComposerStaging } from "./attachments/hooks/useComposerStaging.js";
import { PlanCard } from "./plan/PlanCard.js";
import { SessionLeadChips, SessionLeadProvider } from "./chips/components/SessionLeadChips.js";
import { ToolServersChip } from "./chips/components/ToolServersChip.js";
import { inspectFromComposer } from "./command-list/registry-view.js";
import { ComposerStrip } from "./strip/components/ComposerStrip.js";
import { WorkspaceChip } from "./strip/components/WorkspaceChip.js";
import { RewindMenu } from "./rewind/RewindMenu.js";
import { ComposerToolbar } from "./components/ComposerToolbar.js";
import {
  ComposerControlsContext,
  useComposerControls,
} from "#renderer/hooks/useComposerControls.js";
import { commandScope, resolveCommand } from "./command-list/console/recognizer.js";
import { firstLineRefusal } from "./command-list/console/executor.js";
import { applyComposerControl, applySpeedCommand } from "./command-list/console/lead.js";
import { readSlashCommandName, splitFirstWord } from "./slash-command-syntax.js";
import { CommandChoices, CommandList } from "./command-list/components/CommandList.js";
import { GoalEditorDialog } from "./command-list/components/GoalEditorDialog.js";
import { useComposerCommandLineHandlers } from "./command-list/hooks/useComposerCommandLineHandlers.js";
import { ProviderCommandEnumeration } from "./command-list/provider/enumeration.js";
import { WorkflowRepositoryQuestion } from "./command-list/workflow/components/WorkflowRepositoryQuestion.js";
import { WorkflowStartPrefillQuestion } from "./command-list/workflow/components/WorkflowStartPrefillQuestion.js";
import { useWorkflowStartPrefill } from "./command-list/workflow/hooks/useWorkflowStartPrefill.js";
import { workflowStartOperationsOver } from "./command-list/workflow/start-from-line.js";
import { draftLineIn } from "./draft-line/caret.js";
import { composerDraftKey } from "./draft-line/draft-key.js";
import { useCarryComposerChromeHeight } from "./hooks/useCarryComposerChromeHeight.js";
import { useControlCommands } from "./hooks/useControlCommands.js";
import { useFollowedSessionContext } from "./hooks/useFollowedSessionContext.js";
import { useHeldDraft } from "./hooks/useHeldDraft.js";
import { useMoveToBackground } from "./hooks/useMoveToBackground.js";
import { VoiceStrip } from "./voice/components/VoiceStrip.js";
import { DraftLine, MessageLine } from "./draft-line/components/DraftLine.js";
import { SendButton } from "./draft-line/components/SendButton.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  draftLineCaretIn,
  useComposerSendController,
} from "./draft-line/hooks/useComposerSendController.js";
import { sendCallsOver } from "./draft-line/send/dispatch.js";
import { LeadWorkingLine } from "./components/LeadWorkingLine.js";
import { WorktreeSetupLine } from "./components/WorktreeSetupLine.js";
import { QueuedAnswer } from "./question-card/QueuedQuestions.js";
import { SessionPrompts } from "./question-card/SessionQuestions.js";
import { RecoveryQuestion } from "./run/RecoveryQuestion.js";
import { useRunNotices } from "./run/hooks/useRunNotices.js";
import { LeadRunControlCommands } from "./run/controls/components/LeadRunControlCommands.js";
import { ScratchControls } from "./run/controls/components/ScratchControls.js";
import {
  useLeadRunControls,
  type LeadRunControls,
} from "./run/controls/hooks/useLeadRunControls.js";
import { useServeComposerRequests } from "./hooks/useServeComposerRequests.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useComposerDraft } from "./hooks/useComposerDraft.js";
import { SendIconButton } from "./components/SendIconButton.js";
import { ComposerMeterStrip } from "./components/ComposerMeterStrip.js";
import {
  firstComposition,
  sendFirstMessage,
  type FirstComposition,
} from "./draft-line/send/first.js";
import { useSendKeybinding } from "./draft-line/hooks/useSendKeybinding.js";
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
export function MessageComposer(
  props: ComposerProps & { readonly scratch?: ScratchControlProps },
): React.JSX.Element {
  const regionRef = useRef<HTMLElement | null>(null);
  const leadRunControls = useLeadRunControls(props.bridge, props.sessionStore);
  const clock = useClock();
  const lineCaret = useMemo(() => draftLineCaretIn(regionRef, clock), [clock]);
  const regular = useHeldDraft(props.bridge, props.sessionStore, props.draftStore);
  const editor = useServeComposerRequests(
    props.sessionStore,
    props.draftStore,
    regular.heldDraft,
    leadRunControls.sendNow,
    lineCaret,
    regular.staging,
  );
  const body = (
    <ComposerBody
      composer={props}
      {...{ regionRef, regular, editor, lineCaret, leadRunControls }}
    />
  );
  const composer =
    props.scratch === undefined ? (
      body
    ) : (
      <ScratchControls
        {...props.scratch}
        dispatchState={leadRunControls.dispatchState}
        needsLine={
          editor !== undefined ||
          leadRunControls.returning !== undefined ||
          (regular.reading.extras.attachments?.length ?? 0) !== 0 ||
          regular.reading.saveRefusal !== undefined
        }
      >
        {body}
      </ScratchControls>
    );
  return (
    <>
      {composer}
      <GoalEditorDialog bridge={props.bridge} session={props.sessionStore} />
    </>
  );
}

/** The composer before the first send. Only the picked view owns its files and line. */
export function DraftComposer(props: DraftComposerProps): React.JSX.Element | null {
  const composition = firstComposition(props);
  return composition === undefined ? null : <FirstMessage {...props} composition={composition} />;
}

function ComposerBody({
  composer: props,
  regionRef,
  regular,
  editor,
  lineCaret,
  leadRunControls,
}: {
  readonly composer: ComposerProps;
  readonly regionRef: React.RefObject<HTMLElement | null>;
  readonly regular: ReturnType<typeof useHeldDraft>;
  readonly editor: ReturnType<typeof useServeComposerRequests>;
  readonly lineCaret: ReturnType<typeof draftLineCaretIn>;
  readonly leadRunControls: LeadRunControls;
}): React.JSX.Element {
  const lock = useConversationLock();
  const locked = lock !== undefined;
  const notice =
    lock?.writer === "external"
      ? `Exit Claude in the terminal to resume here · ${terminalStatus(lock)}`
      : undefined;
  const draftScrollerRef = useRef<HTMLDivElement | null>(null);
  const toggleVoice = useRef<(() => void) | undefined>(undefined);
  const composing = useRef<EventTarget | null>(null);
  const mayFocusApproval = useCallback(() => {
    const region = regionRef.current;
    if (!region) return false;
    const field = draftLineIn(region);
    return !!field && field === region.ownerDocument.activeElement && composing.current !== field;
  }, [regionRef]);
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
  const draftKey = composerDraftKey(props.sessionStore.sessionId);
  useMoveToBackground(props.bridge, props.sessionStore);
  // One follow of the session's context reading for every part of the composer that reads it.
  const sessionContext = useFollowedSessionContext(props.bridge, props.sessionStore);
  const { heldDraft, staging: files } = editor ?? regular;
  const draftStore = editor?.draftStore ?? props.draftStore;
  const reading = useSyncExternalStore(heldDraft.subscribe, heldDraft.snapshot);
  const prefillPrompt = useWorkflowStartPrefill({ draftStore, draftKey });
  const sendCalls = useMemo(() => sendCallsOver(props.bridge), [props.bridge]);
  const workflowStartOperations = useMemo(
    () => workflowStartOperationsOver(props.bridge),
    [props.bridge],
  );
  const controls = useComposerControls();
  useControlCommands(controls, draftKey);
  const { commandLineHandlers, answer, dismissAnswer } = useComposerCommandLineHandlers({
    ...props,
    controls,
    commandEnumeration,
    sessionId: props.sessionStore.sessionId,
    workflowStartOperations,
    sessionContext,
  });
  const wireSessionId = readSessionId(props.sessionStore.sessionId);
  const staging = useComposerStaging(props.bridge, files, regionRef, {
    session: props.sessionStore,
    draftKey,
    draftStore,
    heldDraft,
    lineCaret,
  });
  const ordinary = useComposerSendController({
    ...props,
    draftStore,
    calls: sendCalls,
    controls,
    staging: files,
    commandLineHandlers,
    commandEnumeration,
    heldDraft,
    lineCaret,
  });
  const cloud = useCloudMessage(props, ordinary.recognizeConsoleCommand);
  const sendController = cloud.options === undefined ? ordinary : { ...ordinary, send: cloud.send };
  const notices = useRunNotices(props);
  const working = (
    <LeadWorkingLine
      {...props}
      dispatchState={leadRunControls.dispatchState}
      holds={notices.holds}
      sessionContext={sessionContext}
    />
  );
  const composer = (
    <ComposerControlsContext value={locked ? undefined : controls}>
      <WorktreeSetupLine {...props} />
      {wireSessionId === undefined ? (
        working
      ) : (
        <PlanCard
          frameStore={props.frameStore}
          key={wireSessionId}
          sessionId={wireSessionId}
          bridge={props.bridge}
          session={props.sessionStore}
          openSession={(sessionId) => props.frameStore.navigate({ kind: "session", sessionId })}
          caret={lineCaret}
        >
          {working}
        </PlanCard>
      )}
      <SessionPrompts mayFocusApproval={mayFocusApproval} />
      {editor === undefined && cloud.options === undefined ? <QueuedAnswer /> : null}
      {notice === undefined ? null : (
        <AnnouncedLine
          className="meridian-composer__owner"
          element="div"
          words={notice}
          politeness="polite"
        >
          <Glyph name="lock" />
          <span>{notice}</span>
        </AnnouncedLine>
      )}
      <RecoveryQuestion
        bridge={props.bridge}
        sessionStore={props.sessionStore}
        first={notices.first}
        failure={notices.failure}
      />
      <section
        inert={locked}
        className="meridian-composer"
        onPointerDown={focusFromPadding}
        aria-label="Message composer"
        ref={regionRef}
        onCompositionStartCapture={(event) => {
          composing.current = event.target;
        }}
        onCompositionEndCapture={() => {
          composing.current = null;
        }}
        onBlurCapture={() => {
          composing.current = null;
        }}
        onKeyDownCapture={
          answer === undefined
            ? undefined
            : (event) => {
                if (
                  answer.status !== "choose" ||
                  !["ArrowUp", "ArrowDown", "Enter", "Tab"].includes(event.key)
                )
                  dismissAnswer();
              }
        }
      >
        <LeadRunControlCommands
          sessionStore={props.sessionStore}
          dispatchState={leadRunControls.dispatchState}
        />
        <RewindMenu {...props} region={regionRef} />
        <WorkflowRepositoryQuestion bridge={props.bridge} session={props.sessionStore} />
        <WorkflowStartPrefillQuestion prompt={prefillPrompt} />
        {cloud.options === undefined ? null : (
          <CloudMessageOptions
            bridge={props.bridge}
            sessionStore={props.sessionStore}
            options={cloud.options}
            setOptions={cloud.setOptions}
            cancel={cloud.cancel}
            busy={cloud.busy}
            hasFiles={
              (reading.extras.attachments?.length ?? 0) > 0 ||
              (staging?.snapshot.pending.length ?? 0) > 0
            }
          />
        )}
        {answer?.status === "answered" && answer.line !== undefined ? (
          <AnnouncedLine
            className="meridian-command-answer"
            element="div"
            words={answer.line}
            politeness="polite"
          />
        ) : null}
        {cloud.failure === undefined ? null : (
          <AnnouncedLine element="div" words={cloud.failure} politeness="assertive" />
        )}
        {!locked && cloud.options === undefined ? (
          <CommandList
            {...props}
            draftStore={draftStore}
            region={regionRef}
            commandEnumeration={commandEnumeration}
            heldDraft={heldDraft}
            commandLineHandlers={commandLineHandlers}
            choices={answer?.status === "choose" ? answer.choices : undefined}
            dismissAnswer={dismissAnswer}
            sendLine={sendController.send}
          />
        ) : null}
        {staging === undefined ? null : (
          <ComposerAttachmentStrip
            region={regionRef}
            frameStore={props.frameStore}
            bridge={props.bridge}
            sessionStore={props.sessionStore}
            review={
              editor === undefined && props.sessionStore.snapshot().shape === "project"
                ? props
                : undefined
            }
            reading={reading}
            {...staging}
          />
        )}
        <DraftLine
          {...props}
          returning={editor === undefined ? leadRunControls.returning : undefined}
          draftStore={draftStore}
          scrollerRef={draftScrollerRef}
          voice={
            locked || wireSessionId === undefined
              ? undefined
              : {
                  sessionId: wireSessionId,
                  region: regionRef,
                  caret: lineCaret,
                  toggleVoice,
                }
          }
          send={
            <SendButton
              {...props}
              draftStore={draftStore}
              hasPendingFiles={(staging?.snapshot.pending.length ?? 0) > 0}
              waitingForFiles={cloud.options === undefined && hasMissingFiles(reading)}
              controller={sendController}
              heldDraft={heldDraft}
              region={regionRef}
            />
          }
        />
        {regular.reading.saveRefusal === undefined ? null : (
          <InlineRefusal
            code="draft-save-failed"
            detail={refusedActWords("save draft", regular.reading.saveRefusal)}
            attempt={regular.reading.saveRefusal}
            isStanding={regular.reading.saveWasShown}
          />
        )}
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
              {(chips, compaction) => (
                <ComposerToolbar
                  compaction={compaction}
                  {...props}
                  sessionContext={sessionContext}
                  chips={
                    <>
                      {chips}
                      <ToolServersChip
                        staging={staging.staging}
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
              voice={
                <VoiceStrip
                  bridge={props.bridge}
                  toggleVoice={toggleVoice}
                  sessionId={wireSessionId}
                  frameStore={props.frameStore}
                />
              }
              key={wireSessionId}
              bridge={props.bridge}
              sessionStore={props.sessionStore}
              sessionId={wireSessionId}
              openDetails={() => {
                inspectFromComposer(props);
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
    </ComposerControlsContext>
  );
  return wireSessionId === undefined ? (
    composer
  ) : (
    <SessionLeadProvider
      sessionId={wireSessionId}
      bridge={props.bridge}
      sessionStore={props.sessionStore}
    >
      {composer}
    </SessionLeadProvider>
  );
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
  const [failure, setFailure] = useState<{
    readonly line: DraftEntry;
    readonly refusal: Refusal;
  }>();
  const { messages } = composition;
  const enumeration = useMemo(openEnumeration, []);
  const controls = useComposerControls();
  useControlCommands(controls, draftId);
  const entries = useSyncExternalStore(messages.subscribe, messages.snapshot);
  const sending = entries.some((entry) => entry.kind === "sent");
  const staging = useComposerStaging(props.bridge, composition.staging, region);
  const sections = useContext(ProviderSectionsContext)?.state;
  const send = useCallback(async () => {
    const line = draftStore.read(draftId);
    const text = line?.text ?? "";
    const spelling = readSlashCommandName(text);
    const section =
      sections?.status === "served"
        ? sections.sections.find((candidate) => candidate.provider === props.providerName)
        : undefined;
    const command = spelling
      ? resolveCommand(
          spelling,
          commandScope(props.providerName, section, undefined, controls.read("fast")),
        )
      : undefined;
    const argument = splitFirstWord(text).rest.trim();
    setFailure(undefined);
    const blocked = spelling && command && firstLineRefusal(spelling, command);
    if (line && blocked) {
      setFailure({ line, refusal: blocked.refusal });
      return;
    }
    const action =
      command?.kind === "speed"
        ? applySpeedCommand(command.choice, argument)
        : command?.kind === "control"
          ? applyComposerControl(controls, command.word, argument)
          : undefined;
    if (action !== undefined) {
      const outcome = await action;
      if (draftStore.read(draftId) !== line) return;
      if (outcome.status === "applied") draftStore.clear(draftId);
      else if (outcome.status === "refused" && line) setFailure({ line, refusal: outcome.refusal });
      return;
    }
    await sendFirstMessage(props, composition, lineCaret, clock, (provider) =>
      sections?.status === "served"
        ? sections.sections.find((section) => section.provider === provider)
        : undefined,
    );
  }, [props, composition, lineCaret, clock, sections, controls, draftStore, draftId]);
  useSendKeybinding(region, send);
  const empty = useComposerDraft(
    draftStore,
    draftId,
    (entry) => (staging?.snapshot.pending.length ?? 0) === 0 && !entry?.text.trim(),
  );
  const showFailure = useComposerDraft(
    draftStore,
    draftId,
    (entry) => failure !== undefined && entry === failure.line,
  );
  return (
    <ComposerControlsContext value={controls}>
      <section
        className="meridian-composer"
        onPointerDown={focusFromPadding}
        aria-label="Message composer"
        ref={region}
      >
        <CommandChoices
          {...props}
          draftKey={draftId}
          region={region}
          heldDraft={composition.heldDraft}
          commandLineHandlers={undefined}
          commandEnumeration={enumeration}
          target={undefined}
          sendLine={send}
        />
        {staging === undefined ? null : (
          <ComposerAttachmentStrip
            region={region}
            frameStore={props.frameStore}
            bridge={props.bridge}
            reading={composition.heldDraft.snapshot()}
            {...staging}
          />
        )}
        {failure !== undefined && showFailure ? (
          <InlineRefusal {...failure.refusal} isQuiet attempt={failure} />
        ) : null}
        <MessageLine
          draftKey={draftId}
          draftStore={draftStore}
          shape={projectName === undefined ? "chat" : "project"}
          scrollerRef={scroller}
          send={
            <SendIconButton
              type="button"
              size="regular"
              isEmpty={empty}
              isSending={sending}
              isDisabled={props.start === undefined && props.chooseModel === undefined}
              onPress={() => {
                void send();
              }}
            />
          }
        />
        <ComposerMeterStrip
          contextReading={undefined}
          compaction={props.compaction}
          chips={props.controls}
          attach={
            staging === undefined ? null : (
              <AttachButton
                disabled={sending || props.isStartingSession === true}
                pickFiles={staging.pickFiles}
              />
            )
          }
        />
        <div className="meridian-composer-strip">
          <WorkspaceChip projectName={projectName} />
        </div>
      </section>
    </ComposerControlsContext>
  );
}

// Leave input, selections, open menus and buttons to their own pointer behavior.
function focusFromPadding(event: React.PointerEvent<HTMLElement>): void {
  const card = event.currentTarget;
  const target = event.target;
  if (
    event.button !== 0 ||
    event.defaultPrevented ||
    !isElement(target) ||
    !card.contains(target) ||
    !target.matches(
      ".meridian-composer, .meridian-composer__send, .meridian-composer__line-row, " +
        ".meridian-composer__toolbar-cluster, .meridian-composer__chip-space, " +
        ".meridian-composer__chips, .meridian-composer__meters, .meridian-composer-strip, " +
        ".meridian-composer-strip__project, .meridian-composer-attachments, " +
        ".meridian-composer-attachments__list",
    ) ||
    card.querySelector('[aria-expanded="true"]') !== null
  )
    return;
  event.preventDefault();
  draftLineIn(card)?.focus({ preventScroll: true });
}

function AttachButton(props: {
  readonly pickFiles: () => void;
  readonly disabled?: boolean;
}): React.JSX.Element {
  return (
    <HoverLabel text="Attach" textRole="name">
      <button
        type="button"
        className="meridian-icon-action meridian-composer__attach"
        disabled={props.disabled}
        onClick={props.pickFiles}
      >
        <Glyph name="paperclip" />
      </button>
    </HoverLabel>
  );
}
