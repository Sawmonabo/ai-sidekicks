// Moving what the lead's turn waits on in the foreground to the background, asked from anywhere in
// the window (Ctrl+B) and answered by the mounted composer, which follows its session's running
// commands and its agent tree. The ask is an event, not a store: an ask with no composer mounted
// reaches nobody. Whether anything can move is published beside it, so Ctrl+B is bound only then
// and is otherwise the line's own key.

import type {
  AgentCommandBackgroundRequest,
  AgentCommandBackgroundTarget,
  RunningCommand,
} from "@ai-sidekicks/contracts/command";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { isRunSettled } from "#renderer/lib/run-state.js";

/** What the lead's turn may wait on in the foreground, as the composer last read it. */
export interface LeadForeground {
  /** The live run addressed by this session’s lead. */
  readonly leadRunId: string | undefined;
  /** The session's running commands. */
  readonly commands: readonly RunningCommand[];
  /** An empty tree confirms no child runs. A failed or pending read leaves ownership unknown. */
  readonly children: readonly ChildRunLink[] | undefined;
  /** Whether the lead's provider reports that it moves a helper of its own. */
  readonly canMoveHelpers: boolean;
}

/** The one thing the ask carries: that somebody asked. */
type BackgroundRequest = Readonly<Record<string, never>>;

const backgroundRequests = new Emitter<BackgroundRequest>("composer background request");

/** Ask the mounted composer to move what its session's lead waits on to the background. */
export function requestMoveToBackground(): void {
  if (backgroundMoveAvailability.child !== undefined) {
    backgroundMoveAvailability.child.move?.();
    return;
  }
  backgroundRequests.emit({});
}

/** The composer's side: act when asked, until the handle releases it. */
export function subscribeToBackgroundRequests(act: () => void): Unsubscribe {
  return backgroundRequests.subscribe(() => {
    act();
  });
}

/** Say whether anything can move now; the composer publishes `false` as it unmounts. */
export function publishCanMoveToBackground(canMove: boolean): void {
  backgroundMoveAvailability.publish(canMove);
}

/** Whether anything can move now, as the mounted composer last said. */
export function readCanMoveToBackground(): boolean {
  return backgroundMoveAvailability.read();
}

/** Watch whether anything can move. */
export function subscribeToCanMoveToBackground(listener: () => void): Unsubscribe {
  return backgroundMoveAvailability.subscribe(listener);
}

/**
 * Send one background request for each thing the lead's turn waits on in the foreground: every
 * running command of the lead the provider offers to move, then every helper of the lead not in
 * the background, as the provider's own Ctrl+B moves all of them at once. Sends nothing where
 * there is none: the control does not exist then. Each request names the session and one target.
 */
export function moveToBackground(
  sessionId: SessionId,
  foreground: LeadForeground,
  send: (request: AgentCommandBackgroundRequest) => void,
): void {
  for (const target of findForegroundTargets(foreground)) {
    send({ sessionId, target });
  }
}

/** Whether the lead waits on anything in the foreground that can move to the background. */
export function canMoveToBackground(foreground: LeadForeground): boolean {
  return findForegroundTargets(foreground).length > 0;
}

/** A provider's own helper as the agent tree names it. */
type HelperLink = Extract<ChildRunLink, { kind: "providerChild" }>;

/**
 * The lead's movable commands, then its own helpers still live and not in the background. A
 * command or helper inside a child run is that child's, and a helper under another helper is
 * waited on by that helper. A tree can lag a new child, so match commands to the lead's live run.
 */
function findForegroundTargets(
  foreground: LeadForeground,
): readonly AgentCommandBackgroundTarget[] {
  const commands = foreground.commands
    .filter((command) => command.canMoveToBackground && command.runId === foreground.leadRunId)
    .map(
      (command): AgentCommandBackgroundTarget => ({
        kind: "command",
        commandId: command.commandId,
        outputId: command.outputId,
      }),
    );
  if (!foreground.canMoveHelpers || foreground.children === undefined) {
    return commands;
  }
  const childRunIds = new Set(foreground.children.map((link) => link.childRunId));
  const helpers = foreground.children
    .filter(
      (link): link is HelperLink =>
        link.kind === "providerChild" &&
        link.parentChildHandle === undefined &&
        !childRunIds.has(link.runId) &&
        !link.isInBackground &&
        !isRunSettled(link.state),
    )
    .map(
      (helper): AgentCommandBackgroundTarget => ({
        kind: "helper",
        runId: helper.runId,
        childHandle: helper.childHandle,
      }),
    );
  return [...commands, ...helpers];
}

/** Whether the mounted composer's session waits on anything it can move to the background. */
class BackgroundMoveAvailability {
  readonly #changes = new Emitter<void>("composer background move availability");
  #canMove = false;
  public child: { readonly move: (() => void) | undefined } | undefined;

  public read = (): boolean =>
    this.child === undefined ? this.#canMove : this.child.move !== undefined;

  public subscribe = (listener: () => void): Unsubscribe => this.#changes.subscribe(listener);

  public focus(move: (() => void) | undefined): Unsubscribe {
    const focused = { move };
    this.child = focused;
    this.#changes.emit();
    return () => {
      if (this.child === focused) {
        this.child = undefined;
        this.#changes.emit();
      }
    };
  }

  public publish(canMove: boolean): void {
    if (this.#canMove !== canMove) {
      this.#canMove = canMove;
      this.#changes.emit();
    }
  }
}

const backgroundMoveAvailability = new BackgroundMoveAvailability();

/** A child holding focus takes the background chord, even when it has nothing left to move. */
export function focusChildBackground(
  child: ChildRunLink,
  canMoveHelpers: boolean,
  move: (target: Extract<AgentCommandBackgroundTarget, { kind: "helper" }>) => void,
): Unsubscribe {
  return backgroundMoveAvailability.focus(
    child.kind === "providerChild" &&
      canMoveHelpers &&
      !child.isInBackground &&
      !isRunSettled(child.state)
      ? () => move({ kind: "helper", runId: child.runId, childHandle: child.childHandle })
      : undefined,
  );
}
