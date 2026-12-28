// Merge newer service drafts with unsaved local edits. A duplicate revision or the empty
// initial draft changes nothing. Save one revision at a time after typing pauses, immediately
// on send, leave or close. A stale save waits for the newer draft before merging and retrying.
// Only this window's memory and the original service hold the draft.

import {
  SESSION_DRAFT_REVISION_STALE_CODE,
  type SessionDraft,
  type SessionDraftExtras,
  type SessionDraftUpdateResponse,
} from "@ai-sidekicks/contracts/session/draft";
import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import type { WorkflowRunStartRequest } from "@ai-sidekicks/contracts/workflow/run/control";
import type { QueuedSkillPick, SessionMention } from "@ai-sidekicks/contracts/run/queue";

import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { matchesMention } from "#renderer/store/session/mentions.js";
import { pendingSaves, UnsavedDraft } from "#renderer/store/persistence/flush.js";
import type { SessionDraftFrame } from "#renderer/services/daemon/session-draft.js";
import type { DraftEntry, DraftStore } from "#renderer/store/drafts.js";
import type { SentMessages, UnansweredSend } from "#renderer/store/session/sent-messages.js";
import {
  SESSION_GONE,
  type DraftHandBack,
  type DraftSaveOwner,
  type SentDraftExtras,
} from "#renderer/store/session/composer-requests.js";
import { COMPOSER_DRAFT_SAVE_PAUSE_MILLISECONDS } from "../bounds.js";
import { wordsAheadOf } from "../draft-line/returned-words.js";
import {
  hasBlock,
  mergeDrafts,
  orderedAttachments,
  skillPickKey,
  sameDraft,
  withPickedMentions,
  unsentMentions,
} from "./merge.js";
import { DraftReturns } from "./returns.js";
import type { HeldDraftReading } from "./files.js";

/** How a holder saves: the daemon call, and the clock the pause is timed on. */
export interface DraftSaving {
  readonly clock: Clock;
  /** The regular session stream also covers a late save with no composer mounted. */
  readonly follow?: (take: (frame: SessionDraftFrame) => void) => () => void;
  /** A committed Edit identifies the local press whose caret and skill calls it restores. */
  readonly takeEditedPress?: SentMessages["takeEditedPress"];
  /** A receipt that withdrew part of the draft returns undefined to save the remainder. */
  readonly save: (
    draft: SessionDraft,
    expectedRevision: number,
    unanswered: readonly UnansweredSend[],
  ) => Promise<DaemonReply<SessionDraftUpdateResponse> | undefined>;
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
  #deferred: Extract<SessionDraftFrame, { kind: "held" }> | undefined;
  #returnedEntry: DraftEntry | undefined;
  /** A command keeps its receipt only on the draft entry from that press. */
  public unansweredWorkflow: { entry: DraftEntry; request: WorkflowRunStartRequest } | undefined;
  #isRestoring = false;
  /** The newest revision taken or saved here: the one the next save is typed over. */
  #revision = 0;
  /** The draft as the daemon last held it to this holder's knowledge. */
  #synced: SessionDraft = EMPTY_DRAFT;
  /** The draft a save in flight carries, which its echo on the stream must not merge. */
  #inFlight:
    | Readonly<{
        draft: SessionDraft;
        watchers: SaveWatcher[];
        unanswered: readonly UnansweredSend[];
      }>
    | undefined;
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
  readonly #returns = new DraftReturns(this.#callFormByPick);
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
        (frame.files.length > 0 || frame.retryFiles !== this.#reading.retryFiles)
      ) {
        this.#showFiles(this.#reading.extras, frame);
      }
      if (
        frame.held.revision === this.#revision &&
        (this.#reading.saveRefusal || this.#reportedElsewhere)
      )
        this.saveNow();
      return;
    }
    const { returnBaseRevision } = frame.held;
    if (this.#inFlight && returnBaseRevision !== undefined && returnBaseRevision > this.#revision) {
      // A save and a subsequent return can coalesce into one frame. Settle whose save it
      // was before replacing the suffix they share with the person's current typing.
      this.#deferred = frame;
      return;
    }
    this.#awaitingRevision = undefined;
    const held = frame.held.draft;
    const prepended = returnBaseRevision !== undefined && returnBaseRevision <= this.#revision;
    this.#revision = frame.held.revision;
    if (
      returnBaseRevision === undefined &&
      this.#inFlight !== undefined &&
      sameDraft(held, this.#inFlight.draft)
    ) {
      // This holder's own save, heard on the stream before its reply.
      this.#synced = held;
      this.#showFiles(this.#reading.extras, frame);
      return;
    }
    this.#checkReturnedWords();
    const own = this.#current();
    const previous = this.#synced;
    const hasUnsavedTyping = !sameDraft(own, previous);
    const landed = hasUnsavedTyping ? mergeDrafts(held, own, previous, prepended) : held;
    this.#synced = held;
    this.#returns.changeSettings(own.extras, landed.extras);
    let carried = false;
    if (prepended || own.text !== previous.text) {
      this.#returns.prepend(landed.text, held.extras, previous.extras);
      // Only a verified suffix still owns its selection, even if Edit brought a caret too.
      const keepsDraft = landed.text === own.text || landed.text.endsWith(`\n${own.text}`);
      carried = this.#writeReturns(landed.text, keepsDraft ? { start: 0, end: 0 } : undefined);
    } else if (landed.text !== own.text) {
      this.#draftStore.write(this.#draftKey, landed.text);
    }
    const press = this.#saving?.takeEditedPress?.(frame.held);
    if (press) {
      for (const [key, form] of press.callFormByPick) this.#callFormByPick.set(key, form);
      this.#returnedEntry = this.#draftStore.read(this.#draftKey);
      if (press.caret && !carried && this.#returnedEntry)
        this.#draftStore.rememberSelection(this.#returnedEntry, {
          ...press.caret,
          textLength: landed.text.length,
        });
    }
    this.#showFiles(landed.extras, frame);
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

  /** Also check the last change while another window was saving. */
  public get hasUnsavedChanges(): boolean {
    if (this.#discarded || this.#mayRefill) return false;
    if (this.#inFlight || this.#awaitingRevision) return true;
    if (this.#reportedElsewhere || this.#reading.saveRefusal) return true;
    return !sameDraft(this.#current(), this.#synced);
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

  /** Only an explicit choice can replace a stale address with the same spelling. */
  public chooseRecipient(text: string, pick: SessionMention): void {
    const { recipients = [], ...rest } = this.#reading.extras;
    const extras = withPickedMentions(rest, text, {
      recipients: [...recipients.filter((entry) => entry.text !== pick.text), pick],
    });
    this.#publish({ ...this.#reading, extras });
    this.#armPause();
  }

  /** Keep choices with the words the person is editing. */
  public updateMentions(text: string, picked?: SessionDraftExtras): void {
    const { extras } = this.#reading;
    let next = withPickedMentions(extras, text, picked);
    const replaced = this.#draftStore.read(this.#draftKey)?.replaced;
    // Typing before an address turns it into an inline mention. A service prepend
    // carries no input selection and must never authorize a different destination.
    const [recipient, other] = next.recipients ?? [];
    if (
      !picked &&
      replaced?.start === 0 &&
      replaced.end === 0 &&
      recipient &&
      !other &&
      !matchesMention(text, 0, recipient.text)
    ) {
      const { recipients: _moved, ...rest } = next;
      next = withPickedMentions(rest, text, { mentions: [recipient] });
    }
    if (picked) this.#returns.keepPicks(picked);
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
    this.#returns.keepPicks({ skills: [pick] });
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
    if (!picked.length) return extras;
    const words = new Set(text.match(/\S+/gu));
    const kept = picked.filter((pick) => {
      const callForm = this.#callFormByPick.get(skillPickKey(pick));
      return callForm === undefined || words.has(callForm);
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
    this.#returns.changeSettings(this.#reading.extras, extras);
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

  /** Remove a chip immediately and tell staging if an unresolved send could have taken it. */
  public removeFile(artifactId: string): boolean {
    const mayHaveSent = this.#returns.mayHaveSent(artifactId);
    const { attachments = [], ...rest } = this.#reading.extras;
    const kept = attachments.filter((id) => id !== artifactId);
    this.#publish({
      ...this.#reading,
      extras: kept.length === 0 ? rest : { ...rest, attachments: kept },
      files: this.#reading.files.filter((file) => file.artifactId !== artifactId),
    });
    this.#armPause();
    return mayHaveSent;
  }

  /** Set the output speed the next turn alone runs at, or drop it back to the agent's own. */
  public setOutputSpeedForTurn(level: string | undefined): void {
    this.#returns.chooseSpeed();
    const { outputSpeedForTurn: _dropped, ...rest } = this.#reading.extras;
    this.#publish({
      ...this.#reading,
      extras: level === undefined ? rest : { ...rest, outputSpeedForTurn: level },
    });
    this.#armPause();
  }

  /** Keep newer picks and files. Return what this press took so a refusal can restore it. */
  public clearSent(sent: SessionDraftExtras, recipient?: SessionMention): SentDraftExtras {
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
      ...unsentMentions(this.#draftStore.read(this.#draftKey)?.text ?? "", extras, [sent]),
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
      extras: recipient ? { ...sent, recipients: [recipient] } : sent,
      files: files.filter((file) => sentFiles.has(file.artifactId)),
      callFormByPick,
    };
  }

  /** Only presses still represented in this draft can affect its next save or send. */
  public get unanswered(): readonly UnansweredSend[] {
    this.#checkReturnedWords();
    return this.#returns.unanswered;
  }

  /** Only an untouched return of one unanswered press can replay that press's exact request. */
  public unansweredRetry(sessionId: string, childHandle?: string): UnansweredSend | undefined {
    this.#checkReturnedWords();
    return this.#returns.retry(this.#current(), sessionId, childHandle);
  }

  /** Equal words and picks can belong to different presses while a receipt read is in flight. */
  public matchesSave(draft: SessionDraft, unanswered: readonly UnansweredSend[]): boolean {
    const current = this.unanswered;
    return (
      sameDraft(this.#current(), draft) &&
      current.length === unanswered.length &&
      current.every((send, index) => unanswered[index] === send)
    );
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
      this.#draftStore.write(this.#draftKey, wordsAheadOf(existing, handBack.words), {
        start: existing.length,
        end: existing.length,
      });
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
    const typed = this.#draftStore.read(this.#draftKey)?.text ?? "";
    const { extras, files } = this.#reading;
    const { sent } = handBack;
    const available = new Map(
      [...(sent?.files ?? []), ...files].map((file) => [file.artifactId, file]),
    );
    const first = this.#returns.isEmpty;
    const { text, start, extras: returnedExtras } = this.#returns.add(handBack, typed, extras);
    if (unanswered !== undefined) {
      unanswered.onConfirmation = () => this.#withdraw(handBack);
    }
    const carried = this.#writeReturns(text, { start, end: start });
    if (handBack.unansweredWorkflow && !typed && first && this.#returnedEntry)
      this.unansweredWorkflow = {
        entry: this.#returnedEntry,
        request: handBack.unansweredWorkflow,
      };
    const caret = handBack.caret;
    if (caret && this.#returnedEntry && !carried) {
      // A later failed press sits after earlier returns and before anything typed since.
      this.#draftStore.rememberSelection(this.#returnedEntry, {
        ...caret,
        selectionStart: start + Math.min(caret.selectionStart, handBack.words.length),
        selectionEnd: start + Math.min(caret.selectionEnd, handBack.words.length),
        textLength: this.#returnedEntry.text.length,
      });
    }
    this.#publish({
      ...this.#reading,
      extras: returnedExtras,
      files: (returnedExtras.attachments ?? []).flatMap((id) => available.get(id) ?? []),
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
    const pending = this.#inFlight;
    if (pending) {
      // Share a save and its refusal only when the same presses still own these words.
      this.#saveAgain = !this.matchesSave(pending.draft, pending.unanswered);
      if (!this.#saveAgain) {
        pending.watchers.push(...this.#saveWatchers);
        this.#saveWatchers = [];
      }
      return;
    }
    const unanswered = this.unanswered;
    const draft = this.#current();
    if (unanswered.length === 0 && sameDraft(draft, this.#synced)) {
      this.#publishRefusal(undefined);
      this.#answerSaveWatchers(this.#saveWatchers, undefined);
      this.#releaseIdle();
      return;
    }
    const expectedRevision = this.#revision;
    const watchers = this.#saveWatchers;
    this.#saveWatchers = [];
    this.#inFlight = { draft, watchers, unanswered };
    void saving.save(draft, expectedRevision, unanswered).then((reply) => {
      this.#inFlight = undefined;
      if (this.#discarded) {
        this.#answerSaveWatchers(watchers, SESSION_GONE);
        return;
      }
      if (reply === undefined) {
        this.#saveAgain = false;
        this.#saveWatchers = [...watchers, ...this.#saveWatchers];
        this.saveNow();
      } else {
        this.#settle(draft, expectedRevision, reply, watchers);
      }
      if (this.#deferred) {
        const deferred = this.#deferred;
        this.#deferred = undefined;
        this.take(deferred);
      }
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

  #showFiles(
    extras: SessionDraftExtras,
    { files: summaries, retryFiles }: Pick<HeldDraftReading, "files" | "retryFiles">,
  ): void {
    const available = new Map(
      [...this.#reading.files, ...summaries].map((file) => [file.artifactId, file]),
    );
    const files = (extras.attachments ?? []).flatMap((id) => available.get(id) ?? []);
    this.#publish({ ...this.#reading, extras, files, retryFiles });
  }

  #hold(): void {
    if (this.#views === 0 && !this.#saving?.follow) return;
    this.#releaseLine ??= this.#draftStore.retain(this.#draftKey, () => this.dispose());
    if (this.#mayRefill && !this.#draftStore.read(this.#draftKey)) {
      this.#draftStore.write(this.#draftKey, this.#synced.text);
      if (this.#returnedEntry?.text === this.#synced.text) {
        this.#draftStore.carrySelection(this.#returnedEntry, this.#draftStore.read(this.#draftKey));
        this.#returnedEntry = this.#draftStore.read(this.#draftKey);
      }
    }
    this.#mayRefill = false;
    if (this.#saving?.follow && !this.#stopFollowing) {
      this.#withdrawSave ??= pendingSaves.register(
        () => this.#saveForClose(),
        () => !this.hasUnsavedChanges,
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
      if (refusal) throw new UnsavedDraft(refusal.code);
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
    if (!this.hasUnsavedChanges) {
      this.#mayRefill = this.#synced.text.length > 0;
      this.#draftStore.markSaved(this.#draftKey);
      this.#release();
    }
  }

  #release(): void {
    this.#withdrawSave?.();
    this.#withdrawSave = undefined;
    this.#releaseLine?.();
    this.#releaseLine = undefined;
  }

  #writeReturns(text: string, changed: DraftEntry["replaced"]): boolean {
    const before = this.#draftStore.read(this.#draftKey);
    this.#isRestoring = true;
    try {
      this.#draftStore.write(this.#draftKey, text);
      this.#returnedEntry = this.#draftStore.read(this.#draftKey);
      return (
        changed !== undefined &&
        this.#draftStore.carrySelection(before, this.#returnedEntry, changed)
      );
    } finally {
      this.#isRestoring = false;
    }
  }

  #checkReturnedWords(): void {
    const entry = this.#draftStore.read(this.#draftKey);
    if (entry !== this.unansweredWorkflow?.entry) this.unansweredWorkflow = undefined;
    if (entry === this.#returnedEntry) return;
    const extras = this.#returns.edited(entry?.text ?? "", entry?.replaced, this.#reading.extras);
    if (this.#returns.isEmpty) this.#forgetReturns();
    else this.#returnedEntry = entry;
    if (extras !== this.#reading.extras) this.#publish({ ...this.#reading, extras });
  }

  #forgetReturns(): void {
    this.#returns.clear();
    this.#returnedEntry = undefined;
  }

  // A delayed receipt can still own files and choices after the person changed the words.
  #withdraw(part: DraftHandBack): void {
    if (this.#discarded) return;
    this.#hold();
    this.#checkReturnedWords();
    const remaining = this.#returns.withdraw(part, this.#reading.extras);
    if (!remaining) {
      this.#releaseIdle();
      return;
    }
    if (remaining.removed) this.#writeReturns(remaining.text, remaining.removed);
    this.#showFiles(remaining.extras, { files: [], retryFiles: this.#reading.retryFiles });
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
    if (!this.#returns.isEmpty && this.#reading.extras.attachments !== reading.extras.attachments) {
      const extras = this.#returns.retainFiles(reading.extras);
      if (extras !== reading.extras) reading = { ...reading, extras };
      if (this.#returns.isEmpty) this.#forgetReturns();
    }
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
