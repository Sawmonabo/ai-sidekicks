// What the transcript and a failed send ask of one session's composer: words handed back to the
// draft, with what a send took from it, a waiting message put into the draft to edit, and a waiting
// message sent ahead of the turn. The transcript and the composer are separate features, so the
// composer serves these requests here, on the session store both read, and the transcript reads
// back which waiting message is being edited. The regular draft still saves while away. Only a
// request arriving before that draft exists waits for its first mount. A command's refusal after its line
// cleared waits here the same way, so the session's composer draws it whenever it is in view,
// until the person's next key or edit in its line or its next act.

import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import type { PictureRequest } from "../window/pane-open-requests.js";
import type { FilePathRef } from "#shared/preload-api.js";
import type {
  DiffBlock,
  DiffBand,
  DiffCommit,
  DiffCatalogFile,
  DiffFile,
  GitDiffFrame,
} from "@ai-sidekicks/contracts/git/local";
import type { WorkflowRunStartRequest } from "@ai-sidekicks/contracts/workflow/run/control";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import type { SessionRestoreResend } from "@ai-sidekicks/contracts/session/restore";
import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";

import type { DraftCaret, UnansweredSend } from "./sent-messages.js";
import type { HeldValues } from "./held-values.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** A literal change may only select a real diff row. A checked file can also stand alone. */
export type ReviewFile =
  | {
      readonly path: string;
      readonly changeOnly: true;
      readonly ordinal: number;
      readonly line?: never;
    }
  | { readonly path: string; readonly changeOnly: false; readonly line?: number | undefined };

/** A commit's first readable piece. Longer subjects stay with the selected comparison. */
export type ReviewCommit = DiffCommit & { readonly subjectBytes?: number };

/** Random access for the picker, scoped to this comparison's subscription. */
export interface ReviewCommits {
  readonly count: number;
  readonly read: (
    start: number,
    count: number,
    signal: AbortSignal,
  ) => Promise<readonly ReviewCommit[]>;
  readonly subject: (
    index: number,
    piece: number,
    commit: ReviewCommit,
    signal: AbortSignal,
  ) => Promise<{ readonly text: string; readonly hasNext: boolean }>;
}

/** A selected comparison. The opening intent, restore or displayed pane owns it in turn. */
export interface ReviewComparison extends GitDiffFrame {
  /** One page of consecutive files. Advance by the number received. */
  readonly files: (
    start: number,
    count: number,
    signal: AbortSignal,
  ) => Promise<readonly DiffCatalogFile[]>;
  readonly find: (path: string, signal: AbortSignal) => Promise<number | undefined>;
  readonly picture: (
    file: number,
    change: DiffFile["kind"],
    signal: AbortSignal,
  ) => ReturnType<PictureRequest["read"]>;
  readonly editor: (file: number, signal: AbortSignal) => Promise<FilePathRef | undefined>;
  /** A bounded slice of the global band directory, beginning at this exact ordinal. */
  readonly layout: (start: number, signal: AbortSignal) => Promise<readonly DiffBand[]>;
  readonly blocks: (
    start: number,
    count: number,
    signal: AbortSignal,
  ) => Promise<readonly DiffBlock[]>;
  readonly commits?: ReviewCommits;
  /** The subscription ended unexpectedly. Explicit disposal does not report a loss. */
  readonly lost: AbortSignal;
  readonly bytes: (
    file: number,
    offset: number,
    length: number,
    signal: AbortSignal,
  ) => Promise<Uint8Array>;
  /** Move from the last owner's signal to the next, or to explicit disposal. */
  readonly transfer: (signal?: AbortSignal) => void;
  readonly release: () => void;
}

/** An explicit checkout comparison from the composer, the held notes, or an open request. */
export type ReviewDestination =
  | {
      readonly value: ReviewComparison;
      readonly checkout?: ReviewCheckout;
      readonly file?: ReviewFile;
    }
  | "notes"
  | "resume"
  | "changes"
  | { readonly request: ChangeRequestIdentity };

/**
 * What a send took out of the held draft: the extras it carried, the staged files they name, and
 * the call each skill pick wrote into the line, so a send that comes back puts each back as it was.
 */
export interface SentDraftExtras {
  readonly extras: SessionDraftExtras;
  readonly files: readonly MessageAttachmentSummary[];
  readonly callFormByPick: ReadonlyMap<string, string>;
}

/** A pane can show the draft holder's refusal for as long as this control is present. */
export interface DraftSaveOwner {
  /** Each failed send shows the outcome on its own line while that line is mounted. */
  readonly failedSend?: true;
  readonly signal: AbortSignal;
  readonly publish: (refusal: ExtendedRefusal | undefined) => void;
}

/** What goes back into the draft: words, ahead of anything typed, and what a send took too. */
export interface DraftHandBack {
  /** A failed send reports its own save. A pane owns the line while it is still on screen. */
  readonly saveFailureOwner?: DraftSaveOwner;
  /** A retry of the same Review transfer must save the existing text only. */
  readonly reviewNotes?: true;
  /** A single staged attachment edited outside the composer leaves its words untouched. */
  readonly attachmentEdit?: {
    readonly previous: string | undefined;
    readonly next: MessageAttachmentSummary | undefined;
    readonly focus: boolean;
  };
  readonly unanswered?: UnansweredSend;
  readonly unansweredWorkflow?: WorkflowRunStartRequest;
  readonly words: string;
  /** Insert a selection below the existing draft and move the caret to its end. */
  readonly append?: true;
  readonly caret?: DraftCaret;
  /** What a failed send took from the held draft, which goes back with its words. */
  readonly sent?: SentDraftExtras;
}

/** The message being edited, sent as a queue replacement or a restore with a resend. */
export type MessageEdit = {
  readonly rowKey: string;
  readonly content: string;
  readonly attachments: readonly MessageAttachmentSummary[];
} & (
  | {
      readonly queueItemId: string;
      readonly callFormByPick?: ReadonlyMap<string, string> | undefined;
      readonly resend?: never;
      readonly original: Pick<
        SessionDraftExtras,
        "skills" | "agents" | "outputSpeedForTurn" | "workspaceId" | "fileMentions" | "mentions"
      >;
      readonly leave?: never;
    }
  | {
      readonly queueItemId?: never;
      readonly original: SessionRestoreResend;
      readonly resend: (message: SessionRestoreResend) => Promise<void>;
      readonly leave: () => void;
    }
);

/** An edit and the draft set aside until the edit is sent or discarded. */
export type DraftEdit = MessageEdit & {
  /** Temporary text, settings and copies shared only by views editing this row. */
  readonly held: HeldValues;
  readonly finish: (discard: boolean) => void;
  /** Defer a view's hand-back until the service identifies the submitted edit's owner. */
  readonly beginResend: (message: SessionRestoreResend) => (serviceOwnsEdit: boolean) => void;
  readonly hasChanges: () => boolean;
  readonly discardRequested?: boolean;
};

/** The acts the composer performs when the transcript asks for them. */
export interface ComposerRequestHandlers {
  /** Whether the regular draft has unsent words or picks. */
  readonly hasDraft: () => boolean;
  /** Whether a failed attachment save can be retried without staging a new attachment. */
  readonly hasAttachment: (id: string) => boolean;
  /**
   * Puts the words back into the draft, ahead of anything typed there, and what the send took back
   * beside them. Answers the refusal of the save that carries them, or `undefined` once it lands.
   */
  readonly returnToDraft: (handBack: DraftHandBack) => Promise<ExtendedRefusal | undefined>;
  /** Puts a message into the draft to edit, holding what the draft held aside. */
  readonly beginEdit: (edit: MessageEdit) => void;
  /** Delivers the waiting item first, ahead of the rest. Rejects with the service's refusal. */
  readonly sendNow: (queueItemId: string) => Promise<void>;
}

/**
 * One session's requests to its composer, the waiting message the draft is editing, and the late
 * refusal its line draws.
 */
export class ComposerRequests {
  readonly #reviewChanges = new Emitter<void>("checkout review");
  #review: ReviewDestination | undefined;

  /** The visible transcript resolves commands in the same window as the composer. */
  public transcript:
    | {
        readonly copy: (ordinal: number) => boolean;
        readonly fork: (name: string) => boolean;
      }
    | undefined;

  readonly #changes = new Emitter<void>("composer requests");

  readonly #handlers: ComposerRequestHandlers[] = [];
  #draft: SessionDraftOwner | undefined;
  readonly #lifetime = new AbortController();
  /** One owner for the session's draft and pending receipt, across individual view closes. */
  public readonly lifetime = this.#lifetime.signal;

  #edit: DraftEdit | undefined = undefined;

  #lateRefusal: ExtendedRefusal | undefined = undefined;
  /** Hand-backs made while no composer was mounted, in the order made, each with its answer. */
  #waitingHandBacks: {
    readonly handBack: DraftHandBack;
    readonly answer: (refusal: Promise<ExtendedRefusal | undefined> | ExtendedRefusal) => void;
  }[] = [];
  /** The waiting message the draft is editing, or `undefined`. */
  public editSnapshot = (): DraftEdit | undefined => this.#edit;
  /** The refusal a command's answer brought after its line cleared, or `undefined`. */
  public lateRefusalSnapshot = (): ExtendedRefusal | undefined => this.#lateRefusal;
  /** Watch which waiting message the draft is editing, and the late refusal. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  /** Keep the regular draft available when a late send settles after the view has gone. */
  public holdDraft(draft: SessionDraftOwner): void {
    if (this.lifetime.aborted) draft.dispose();
    else this.#draft = draft;
  }

  /** Save only this conversation before its history and attachments are captured. */
  public async flushDraft(): Promise<ExtendedRefusal | undefined> {
    if (this.lifetime.aborted) return SESSION_GONE;
    return this.#draft?.flush();
  }

  /** The session disappeared or its registry shut down. A view close alone never calls this. */
  public dispose(): void {
    this.#lifetime.abort();
    this.discardReview();
    this.#draft?.dispose();
    this.#draft = undefined;
    for (const { answer } of this.#waitingHandBacks) answer(SESSION_GONE);
    this.#waitingHandBacks = [];
  }

  /** Hand the comparison or Notes tab that opened Review to the mounted or next pane. */
  public review(changes: ReviewDestination): void {
    this.discardReview();
    if (typeof changes === "object" && "value" in changes) {
      if (this.lifetime.aborted) {
        changes.value.release();
        return;
      }
      changes.value.transfer();
    }
    this.#review = changes;
    this.#reviewChanges.emit();
  }

  /** A newer press, failed open or session disposal releases an unclaimed selection. */
  public discardReview(expected?: ReviewDestination): void {
    if (expected !== undefined && this.#review !== expected) return;
    const held = this.takeReview();
    if (typeof held === "object" && "value" in held) held.value.release();
  }

  /** Consume the pending comparison exactly once, leaving reloads to ask the daemon. */
  public takeReview(): ReviewDestination | undefined {
    const changes = this.#review;
    this.#review = undefined;
    return changes;
  }

  /** Refresh an already open pane when a command supplies a new comparison. */
  public onReview(signal: () => void): () => void {
    return this.#reviewChanges.subscribe(signal);
  }

  /**
   * The mounted composer serves the requests until the returned function is called, taking first
   * every hand-back that waited for it.
   */
  public serve(handlers: ComposerRequestHandlers): () => void {
    this.#handlers.push(handlers);
    const waiting = this.#waitingHandBacks;
    this.#waitingHandBacks = [];
    for (const { handBack, answer } of waiting) {
      answer(handlers.returnToDraft(handBack));
    }
    return () => {
      const index = this.#handlers.indexOf(handlers);
      if (index >= 0) {
        this.#handlers.splice(index, 1);
      }
      if (this.#handlers.length === 0 && this.#edit?.resend !== undefined) {
        this.publishEdit(undefined, !this.#edit.hasChanges());
      }
    };
  }

  /**
   * A mounted composer can also set the caret. A late reply still saves through its own draft.
   */
  public async returnToDraft(handBack: DraftHandBack): Promise<ExtendedRefusal | undefined> {
    if (this.lifetime.aborted) return SESSION_GONE;
    const handlers = this.#handlers.at(-1);
    if (handlers !== undefined) {
      return await handlers.returnToDraft(handBack);
    }
    if (this.#draft) return await this.#draft.restoreMessage(handBack);
    return await new Promise<ExtendedRefusal | undefined>((resolve) => {
      this.#waitingHandBacks.push({ handBack, answer: resolve });
    });
  }

  /** Reading a selection can outlast a move. Only append to a draft still accepting edits. */
  public async appendToDraft(words: string): Promise<void> {
    if (!this.#draft?.canAppend()) return;
    await this.returnToDraft({ words, append: true });
  }

  /** Whether a restore would affect a draft the person already started. */
  public hasDraft(): boolean {
    const owner = this.#handlers.at(-1) ?? this.#draft;
    return this.#waitingHandBacks.length > 0 || owner?.hasDraft() === true;
  }

  /** A staged sheet belongs to this draft only until its exact chip leaves it. */
  public onAttachmentRemoved(id: string, release: () => void): (() => void) | undefined {
    const draft = this.#draft;
    if (!draft?.hasAttachment(id)) {
      release();
      return undefined;
    }
    const stop = draft.subscribe(() => {
      if (draft.hasAttachment(id)) return;
      stop();
      release();
    });
    return stop;
  }

  /** Retry only the save, and only while the draft still holds that exact attachment. */
  public retryAttachmentSave(
    id: string,
    owner: DraftSaveOwner,
    focus: boolean,
  ): Promise<ExtendedRefusal | undefined> | undefined {
    const draft = this.#handlers.at(-1) ?? this.#draft;
    if (!draft?.hasAttachment(id)) return undefined;
    return this.returnToDraft({
      words: "",
      attachmentEdit: { previous: undefined, next: undefined, focus },
      saveFailureOwner: owner,
    });
  }

  /** Put a message in the editor if its composer is still mounted after a preview. */
  public beginEdit(edit: MessageEdit): boolean {
    const handlers = this.#handlers.at(-1);
    handlers?.beginEdit(edit);
    return handlers !== undefined;
  }

  /** Sends the waiting item now. Rejects with the refusal, or when no composer is mounted. */
  public async sendNow(queueItemId: string): Promise<void> {
    await this.#served().sendNow(queueItemId);
  }

  /** The composer's record of the edit it holds: `undefined` once it is sent or left. */
  public publishEdit(edit: DraftEdit | undefined, discard = false): void {
    const previous = this.#edit;
    this.#edit = edit;
    if (previous !== undefined && previous.held !== edit?.held) {
      const replaced =
        edit !== undefined && (previous.resend === undefined || !previous.hasChanges());
      previous.finish(discard || replaced);
      previous.leave?.();
    }
    this.#changes.emit();
  }

  /** Draw `refusal` beside the session's line: a command's answer that came after it cleared. */
  public postLateRefusal(refusal: ExtendedRefusal): void {
    this.#lateRefusal = refusal;
    this.#changes.emit();
  }

  /** Clear the late refusal: the next key or edit in the line, or the next act settled. */
  public dismissLateRefusal(): void {
    // Every key and edit asks, so one with nothing to clear wakes nobody.
    if (this.#lateRefusal === undefined) {
      return;
    }
    this.#lateRefusal = undefined;
    this.#changes.emit();
  }

  #served(): ComposerRequestHandlers {
    const handlers = this.#handlers.at(-1);
    if (handlers === undefined) {
      throw new Error("No composer is mounted on this session to take the request");
    }
    return handlers;
  }
}

interface SessionDraftOwner {
  readonly canAppend: () => boolean;
  readonly flush: () => Promise<ExtendedRefusal | undefined>;
  readonly subscribe: (listener: () => void) => () => void;
  readonly restoreMessage: ComposerRequestHandlers["returnToDraft"];
  readonly hasDraft: ComposerRequestHandlers["hasDraft"];
  readonly hasAttachment: ComposerRequestHandlers["hasAttachment"];
  readonly dispose: () => void;
}

/** A deleted session cannot accept a delayed draft update. */
export const SESSION_GONE: ExtendedRefusal = refuse("composer", "session-gone", "Session gone");
