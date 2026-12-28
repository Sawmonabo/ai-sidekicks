import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import type { WorkflowVersionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { Emitter } from "#renderer/lib/emitter.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { answerLost, callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { readConflictingWorkflowRun } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type {
  DaemonParams,
  DaemonResult,
  RegisteredDaemonMethod,
} from "#shared/daemon/method-bindings.js";
import type { Unsubscribe } from "#shared/preload-api.js";

/** The submitted command and the local source to which another press must still refer. */
export type RunIntent =
  | Start<"workflow.run.start">
  | (Start<"workflow.node.execute"> & { readonly reuseRun: WorkflowRunId | undefined })
  | (Start<"workflow.run.retry"> &
      Pick<WorkflowStep, "attempt" | "executionIndex"> & {
        readonly version: WorkflowVersionId;
      })
  | (Start<"workflow.run.rerun"> & { readonly version: WorkflowVersionId });

/** Every start command identifies the run to open, even when their other results differ. */
export type StartResult = Pick<DaemonResult<RunIntent["method"]>, "workflowRunId">;

/** A held start leaves the control that sent it. Runs keeps its refusal until dismissed or retried. */
export interface HeldFailure {
  readonly name: string;
  readonly key: string;
  readonly refusal: ExtendedRefusal;
  readonly intent: RunIntent | undefined;
}

/**
 * One workflow screen on one machine. The service can lose the reply after recording the run.
 * Only another press may recover it. Compare the exact payload and the source the person saw,
 * including details the daemon looks up itself. Never include those details on the wire.
 */
export class RunStarts {
  readonly #bridge: PlatformBridge;
  readonly #changes = new Emitter<void>("held workflow starts");
  readonly #pending = new Map<string, PendingStart>();
  #held: readonly HeldFailure[] = [];

  public readonly subscribe = (notify: () => void): Unsubscribe => this.#changes.subscribe(notify);
  public readonly failures = (): readonly HeldFailure[] => this.#held;

  public constructor(bridge: PlatformBridge) {
    this.#bridge = bridge;
  }

  /** A held press has its own Try again. A new press can queue identical work while paused. */
  public send(intent: RunIntent, heldName?: string): Promise<StartReply> {
    for (const [key, pending] of this.#pending) {
      if (!deepEqual(intent, pending.intent)) continue;
      if ("sending" in pending) {
        if (pending.heldName !== undefined) continue;
        if (heldName !== undefined) pending.heldName = heldName;
        return pending.sending;
      }
      this.#pending.delete(key);
      return this.#send(key, pending.intent, heldName);
    }
    return this.#send(crypto.randomUUID(), intent, heldName);
  }

  /** Editing or canceling the refused form ends that particular press. */
  public discard(refusal: ExtendedRefusal): void {
    for (const [key, pending] of this.#pending) {
      if ("refusal" in pending && pending.refusal === refusal) this.#pending.delete(key);
    }
  }

  /** Retry only the press whose refusal is still shown, even if another has identical inputs. */
  public retry(failure: HeldFailure): Promise<StartReply> | undefined {
    if (!failure.intent || !this.#held.includes(failure)) return undefined;
    this.dismiss(failure);
    return this.#send(failure.key, failure.intent, failure.name);
  }

  public dismiss(failure: HeldFailure): void {
    this.#held = this.#held.filter((entry) => entry !== failure);
    this.#changes.emit();
  }

  #send(key: string, intent: RunIntent, heldName: string | undefined): Promise<StartReply> {
    const sending = callDaemon(this.#bridge, intent.method, {
      ...intent.params,
      clientIdempotencyKey: key,
    }).then((reply) => {
      const pending = this.#pending.get(key);
      const name = pending && "sending" in pending ? pending.heldName : heldName;
      this.#pending.delete(key);
      if (reply.status === "refused" && readConflictingWorkflowRun(reply.refusal) === undefined) {
        const lost = answerLost(reply);
        if (name !== undefined) {
          this.#held = [
            ...this.#held,
            { name, key, refusal: reply.refusal, intent: lost ? intent : undefined },
          ];
          this.#changes.emit();
        } else if (lost) {
          this.#pending.set(key, { intent, refusal: reply.refusal });
        }
      }
      return reply;
    });
    // An ordinary control can remount before its promise settles. A queued press already left
    // its control for Runs, so the next press there is independent, even with the same input.
    if (heldName === undefined) this.#pending.set(key, { intent, sending });
    return sending;
  }
}

type PendingStart =
  | { readonly intent: RunIntent; readonly sending: Promise<StartReply>; heldName?: string }
  | { readonly intent: RunIntent; readonly refusal: ExtendedRefusal };

type Start<Method extends RegisteredDaemonMethod> = {
  readonly method: Method;
  readonly params: Omit<DaemonParams<Method>, "clientIdempotencyKey">;
};

type StartReply = DaemonReply<StartResult>;
