// A session's unsent draft as the daemon holds it, followed through `session.draft.subscribe`,
// which delivers the draft held now and again after each change: a save from any device, or a
// message a Stop put back. A draft that names staged files comes with what the daemon found for
// each, read from the staged set and the files a Stop returned to the draft on `session.read`. A
// draft naming only files the last read found reuses them on the echo of this window's own save.
// A failed or incomplete supplemental read leaves the revision in place and retries only its files.

import type { HeldSessionDraft } from "@ai-sidekicks/contracts/session/draft";
import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ChildHandle } from "@ai-sidekicks/contracts/agent/tree";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";

import { SESSION_DRAFT_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { callDaemon } from "./reply.js";

/** A returned message's stored file can be read or removed but can no longer be covered. */
export type DraftFile = MessageAttachmentSummary & { readonly returned?: boolean };

/**
 * One delivery: the draft as held, with each staged file it names in the draft's order, or word
 * that the draft could not be read.
 */
export type SessionDraftFrame =
  | {
      readonly kind: "held";
      readonly held: HeldSessionDraft;
      readonly files: readonly DraftFile[];
      /** The supplemental read spent its retries without resolving every named file. */
      readonly retryFiles?: () => void;
    }
  | { readonly kind: "lost" };

/** Follow one session's held draft, handing each frame on, until the handle releases it. */
export function followSessionDraft(
  bridge: PlatformBridge,
  sessionId: SessionId,
  childHandle: ChildHandle | undefined,
  clock: Clock,
  onFrame: (frame: SessionDraftFrame) => void,
): Unsubscribe {
  return new SessionDraftFollower(bridge, sessionId, childHandle, clock, onFrame).open();
}

/** One open of the stream, and the staged-file read each draft that names files takes. */
class SessionDraftFollower {
  readonly #bridge: PlatformBridge;
  readonly #sessionId: SessionId;
  readonly #childHandle: ChildHandle | undefined;
  readonly #fileRetries: ReadRetries;
  readonly #onFrame: (frame: SessionDraftFrame) => void;
  #closed = false;
  // The staged-file read in flight, aborted when a newer draft arrives or the stream is released.
  #filesRead: AbortController | undefined;
  // What the last completed staged-file read found for each file, by artifact.
  #found: ReadonlyMap<string, DraftFile> = new Map();

  public constructor(
    bridge: PlatformBridge,
    sessionId: SessionId,
    childHandle: ChildHandle | undefined,
    clock: Clock,
    onFrame: (frame: SessionDraftFrame) => void,
  ) {
    this.#bridge = bridge;
    this.#sessionId = sessionId;
    this.#childHandle = childHandle;
    this.#fileRetries = new ReadRetries(clock);
    this.#onFrame = onFrame;
  }

  public open(): Unsubscribe {
    const bridge = this.#bridge;
    const releaseStream = openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject: SESSION_DRAFT_STREAM,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, onEnded) =>
        bridge.daemon.subscribe(
          SESSION_DRAFT_STREAM,
          {
            sessionId: this.#sessionId,
            ...(this.#childHandle === undefined ? {} : { childHandle: this.#childHandle }),
          },
          deliver,
          onEnded,
        ),
      onFrame: (payload) => {
        this.#takeDraft(payload as HeldSessionDraft);
      },
      onReopenRefusal: (refusal) => {
        if (refusal !== undefined) {
          this.#onFrame({ kind: "lost" });
        }
      },
    });
    return () => {
      this.#closed = true;
      this.#fileRetries.cancel();
      this.#filesRead?.abort();
      this.#filesRead = undefined;
      releaseStream();
    };
  }

  #takeDraft(payload: HeldSessionDraft): void {
    this.#filesRead?.abort();
    this.#fileRetries.cancel();
    this.#filesRead = undefined;
    const named = payload.draft.extras.attachments ?? [];
    // A file that leaves with Send can return on Stop as a read-only copy of the same id.
    const retained = new Set<string>(named);
    this.#found = new Map([...this.#found].filter(([id]) => retained.has(id)));
    this.#onFrame({ kind: "held", held: payload, files: this.#filesNamed(named) });
    if (this.#closed) return;
    if (
      named.length === 0 ||
      (payload.returnBaseRevision === undefined &&
        named.every((artifactId) => this.#found.has(artifactId)))
    ) {
      this.#fileRetries.noteRead();
      return;
    }
    this.#readFiles(payload, named);
  }

  #readFiles(payload: HeldSessionDraft, named: readonly string[]): void {
    const filesRead = new AbortController();
    this.#filesRead = filesRead;
    void callDaemon(
      this.#bridge,
      "session.read",
      { sessionId: this.#sessionId },
      { signal: filesRead.signal },
    ).then((reply) => {
      if (filesRead.signal.aborted) {
        return;
      }
      if (reply.status !== "refused") {
        const { attachments, heldDraft } = reply.value.session;
        const found = new Map<string, DraftFile>(
          attachments.map((file) => [file.artifactId, file]),
        );
        for (const file of heldDraft.returnedAttachments ?? []) {
          found.set(file.artifactId, { ...file, returned: true });
        }
        const retained = new Set(named);
        this.#found = new Map([...found].filter(([id]) => retained.has(id)));
      }
      const files = this.#filesNamed(named);
      if (reply.status !== "refused" && files.length === named.length) {
        this.#fileRetries.noteRead();
      } else if (this.#fileRetries.noteFailed(() => this.#readFiles(payload, named)) === "spent") {
        this.#onFrame({
          kind: "held",
          held: payload,
          files,
          retryFiles: () => {
            if (filesRead.signal.aborted) return;
            this.#fileRetries.noteRead();
            this.#takeDraft(payload);
          },
        });
        return;
      }
      if (reply.status !== "refused") this.#onFrame({ kind: "held", held: payload, files });
    });
  }

  #filesNamed(named: readonly string[]): readonly DraftFile[] {
    return named.flatMap((artifactId) => {
      const file = this.#found.get(artifactId);
      return file === undefined ? [] : [file];
    });
  }
}
