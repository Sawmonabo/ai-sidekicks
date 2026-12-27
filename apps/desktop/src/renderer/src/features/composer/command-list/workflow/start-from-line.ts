// Starting a workflow from the line by the name a person types. The registry's `run()` takes no
// argument, so `line-handlers.ts` hands the executor a line handler for the root
// id, which it prefers over `invoke`. The name is matched against the whole enumeration, never
// guessed: `workflow.run.start` needs a `workflowVersionId` a person cannot type, and the start
// uses that entry's own `latestWorkflowVersionId`. Each line is one start under its own fresh
// idempotency key, in the chat mode a run started from a conversation takes. Whether a start is
// permitted is the daemon's answer. A conflicting start opens the original run in this window.

import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import type {
  WorkflowDefinitionSummary,
  WorkflowCommand,
} from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { repositoryChoiceFor } from "./repository.js";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowDefinitionListCursor } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowRunStartRequest } from "@ai-sidekicks/contracts/workflow/run/control";

import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { workflowRunsRoute } from "#renderer/routing/readers.js";
import {
  heldIdAsWireId,
  readConflictingWorkflowRun,
  readWorkflowRunId,
} from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { CommandOutcome, ComposerCommandLine } from "../../types.js";
import {
  readWorkflowDefinitions,
  type ReadWorkflowDefinitionPage,
} from "./definition/enumeration.js";
import { matchWorkflowDefinition } from "./definition/match.js";
import { readWorkflowCommandLine } from "./grammar.js";

/** The two calls the line handler makes, both supplied by the caller. */
export interface WorkflowStartOperations {
  readonly readDefinitionPage: ReadWorkflowDefinitionPage;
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
  if (reading?.verb === undefined || input.sessionId === undefined) return FORWARD;
  const { verb } = reading;
  const sessionId = heldIdAsWireId<SessionId>(input.sessionId);
  const argument = reading.rest.trim();
  const { target } = input;
  if (verb === "list") {
    if (target === undefined || argument !== "") return FORWARD;
    target.frameStore.navigate({ kind: "workflows" });
    return APPLIED;
  }
  if (argument === "") return FORWARD;
  if (verb === "create") return author(verb, argument);

  async function control(command: WorkflowCommand): Promise<CommandOutcome> {
    if (target === undefined) return FORWARD;
    const reply = await callDaemon(target.bridge, "workflow.command.execute", {
      sessionId,
      command,
    });
    return reply.status === "served" ? APPLIED : reply;
  }
  async function results(workflowRunId: WorkflowRunId | undefined): Promise<CommandOutcome> {
    if (target === undefined || workflowRunId === undefined) return FORWARD;
    const reply = await callDaemon(target.bridge, "workflow.results.post", {
      sessionId,
      workflowRunId,
    });
    return reply.status === "served" ? APPLIED : reply;
  }

  if (verb === "cancel" || verb === "resume" || verb === "results") {
    const id = readWorkflowRunId(argument);
    if (verb !== "results")
      return id === undefined ? FORWARD : control({ kind: verb, workflowRunId: id });
    if (id !== undefined) return results(id);
  }
  const listed = await readWorkflowDefinitions(input.operations.readDefinitionPage);
  if (!listed.complete) return FORWARD;
  const match = readNamedCommand(listed.definitions, argument);
  if (match === undefined) return FORWARD;
  const { definition, tail } = match;
  const definitionId = definition.id;
  switch (verb) {
    case "fix":
    case "edit":
      return tail === "" ? FORWARD : author(verb, tail, definition);
    case "run":
      return await run(input, sessionId, definition, tail);
    case "results":
      return tail === "" ? results(definition.lastRun?.workflowRunId) : FORWARD;
    case "schedule":
      return tail === ""
        ? FORWARD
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
        : FORWARD;
    case "open":
    case "runs":
      if (tail !== "" || target === undefined) return FORWARD;
      target.frameStore.navigate(
        verb === "open"
          ? { kind: "workflows", tab: "builder", definitionId }
          : { kind: "workflows", tab: "runs", definitionId },
      );
      return APPLIED;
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

// Names may include spaces. Prefer the longest exact name before reading trailing arguments.
function readNamedCommand(
  definitions: readonly WorkflowDefinitionSummary[],
  line: string,
):
  | {
      readonly definition: WorkflowDefinitionSummary;
      readonly tail: string;
    }
  | undefined {
  const ends = new Set(definitions.map((definition) => definition.name.length));
  ends.add(line.length);
  for (const end of [...ends].sort((left, right) => right - left)) {
    if (end > line.length || (end < line.length && !/\s/u.test(line.charAt(end)))) continue;
    const match = matchWorkflowDefinition(definitions, line.slice(0, end));
    if (match.status === "matched")
      return { definition: match.definition, tail: line.slice(end).trim() };
  }
  return undefined;
}

async function run(
  input: WorkflowStartInput,
  sessionId: SessionId,
  definition: WorkflowDefinitionSummary,
  tail: string,
): Promise<CommandOutcome> {
  const entries: [string, string][] = [];
  if (tail !== "") {
    for (const pair of tail.split(/\s+(?=[^\s=]+=)/u)) {
      const at = pair.indexOf("=");
      if (at <= 0 || /\s/u.test(pair.slice(0, at))) return FORWARD;
      entries.push([pair.slice(0, at), pair.slice(at + 1)]);
    }
  }
  const request: WorkflowRunStartRequest = {
    clientIdempotencyKey: crypto.randomUUID(),
    workflowVersionId: definition.latestWorkflowVersionId,
    sessionId,
    mode: "chat",
    ...(entries.length === 0 ? {} : { input: [{ json: Object.fromEntries(entries) }] }),
  };
  async function start(attempt: WorkflowRunStartRequest): Promise<void> {
    try {
      await input.operations.startRun(attempt);
    } catch (failure) {
      if (!(failure instanceof RefusalError) || input.target === undefined) throw failure;
      const existing = readConflictingWorkflowRun(failure.refusal);
      if (existing === undefined) throw failure;
      input.target.frameStore.navigate(workflowRunsRoute(existing));
    }
  }
  try {
    await start(request);
  } catch (failure) {
    if (
      !(failure instanceof RefusalError) ||
      failure.refusal.code !== "workflow.run.repositoryRequired" ||
      input.target === undefined
    )
      throw failure;
    const projectId = await repositoryChoiceFor(input.target.sessionStore).choose();
    if (projectId === undefined) return { status: "not-run" };
    await start({
      ...request,
      projectId,
      clientIdempotencyKey: crypto.randomUUID(),
    });
  }
  return APPLIED;
}
