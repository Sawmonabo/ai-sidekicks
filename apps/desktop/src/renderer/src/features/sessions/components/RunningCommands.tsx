import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import {
  AGENT_COMMAND_NOT_IN_FOREGROUND_CODE,
  type AgentCommandBackgroundTarget,
  type BridgeWait,
  type BridgeWaitId,
  type CommandOutputId,
  type RunningCommand,
} from "@ai-sidekicks/contracts/command";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { AGENT_CHILD_RUN_NOT_FOUND_CODE } from "@ai-sidekicks/contracts/run/children";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { Clock } from "#renderer/lib/clock.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { onNextAct } from "#renderer/lib/next-act-events.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { CommandTail, type LiveCommand } from "#renderer/lib/running-command.js";
import { BridgeFeeds } from "#renderer/services/daemon/bridge-feeds.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { followRunningCommands } from "#renderer/services/daemon/running-commands.js";
import { followToolCallStatuses } from "#renderer/services/daemon/tool-call-status.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  sessionChildRunLinks,
  type SessionChildRunLinksRead,
} from "#renderer/store/session/child-run-links.js";
import {
  RunningCommandsContext,
  type HelperTarget,
  type RunningCommandsReading,
  type ShowCommand,
} from "#renderer/store/session/commands.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { SessionToolStatuses } from "#renderer/store/session/tool-call-status.js";

/** A session and its detached Sidekicks pane share the stream, tails and pending controls. */
export function RunningCommands(props: {
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore | undefined;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const reading = useRunningCommands(props.bridge, props.sessionStore);
  return (
    <RunningCommandsContext value={reading}>
      {reading?.announcements.map(({ key, failure }) => (
        <CommandAnnouncement key={key} failure={failure} />
      ))}
      {props.children}
    </RunningCommandsContext>
  );
}

// Speak once at the origin, even if the matching row is off screen or drawn in several views.
function CommandAnnouncement({ failure }: { readonly failure: CommandFailure }): null {
  useAnnounceWhenChanged(failure.words, "assertive", { attempt: failure });
  return null;
}

interface CommandFailure {
  readonly source: object;
  readonly action: string;
  readonly words: string;
}

interface HelperMove {
  readonly childRunId: string;
  readonly target: HelperTarget;
  failure?: CommandFailure;
}

interface CommandEntry {
  command: RunningCommand;
  readonly tail: CommandTail;
  failure?: CommandFailure;
}

interface CommandsInView extends RunningCommandsReading {
  readonly announcements: readonly { readonly key: string; readonly failure: CommandFailure }[];
  readonly hasFailures: boolean;
}

const MOVE = "move to background";
const commandsByBridge = new BridgeFeeds(() => new WeakMap<SessionStore, SessionCommands>());

function useRunningCommands(
  bridge: PlatformBridge,
  sessionStore: SessionStore | undefined,
): CommandsInView | undefined {
  const clock = useClock();
  const ownerDocument = useOwnerWindow().document;
  const [source] = useState(() => ({}));
  const sessionId = sessionStore && readSessionId(sessionStore.sessionId);
  let commands: SessionCommands | undefined;
  if (sessionStore && sessionId) {
    const sessions = commandsByBridge.feedFor(bridge);
    commands = sessions.get(sessionStore);
    if (!commands) {
      commands = new SessionCommands(bridge, sessionStore, sessionId, clock);
      sessions.set(sessionStore, commands);
    }
  }
  const snapshot = useCallback(() => commands?.read(source), [commands, source]);
  const reading = useSyncExternalStore(commands?.subscribe ?? closedSession, snapshot);
  useEffect(() => {
    if (reading?.hasFailures && commands) return onNextAct(ownerDocument, commands.clearFailures);
    return undefined;
  }, [reading?.hasFailures, ownerDocument, commands]);
  return reading;
}

function closedSession(): () => void {
  return () => undefined;
}

class SessionCommands {
  readonly #bridge: PlatformBridge;
  readonly #session: SessionStore;
  readonly #sessionId: SessionId;
  readonly #clock: Clock;
  readonly #statuses: SessionToolStatuses;
  readonly #show = new Emitter<ShowCommand>("show running command");
  readonly #changes = new Emitter<void>("running commands");
  readonly #attempts = new GenerationLatch();
  readonly #helpers = new Map<string, HelperMove>();
  readonly #bridgeWaits = new Map<BridgeWaitId, BridgeWait>();
  #backgroundChildren: ReadonlySet<RunId> = new Set();
  #entries = new Map<CommandOutputId, CommandEntry>();
  #views = new WeakMap<object, CommandsInView>();
  #links: SessionChildRunLinksRead | undefined;
  #stop: (() => void) | undefined;

  public readonly subscribe = (listener: () => void): (() => void) => {
    const release = this.#changes.subscribe(listener);
    this.#stop ??= this.#follow();
    return () => {
      release();
      if (!this.#changes.hasSinks) {
        this.#stop?.();
        this.#stop = undefined;
      }
    };
  };

  public readonly clearFailures = (): void => {
    for (const [id, move] of this.#helpers) {
      if (move.failure !== undefined) this.#helpers.delete(id);
    }
    for (const entry of this.#entries.values()) delete entry.failure;
    this.#publish();
  };

  public constructor(
    bridge: PlatformBridge,
    session: SessionStore,
    sessionId: SessionId,
    clock: Clock,
  ) {
    this.#bridge = bridge;
    this.#session = session;
    this.#sessionId = sessionId;
    this.#clock = clock;
    this.#statuses = new SessionToolStatuses(sessionId);
  }

  public read(source: object): CommandsInView {
    const held = this.#views.get(source);
    if (held) return held;
    const announcements: { key: string; failure: CommandFailure }[] = [];
    const rows = Array.from(this.#entries.values(), (entry) => {
      if (entry.failure?.source === source) {
        announcements.push({ key: "command-" + entry.command.outputId, failure: entry.failure });
      }
      return this.#row(entry, source);
    });
    const failures = new Map<string, HelperMove>();
    for (const [id, move] of this.#helpers) {
      if (move.failure === undefined) continue;
      if (move.failure.source === source) {
        announcements.push({ key: "helper-" + id, failure: move.failure });
      }
      failures.set(move.childRunId, move);
    }
    const view: CommandsInView = {
      statuses: this.#statuses,
      rows,
      bridgeWaits: Array.from(this.#bridgeWaits.values()),
      backgroundChildren: this.#backgroundChildren,
      announcements,
      show: this.#show,
      links: this.#links,
      moveHelper: (id, target) => this.#moveHelper(id, target, source),
      hasFailures: failures.size > 0 || rows.some((row) => row.failure !== undefined),
      helperFailure: (child) => {
        const move = failures.get(child.childRunId);
        return move && matchesChild(child, move.target) ? move.failure?.words : undefined;
      },
    };
    this.#views.set(source, view);
    return view;
  }

  #follow(): () => void {
    const lease = sessionChildRunLinks.acquire(this.#session, () =>
      createChildRunLinks(this.#bridge, this.#session, this.#clock, readChildRunLinks),
    );
    this.#links = lease.read;
    const retireHelpers = lease.read.onChange(() => {
      const state = lease.read.state;
      if (state.kind === "loaded") this.#updateHelpers(state.value.children);
    });
    lease.read.start();
    this.#views = new WeakMap();
    const stopStatuses = followToolCallStatuses(
      this.#bridge,
      this.#sessionId,
      this.#clock,
      this.#statuses.publish,
    );
    const stop = followRunningCommands(this.#bridge, this.#sessionId, (frame) => {
      if (frame.kind === "output") {
        this.#entries
          .get(frame.outputId)
          ?.tail.append(frame.data, frame.endOffset, frame.fullOutputAvailable);
        return;
      }
      this.#bridgeWaits.clear();
      if (frame.kind === "commands") {
        for (const wait of frame.bridgeWaits) this.#bridgeWaits.set(wait.waitId, wait);
      }
      this.#backgroundChildren = new Set(frame.kind === "commands" ? frame.backgroundChildren : []);
      for (const [id, move] of this.#helpers) {
        if (move.target.kind === "bridge" && !this.#bridgeWaits.has(move.target.wait.waitId)) {
          this.#helpers.delete(id);
        }
      }
      const next = new Map<CommandOutputId, CommandEntry>();
      for (const command of frame.kind === "commands" ? frame.commands : []) {
        const held = this.#entries.get(command.outputId);
        if (held === undefined) {
          next.set(command.outputId, { command, tail: new CommandTail() });
          continue;
        }
        held.command = command;
        if (!command.waitingInForeground) {
          this.#attempts.supersede(held, MOVE);
          if (held.failure?.action === MOVE) delete held.failure;
        }
        next.set(command.outputId, held);
      }
      for (const [id, held] of this.#entries) {
        if (next.get(id) !== held) held.tail.dispose();
      }
      this.#entries = next;
      this.#publish();
    });
    return () => {
      stop();
      stopStatuses();
      this.#statuses.publish(undefined);
      retireHelpers();
      lease.release();
      this.#links = undefined;
      this.#bridgeWaits.clear();
      this.#backgroundChildren = new Set();
      this.#helpers.clear();
      for (const held of this.#entries.values()) held.tail.dispose();
      this.#entries.clear();
      this.#attempts.supersedeAll();
      this.#views = new WeakMap();
    };
  }

  #moveHelper(childRunId: string, target: HelperTarget, source: object): void {
    if (target.kind === "bridge") {
      if (childRunId !== target.wait.childRunId || !this.#bridgeWaits.has(target.wait.waitId))
        return;
    } else {
      const state = this.#links?.state;
      if (state?.kind !== "loaded") return;
      const child = state.value.children.find((link) => link.childRunId === childRunId);
      if (!matchesChild(child, target)) return;
    }
    const id = target.kind === "bridge" ? "wait-" + target.wait.waitId : childRunId;
    const held = this.#helpers.get(id);
    if (held && held.failure === undefined) return;
    const move: HelperMove = { childRunId, target };
    this.#helpers.set(id, move);
    if (held) this.#publish();
    void this.#move(target).then((reply) => {
      if (this.#helpers.get(id) !== move) return;
      if (reply.status === "served" || momentPassed(reply.refusal.code)) {
        // A native helper can start a fresh wait before the tree reports its previous move.
        // Bridge occurrences retire only with their own subscription entry.
        if (target.kind === "helper") this.#helpers.delete(id);
        return;
      }
      move.failure = { source, action: MOVE, words: refusedActWords(MOVE, reply.refusal) };
      this.#publish();
    });
  }

  #updateHelpers(children: readonly ChildRunLink[]): void {
    if (!this.#helpers.size) return;
    const live = new Map<string, ChildRunLink>(children.map((child) => [child.childRunId, child]));
    let changed = false;
    for (const [id, move] of this.#helpers) {
      if (move.target.kind === "helper" && !matchesChild(live.get(id), move.target)) {
        this.#helpers.delete(id);
        changed ||= move.failure !== undefined;
      }
    }
    if (changed) this.#publish();
  }

  #move(target: AgentCommandBackgroundTarget): Promise<DaemonReply<unknown>> {
    return callDaemon(this.#bridge, "agent.command.background", {
      sessionId: this.#sessionId,
      target,
    });
  }

  #publish(): void {
    this.#views = new WeakMap();
    this.#changes.emit();
  }

  #row(entry: CommandEntry, source: object): LiveCommand {
    const { command, tail } = entry;
    const { commandId, outputId } = command;
    const target = { sessionId: this.#sessionId, commandId, outputId };
    const perform = (action: string, send: () => Promise<DaemonReply<unknown>>): void => {
      if (this.#entries.get(outputId) !== entry) return;
      const move = action === MOVE ? this.#attempts.claim(entry, MOVE) : undefined;
      if (action === MOVE && (!move || !entry.command.canMoveToBackground)) {
        move?.release();
        return;
      }
      const latest = this.#attempts.supersedeAndClaim(entry, "latest");
      if (entry.failure !== undefined) {
        delete entry.failure;
        this.#publish();
      }
      void send().then((reply) => {
        // A positive receipt holds off repeated presses until the row moves or ends.
        if (reply.status === "refused") {
          if (
            !momentPassed(reply.refusal.code) &&
            latest.isCurrent &&
            (!move || move.isCurrent) &&
            this.#entries.get(outputId) === entry
          ) {
            entry.failure = { action, source, words: refusedActWords(action, reply.refusal) };
            this.#publish();
          }
          move?.release();
        }
        latest.release();
      });
    };
    return {
      command,
      tail,
      failure: entry.failure?.words,
      stop: () => perform("stop", () => callDaemon(this.#bridge, "agent.command.stop", target)),
      move: () => perform(MOVE, () => this.#move({ kind: "command", commandId, outputId })),
      write: (input) => {
        const promptId = command.prompt?.promptId;
        if (entry.command.prompt?.promptId !== promptId) return;
        perform("send input", () =>
          callDaemon(this.#bridge, "agent.command.write", {
            ...target,
            ...input,
            ...(promptId === undefined ? {} : { promptId }),
          }),
        );
      },
    };
  }
}

function momentPassed(code: string): boolean {
  return code === AGENT_COMMAND_NOT_IN_FOREGROUND_CODE || code === AGENT_CHILD_RUN_NOT_FOUND_CODE;
}

function matchesChild(child: ChildRunLink | undefined, target: HelperTarget): boolean {
  if (!child || isRunSettled(child.state)) return false;
  if (target.kind === "bridge") {
    return child.kind === "run" && child.childRunId === target.wait.childRunId;
  }
  return (
    child.kind === "providerChild" &&
    child.childHandle === target.childHandle &&
    child.runId === target.runId &&
    !child.isInBackground
  );
}
