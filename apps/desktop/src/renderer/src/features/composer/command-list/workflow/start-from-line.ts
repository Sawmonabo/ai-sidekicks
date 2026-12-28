// Starting a workflow from the line by the name a person types. The registry's `run()` takes no
// argument, so `line-handlers.ts` hands the executor a line handler for the root
// id, which it prefers over `invoke`. The name is matched against the whole enumeration, never
// guessed: `workflow.run.start` needs a `workflowVersionId` a person cannot type, and the start
// uses that entry's own `latestWorkflowVersionId`. Each line is one start under its own fresh
// idempotency key, in the chat mode a run started from a conversation takes. Whether a start is
// permitted is the daemon's answer. A conflicting start opens the original run in this window.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowTriggerInput } from "@ai-sidekicks/contracts/workflow/definition/document";
import type {
  WorkflowCommand,
  WorkflowDefinitionListCursor,
  WorkflowDefinitionSummary,
  WorkflowScheduleRefusalReason,
} from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowRunStartRequest } from "@ai-sidekicks/contracts/workflow/run/control";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";

import { knownRefusalCause } from "#renderer/lib/code-words.js";
import { readFrozenRecord } from "#renderer/lib/frozen-record.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";

import { workflowRunsRoute } from "#renderer/routing/readers.js";
import { answerLost, callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import {
  heldIdAsWireId,
  readConflictingWorkflowRun,
  readWorkflowRunId,
} from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { CommandOutcome, ComposerCommandLine } from "../../types.js";
import { commandUnavailable, CONSOLE_COMMAND_REFUSAL_ORIGIN } from "../console/recognizer.js";
import {
  readWorkflowDefinitions,
  type ReadWorkflowDefinitionPage,
} from "./definition/enumeration.js";
import { matchWorkflowDefinition } from "./definition/match.js";
import { readWorkflowCommandLine, WORKFLOW_COMMAND_ROOT } from "./grammar.js";
import { repositoryChoiceFor } from "./repository.js";

/** Reads and start supplied by the composer. */
export interface WorkflowStartOperations {
  readonly readDefinitionPage: ReadWorkflowDefinitionPage;
  /** Read input declarations only when a person supplies arguments. */
  readonly readInputs: (
    definition: WorkflowDefinitionSummary,
  ) => Promise<readonly WorkflowTriggerInput[]>;
  /** Starts one run; resolves when the daemon has accepted it. */
  readonly startRun: (request: WorkflowRunStartRequest) => Promise<void>;
}

/** What the line handler needs to start a run, all of it the composer's own. */
export interface WorkflowStartInput {
  readonly operations: WorkflowStartOperations;
  /** Present when the command is attached to a session and its window. */
  readonly target?: Pick<ComposerProps, "bridge" | "frameStore" | "sessionStore">;
  /** The session this composer is addressed within, or nothing where it has none. */
  readonly sessionId: string | undefined;
}

/**
 * The definition list and a chat start. A refused call rejects with the daemon's own refusal.
 */
export function workflowStartOperationsOver(bridge: PlatformBridge): WorkflowStartOperations {
  return {
    readDefinitionPage: async (request) => {
      const page = unwrapDaemonReply(
        await callDaemon(
          bridge,
          "workflow.definition.list",
          request.cursor === undefined
            ? {}
            : { cursor: heldIdAsWireId<WorkflowDefinitionListCursor>(request.cursor) },
        ),
      );
      return { definitions: page.definitions, nextCursor: page.nextCursor };
    },
    readInputs: async (definition) => {
      const saved = unwrapDaemonReply(
        await callDaemon(bridge, "workflow.definition.read", {
          definitionId: definition.id,
          version: definition.latestVersionNumber,
        }),
      );
      return saved.document.trigger.inputs ?? [];
    },
    startRun: async (request) => {
      unwrapDaemonReply(await callDaemon(bridge, "workflow.run.start", request));
    },
  };
}

const FORWARD = { status: "send-as-typed" } as const;
const APPLIED = { status: "applied" } as const;

/** Resolve a complete command against the same library that completed its name. */
export async function startWorkflowFromLine(
  line: ComposerCommandLine,
  input: WorkflowStartInput,
): Promise<CommandOutcome> {
  const reading = readWorkflowCommandLine(line.text);
  const unavailable = (reason?: string) => commandUnavailable(WORKFLOW_COMMAND_ROOT, reason);
  if (reading === undefined || !reading.typedVerb) return unavailable("Choose a workflow command");
  if (reading.verb === undefined) return FORWARD;
  if (input.sessionId === undefined) return unavailable("Open a session to use this command");
  const { verb } = reading;
  const sessionId = heldIdAsWireId<SessionId>(input.sessionId);
  if (line.unansweredWorkflow !== undefined) {
    const request = line.unansweredWorkflow;
    if (verb !== "run" || request.sessionId !== sessionId || request.mode !== "chat")
      return unavailable();
    return submit(input, request);
  }
  const argument = reading.rest.trim();
  const { target } = input;
  if (verb === "list") {
    if (target === undefined || argument !== "") return unavailable();
    target.frameStore.navigate({ kind: "workflows" });
    return APPLIED;
  }
  if (argument === "") return unavailable();
  if (verb === "create") return author(verb, argument);

  async function control(command: WorkflowCommand): Promise<CommandOutcome> {
    if (target === undefined) return unavailable();
    const reply = await callDaemon(target.bridge, "workflow.command.execute", {
      sessionId,
      command,
    });
    if (reply.status === "served") return APPLIED;
    return {
      status: "refused",
      refusal: commandFailedRefusal(
        CONSOLE_COMMAND_REFUSAL_ORIGIN,
        { title: controlAction(command) },
        controlCause(reply.refusal),
      ),
    };
  }
  async function results(workflowRunId: WorkflowRunId | undefined): Promise<CommandOutcome> {
    if (target === undefined) return unavailable();
    if (workflowRunId === undefined) return unavailable("This workflow hasn’t run yet");
    const reply = await callDaemon(target.bridge, "workflow.results.post", {
      sessionId,
      workflowRunId,
    });
    return reply.status === "served" ? APPLIED : reply;
  }

  if (verb === "cancel" || verb === "resume" || verb === "results") {
    const id = readWorkflowRunId(argument);
    if (verb !== "results")
      return id === undefined
        ? unavailable("Enter a run ID")
        : control({ kind: verb, workflowRunId: id });
    if (id !== undefined) return results(id);
  }
  const listed = await readWorkflowDefinitions(input.operations.readDefinitionPage);
  if (!listed.complete) return unavailable("Couldn’t read the full workflow list");
  const match = matchWorkflowDefinition(listed.definitions, argument);
  if (match === undefined) return FORWARD;
  const { definition, tail } = match;
  const definitionId = definition.id;
  switch (verb) {
    case "fix":
    case "edit":
      return tail === ""
        ? unavailable("Describe the change to make")
        : author(verb, tail, definition);
    case "run":
      return await run(input, sessionId, definition, tail);
    case "results":
      return tail === "" ? results(definition.lastRun?.workflowRunId) : unavailable();
    case "schedule":
      return tail === ""
        ? unavailable("Enter a schedule or off")
        : control({
            kind: "schedule",
            definitionId,
            expectedVersionNumber: definition.latestVersionNumber,
            expression: tail,
          });
    case "enable":
    case "disable":
      return tail === ""
        ? control({ kind: "enabled", definitionId, enabled: verb === "enable" })
        : unavailable();
    case "open":
    case "runs":
      if (tail !== "" || target === undefined) return unavailable();
      target.frameStore.navigate(
        verb === "open"
          ? { kind: "workflows", tab: "builder", definitionId }
          : { kind: "workflows", tab: "runs", definitionId },
      );
      return APPLIED;
  }
}

const SCHEDULE_CAUSES: Readonly<Record<WorkflowScheduleRefusalReason, string>> = {
  missingTrigger: "Add a schedule trigger in the builder",
  invalidInterval: "Use an interval such as every 2h",
  missingTimeZone: "Set the time zone in the builder",
  invalidSchedule: "Check the interval or enter six cron fields with seconds first",
  savedButNotApplied: "Version saved · Check the trigger in the builder",
};

function controlAction(command: WorkflowCommand): string {
  switch (command.kind) {
    case "enabled":
      return command.enabled ? "enable workflow" : "disable workflow";
    case "schedule":
      return "change schedule";
    case "cancel":
      return "cancel run";
    case "resume":
      return "resume run";
  }
}

function controlCause({ code, reason }: ExtendedRefusal): string | undefined {
  switch (code) {
    case "session.notFound":
      return "Session not found";
    case "workflow.trigger.unarmable":
      return readFrozenRecord(SCHEDULE_CAUSES, reason ?? "") ?? "Check the trigger in the builder";
    case "workflow.version.stale":
      return "The workflow changed · Review the latest version";
    case "workflow.definition.refused":
      return "Check the workflow in the builder";
    default:
      return knownRefusalCause(code, reason);
  }
}

function author(
  intent: "create" | "edit" | "fix",
  instruction: string,
  definition?: WorkflowDefinitionSummary,
): CommandOutcome {
  const hint = JSON.stringify({ intent, definitionId: definition?.id, name: definition?.name });
  return {
    status: "compose",
    content: instruction + "\n\nUse the workflow tools for this request.\n" + hint,
  };
}

async function run(
  input: WorkflowStartInput,
  sessionId: SessionId,
  definition: WorkflowDefinitionSummary,
  tail: string,
): Promise<CommandOutcome> {
  const entries = new Map<string, string | boolean>();
  if (tail !== "") {
    const inputs = await input.operations.readInputs(definition);
    const types = new Map(inputs.map((field) => [field.name, field.type]));
    for (const pair of tail.split(/\s+(?=[^\s=]+=)/u)) {
      const at = pair.indexOf("=");
      const key = pair.slice(0, at);
      if (at <= 0 || /\s/u.test(key))
        return commandUnavailable(WORKFLOW_COMMAND_ROOT, "Enter each input as name=value");
      if (entries.has(key))
        return commandUnavailable(WORKFLOW_COMMAND_ROOT, "Enter each input only once");
      if (types.size > 0 && !types.has(key))
        return commandUnavailable(
          WORKFLOW_COMMAND_ROOT,
          "Use the input names declared by this workflow",
        );
      const value = pair.slice(at + 1);
      // Leave defaults, required fields and type checks to the same start as Run now.
      entries.set(
        key,
        types.get(key) === "boolean" && (value === "true" || value === "false")
          ? value === "true"
          : value,
      );
    }
  }
  const request: WorkflowRunStartRequest = {
    clientIdempotencyKey: crypto.randomUUID(),
    workflowVersionId: definition.latestWorkflowVersionId,
    sessionId,
    mode: "chat",
    ...(entries.size === 0 ? {} : { input: [{ json: Object.fromEntries(entries) }] }),
  };
  return submit(input, request);
}

// A dropped reply can conceal an accepted run. Only a repository refusal before creation
// changes the request, and only after the person supplies the missing project.
async function submit(
  input: WorkflowStartInput,
  request: WorkflowRunStartRequest,
): Promise<CommandOutcome> {
  try {
    await input.operations.startRun(request);
    return APPLIED;
  } catch (failure) {
    if (!(failure instanceof RefusalError)) throw failure;
    const reply = { status: "refused", refusal: failure.refusal } as const;
    if (answerLost(reply)) return { ...reply, unansweredWorkflow: request };
    if (!input.target) return reply;
    const existing = readConflictingWorkflowRun(failure.refusal);
    if (existing !== undefined) {
      input.target.frameStore.navigate(workflowRunsRoute(existing));
      return APPLIED;
    }
    if (
      failure.refusal.code !== "workflow.run.repositoryRequired" ||
      request.projectId !== undefined
    )
      return reply;
    const projectId = await repositoryChoiceFor(input.target.sessionStore).choose();
    if (projectId === undefined) return { status: "not-run" };
    return submit(input, { ...request, projectId, clientIdempotencyKey: crypto.randomUUID() });
  }
}
