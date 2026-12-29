import { useMentionEntries } from "../hooks/useMentionEntries.js";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { VOICE_HOLD_HINT, VOICE_TAP_HINT } from "@ai-sidekicks/contracts/transcript/search";
import type {
  SessionCommandChoice,
  SessionServerPrompt,
} from "@ai-sidekicks/contracts/session/controls/methods";
import {
  useCallback,
  useContext,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import {
  ComposerControlsContext,
  useBindComposerControls,
  useControlChoices,
} from "#renderer/hooks/useComposerControls.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { VOICE_ACTIONS } from "#renderer/lib/voice.js";
import { voiceSettingsRoute } from "#renderer/routing/readers.js";
import { voices } from "#renderer/services/voice/controller.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { commandScope, resolveCommand } from "../console/recognizer.js";
import { REVIEW_TARGETS } from "../console/session.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ComposerProps, DraftComposerProps } from "#renderer/registries/composer/registry.js";
import { agentDefinitionFeedFor } from "#renderer/services/daemon/definitions.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProviderAccountRead } from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { skillListFeedFor } from "#renderer/services/daemon/skills.js";
import { useAgentDefinitions } from "#renderer/store/agents/hooks/useAgentDefinitions.js";
import { useSharedFeedsState } from "#renderer/store/hooks/useSharedFeedsState.js";
import { projectLists } from "#renderer/store/projects/list.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { useSkillListState } from "#renderer/store/skills/hooks/useSkillListState.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { hasPickedMentions } from "../../held-draft/merge.js";
import { useComposerDraft } from "../../hooks/useComposerDraft.js";
import { ComposerLeadContext } from "../../chips/hooks/useComposerLead.js";
import {
  readSlashCommandName,
  splitFirstWord,
  startsCommandOrSkill,
} from "../../slash-command-syntax.js";
import { useComposerAddress } from "../../hooks/useComposerAddress.js";
import type { ComposerTarget } from "../../target.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { composerDraftKey } from "../../draft-line/draft-key.js";
import { readComposerCommands } from "../registry-view.js";
import { useCommandListTrigger, type LineChoice } from "../hooks/useCommandListTrigger.js";
import {
  commandSpelling,
  composeCommandList,
  filterCommandList,
  type CommandListEntry,
} from "../entries.js";
import { useProviderCommandEnumeration } from "../hooks/useProviderCommandEnumeration.js";
import type { ComposerCommandLineHandlers } from "../line-handlers.js";
import { type ProviderCommandEnumeration } from "../provider/enumeration.js";
import {
  readWorkflowCommandLine,
  WORKFLOW_COMMAND_VERBS,
  WORKFLOW_COMMAND_ROOT,
} from "../workflow/grammar.js";
import { WorkflowStartCandidates } from "../workflow/components/WorkflowStartCandidates.js";
import { CommandListPopover } from "./CommandListPopover.js";
import { AccountCommand } from "./AccountCommand.js";
import { ServerPrompt } from "./ServerPrompt.js";
import { EnumerationState } from "./EnumerationState.js";
import "./CommandList.css";

/** Resolve the lead from the open session, including when its last run is at rest. */
export function CommandList(props: PickerProps & ComposerProps): React.JSX.Element {
  const target = useComposerAddress(props.sessionStore);
  return (
    <CommandChoices
      {...props}
      draftKey={composerDraftKey(props.sessionStore.sessionId)}
      target={target}
      providerName={target.providerName}
      projectId={undefined}
    />
  );
}

/** Bind the same provider actions before and after the first send. */
export function CommandChoices(props: CommandChoicesProps): React.JSX.Element {
  const section = useProviderSections().find((entry) => entry.provider === props.providerName);
  const show = (text: string) => ({
    press: (argument: string) => {
      if (argument !== "") return false;
      props.draftStore.write(props.draftKey, text);
      if (props.region.current) draftLineIn(props.region.current)?.focus();
      return true;
    },
  });
  useBindComposerControls({
    help: show("/"),
    skills: show("/skills "),
    review: show("/review "),
    voice: {
      press: (argument) => {
        if (argument === "") return show("/voice ").press("");
        if (argument.toLowerCase() !== "settings" || !section?.voiceKinds.length) return false;
        const sessionId = props.target?.sessionId;
        const active = sessionId && voices.valueIfCurrent(props.bridge)?.kindFor(sessionId);
        if (!active && section.voiceKinds.length > 1) return show("/voice settings ").press("");
        const kind = section.voiceKinds.find((entry) => !active || entry === active);
        if (!kind) return false;
        props.frameStore.navigate(voiceSettingsRoute(kind, section.provider, sessionId));
        return true;
      },
    },
  });
  return (
    <>
      <AccountCommand {...props} section={section} />
      <CommandPicker {...props} section={section} />
    </>
  );
}

type CommandChoicesProps = PickerProps &
  Pick<DraftComposerProps, "projectId" | "providerName"> & {
    readonly draftKey: string;
    readonly sessionStore?: SessionStore;
    readonly target: ComposerTarget | undefined;
  };

type CommandPickerProps = CommandChoicesProps & { readonly section: ProviderSection | undefined };

function CommandPicker(props: CommandPickerProps): React.JSX.Element | null {
  const { region, bridge, target, commandEnumeration, draftStore, draftKey, heldDraft } = props;
  // Editing an existing pick can drop it even when the new text has no marker.
  const hasPicks = useSyncExternalStore(heldDraft.subscribe, () =>
    hasPickedMentions(heldDraft.snapshot().extras),
  );
  const text = useComposerDraft(draftStore, draftKey, (entry) => {
    const value = entry?.text ?? "";
    return hasPicks ||
      props.choices !== undefined ||
      startsCommandOrSkill(value) ||
      value.includes("@")
      ? value
      : "";
  });
  const lineChoice = useRef<((event: KeyboardEvent) => boolean) | undefined>(undefined);
  const trigger = useCommandListTrigger(
    region,
    draftStore,
    draftKey,
    text,
    lineChoice,
    props.choices === undefined ? undefined : props.dismissAnswer,
  );
  useLayoutEffect(() => {
    if (hasPicks) heldDraft.updateMentions(text);
  }, [hasPicks, heldDraft, text]);
  // Sending still resolves slash commands and mentions with the list closed.
  const isOpen = trigger.prefix !== undefined;
  const spelling = readSlashCommandName(text);
  const reading = useProviderCommandEnumeration({
    enumeration: commandEnumeration,
    sessionStore: props.sessionStore,
    bridge,
    target,
    isOpen: isOpen || spelling !== undefined,
  });
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(bridge),
    text.includes("@") || (isOpen && target !== undefined),
  );
  if (!isOpen && trigger.mention === undefined && props.choices === undefined) return null;
  return (
    <CommandResults
      {...props}
      {...trigger}
      text={text}
      lineChoice={lineChoice}
      reading={reading}
      directory={directory}
      spelling={spelling}
    />
  );
}

function CommandResults(
  props: CommandPickerProps &
    ReturnType<typeof useCommandListTrigger> & {
      readonly text: string;
      readonly spelling: string | undefined;
      readonly lineChoice: LineChoice;
      readonly reading: ReturnType<typeof useProviderCommandEnumeration>;
      readonly directory: ReturnType<typeof useSessionDirectory>;
    },
): React.JSX.Element | null {
  const {
    region,
    bridge,
    target,
    commandEnumeration,
    draftStore,
    draftKey,
    heldDraft,
    commandLineHandlers,
    route,
    sendLine,
    prefix,
    text,
    dismiss,
    mention,
    lineChoice,
    reading,
    directory,
    spelling,
  } = props;
  const [selected, setSelected] = useState<{ prompt: SessionServerPrompt; line: string }>();
  const isOpen = prefix !== undefined;
  const { rest } = splitFirstWord(text);
  const controls = useContext(ComposerControlsContext);
  const speed = controls?.read("fast");
  const scope = commandScope(
    props.providerName,
    props.section,
    target && { sessionId: target.sessionId, reading },
    speed,
  );
  const { list } = scope;
  const resolved =
    prefix === undefined || spelling === undefined ? undefined : resolveCommand(spelling, scope);
  const argumentWord = rest !== "" && resolved?.kind === "control" ? resolved.word : undefined;
  const control = useControlChoices(argumentWord ?? (isOpen ? "persistent" : undefined));
  const skills = useSkillListState(skillListFeedFor(bridge), isOpen);
  const agents = useAgentDefinitions(agentDefinitionFeedFor(bridge), isOpen);
  const lead = useContext(ComposerLeadContext)?.lead?.binding;
  const accounts = useProviderAccountRead(
    bridge,
    useClock(),
    isOpen && props.providerName !== undefined,
  );
  const drafts = useSharedFeedsState(
    projectLists,
    projectListFeedFor(bridge),
    (isOpen || mention !== undefined) && target === undefined && props.projectId !== undefined,
  );
  const mentions = useMentionEntries(
    bridge,
    directory,
    props.sessionStore,
    props.choices === undefined ? mention?.query : undefined,
    target === undefined ? props.projectId : undefined,
    drafts,
  );
  const insert = useCallback(
    (value: string, retainHint = false) => {
      if (draftStore.read(draftKey)?.text !== text) return false;
      draftStore.write(draftKey, value);
      setSelected(undefined);
      if (!retainHint) dismiss();
      if (region.current !== null) draftLineIn(region.current)?.focus();
      return true;
    },
    [draftStore, draftKey, dismiss, region, text],
  );
  if (props.choices !== undefined) {
    const rows = props.choices.map((choice) => ({
      source: "argument" as const,
      name: choice.label,
      text: choice.command,
      key: choice.command,
      description: choice.selected ? "Current" : undefined,
    }));
    return (
      <CommandListPopover
        region={region}
        lineChoice={lineChoice}
        entries={rows}
        text={text}
        onPick={(entry, completeOnly) => {
          if (entry.source !== "argument") return;
          insert(entry.text);
          if (!completeOnly) void sendLine();
        }}
      >
        {null}
      </CommandListPopover>
    );
  }
  if (mention !== undefined && mentions !== undefined) {
    return (
      <CommandListPopover
        region={region}
        lineChoice={lineChoice}
        text={text}
        label="Sessions and files"
        entries={mentions.entries}
        mention={{ draftKey, start: mention.start, pendingEntries: mentions.pendingEntries }}
        onPick={(entry) => {
          if (entry.source !== "argument") return;
          if (entry.sessionId !== undefined && !mentions.sessionsAreCurrent()) return;
          const before = text.slice(0, mention.start) + entry.text + " ";
          const value = before + text.slice(mention.end);
          if (!insert(value)) return;
          if (entry.sessionId !== undefined) {
            const pick = { sessionId: entry.sessionId, text: entry.text };
            if (mention.start === 0) heldDraft.chooseRecipient(value, pick);
            else heldDraft.updateMentions(value, { mentions: [pick] });
          } else if (entry.path !== undefined) {
            heldDraft.updateMentions(value, { fileMentions: [entry.path] });
          }
          queueMicrotask(() => {
            const line = region.current === null ? null : draftLineIn(region.current);
            if (line?.value === value) line.setSelectionRange(before.length, before.length);
          });
        }}
      >
        {mentions.refusal ? (
          <InlineRefusal
            isQuiet
            code={mentions.refusal.code}
            detail={mentions.refusal.detail}
            onTryAgain={() => {
              if (region.current) draftLineIn(region.current)?.focus();
              mentions.retry();
            }}
            attempt={mentions.refusal}
          />
        ) : mentions.status ? (
          <AnnouncedLine
            className="meridian-command-discovery__state"
            element="div"
            words={mentions.status}
            politeness="polite"
            isBusy={mentions.pendingEntries !== undefined}
          />
        ) : null}
      </CommandListPopover>
    );
  }
  if (prefix === undefined) return null;
  if (
    selected?.line === text &&
    selected.prompt.invocation.kind === "read" &&
    list?.serverPrompts.includes(selected.prompt)
  ) {
    return (
      <ServerPrompt
        bridge={bridge}
        sessionId={list.sessionId}
        prompt={selected.prompt}
        origin={selected.prompt.invocation.origin}
        insert={insert}
        cancel={() => {
          setSelected(undefined);
          dismiss();
          if (region.current !== null) draftLineIn(region.current)?.focus();
        }}
      />
    );
  }
  const session = target === undefined ? undefined : listedSessionOf(directory, target.sessionId);
  const projectId = session?.shape === "project" ? session.projectId : props.projectId;
  const pick = (entry: CommandListEntry, completeOnly: boolean): void => {
    if (
      draftStore.read(draftKey)?.text !== text ||
      (entry.source === "console" &&
        entry.commandId === "fast" &&
        controls?.read("fast") !== speed) ||
      (target && commandEnumeration.snapshot() !== reading)
    )
      return;
    switch (entry.source) {
      case "skill":
        insert(entry.callForm + " ");
        heldDraft.addSkillPick(entry.pick, entry.callForm);
        return;
      case "agent": {
        const value = entry.form.text + " ";
        if (insert(value) && entry.caller !== entry.form.targetProvider) {
          heldDraft.updateMentions(value, {
            agents: [
              {
                definitionId: entry.agent.definitionId,
                updatedAt: entry.agent.updatedAt,
                callerProvider: entry.caller,
                form: entry.form,
              },
            ],
          });
        }
        return;
      }
      case "argument":
        insert(
          entry.text,
          argumentWord === WORKFLOW_COMMAND_ROOT && entry.description !== undefined,
        );
        return;
      case "provider":
        insert("/" + commandSpelling(entry, prefix) + " ");
        return;
      case "prompt":
        if (entry.prompt.invocation.kind === "insert") insert(entry.prompt.invocation.text + " ");
        else setSelected({ prompt: entry.prompt, line: text });
        return;
      case "console": {
        const word = commandSpelling(entry, prefix);
        if (entry.name === "workflow") {
          draftStore.write(draftKey, "/" + WORKFLOW_COMMAND_ROOT + " ");
          return;
        }
        if (entry.name === "help" || entry.name === "skills") {
          draftStore.write(draftKey, entry.name === "skills" ? "/skills " : "/");
          return;
        }
        if (
          completeOnly ||
          [
            "rename",
            "goal",
            "btw",
            "model",
            "effort",
            "level",
            "account",
            "worktree",
            "review",
            "voice",
          ].includes(entry.commandId)
        ) {
          draftStore.write(draftKey, "/" + word + " ");
          return;
        }
        draftStore.write(draftKey, "/" + word);
        dismiss();
        void sendLine();
      }
    }
  };
  const navigation = { region, lineChoice, text, onPick: pick };
  if (argumentWord === "voice") {
    const { section } = props;
    const typed = rest.trimStart().toLowerCase();
    const settings = typed === "settings " && section && section.voiceKinds.length > 1;
    const choices = (section?.voiceKinds ?? []).map((kind) => VOICE_ACTIONS[kind]);
    const rows = settings
      ? choices
      : [
          ...choices,
          { word: "hold", label: VOICE_HOLD_HINT },
          { word: "tap", label: VOICE_TAP_HINT },
          ...(choices.length ? [{ word: "settings", label: "Voice settings" }] : []),
          { word: "off", label: "Turn off voice" },
        ];
    const entries = rows
      .filter(({ word }) => settings || word.startsWith(typed.trim()))
      .map(({ word, label }) => ({
        source: "argument" as const,
        key: word,
        name: label,
        description: settings ? undefined : "/voice " + word,
        text: "/voice " + word,
      }));
    return (
      <CommandListPopover
        {...navigation}
        label={settings ? "Voice settings" : "Voice"}
        entries={entries}
        onPick={(entry, completeOnly) => {
          if (entry.source !== "argument" || draftStore.read(draftKey)?.text !== text) return;
          if (settings) {
            const kind = section?.voiceKinds.find(
              (choice) => VOICE_ACTIONS[choice].word === entry.key,
            );
            if (completeOnly || !kind || !section) return;
            insert("");
            props.frameStore.navigate(
              voiceSettingsRoute(kind, section.provider, target?.sessionId),
            );
            return;
          }
          insert(entry.text);
          if (!completeOnly) void sendLine();
        }}
      >
        {null}
      </CommandListPopover>
    );
  }
  const workflow = readWorkflowCommandLine(text);
  if (argumentWord === "workflow" && workflow !== undefined) {
    if (workflow.rest === "") {
      const entries = WORKFLOW_COMMAND_VERBS.filter(([verb]) =>
        verb.startsWith(workflow.typedVerb),
      ).map(([name, description]) => ({
        source: "argument" as const,
        name,
        key: name,
        description,
        text: "/" + WORKFLOW_COMMAND_ROOT + " " + name + (name === "list" ? "" : " "),
      }));
      return (
        <CommandListPopover
          {...navigation}
          entries={entries}
          onPick={(entry, completeOnly) => {
            if (entry.source !== "argument") return;
            draftStore.write(draftKey, entry.text);
            if (entry.name === "list" && !completeOnly) void sendLine();
          }}
        >
          {null}
        </CommandListPopover>
      );
    }
    if (workflow.verb === undefined || !workflow.namesWorkflow) return null;
    return (
      <WorkflowStartCandidates
        {...navigation}
        bridge={bridge}
        verb={workflow.verb}
        typedPrefix={workflow.rest.trimStart() || undefined}
      />
    );
  }
  if (argumentWord !== undefined && (control?.choices !== undefined || argumentWord === "review")) {
    const typed = rest.trim().toLowerCase();
    const choices =
      argumentWord === "review"
        ? REVIEW_TARGETS.map(({ name, aliases }) => ({ name, description: undefined, aliases }))
        : (control?.choices?.() ?? []);
    const rows = choices
      .filter((choice) =>
        [choice.name, ...(choice.aliases ?? [])].some((word) =>
          word.toLowerCase().startsWith(typed),
        ),
      )
      .map((choice, index) => ({
        source: "argument" as const,
        key: choice.name + String(index),
        name: choice.name,
        description: choice.description,
        text: "/" + prefix + " " + choice.name,
      }));
    return (
      <CommandListPopover {...navigation} entries={rows}>
        {choices.length === 0 && control?.empty !== undefined ? (
          <Nothing kind="empty" title={control.empty} />
        ) : null}
      </CommandListPopover>
    );
  }
  const onlySkills = argumentWord === "skills";
  if (rest.length > 0 && !onlySkills) return null;
  const project =
    target === undefined && drafts.status === "served"
      ? drafts.projects.find((entry) => entry.projectId === projectId)
      : undefined;
  const entries = composeCommandList(
    {
      persistent: spelling !== undefined ? control?.description : undefined,
      place: session?.place ?? project?.place,
      runnableCommands: readComposerCommands(route, commandLineHandlers).runnableCommands,
      ...scope,
      skills: skills.state.status === "served" ? skills.state.skills : [],
      definitions: agents.state.status === "served" ? agents.state.definitions : [],
      accounts: accounts.state,
      payer:
        target === undefined
          ? null
          : (list?.commands[0]?.binding.providerAccountId ??
            (lead && lead.providerName === props.providerName
              ? lead.providerAccountId
              : undefined)),
      projectId,
    },
    prefix,
  );
  const matches = onlySkills
    ? filterCommandList(
        entries.filter((entry) => entry.source === "skill"),
        rest.trimStart(),
      )
    : filterCommandList(entries, prefix);
  const hasErrors =
    reading.phase === "not-loaded" ||
    reading.phase === "refused" ||
    agents.state.status === "failed" ||
    skills.state.status === "failed";
  return (
    <CommandListPopover {...navigation} entries={matches} blocked={resolved?.kind === "blocked"}>
      {hasErrors ? (
        <>
          <EnumerationState enumeration={reading} />
          {skills.state.status === "failed" ? (
            <InlineRefusal
              code={skills.state.refusal.code}
              isQuiet
              detail={refusedActWords("load skills", skills.state.refusal)}
              onTryAgain={skills.state.retryStanding === "spent" ? skills.readAgain : undefined}
            />
          ) : null}
          {agents.state.status === "failed" ? (
            <InlineRefusal
              code={agents.state.refusal.code}
              isQuiet
              detail={refusedActWords("load sidekicks", agents.state.refusal)}
              onTryAgain={agents.state.retryStanding === "spent" ? agents.readAgain : undefined}
            />
          ) : null}
        </>
      ) : null}
    </CommandListPopover>
  );
}

interface PickerProps extends Pick<
  ComposerProps,
  "bridge" | "draftStore" | "route" | "frameStore"
> {
  readonly region: React.RefObject<HTMLElement | null>;
  readonly commandEnumeration: ProviderCommandEnumeration;
  readonly heldDraft: ComposerHeldDraft;
  readonly commandLineHandlers: ComposerCommandLineHandlers | undefined;
  readonly sendLine: () => Promise<void>;
  readonly choices?: readonly SessionCommandChoice[] | undefined;
  readonly dismissAnswer?: () => void;
}
