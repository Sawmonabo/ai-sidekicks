// The command list: a discovery autocomplete of what the bound provider offers, what this console
// can do and the skills the addressed provider runs. A provider row writes `/<name> ` at the head
// of the line and starts no turn; a console row the composer runs from its own line writes its
// word there and is sent through Send, as the word typed whole and Enter are, and a press on any
// other console row and the Enter and Space keys run the console-command executor; a skill row
// puts the skill's call form at the head of the line and adds the pick to what rides with the
// draft. The list is drawn only while a row matches what is typed, and only the addressed run's
// binding group renders. The skills are read only while the list is open. What it says out loud
// goes through the app's announcer.

import { useCallback, useMemo, useRef } from "react";
import { type ComposerProps } from "#renderer/registries/composer/registry.js";
import { skillListFeedFor } from "#renderer/services/daemon/skills.js";
import { useSkillListState } from "#renderer/store/skills/hooks/useSkillListState.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { splitFirstWord } from "../../slash-command-syntax.js";
import { useComposerAddress } from "../../hooks/useComposerAddress.js";
import { composerDraftKey } from "../../draft-line/draft-key.js";
import { readComposerCommands } from "../registry-view.js";
import { useCommandListTrigger } from "../hooks/useCommandListTrigger.js";
import {
  addressedProviderBinding,
  type ConsoleCommandEntry,
  type ProviderCommandEntry,
  type SkillCommandEntry,
} from "../entries.js";
import { useProviderCommandEnumeration } from "../hooks/useProviderCommandEnumeration.js";
import { isPickSentAsLine, type ComposerCommandLineHandlers } from "../line-handlers.js";
import { type ProviderCommandEnumeration } from "../provider/enumeration.js";
import { CommandListPopover } from "./CommandListPopover.js";

import "./CommandList.css";

/** Props for the command list. */
export type CommandListProps = ComposerProps & {
  /** The composer region whose line this list watches. It writes to none of it. */
  readonly region: React.RefObject<HTMLElement | null>;
  /**
   * The composer's one enumeration reading. This list opens it when the line starts with a
   * slash, and the send path observes the same holder rather than reading the wire again.
   */
  readonly commandEnumeration: ProviderCommandEnumeration;
  /** What rides with the draft, which a picked skill joins. */
  readonly heldDraft: ComposerHeldDraft;
  /** The commands the composer runs from its own line, whose picked rows are sent as that line. */
  readonly commandLineHandlers: ComposerCommandLineHandlers;
  /** Sends the line as Send does, which a picked row's line goes through. */
  readonly sendLine: () => Promise<void>;
};

/** Renders the discovery popover while the line starts with a slash, otherwise nothing. */
export function CommandList(props: CommandListProps): React.JSX.Element | null {
  const { region, bridge, route, commandEnumeration, draftStore, heldDraft } = props;
  const { commandLineHandlers, sendLine } = props;
  // Resolved here, as the toolbar and Send do, rather than handed down.
  const target = useComposerAddress(props.sessionStore);
  const draftKey = composerDraftKey(props.sessionStore.sessionId);
  // The same store and key the send bar reads its line from, so both see one reading.
  // The open popover answers the line's Enter through this, so Enter chooses its active row.
  const lineEnterChoiceRef = useRef<(() => boolean) | undefined>(undefined);
  const discovery = useCommandListTrigger(region, { draftStore, draftKey }, lineEnterChoiceRef);
  const isOpen = discovery.prefix !== undefined;
  const enumeration = useProviderCommandEnumeration({
    enumeration: commandEnumeration,
    bridge,
    target,
    isOpen,
  });
  const readCommands = useCallback(() => readComposerCommands(route), [route]);
  const addressed = useMemo(() => addressedProviderBinding(target), [target]);
  const skills = useSkillListState(isOpen ? skillListFeedFor(bridge) : undefined);
  const { dismiss } = discovery;
  // A picked word replaces the typed one and the rest of the line stays; a line with no rest ends
  // in `ending`, a space where the person goes on typing after the word.
  const writeLineHead = useCallback(
    (head: string, ending: string) => {
      const { rest } = splitFirstWord(draftStore.read(draftKey)?.text ?? "");
      draftStore.write(draftKey, `${head}${rest.length === 0 ? ending : rest}`);
    },
    [draftStore, draftKey],
  );
  const pickProviderCommand = useCallback(
    (entry: ProviderCommandEntry) => {
      writeLineHead(`/${entry.name}`, " ");
      dismiss();
    },
    [writeLineHead, dismiss],
  );
  // A skill's pick rides with the draft, so the send names the folder picked.
  const pickSkill = useCallback(
    (entry: SkillCommandEntry) => {
      writeLineHead(entry.callForm, " ");
      heldDraft.addSkillPick(entry.pick, entry.callForm);
      dismiss();
    },
    [writeLineHead, heldDraft, dismiss],
  );
  // A console row the line runs goes through Send, so it clears and answers as the typed word does.
  const pickLineCommand = useCallback(
    (entry: ConsoleCommandEntry): boolean => {
      if (!isPickSentAsLine(entry.commandId, commandLineHandlers)) {
        return false;
      }
      // No space after the word: the line is sent as it stands.
      writeLineHead(`/${entry.commandId}`, "");
      dismiss();
      void sendLine();
      return true;
    },
    [sendLine, commandLineHandlers, writeLineHead, dismiss],
  );
  return isOpen ? (
    <CommandListPopover
      prefix={discovery.prefix ?? ""}
      readCommands={readCommands}
      enumeration={enumeration}
      skills={skills.state}
      onReadSkillsAgain={skills.readAgain}
      onPickProviderCommand={pickProviderCommand}
      onPickSkill={pickSkill}
      onPickLineCommand={pickLineCommand}
      addressed={addressed}
      stepIntoListToken={discovery.stepIntoListToken}
      lineEnterChoiceRef={lineEnterChoiceRef}
      onDismiss={discovery.dismiss}
    />
  ) : null;
}
