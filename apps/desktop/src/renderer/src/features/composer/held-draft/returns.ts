// Each original press owns one range, even when two people sent the same words. The
// selection never moves to another occurrence of the message by searching its text.

import type { SessionDraft, SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import type { DraftEntry } from "#renderer/store/drafts.js";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import type { UnansweredSend } from "#renderer/store/session/sent-messages.js";
import { wordsAheadOf } from "../draft-line/returned-words.js";
import { sameDraft, skillPickKey, unsentMentions } from "./merge.js";

/** A receipt can still own files after an edit releases its words. */
export class DraftReturns {
  #ranges: ReturnedRange[] = [];
  #text = "";

  public get isEmpty(): boolean {
    return this.#ranges.length === 0;
  }

  public get extras(): readonly SessionDraftExtras[] {
    return this.#ranges.map(({ extras }) => extras);
  }

  public get unanswered(): readonly UnansweredSend[] {
    return this.#ranges.flatMap(({ part }) => part.unanswered ?? []);
  }

  /** An unresolved send may already have taken the staged file. */
  public mayHaveSent(artifactId: string): boolean {
    return this.#ranges.some(
      ({ part, extras }) => part.unanswered && extras.attachments?.some((id) => id === artifactId),
    );
  }

  /** Only a complete, unedited submission to this same conversation can reuse its key. */
  public retry(
    draft: SessionDraft,
    sessionId: string,
    childHandle?: string,
  ): UnansweredSend | undefined {
    const [range, other] = this.#ranges;
    if (!range || other || range.start !== 0) return undefined;
    if (range.part.sent && range.extras !== range.part.sent.extras) return undefined;
    const send = range.part.unanswered;
    if (!send || send.request.sessionId !== sessionId) return undefined;
    const { request } = send;
    if (("childHandle" in request ? request.childHandle : undefined) !== childHandle)
      return undefined;
    return sameDraft(draft, {
      text: range.part.words,
      extras: "childHandle" in request ? {} : request,
    })
      ? send
      : undefined;
  }

  public clear(): void {
    for (const { part } of this.#ranges) part.unanswered?.forget();
    this.#ranges = [];
    this.#text = "";
  }

  /** Move the ranges over a known prepend, including a second identical press. */
  public prepend(text: string): void {
    if (this.isEmpty) return;
    const offset = text.length - this.#text.length;
    for (const range of this.#ranges) {
      if (range.start !== undefined) range.start += offset;
    }
    this.#text = text;
  }

  /** Only the changed region loses its original press. An edit can leave both sides intact. */
  public edited(text: string, replaced: DraftEntry["replaced"]): void {
    const before = this.#text;
    if (this.isEmpty || (text === before && replaced?.start === replaced?.end)) return;
    const { start: left, end: changedEnd } = changedRange(before, text, replaced);
    this.#ranges = this.#ranges.filter((range) => {
      const { start, part } = range;
      if (start === undefined) return true;
      if (!part.words) {
        range.start = Math.min(start, text.length);
        return true;
      }
      const end = start + part.words.length;
      if (end <= left && (end === text.length || text[end] === "\n")) return true;
      if (start >= changedEnd) {
        range.start = start + text.length - before.length;
        if (range.start === 0 || text[range.start - 1] === "\n") return true;
      }
      const { attachments } = range.extras;
      if (attachments?.length) {
        range.start = undefined;
        range.extras = { attachments };
        return true;
      }
      part.unanswered?.forget();
      return false;
    });
    this.#text = text;
  }

  /** Removing a chip also ends its claim on that copy, even if another press adds it later. */
  public retainFiles(attachments: SessionDraftExtras["attachments"]): void {
    const attached = new Set(attachments);
    this.#ranges = this.#ranges.filter((range) => {
      const { attachments: previous, ...rest } = range.extras;
      if (!previous?.length) return true;
      const kept = previous.filter((id) => attached.has(id));
      if (kept.length === previous.length) return true;
      range.extras = kept.length ? { ...rest, attachments: kept } : rest;
      if (kept.length || (range.start !== undefined && range.part.words)) return true;
      range.part.unanswered?.forget();
      return false;
    });
  }

  /** Insert after earlier returns, before the person's newer typing. */
  public add(part: DraftHandBack, current: string): { text: string; start: number } {
    const last = this.#ranges.findLast(
      ({ start, part }) => start !== undefined && part.words.length > 0,
    );
    const end = last?.start === undefined ? 0 : last.start + last.part.words.length;
    const start = end === 0 ? 0 : end + 1;
    this.#text = !part.words
      ? current
      : end === 0
        ? wordsAheadOf(part.words, current)
        : current.slice(0, end) + "\n" + part.words + current.slice(end);
    this.#ranges.push({ part, start: part.words ? start : end, extras: part.sent?.extras ?? {} });
    return { text: this.#text, start };
  }

  /** Remove just the confirmed message and its line break, leaving neighboring edits alone. */
  public withdraw(
    part: DraftHandBack,
    current: SessionDraftExtras,
    before: SessionDraftExtras,
    calls: Map<string, string>,
  ): SessionDraft | undefined {
    const range = this.#ranges.find((entry) => entry.part === part);
    if (!range) return undefined;
    this.#ranges = this.#ranges.filter((entry) => entry !== range);
    if (part.words && range.start !== undefined) {
      let start = range.start;
      let end = start + part.words.length;
      if (end < this.#text.length) end++;
      else if (start > 0) start--;
      this.#text = this.#text.slice(0, start) + this.#text.slice(end);
      for (const entry of this.#ranges) {
        if (entry.start !== undefined && entry.start > start)
          entry.start = Math.max(start, entry.start - (end - start));
      }
    }
    return {
      text: this.#text,
      extras: withoutPress(this.#text, current, before, this.extras, range.extras, calls),
    };
  }
}

/** A confirmed press cannot reclaim another return's files or the draft's original choices. */
function withoutPress(
  text: string,
  extras: SessionDraftExtras,
  before: SessionDraftExtras,
  others: readonly SessionDraftExtras[],
  sent: SessionDraftExtras,
  calls: Map<string, string>,
): SessionDraftExtras {
  const keptFiles = new Set([
    ...(before.attachments ?? []),
    ...others.flatMap((each) => each.attachments ?? []),
  ]);
  const keptSkills = new Set(
    [...(before.skills ?? []), ...others.flatMap((each) => each.skills ?? [])].map(skillPickKey),
  );
  const attachments = (extras.attachments ?? []).filter(
    (id) => keptFiles.has(id) || !sent.attachments?.includes(id),
  );
  const skills = (extras.skills ?? []).filter((pick) => {
    const key = skillPickKey(pick);
    if (keptSkills.has(key) || !sent.skills?.some((each) => skillPickKey(each) === key))
      return true;
    calls.delete(key);
    return false;
  });
  const outputSpeedForTurn =
    sent.outputSpeedForTurn !== undefined && extras.outputSpeedForTurn === sent.outputSpeedForTurn
      ? (before.outputSpeedForTurn ??
        others.find((each) => each.outputSpeedForTurn !== undefined)?.outputSpeedForTurn)
      : extras.outputSpeedForTurn;
  const workspaceId =
    sent.workspaceId !== undefined && extras.workspaceId === sent.workspaceId
      ? (before.workspaceId ?? others.find((each) => each.workspaceId !== undefined)?.workspaceId)
      : extras.workspaceId;
  return {
    ...unsentMentions(text, extras, sent),
    ...(attachments.length === 0 ? {} : { attachments }),
    ...(skills.length === 0 ? {} : { skills }),
    ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
    ...(workspaceId === undefined ? {} : { workspaceId }),
  };
}

interface ReturnedRange {
  readonly part: DraftHandBack;
  start: number | undefined;
  extras: SessionDraftExtras;
}

/** A range applies only to the change it describes. A programmatic replacement or a missed
 * intermediate write may have no matching range. Neither receipt can claim ambiguous words. */
function changedRange(
  before: string,
  text: string,
  replaced: DraftEntry["replaced"],
): { start: number; end: number } {
  if (replaced) {
    const { start, end } = replaced;
    const newEnd = text.length - (before.length - end);
    if (
      newEnd >= start &&
      end <= before.length &&
      before.slice(0, start) === text.slice(0, start) &&
      before.slice(end) === text.slice(newEnd)
    )
      return replaced;
  }
  const length = Math.min(before.length, text.length);
  let left = 0;
  while (left < length && before[left] === text[left]) left++;
  let right = 0;
  while (right < length && before.at(-right - 1) === text.at(-right - 1)) right++;
  return {
    start: Math.min(left, length - right),
    end: before.length - Math.min(right, length - left),
  };
}
