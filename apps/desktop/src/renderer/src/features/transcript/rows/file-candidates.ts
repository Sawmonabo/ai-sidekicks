import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { TRANSCRIPT_PATH_BATCH } from "@ai-sidekicks/contracts/transcript/path";
import type { CheckedFile, PictureCandidate } from "#renderer/components/Markdown/WorkspaceFile.js";
import type { Clock } from "#renderer/lib/clock.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { RefreshScheduler, type RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import type { ReadRound } from "#renderer/lib/reads/scope.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sameCheckout, watchWorkingFolder } from "#renderer/services/daemon/session/workspace.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  requestReadOnWindowFocus,
  type ReadTriggerTarget,
} from "#renderer/store/reads/triggers.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** One reading shared by the session's transcript and child logs, held only for visible names. */
export class FileCandidates implements ReadTriggerTarget {
  public readonly triggeringEventKinds: ReadTriggerTarget["triggeringEventKinds"] =
    NO_TRIGGERING_EVENT_KINDS;
  readonly #bridge: PlatformBridge;
  readonly #session: SessionStore;
  readonly #sessionId: SessionId;
  readonly #clock: Clock;
  readonly #retries: ReadRetries;
  readonly #changes = new Emitter<ReadonlySet<string>>("workspace files");
  readonly #visible = new Map<string, Candidate>();
  readonly #pending = new Set<string>();
  readonly #failed = new Set<string>();
  readonly #windows = new Map<Window, { readers: number; stop: () => void }>();
  #scheduler: RefreshScheduler | undefined;
  #stop: (() => void) | undefined;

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
    this.#retries = new ReadRetries(clock);
  }

  public file(path: string): CheckedFile | undefined {
    const current = this.#visible.get(path)?.current;
    return typeof current === "string" ? undefined : current?.file;
  }

  /** Refresh the picture header on a disk notice even if its link still points to the same name. */
  public candidate(path: string): PictureCandidate {
    return this.#visible.get(path)?.current ?? "loading";
  }

  public requestRead(reason: RefreshReason): void {
    this.#scheduler?.request(reason);
  }

  public subscribe(owner: Window, paths: ReadonlySet<string>, listener: () => void): () => void {
    if (paths.size === 0) return () => undefined;
    let focus = this.#windows.get(owner);
    if (!focus) {
      focus = { readers: 0, stop: requestReadOnWindowFocus(this, owner) };
      this.#windows.set(owner, focus);
    }
    focus.readers += 1;
    const hadPending = this.#pending.size > 0;
    for (const path of paths) {
      const entry = this.#visible.get(path);
      if (entry) {
        entry.readers += 1;
      } else {
        this.#visible.set(path, { readers: 1, current: "loading" });
        this.#pending.add(path);
      }
    }
    // A single paragraph can name many files. Redraw it once per changed batch.
    const detach = this.#changes.subscribe((changed) => {
      for (const path of changed) {
        if (paths.has(path)) {
          listener();
          return;
        }
      }
    });
    if (!this.#scheduler) this.#start();
    if (!hadPending && this.#pending.size > 0) this.requestRead("subscribe");
    let active = true;
    return () => {
      if (!active) return;
      active = false;
      detach();
      focus.readers -= 1;
      if (focus.readers === 0) {
        focus.stop();
        this.#windows.delete(owner);
      }
      for (const path of paths) {
        const entry = this.#visible.get(path);
        if (!entry) continue;
        entry.readers -= 1;
        if (entry.readers === 0) {
          this.#visible.delete(path);
          this.#pending.delete(path);
          if (this.#failed.delete(path) && this.#failed.size === 0) this.#retries.noteRead();
        }
      }
      if (this.#visible.size === 0) {
        this.#stop?.();
        this.#stop = undefined;
        this.#scheduler?.dispose();
        this.#scheduler = undefined;
      }
    };
  }

  #start(): void {
    this.#scheduler = new RefreshScheduler({
      clock: this.#clock,
      perform: (reasons, round) => this.#resolve(reasons, round),
    });
    // The shared feed sends an empty notice after reopening, including after reconnect.
    this.#stop = watchWorkingFolder(
      this.#bridge,
      this.#session,
      this.#sessionId,
      this.#clock,
      (change) => this.requestRead(change ? "terminal-event" : "reconnect"),
    );
  }

  async #resolve(reasons: readonly RefreshReason[], round: ReadRound): Promise<void> {
    // A mount adds only its own candidates. A folder change or reconnect can invalidate any
    // visible name, including one that was plain text while a distribution was asleep.
    const demanded = new Set(this.#pending);
    if (reasons.includes("timed-retry")) {
      for (const path of this.#failed) demanded.add(path);
    }
    const names = reasons.every((reason) => reason === "subscribe" || reason === "timed-retry")
      ? [...demanded]
      : [...this.#visible.keys()];
    this.#pending.clear();
    let refused = false;
    for (let start = 0; start < names.length; start += TRANSCRIPT_PATH_BATCH) {
      const paths = names
        .slice(start, start + TRANSCRIPT_PATH_BATCH)
        .filter((path) => this.#visible.has(path) && !this.#pending.has(path));
      const [first, ...rest] = paths;
      if (first === undefined) continue;
      const reply = await callDaemon(
        this.#bridge,
        "transcript.path.resolve",
        { sessionId: this.#sessionId, paths: [first, ...rest] },
        { signal: round.signal },
      );
      if (!round.isCurrent) return;
      const result = reply.status === "served" ? reply.value : undefined;
      const changed = new Set<string>();
      for (const [index, path] of paths.entries()) {
        const entry = this.#visible.get(path);
        if (!entry || this.#pending.has(path)) continue;
        if (result) {
          this.#failed.delete(path);
        } else {
          this.#failed.add(path);
          refused = true;
        }
        const answer = result?.paths[index];
        const next =
          result && answer?.path === path && answer.file
            ? { ...answer.file, candidate: path, checkout: result.checkout }
            : undefined;
        const previous = entry.current;
        if (!next) {
          const status = result ? "unavailable" : "refused";
          if (previous === status) continue;
          entry.current = status;
        } else if (typeof previous !== "string" && sameTarget(previous.file, next)) {
          if (!reasons.includes("terminal-event") && !reasons.includes("reconnect")) continue;
          // Invalidate the picture header, but retain any pending link press.
          entry.current = { file: previous.file };
        } else {
          entry.current = { file: next };
        }
        changed.add(path);
      }
      if (changed.size > 0) this.#changes.emit(changed);
    }
    if (this.#failed.size === 0) {
      this.#retries.noteRead();
    } else if (refused) {
      this.#retries.noteFailed(() => this.requestRead("timed-retry"));
    }
  }
}

interface Candidate {
  readers: number;
  current: PictureCandidate;
}

// A fresh reading of the same file must not reset the link's pending press or refusal.
function sameTarget(previous: CheckedFile, next: CheckedFile): boolean {
  return (
    previous.path === next.path &&
    previous.line === next.line &&
    previous.column === next.column &&
    sameCheckout(previous.checkout, next.checkout)
  );
}
