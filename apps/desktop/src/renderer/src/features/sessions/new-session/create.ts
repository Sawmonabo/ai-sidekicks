import type { ExecutionMode } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionCreateRequest, SessionLead } from "@ai-sidekicks/contracts/session/directory";
import type {
  PermissionLevel,
  SessionMode,
} from "@ai-sidekicks/contracts/session/controls/methods";

import type { NewSessionProject } from "./control-contract.js";

/** The draft's choices. Leaving a control untouched preserves the driver's starting value. */
export interface SessionStartChoice {
  readonly project: NewSessionProject | undefined;
  readonly defaultCheckout: ExecutionMode | undefined;
  readonly lead: SessionLead | undefined;
  readonly permissionLevel: PermissionLevel | undefined;
  readonly sessionMode: SessionMode | undefined;
}

/** Every create member except the key, with the chat and project arms kept distinct. */
export type PendingCreate = WithoutKey<SessionCreateRequest>;

/** A draft retains keys across lost replies, including failures after the session was recorded. */
export class UnsettledCreateKeys {
  readonly #keys = new Map<string, string>();

  /** A repeated press with unchanged choices asks for the same session. */
  public requestFor(request: PendingCreate): SessionCreateRequest {
    const identity = createIdentityOf(request);
    let clientIdempotencyKey = this.#keys.get(identity);
    if (clientIdempotencyKey === undefined) {
      clientIdempotencyKey = crypto.randomUUID();
      this.#keys.set(identity, clientIdempotencyKey);
    }
    return { ...request, clientIdempotencyKey };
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
    ...(permissionLevel === undefined ? {} : { permissionLevel }),
    ...(sessionMode === undefined ? {} : { sessionMode }),
  };
  if (project === undefined) {
    return { ...controls, binding: { kind: "chat" } };
  }
  const executionMode = project.executionMode ?? defaultCheckout;
  return executionMode === undefined
    ? undefined
    : {
        ...controls,
        binding: { kind: "project", projectId: project.projectId, executionMode },
      };
}

type WithoutKey<Request> = Request extends unknown ? Omit<Request, "clientIdempotencyKey"> : never;

// The key covers the entire request, with object members in name order, including driver options.
function createIdentityOf(request: PendingCreate): string {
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
