import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type {
  SessionGoalEditResult,
  SessionGoalUpdateRequest,
} from "@ai-sidekicks/contracts/session/goal";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { Emitter } from "#renderer/lib/emitter.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { commandFailedRefusal, commandFailure } from "#renderer/registries/commands/refusal.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { readSlashCommandName, splitFirstWord } from "../slash-command-syntax.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./console/recognizer.js";
import { consoleWord } from "./console/words.js";

/** Keep the typed line when the target cannot run goal commands or is editing a message. */
export function blockedGoalCommand(
  line: string,
  reason: "editing" | "shared",
  provider: ProviderSection | undefined,
): Refusal | undefined {
  if (!isGoalLine(line, provider)) return undefined;
  return commandFailedRefusal(
    CONSOLE_COMMAND_REFUSAL_ORIGIN,
    { title: "run /goal" },
    reason === "editing"
      ? "Finish editing the message first"
      : "This Sidekick shares its parent’s conversation",
  );
}

/** Capture the goal command and its exact recipient before joining the send order. */
export function goalCommand(
  bridge: PlatformBridge,
  session: SessionStore,
  agent: string | undefined,
  line: string,
  provider: ProviderSection | undefined,
  selection: GoalSelection,
): (() => Promise<DaemonReply<unknown>>) | undefined {
  if (!isGoalLine(line, provider)) return undefined;
  return () => runGoalCommand(bridge, session, agent, line, selection);
}

/** The command resolver already matched the spelling on the selected conversation. */
export async function runGoalCommand(
  bridge: PlatformBridge,
  session: SessionStore,
  agent: string | undefined,
  line: string,
  selection: GoalSelection,
): Promise<DaemonReply<unknown>> {
  const { providerId: expectedProviderId, bindingRevision, firstSend } = selection;
  const text = splitFirstWord(line).rest.trim();
  const title = text === "" ? "read goal" : "change goal";
  if (agent === undefined) {
    return {
      status: "refused",
      refusal: commandFailedRefusal(
        CONSOLE_COMMAND_REFUSAL_ORIGIN,
        { title },
        "Conversation unavailable",
      ),
    };
  }
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const agentId = heldIdAsWireId<AgentId>(agent);
  const target: Target = {
    sessionId,
    agentId,
    ...(expectedProviderId === undefined ? {} : { expectedProviderId }),
    ...(bindingRevision === undefined ? {} : { bindingRevision }),
    ...(firstSend === undefined ? {} : { firstSend }),
  };
  const reply = await (text === ""
    ? callDaemon(bridge, "session.goal.control", { ...target, control: "read" })
    : updateGoal(bridge, session, target, text));
  return reply.status === "refused"
    ? {
        status: "refused",
        refusal: commandFailure(
          CONSOLE_COMMAND_REFUSAL_ORIGIN,
          { id: "goal", title },
          reply.refusal,
        ),
      }
    : reply;
}

/** A child has its own view store even when the session id is the lead’s. */
export function goalEditorFor(session: SessionStore): GoalEditor {
  return session.heldValues.valueOf(EDITOR, () => {
    const editor = new GoalEditor();
    temporaryInput(session.heldValues).edits.push(() => {
      const edit = editor.snapshot();
      return edit?.kind === "draft" && (edit.busy || edit.text !== edit.draft.goal.text)
        ? [edit.text]
        : [];
    });
    return editor;
  });
}

function isGoalLine(line: string, provider: ProviderSection | undefined): boolean {
  const name = readSlashCommandName(line);
  return name !== undefined && consoleWord(name, provider) === "goal";
}

type Target = Pick<
  SessionGoalUpdateRequest,
  "sessionId" | "agentId" | "expectedProviderId" | "bindingRevision" | "firstSend"
>;

interface GoalSelection {
  readonly providerId: ProviderId | undefined;
  readonly bindingRevision?: Target["bindingRevision"];
  readonly firstSend?: Target["firstSend"];
}

async function updateGoal(
  bridge: PlatformBridge,
  session: SessionStore,
  target: Target,
  text: string,
): Promise<DaemonReply<unknown>> {
  const reply = await callDaemon(bridge, "session.goal.update", { ...target, goal: { text } });
  if (reply.status === "served" && reply.value.edit?.kind === "draft") {
    const editor = goalEditorFor(session);
    if (editor.snapshot() !== undefined) {
      return {
        status: "refused",
        refusal: commandFailedRefusal(
          CONSOLE_COMMAND_REFUSAL_ORIGIN,
          { title: "edit goal" },
          "Finish the open edit first",
        ),
      };
    }
    editor.open(target, reply.value.edit);
  }
  return reply;
}

type Draft = Extract<SessionGoalEditResult, { kind: "draft" }>;
type Editing =
  | (Draft & {
      readonly target: Target;
      readonly text: string;
      readonly busy: boolean;
      readonly failure?: Refusal | undefined;
    })
  | Extract<SessionGoalEditResult, { kind: "saved" }>;

/** The transient edit belongs to its original lead or independent conversation,
 * even across remounts. A refusal keeps both the words and the original selection. */
class GoalEditor {
  readonly #changes = new Emitter<void>("goal editor");
  #editing: Editing | undefined;

  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);
  public snapshot = (): Editing | undefined => this.#editing;

  public open(target: Target, edit: Draft): void {
    this.#set({ ...edit, target, text: edit.draft.goal.text, busy: false });
  }

  public close(): void {
    if (this.#editing?.kind === "draft" && this.#editing.busy) return;
    this.#set(undefined);
  }

  public change(text: string): void {
    if (this.#editing?.kind !== "draft" || this.#editing.busy) return;
    this.#set({ ...this.#editing, text, failure: undefined });
  }

  public async save(bridge: PlatformBridge): Promise<void> {
    const edit = this.#editing;
    if (edit?.kind !== "draft" || edit.busy || !edit.text.trim()) return;
    this.#set({ ...edit, busy: true, failure: undefined });
    const reply = await callDaemon(bridge, "session.goal.update", {
      ...edit.target,
      goal: { text: edit.text },
      editRevision: edit.draft.revision,
    });
    if (reply.status === "served" && reply.value.edit?.kind === "saved") {
      this.#set(reply.value.edit);
      return;
    }
    const title = "save goal";
    const failure =
      reply.status === "refused"
        ? commandFailure(CONSOLE_COMMAND_REFUSAL_ORIGIN, { id: "goal", title }, reply.refusal)
        : commandFailedRefusal(
            CONSOLE_COMMAND_REFUSAL_ORIGIN,
            { title },
            "Check the goal with /goal",
          );
    this.#set({ ...edit, failure });
  }

  #set(editing: Editing | undefined): void {
    this.#editing = editing;
    this.#changes.emit();
  }
}

const EDITOR = new HeldValueKey<GoalEditor>();
