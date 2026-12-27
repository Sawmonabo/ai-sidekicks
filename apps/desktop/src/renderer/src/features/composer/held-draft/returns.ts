// Each original press owns one range, even when two people sent the same words. The
// selection never moves to another occurrence of the message by searching its text.

import type { SessionDraft, SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import type { DraftEntry } from "#renderer/store/drafts.js";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import type { UnansweredSend } from "#renderer/store/session/sent-messages.js";
import { wordsAheadOf } from "../draft-line/returned-words.js";
import {
  mergeExtras,
  returnedPicks,
  sameDraft,
  skillPickKey,
  unsentMentions,
  withPickedMentions,
} from "./merge.js";

/** A receipt can still own files and turn settings after an edit releases its words. */
export class DraftReturns {
  #ranges: ReturnedRange[] = [];
  #text = "";
  #before: SessionDraftExtras = {};
  #speedChosen = false;
  #workspaceChosen = false;
  readonly #calls: Map<string, string>;

  public constructor(calls: Map<string, string>) {
    this.#calls = calls;
  }

  public get isEmpty(): boolean {
    return this.#ranges.length === 0;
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
    this.#before = {};
    this.#speedChosen = false;
    this.#workspaceChosen = false;
  }

  /** An explicit speed choice, including a reset or the same level, supersedes every return. */
  public chooseSpeed(): void {
    if (!this.isEmpty) this.#speedChosen = true;
  }

  /** Keep a newer service or editor choice even if it matches one of the original presses. */
  public changeSettings(current: SessionDraftExtras, next: SessionDraftExtras): void {
    if (this.isEmpty) return;
    if (current.outputSpeedForTurn !== next.outputSpeedForTurn) this.#speedChosen = true;
    if (current.workspaceId !== next.workspaceId) this.#workspaceChosen = true;
  }

  /** A new explicit pick belongs to the person even if a returned message has the same one. */
  public keepPicks(picked: SessionDraftExtras): void {
    if (this.isEmpty) return;
    const { agents, fileMentions, skills } = picked;
    this.#before = mergeExtras(
      {
        ...(agents ? { agents } : {}),
        ...(fileMentions ? { fileMentions } : {}),
        ...(skills ? { skills } : {}),
      },
      this.#before,
      undefined,
    );
  }

  /** Move the ranges over a known prepend, including a second identical press. */
  public prepend(text: string, held: SessionDraftExtras, previous: SessionDraftExtras): void {
    if (this.isEmpty) return;
    this.#before = mergeExtras(held, this.#before, previous);
    const offset = text.length - this.#text.length;
    for (const range of this.#ranges) {
      if (range.start !== undefined) range.start += offset;
    }
    this.#text = text;
  }

  /** Only the changed region loses its original press. An edit can leave both sides intact. */
  public edited(
    text: string,
    replaced: DraftEntry["replaced"],
    current: SessionDraftExtras,
  ): SessionDraftExtras {
    const before = this.#text;
    if (this.isEmpty || (text === before && replaced?.start === replaced?.end)) return current;
    const { start: left, end: changedEnd } = changedRange(before, text, replaced);
    const dropped: SessionDraftExtras[] = [];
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
      if (range.extras.attachments?.length) {
        range.start = undefined;
        return true;
      }
      if (left <= start && changedEnd >= end) dropped.push(range.extras);
      part.unanswered?.forget();
      return false;
    });
    this.#text = text;
    return this.#afterEdit(current, dropped);
  }

  /** Removing a chip also ends its claim on that copy, even if another press adds it later. */
  public retainFiles(current: SessionDraftExtras): SessionDraftExtras {
    const attached = new Set(current.attachments);
    const dropped: SessionDraftExtras[] = [];
    this.#ranges = this.#ranges.filter((range) => {
      const { attachments: previous, ...rest } = range.extras;
      if (!previous?.length) return true;
      const kept = previous.filter((id) => attached.has(id));
      if (kept.length === previous.length) return true;
      range.extras = kept.length ? { ...rest, attachments: kept } : rest;
      if (kept.length || (range.start !== undefined && range.part.words)) return true;
      dropped.push(range.extras);
      range.part.unanswered?.forget();
      return false;
    });
    return this.#afterEdit(current, dropped);
  }

  /** Insert after earlier returns, before the person's newer typing. */
  public add(
    part: DraftHandBack,
    current: string,
    extras: SessionDraftExtras,
  ): SessionDraft & { start: number } {
    if (this.isEmpty) this.#before = extras;
    const sent = part.sent?.extras;
    const previous = this.#ranges.map((range) => range.extras);
    const attachments = returnedPicks(
      previous.flatMap((each) => each.attachments ?? []),
      sent?.attachments,
      extras.attachments,
      (id) => id,
    );
    const skills = returnedPicks(
      previous.flatMap((each) => each.skills ?? []),
      sent?.skills,
      extras.skills,
      skillPickKey,
    );
    for (const [key, form] of part.sent?.callFormByPick ?? []) this.#calls.set(key, form);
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
    this.#ranges.push({ part, start: part.words ? start : end, extras: sent ?? {} });
    return {
      text: this.#text,
      start,
      extras: {
        ...withPickedMentions({}, this.#text, sent, extras),
        ...(attachments.length === 0 ? {} : { attachments }),
        ...(skills.length === 0 ? {} : { skills }),
        ...this.#settings(extras),
      },
    };
  }

  /** Remove just the confirmed message and its line break, leaving neighboring edits alone. */
  public withdraw(part: DraftHandBack, current: SessionDraftExtras): SessionDraft | undefined {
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
    const draft = { text: this.#text, extras: this.#withoutPresses(current, [range.extras]) };
    if (this.isEmpty) this.clear();
    return draft;
  }

  #settings(current: SessionDraftExtras): SessionDraftExtras {
    const outputSpeedForTurn = this.#speedChosen
      ? current.outputSpeedForTurn
      : (this.#before.outputSpeedForTurn ??
        this.#ranges.find(({ extras }) => extras.outputSpeedForTurn !== undefined)?.extras
          .outputSpeedForTurn);
    const workspaceId = this.#workspaceChosen
      ? current.workspaceId
      : (this.#before.workspaceId ??
        this.#ranges.find(({ extras }) => extras.workspaceId !== undefined)?.extras.workspaceId);
    return {
      ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
      ...(workspaceId === undefined ? {} : { workspaceId }),
    };
  }

  #afterEdit(
    current: SessionDraftExtras,
    dropped: readonly SessionDraftExtras[],
  ): SessionDraftExtras {
    if (!dropped.length) return current;
    if (!this.#text) {
      // Send clears the line before it takes the picks and their spellings.
      const { outputSpeedForTurn: _speed, workspaceId: _workspace, ...kept } = current;
      return { ...kept, ...this.#settings(current) };
    }
    if (this.isEmpty) return current;
    return this.#withoutPresses(current, dropped);
  }

  #withoutPresses(
    extras: SessionDraftExtras,
    dropped: readonly SessionDraftExtras[],
  ): SessionDraftExtras {
    const remaining = [this.#before, ...this.#ranges.map((range) => range.extras)];
    const removedFiles = new Set(dropped.flatMap((each) => each.attachments ?? []));
    const removedSkills = new Set(dropped.flatMap((each) => each.skills ?? []).map(skillPickKey));
    for (const kept of remaining) {
      for (const id of kept.attachments ?? []) removedFiles.delete(id);
      for (const pick of kept.skills ?? []) removedSkills.delete(skillPickKey(pick));
    }
    const attachments = (extras.attachments ?? []).filter((id) => !removedFiles.has(id));
    const skills = (extras.skills ?? []).filter((pick) => {
      const key = skillPickKey(pick);
      if (!removedSkills.has(key)) return true;
      this.#calls.delete(key);
      return false;
    });
    return {
      ...unsentMentions(this.#text, extras, dropped, remaining),
      ...(attachments.length === 0 ? {} : { attachments }),
      ...(skills.length === 0 ? {} : { skills }),
      ...this.#settings(extras),
    };
  }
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
