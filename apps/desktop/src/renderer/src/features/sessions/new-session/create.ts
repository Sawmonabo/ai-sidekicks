import type { EffortToggleSelection } from "@ai-sidekicks/contracts/agent/provider-binding";
import type { ExecutionMode } from "@ai-sidekicks/contracts/repo/mount";
import type {
  SessionCreateRequest,
  SessionCreateResponse,
  SessionLead,
} from "@ai-sidekicks/contracts/session/directory";
import type {
  PermissionLevel,
  SessionMode,
} from "@ai-sidekicks/contracts/session/controls/methods";

import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { NewSessionProject } from "./control-contract.js";

/** The draft's choices. Leaving a control untouched preserves the driver's starting value. */
export interface SessionStartChoice {
  readonly effortToggle?: EffortToggleSelection | undefined;
  readonly project: NewSessionProject | undefined;
  readonly defaultCheckout: ExecutionMode | undefined;
  readonly lead: SessionLead | undefined;
  readonly useProviderModel?: boolean;
  readonly permissionLevel: PermissionLevel | undefined;
  readonly sessionMode: SessionMode | undefined;
}

/** The draft's choices before the first send assigns its request key. */
export type PendingCreate = WithoutKey<DraftCreateRequest>;

/** One unanswered create per draft. Only a confirmed absence frees it to use another key. */
export class UnsettledCreate {
  #pending: { identity: string; request: DraftCreateRequest } | undefined;

  /** Recover a committed session even when the person changed a choice before retrying. */
  public async submit(
    bridge: PlatformBridge,
    request: PendingCreate,
    ownsDraft: () => boolean,
  ): Promise<DaemonReply<CreatedSession>> {
    const identity = createIdentityOf(request);
    const pending = this.#pending;
    if (pending !== undefined && pending.identity !== identity) {
      const { clientIdempotencyKey } = pending.request;
      const read = await callDaemon(bridge, "session.create.read", { clientIdempotencyKey });
      if (read.status === "refused") {
        return read;
      }
      if (!ownsDraft()) {
        return { status: "refused", refusal: abandonedReadRefusal() };
      }
      if (read.value.session !== null) {
        const original = pending.request;
        if (read.value.session.state === "provisioning") {
          const finish = await callDaemon(bridge, "session.create", original);
          return finish.status === "refused"
            ? finish
            : { status: "served", value: { session: finish.value, original } };
        }
        return {
          status: "served",
          value: { session: read.value.session, original },
        };
      }
      this.#pending = undefined;
    }
    this.#pending ??= {
      identity,
      request: { ...request, clientIdempotencyKey: crypto.randomUUID() },
    };
    const created = await callDaemon(bridge, "session.create", this.#pending.request);
    return created.status === "refused"
      ? created
      : { status: "served", value: { session: created.value } };
  }
}

/** Build the create only when both its lead and its destination are ready. */
export function pendingCreate(choice: SessionStartChoice): PendingCreate | undefined {
  const { project, defaultCheckout, lead, permissionLevel, sessionMode } = choice;
  if (lead === undefined) {
    return undefined;
  }
  const controls = {
    lead,
    ...(choice.effortToggle === undefined ? {} : { effortToggle: choice.effortToggle }),
    ...(choice.useProviderModel ? { useProviderModel: true as const } : {}),
    ...(permissionLevel === undefined ? {} : { permissionLevel }),
    ...(sessionMode === undefined ? {} : { sessionMode }),
  };
  if (project === undefined) {
    return { ...controls, binding: { kind: "chat" } };
  }
  const executionMode =
    project.executionMode ??
    (project.requestHead === undefined ? defaultCheckout : "provisionedWorktree");
  return executionMode === undefined
    ? undefined
    : {
        ...controls,
        ...(project.groupId === undefined ? {} : { groupId: project.groupId }),
        binding: {
          kind: "project",
          projectId: project.projectId,
          executionMode,
          ...(project.requestHead === undefined ? {} : { requestHead: project.requestHead }),
        },
      };
}

/** Recover changed controls only when the unanswered press still targets this reviewed checkout. */
export function changedRequestCheckout(original: PendingCreate, next: PendingCreate): boolean {
  const reviewed = (binding: PendingCreate["binding"]): boolean =>
    binding.kind === "project" && binding.requestHead !== undefined;
  return (
    (reviewed(original.binding) || reviewed(next.binding)) &&
    createIdentityOf(original.binding) !== createIdentityOf(next.binding)
  );
}

type DraftCreateRequest = Extract<SessionCreateRequest, { lead: SessionLead }>;

type WithoutKey<Request> = Request extends unknown ? Omit<Request, "clientIdempotencyKey"> : never;

interface CreatedSession {
  readonly session: SessionCreateResponse;
  readonly original?: PendingCreate;
}

// The key covers the entire request, with object members in name order, including driver options.
function createIdentityOf(request: PendingCreate | PendingCreate["binding"]): string {
  return JSON.stringify(request, (_name: string, value: unknown): unknown =>
    typeof value === "object" && value !== null && !Array.isArray(value)
      ? Object.fromEntries(
          Object.entries(value as Record<string, unknown>).sort(([left], [right]) =>
            left < right ? -1 : 1,
          ),
        )
      : value,
  );
}
