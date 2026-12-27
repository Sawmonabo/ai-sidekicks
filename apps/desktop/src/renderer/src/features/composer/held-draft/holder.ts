// One session's draft as the daemon holds it, beside the words the window's draft store holds for
// the line. A held draft at a newer revision lands in the line: whole where nothing typed here is
// unsaved, merged with that typing where something is (`merge.ts`), and a draft at a revision this
// composer already took, or the empty draft of revision 0, writes nothing. The words and what rides
// with them are saved to the daemon one second after typing pauses, at once when asked (the session
// is left, the window closes, Send cleared the draft), one save at a time; a save the daemon
// refuses as stale waits for the newer draft, merges it and saves again. Nothing is kept anywhere
// but the window's memory and the daemon.

import {
  SESSION_DRAFT_REVISION_STALE_CODE,
  type SessionDraft,
  type SessionDraftExtras,
  type SessionDraftUpdateResponse,
} from "@ai-sidekicks/contracts/session/draft";
import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import type { WorkflowRunStartRequest } from "@ai-sidekicks/contracts/workflow/run/control";
import type { QueuedSkillPick } from "@ai-sidekicks/contracts/run/queue";

import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { SessionDraftFrame } from "#renderer/services/daemon/session-draft.js";
import type { DraftEntry, DraftStore } from "#renderer/store/drafts.js";
import type { UnansweredSend } from "#renderer/store/session/sent-messages.js";
import {
  SESSION_GONE,
  type DraftHandBack,
  type DraftSaveOwner,
  type SentDraftExtras,
} from "#renderer/store/session/composer-requests.js";
import { COMPOSER_DRAFT_SAVE_PAUSE_MILLISECONDS } from "../bounds.js";
import { wordsAheadOf } from "../draft-line/returned-words.js";
import {
  mergeDrafts,
  orderedAttachments,
  skillPickKey,
  sameDraft,
  withPickedMentions,
  unsentMentions,
} from "./merge.js";

/** What the composer draws beside the words: the draft's extras, its files, a refused save. */
export interface HeldDraftReading {
  readonly extras: SessionDraftExtras;
  /** The staged files the extras name, as the daemon found them, in the draft's order. */
  readonly files: readonly MessageAttachmentSummary[];
  /** Why the last save was refused, until a save lands; a stale save is merged, never shown. */
  readonly saveRefusal: ExtendedRefusal | undefined;
  readonly saveWasShown?: boolean;
}

/** How a holder saves: the daemon call, and the clock the pause is timed on. */
export interface DraftSaving {
  readonly clock: Clock;
  /** The regular session stream also covers a late save with no composer mounted. */
  readonly follow?: (take: (frame: SessionDraftFrame) => void) => () => void;
  /** Save `draft` over `expectedRevision`; answers the daemon's reply, never rejects. */
  readonly save: (
    draft: SessionDraft,
    expectedRevision: number,
  ) => Promise<DaemonReply<SessionDraftUpdateResponse>>;
}

/** What a holder is built over; without `saving` it follows the held draft and saves nothing. */
export interface ComposerHeldDraftOptions {
  readonly draftStore: DraftStore;
  readonly draftKey: string;
  readonly saving?: DraftSaving;
}

/** One session's held draft, beside the words its draft store holds. */
export class ComposerHeldDraft {
  readonly #draftStore: DraftStore;
  readonly #draftKey: string;
  readonly #saving: DraftSaving | undefined;
  readonly #changes = new Emitter<void>("composer held draft");
  #reading: HeldDraftReading = NOTHING_HELD;
  /** Failed presses form an ordered prefix ahead of whatever the person has typed since. */
  #returned: DraftHandBack[] = [];
  #returnedEntry: DraftEntry | undefined;
  /** A command keeps its receipt only on the draft entry from that press. */
  public unansweredWorkflow: { entry: DraftEntry; request: WorkflowRunStartRequest } | undefined;
  #pendingCaret: DraftHandBack["caret"];
  #returnedExtras: SessionDraftExtras | undefined;
  #beforeReturns: SessionDraftExtras | undefined;
  #isRestoring = false;
  /** The newest revision taken or saved here: the one the next save is typed over. */
  #revision = 0;
  /** The draft as the daemon last held it to this holder's knowledge. */
  #synced: SessionDraft = EMPTY_DRAFT;
  /** The draft a save in flight carries, which its echo on the stream must not merge. */
  #inFlight: { readonly draft: SessionDraft; readonly watchers: SaveWatcher[] } | undefined;
  #saveAgain = false;
  #awaitingRevision: ExtendedRefusal | undefined;
  #streamLost = false;
  #pause: ScheduledHandle | undefined;
  #views = 0;
  #discarded = false;
  #withdrawSave: (() => void) | undefined;
  #closing: Promise<void> | undefined;
  #stopFollowing: (() => void) | undefined;
  #releaseLine: (() => void) | undefined;
  #mayRefill = false;
  #stopWatchingLine: (() => void) | undefined;
  /** The call each skill picked here wrote into the line, by the pick's key. */
  readonly #callFormByPick = new Map<string, string>();
  /** Who waits for the next save that carries the draft as it stood when they asked. */
  #saveWatchers: SaveWatcher[] = [];
  #reportedElsewhere = false;
  #releaseFailureOwner: (() => void) | undefined;

  /** The reading as it stands. Stable between changes. */
  public snapshot = (): HeldDraftReading => this.#reading;

  /** Watch the reading. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  /** Take one delivery of the daemon's draft. A lost draft keeps what is shown. */
  public take = (frame: SessionDraftFrame): void => {
    if (this.#discarded) return;
    this.#streamLost = frame.kind === "lost";
    if (frame.kind === "lost") {
      if (this.#awaitingRevision) {
        this.#answerSaveWatchers(this.#saveWatchers, this.#awaitingRevision);
        this.#awaitingRevision = undefined;
        this.#releaseIdle();
      }
      return;
    }
    if (frame.held.revision <= this.#revision) {
      if (
        frame.held.revision === this.#revision &&
        (this.#reading.saveRefusal || this.#reportedElsewhere)
      )
        this.saveNow();
      return;
    }
    this.#awaitingRevision = undefined;
    const held = frame.held.draft;
    this.#revision = frame.held.revision;
    if (this.#inFlight !== undefined && sameDraft(held, this.#inFlight.draft)) {
      // This holder's own save, heard on the stream before its reply.
      this.#synced = held;
      return;
    }
    const own = this.#current();
    const hasUnsavedTyping = !sameDraft(own, this.#synced);
    const landed = hasUnsavedTyping ? mergeDrafts(held, own, this.#synced) : held;
    this.#synced = held;
    this.#draftStore.write(this.#draftKey, landed.text);
    const available = new Map(
      [...this.#reading.files, ...frame.files].map((file) => [file.artifactId, file]),
    );
    const files = (landed.extras.attachments ?? []).flatMap((id) => available.get(id) ?? []);
    this.#publish({ ...this.#reading, extras: landed.extras, files });
    if (hasUnsavedTyping || this.#saveWatchers.length > 0) {
      this.saveNow();
    }
  };

  public constructor(options: ComposerHeldDraftOptions) {
    this.#draftStore = options.draftStore;
    this.#draftKey = options.draftKey;
    this.#saving = options.saving;
  }

  /** Follow the line's words, saving after each pause, until `stop` saves what is left. */
  public start(): void {
    if (this.#discarded) return;
    this.#views += 1;
    if (this.#views > 1) {
      return;
    }
    this.#closing = undefined;
    this.#hold();
    if (!sameDraft(this.#current(), this.#synced)) {
      this.#armPause();
    }
    this.#stopWatchingLine ??= this.#draftStore.subscribe(this.#draftKey, () => {
      if (!this.#isRestoring) {
        this.#checkReturnedWords();
      }
      this.#armPause();
    });
  }

  /** Stop following the line and save any unsaved words now: the session is being left. */
  public stop(): void {
    if (this.#discarded) return;
    this.#views -= 1;
    if (this.#views > 0) {
      return;
    }
    this.#stopWatchingLine?.();
    this.#stopWatchingLine = undefined;
    // A failed save remains registered for shutdown. The next mount sees its text and refusal.
    void pendingSaves.writing(this.#saveForClose()).catch(() => {
      // The holder already published the refusal. Only a successful save releases the line.
    });
  }

  /** A confirmed session deletion retires its late hand-backs and any pending save. */
  public dispose(): void {
    if (this.#discarded) return;
    this.#discarded = true;
    this.#stopWatchingLine?.();
    this.#stopFollowing?.();
    if (this.#saving) this.#cancelPause(this.#saving);
    this.#releaseFailureOwner?.();
    this.#forgetReturns();
    this.#release();
    this.#answerSaveWatchers(this.#saveWatchers, SESSION_GONE);
  }

  /** A dormant saved line can be evicted from the window cache and refilled on return. */
  public get hasContent(): boolean {
    return (
      this.#mayRefill ||
      this.#draftStore.read(this.#draftKey) !== undefined ||
      Object.keys(this.#reading.extras).length > 0
    );
  }

  /** Retrying a failed save must never reinsert a chip removed from the draft. */
  public hasAttachment(id: string): boolean {
    return this.#reading.extras.attachments?.some((artifactId) => artifactId === id) === true;
  }

  /** Restore the selection of an unchanged failed press once, when its composer returns. */
  public takeReturnedCaret(): DraftHandBack["caret"] {
    const caret = this.#pendingCaret;
    this.#pendingCaret = undefined;
    return this.#draftStore.read(this.#draftKey) === this.#returnedEntry ? caret : undefined;
  }

  /** Remove a choice as soon as its last complete mention disappears. */
  public updateMentions(text: string, picked?: SessionDraftExtras): void {
    const { extras } = this.#reading;
    const next = withPickedMentions(extras, text, picked);
    if (next === extras) return;
    this.#publish({ ...this.#reading, extras: next });
    this.#armPause();
  }

  /**
   * Add a skill picked from the command list after the ones picked before it, once. The pick rides
   * with the words only while `callForm`, the call it wrote into the line, is still in it.
   */
  public addSkillPick(pick: QueuedSkillPick, callForm: string): void {
    const { extras } = this.#reading;
    const picked = extras.skills ?? [];
    this.#callFormByPick.set(skillPickKey(pick), callForm);
    if (picked.some((each) => skillPickKey(each) === skillPickKey(pick))) {
      return;
    }
    this.#publish({
      ...this.#reading,
      extras: { ...extras, skills: [...picked, pick] },
    });
    this.#armPause();
  }

  /**
   * What rides with `text`: the held extras, less each skill picked here whose call the person has
   * since taken out of it. The pick stays held, so it rides again once its call is back.
   */
  public extrasFor(text: string): SessionDraftExtras {
    const extras = withPickedMentions(this.#reading.extras, text);
    const picked = extras.skills ?? [];
    const kept = picked.filter((pick) => {
      const callForm = this.#callFormByPick.get(skillPickKey(pick));
      return callForm === undefined || text.includes(callForm);
    });
    if (kept.length === picked.length) {
      return extras;
    }
    const { skills: _dropped, ...rest } = extras;
    return kept.length === 0 ? rest : { ...rest, skills: kept };
  }

  /** Keep picks made while a session was starting, including the spelling that removes each. */
  public transferPicksTo(destination: ComposerHeldDraft, text: string): void {
    const extras = this.extrasFor(text);
    destination.updateMentions(destination.#current().text, extras);
    for (const pick of extras.skills ?? []) {
      const callForm = this.#callFormByPick.get(skillPickKey(pick));
      if (callForm !== undefined) destination.addSkillPick(pick, callForm);
    }
  }

  /** A historical edit needs confirmation when the person changed any part of it. */
  public matches(message: { readonly content: string } & SessionDraftExtras): boolean {
    return sameDraft(this.#current(), { text: message.content, extras: message });
  }

  /** Take a message's own files and picks into the editor, or restore the saved draft. */
  public replaceExtras(
    extras: SessionDraftExtras,
    files: readonly MessageAttachmentSummary[],
    calls?: ReadonlyMap<string, string>,
  ): void {
    if (calls) for (const [key, form] of calls) this.#callFormByPick.set(key, form);
    this.#publish({ ...this.#reading, extras, files });
    this.#armPause();
  }

  /** Add only the copies this line still owns. */
  public addFiles(
    added: readonly MessageAttachmentSummary[],
    prepend = false,
    groups: Parameters<typeof orderedAttachments>[1] = [],
  ): void {
    if (added.length === 0) {
      return;
    }
    const { files, extras } = this.#reading;
    const ids = added.map((file) => file.artifactId);
    const previous = extras.attachments ?? [];
    const attachments = orderedAttachments(
      prepend ? [...ids, ...previous] : [...previous, ...ids],
      groups,
    );
    const summaries = new Map([...files, ...added].map((file) => [file.artifactId, file]));
    this.#publish({
      ...this.#reading,
      extras: { ...extras, attachments },
      files: attachments.flatMap((id) => summaries.get(id) ?? []),
    });
    this.#armPause();
  }

  /** A press on × removes the file from the next message immediately. */
  public removeFile(artifactId: string): void {
    const { attachments = [], ...rest } = this.#reading.extras;
    const kept = attachments.filter((id) => id !== artifactId);
    this.#publish({
      ...this.#reading,
      extras: kept.length === 0 ? rest : { ...rest, attachments: kept },
      files: this.#reading.files.filter((file) => file.artifactId !== artifactId),
    });
    this.#armPause();
  }

  /** Set the output speed the next turn alone runs at, or drop it back to the agent's own. */
  public setOutputSpeedForTurn(level: string | undefined): void {
    const { outputSpeedForTurn: _dropped, ...rest } = this.#reading.extras;
    this.#publish({
      ...this.#reading,
      extras: level === undefined ? rest : { ...rest, outputSpeedForTurn: level },
    });
    this.#armPause();
  }

  /**
   * Drop from what rides with the words what a send carried, and save the draft without it. What
   * was picked or staged after the send left stays for the next message. Answers what was taken,
   * which `restoreMessage` puts back.
   */
  public clearSent(sent: SessionDraftExtras): SentDraftExtras {
    this.#forgetReturns();
    const { extras, files } = this.#reading;
    const sentFiles = new Set(sent.attachments ?? []);
    const sentSkills = new Set((sent.skills ?? []).map(skillPickKey));
    const attachments = (extras.attachments ?? []).filter((id) => !sentFiles.has(id));
    const skills = (extras.skills ?? []).filter((pick) => !sentSkills.has(skillPickKey(pick)));
    const callFormByPick = new Map<string, string>();
    for (const key of sentSkills) {
      const callForm = this.#callFormByPick.get(key);
      if (callForm !== undefined) {
        callFormByPick.set(key, callForm);
      }
      this.#callFormByPick.delete(key);
    }
    const kept: SessionDraftExtras = {
      ...unsentMentions(this.#draftStore.read(this.#draftKey)?.text ?? "", extras, sent),
      ...(attachments.length === 0 ? {} : { attachments }),
      ...(skills.length === 0 ? {} : { skills }),
      ...(extras.outputSpeedForTurn === undefined ||
      extras.outputSpeedForTurn === sent.outputSpeedForTurn
        ? {}
        : { outputSpeedForTurn: extras.outputSpeedForTurn }),
      ...(extras.workspaceId === undefined || extras.workspaceId === sent.workspaceId
        ? {}
        : { workspaceId: extras.workspaceId }),
    };
    this.#publish({
      ...this.#reading,
      extras: kept,
      files: files.filter((file) => !sentFiles.has(file.artifactId)),
    });
    this.saveNow();
    return {
      extras: sent,
      files: files.filter((file) => sentFiles.has(file.artifactId)),
      callFormByPick,
    };
  }

  /** A fresh queue reading must account for any uncertain presses before sending this draft. */
  public get hasUnanswered(): boolean {
    return this.#returned.some((part) => part.unanswered !== undefined);
  }

  /** Only an untouched return of one unanswered press can replay that press's exact request. */
  public unansweredRetry(): UnansweredSend | undefined {
    const part = this.#returned[0];
    return part?.unanswered !== undefined &&
      this.#returned.length === 1 &&
      this.#draftStore.read(this.#draftKey) === this.#returnedEntry &&
      this.#reading.extras === this.#returnedExtras &&
      sameDraft(this.#current(), { text: part.words, extras: part.unanswered.request })
      ? part.unanswered
      : undefined;
  }

  /** Insert a failed press after earlier returns and before the next draft, then save it. */
  public async restoreMessage({
    saveFailureOwner,
    ...handBack
  }: DraftHandBack): Promise<ExtendedRefusal | undefined> {
    if (this.#discarded) return SESSION_GONE;
    this.#hold();
    if (handBack.append) {
      const existing = this.#draftStore.read(this.#draftKey)?.text ?? "";
      this.#draftStore.write(this.#draftKey, wordsAheadOf(existing, handBack.words));
      return this.flush(saveFailureOwner);
    }
    if (handBack.attachmentEdit) {
      const { previous, next } = handBack.attachmentEdit;
      if (previous !== undefined) this.removeFile(previous);
      if (
        next !== undefined &&
        !this.#reading.files.some((file) => file.artifactId === next.artifactId)
      )
        this.addFiles([next]);
      return this.flush(saveFailureOwner);
    }
    const { unanswered } = handBack;
    if (unanswered?.confirmed === true) {
      this.#releaseIdle();
      return undefined;
    }
    this.#checkReturnedWords();
    if (handBack.reviewNotes) {
      // A retry can arrive through a remounted Review pane or a newly restored draft.
      const text = this.#draftStore.read(this.#draftKey)?.text;
      if (hasBlock(text ?? "", handBack.words)) {
        return this.flush(saveFailureOwner, handBack.words);
      }
    }
    const typed = this.#typedSinceReturns();
    const { extras, files } = this.#reading;
    const { sent } = handBack;
    const previousFiles = new Set(
      this.#returned.flatMap((part) => part.sent?.extras.attachments ?? []),
    );
    const previousSkills = new Set(
      this.#returned.flatMap((part) => part.sent?.extras.skills?.map(skillPickKey) ?? []),
    );
    const attachments = [
      ...new Set([
        ...(extras.attachments ?? []).filter((id) => previousFiles.has(id)),
        ...(sent?.extras.attachments ?? []),
        ...(extras.attachments ?? []),
      ]),
    ];
    const available = new Map(
      [...(sent?.files ?? []), ...files].map((file) => [file.artifactId, file]),
    );
    const skills = [
      ...new Map(
        [
          ...(extras.skills ?? []).filter((pick) => previousSkills.has(skillPickKey(pick))),
          ...(sent?.extras.skills ?? []),
          ...(extras.skills ?? []),
        ].map((pick) => [skillPickKey(pick), pick]),
      ).values(),
    ];
    const outputSpeedForTurn = extras.outputSpeedForTurn ?? sent?.extras.outputSpeedForTurn;
    const workspaceId = extras.workspaceId ?? sent?.extras.workspaceId;
    for (const [key, callForm] of sent?.callFormByPick ?? []) {
      this.#callFormByPick.set(key, callForm);
    }
    this.#beforeReturns ??= extras;
    this.#returned.push(handBack);
    if (unanswered !== undefined) {
      unanswered.onConfirmation = () => this.#withdraw(handBack);
    }
    this.#writeReturns(typed);
    if (handBack.unansweredWorkflow && !typed && this.#returned.length === 1 && this.#returnedEntry)
      this.unansweredWorkflow = {
        entry: this.#returnedEntry,
        request: handBack.unansweredWorkflow,
      };
    const caret = handBack.caret;
    if (caret && this.#returnedEntry) {
      // A later failed press sits after earlier returns and before anything typed since.
      const start = this.#returnedWords().length - handBack.words.length;
      this.#pendingCaret = {
        selectionStart: start + Math.min(caret.selectionStart, handBack.words.length),
        selectionEnd: start + Math.min(caret.selectionEnd, handBack.words.length),
        textLength: this.#returnedEntry.text.length,
      };
    } else {
      this.#pendingCaret = undefined;
    }
    this.#returnedExtras = {
      ...withPickedMentions({}, this.#returnedEntry?.text ?? "", sent?.extras, extras),
      ...(attachments.length === 0 ? {} : { attachments }),
      ...(skills.length === 0 ? {} : { skills }),
      ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
      ...(workspaceId === undefined ? {} : { workspaceId }),
    };
    this.#publish({
      ...this.#reading,
      extras: this.#returnedExtras,
      files: attachments.flatMap((id) => available.get(id) ?? []),
    });
    return this.flush(saveFailureOwner, handBack.reviewNotes ? handBack.words : undefined);
  }

  /** Save the draft now when it differs from what the daemon holds; one save at a time. */
  public saveNow(): void {
    if (this.#discarded) {
      this.#answerSaveWatchers(this.#saveWatchers, SESSION_GONE);
      return;
    }
    const saving = this.#saving;
    if (saving === undefined) {
      this.#answerSaveWatchers(this.#saveWatchers, undefined);
      return;
    }
    this.#hold();
    this.#cancelPause(saving);
    const draft = this.#current();
    if (this.#inFlight) {
      // Leaving a view and quitting can ask about the same edit in one turn. A refused
      // save must reach both callers without a second write or a second failure line.
      this.#saveAgain = !sameDraft(this.#inFlight.draft, draft);
      if (!this.#saveAgain) {
        this.#inFlight.watchers.push(...this.#saveWatchers);
        this.#saveWatchers = [];
      }
      return;
    }
    if (sameDraft(draft, this.#synced)) {
      this.#publishRefusal(undefined);
      this.#answerSaveWatchers(this.#saveWatchers, undefined);
      this.#releaseIdle();
      return;
    }
    const expectedRevision = this.#revision;
    const watchers = this.#saveWatchers;
    this.#saveWatchers = [];
    this.#inFlight = { draft, watchers };
    void saving.save(draft, expectedRevision).then((reply) => {
      this.#inFlight = undefined;
      if (this.#discarded) {
        this.#answerSaveWatchers(watchers, SESSION_GONE);
        return;
      }
      this.#settle(draft, expectedRevision, reply, watchers);
      this.#releaseIdle();
    });
  }

  /** Wait through any save already in flight until the current edit reaches the daemon. */
  public flush(
    owner?: DraftHandBack["saveFailureOwner"],
    reviewWords?: string,
  ): Promise<ExtendedRefusal | undefined> {
    return new Promise<ExtendedRefusal | undefined>((resolve) => {
      this.#saveWatchers.push({ owner, reviewWords, resolve });
      this.saveNow();
    });
  }

  #hold(): void {
    if (this.#views === 0 && !this.#saving?.follow) return;
    this.#releaseLine ??= this.#draftStore.retain(this.#draftKey, () => this.dispose());
    if (this.#mayRefill && !this.#draftStore.read(this.#draftKey)) {
      this.#draftStore.write(this.#draftKey, this.#synced.text);
      if (this.#returnedEntry?.text === this.#synced.text) {
        this.#returnedEntry = this.#draftStore.read(this.#draftKey);
      }
    }
    this.#mayRefill = false;
    if (this.#saving?.follow && !this.#stopFollowing) {
      this.#withdrawSave ??= pendingSaves.register(
        () => this.#saveForClose(),
        () =>
          !this.#inFlight && !this.#awaitingRevision && sameDraft(this.#current(), this.#synced),
      );
      this.#streamLost = false;
      this.#stopFollowing = this.#saving.follow(this.take);
    }
  }

  #saveForClose(): Promise<void> {
    if (this.#closing) return this.#closing;
    const saving: Promise<void> = this.flush().then((refusal) => {
      if (this.#discarded) return;
      if (this.#views === 0 && this.#closing === saving) {
        this.#closing = undefined;
        this.#releaseIdle();
      }
      if (refusal) throw new Error(refusal.code);
    });
    if (this.#views === 0) this.#closing = saving;
    return saving;
  }

  #releaseIdle(): void {
    if (
      this.#views > 0 ||
      this.#closing ||
      this.#inFlight ||
      this.#awaitingRevision ||
      this.#pause ||
      !this.#releaseLine
    )
      return;
    this.#stopFollowing?.();
    this.#stopFollowing = undefined;
    if (sameDraft(this.#current(), this.#synced)) {
      this.#mayRefill = this.#synced.text.length > 0;
      if (import.meta.env.DEV) this.#draftStore.markSaved(this.#draftKey);
      this.#release();
    }
  }

  #release(): void {
    this.#withdrawSave?.();
    this.#withdrawSave = undefined;
    this.#releaseLine?.();
    this.#releaseLine = undefined;
  }

  #returnedWords(): string {
    return this.#returned
      .map((part) => part.words)
      .filter(Boolean)
      .join("\n");
  }

  #typedSinceReturns(): string {
    const text = this.#draftStore.read(this.#draftKey)?.text ?? "";
    const prefix = this.#returnedWords();
    return prefix.length === 0 ? text : text.slice(prefix.length + 1);
  }

  #writeReturns(typed: string): void {
    this.#isRestoring = true;
    try {
      this.#draftStore.write(this.#draftKey, wordsAheadOf(this.#returnedWords(), typed));
      this.#returnedEntry = this.#draftStore.read(this.#draftKey);
    } finally {
      this.#isRestoring = false;
    }
  }

  #checkReturnedWords(): void {
    const entry = this.#draftStore.read(this.#draftKey);
    if (entry !== this.unansweredWorkflow?.entry) this.unansweredWorkflow = undefined;
    if (this.#returned.length === 0 || entry === this.#returnedEntry) return;
    const prefix = this.#returnedWords();
    if (prefix.length > 0 && entry?.text !== prefix && !entry?.text.startsWith(`${prefix}\n`)) {
      this.#forgetReturns();
    }
  }

  #forgetReturns(): void {
    this.#pendingCaret = undefined;
    for (const part of this.#returned) {
      part.unanswered?.forget();
    }
    this.#returned = [];
    this.#returnedEntry = undefined;
    this.#returnedExtras = undefined;
    this.#beforeReturns = undefined;
  }

  // A delayed queue report owns just this press, never a newer pick or the rest of the line.
  #withdraw(part: DraftHandBack): void {
    if (this.#discarded) return;
    this.#hold();
    this.#checkReturnedWords();
    const before = this.#beforeReturns;
    if (before === undefined || !this.#returned.includes(part)) {
      this.#releaseIdle();
      return;
    }
    const typed = this.#typedSinceReturns();
    this.#pendingCaret = undefined;
    this.#returned = this.#returned.filter((each) => each !== part);
    if (this.#returned.length === 0) {
      this.#beforeReturns = undefined;
    }
    const sent = part.sent?.extras;
    const { extras, files } = this.#reading;
    const keptFiles = new Set([
      ...(before.attachments ?? []),
      ...this.#returned.flatMap((each) => each.sent?.extras.attachments ?? []),
    ]);
    const keptSkills = new Set(
      [
        ...(before.skills ?? []),
        ...this.#returned.flatMap((each) => each.sent?.extras.skills ?? []),
      ].map(skillPickKey),
    );
    const attachments = (extras.attachments ?? []).filter(
      (id) => keptFiles.has(id) || !sent?.attachments?.includes(id),
    );
    const skills = (extras.skills ?? []).filter((pick) => {
      const key = skillPickKey(pick);
      if (keptSkills.has(key) || !sent?.skills?.some((each) => skillPickKey(each) === key)) {
        return true;
      }
      this.#callFormByPick.delete(key);
      return false;
    });
    const outputSpeedForTurn =
      extras.outputSpeedForTurn === sent?.outputSpeedForTurn
        ? (before.outputSpeedForTurn ??
          this.#returned.find((each) => each.sent?.extras.outputSpeedForTurn !== undefined)?.sent
            ?.extras.outputSpeedForTurn)
        : extras.outputSpeedForTurn;
    const workspaceId =
      extras.workspaceId === sent?.workspaceId
        ? (before.workspaceId ??
          this.#returned.find((each) => each.sent?.extras.workspaceId !== undefined)?.sent?.extras
            .workspaceId)
        : extras.workspaceId;
    this.#writeReturns(typed);
    this.#returnedExtras = {
      ...unsentMentions(this.#returnedEntry?.text ?? "", extras, sent),
      ...(attachments.length === 0 ? {} : { attachments }),
      ...(skills.length === 0 ? {} : { skills }),
      ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
      ...(workspaceId === undefined ? {} : { workspaceId }),
    };
    this.#publish({
      ...this.#reading,
      extras: this.#returnedExtras,
      files: files.filter((file) => attachments.includes(file.artifactId)),
    });
    this.saveNow();
  }

  #settle(
    draft: SessionDraft,
    expectedRevision: number,
    reply: DaemonReply<SessionDraftUpdateResponse>,
    watchers: readonly SaveWatcher[],
  ): void {
    if (reply.status === "served") {
      if (this.#revision <= reply.value.revision) {
        this.#revision = reply.value.revision;
        this.#synced = draft;
      }
      this.#awaitingRevision = undefined;
      this.#publishRefusal(undefined);
      this.#answerSaveWatchers(watchers, undefined, draft);
    } else if (reply.refusal.code === SESSION_DRAFT_REVISION_STALE_CODE) {
      // A newer draft is held. Where the stream has brought it, `take` merged it and the draft is
      // saved again over it now; otherwise its arrival merges and saves. Either save carries what
      // the watchers wait for.
      this.#saveAgain = this.#revision > expectedRevision;
      this.#saveWatchers = [...watchers, ...this.#saveWatchers];
      if (!this.#saveAgain) {
        if (this.#streamLost) this.#answerSaveWatchers(this.#saveWatchers, reply.refusal);
        else this.#awaitingRevision = reply.refusal;
      }
    } else {
      this.#answerSaveWatchers(watchers, reply.refusal);
    }
    if (this.#saveAgain) {
      this.#saveAgain = false;
      this.saveNow();
    }
  }

  #answerSaveWatchers(
    watchers: readonly SaveWatcher[],
    refusal: ExtendedRefusal | undefined,
    saved?: SessionDraft,
  ): void {
    if (watchers === this.#saveWatchers) {
      this.#saveWatchers = [];
    }
    if (refusal && !this.#discarded) {
      const visible = watchers.flatMap(({ owner }) =>
        owner && !owner.signal.aborted ? [owner] : [],
      );
      const sends = visible.filter((owner) => owner.failedSend);
      this.#publishRefusal(refusal, sends.length > 0 ? sends : visible.slice(0, 1));
    }
    for (const watcher of watchers) {
      // Notes may have been undone while an earlier save was in flight. Only a saved draft
      // carrying the whole block can authorize their removal from Review.
      if (
        !refusal &&
        watcher.reviewWords !== undefined &&
        !hasBlock((saved ?? this.#current()).text, watcher.reviewWords)
      ) {
        watcher.resolve(refuse("composer", "notes-removed", "The draft changed"));
      } else {
        watcher.resolve(refusal);
      }
    }
  }

  /** Restart the pause after a change to the words or the extras. */
  #armPause(): void {
    const saving = this.#saving;
    if (this.#discarded || saving === undefined) {
      return;
    }
    this.#hold();
    this.#cancelPause(saving);
    this.#pause = saving.clock.scheduleTimeout(() => {
      this.#pause = undefined;
      this.saveNow();
    }, COMPOSER_DRAFT_SAVE_PAUSE_MILLISECONDS);
  }

  #cancelPause(saving: DraftSaving): void {
    if (this.#pause !== undefined) {
      saving.clock.cancel(this.#pause);
      this.#pause = undefined;
    }
  }

  /** The draft as this composer has it: the line's words and what rides with them. */
  #current(): SessionDraft {
    const text = this.#draftStore.read(this.#draftKey)?.text ?? "";
    return { text, extras: this.extrasFor(text) };
  }

  #publishRefusal(
    refusal: ExtendedRefusal | undefined,
    owners: readonly DraftSaveOwner[] = [],
    saveWasShown = false,
  ): void {
    this.#releaseFailureOwner?.();
    this.#releaseFailureOwner = undefined;
    // The signal only transfers the line. A save already sent always runs to completion.
    if (owners.length > 0) {
      const transfer = (): void => {
        if (owners.every(({ signal }) => signal.aborted)) {
          this.#publishRefusal(refusal, [], true);
        }
      };
      for (const owner of owners) {
        owner.signal.addEventListener("abort", transfer, { once: true });
        owner.publish(refusal);
      }
      this.#releaseFailureOwner = () => {
        for (const owner of owners) {
          owner.signal.removeEventListener("abort", transfer);
          if (!owner.signal.aborted) owner.publish(undefined);
        }
      };
    }
    this.#reportedElsewhere = owners.length > 0;
    const saveRefusal = this.#reportedElsewhere ? undefined : refusal;
    if (this.#reading.saveRefusal !== saveRefusal) {
      this.#publish({ ...this.#reading, saveRefusal, saveWasShown });
    }
  }

  #publish(reading: HeldDraftReading): void {
    this.#reading = reading;
    this.#changes.emit();
  }
}

/** A draft with no words and nothing riding with them. */
const EMPTY_DRAFT: SessionDraft = { text: "", extras: {} };

/** A draft with nothing riding with its words and no refused save. */
const NOTHING_HELD: HeldDraftReading = { extras: {}, files: [], saveRefusal: undefined };

interface SaveWatcher {
  readonly owner: DraftHandBack["saveFailureOwner"];
  readonly reviewWords: string | undefined;
  readonly resolve: (refusal: ExtendedRefusal | undefined) => void;
}

function hasBlock(text: string, words: string): boolean {
  return `\n${text}\n`.includes(`\n${words}\n`);
}
