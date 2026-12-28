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
    return this.#ranges.flatMap(({ part }) => part?.unanswered ?? []);
  }

  /** An unresolved send may already have taken the staged file. */
  public mayHaveSent(artifactId: string): boolean {
    return this.#ranges.some(
      ({ part, extras }) => part?.unanswered && extras.attachments?.some((id) => id === artifactId),
    );
  }

  /** Only a complete, unedited submission to this same conversation can reuse its key. */
  public retry(
    draft: SessionDraft,
    sessionId: string,
    childHandle?: string,
  ): UnansweredSend | undefined {
    const [range, other] = this.#ranges;
    if (!range?.part || other || range.isEdited || range.start !== 0) return undefined;
    if (range.part.sent && range.extras !== range.part.sent.extras) return undefined;
    const send = range.part.unanswered;
    if (!send || send.request.sessionId !== sessionId) return undefined;
    const { request } = send;
    if (("childHandle" in request ? request.childHandle : undefined) !== childHandle)
      return undefined;
    return sameDraft(draft, {
      text: range.part.words,
      extras: range.part.sent?.extras ?? ("childHandle" in request ? {} : request),
    })
      ? send
      : undefined;
  }

  public clear(): void {
    for (const { part } of this.#ranges) part?.unanswered?.forget();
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
    for (const range of this.#ranges) shiftRange(range, offset);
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
    const offset = text.length - before.length;
    const dropped: SessionDraftExtras[] = [];
    this.#ranges = this.#ranges.filter((range) => {
      const { start, end } = range;
      if (start === end) {
        if (start > text.length) shiftRange(range, text.length - start);
        return true;
      }
      if (end <= left && (end === text.length || text[end] === "\n")) return true;
      if (start >= changedEnd && (start + offset === 0 || text[start + offset - 1] === "\n")) {
        shiftRange(range, offset);
        return true;
      }
      // An edit ends replay and text withdrawal. Keep choices with the surviving words
      // until those words and the last attached file are gone.
      range.isEdited = true;
      range.start = start < left ? start : Math.max(start, changedEnd) + offset;
      range.end = Math.max(range.start, end > changedEnd ? end + offset : Math.min(left, end));
      return retainRange(range, dropped);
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
      return retainRange(range, dropped);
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
    const last = this.#ranges.findLast((range) => !range.isEdited && range.start < range.end);
    const end = last?.end ?? 0;
    const start = end === 0 ? 0 : end + 1;
    this.#text = !part.words
      ? current
      : end === 0
        ? wordsAheadOf(part.words, current)
        : current.slice(0, end) + "\n" + part.words + current.slice(end);
    if (part.words) {
      for (const range of this.#ranges) {
        if (range.start >= start && range.start < range.end)
          shiftRange(range, this.#text.length - current.length);
      }
    }
    const position = part.words ? start : end;
    this.#ranges.push({
      part,
      start: position,
      end: position + part.words.length,
      isEdited: false,
      extras: sent ?? {},
    });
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
  public withdraw(
    part: DraftHandBack,
    current: SessionDraftExtras,
  ): (SessionDraft & { removed: DraftEntry["replaced"] }) | undefined {
    const range = this.#ranges.find((entry) => entry.part === part);
    if (!range) return undefined;
    this.#ranges = this.#ranges.filter((entry) => entry !== range);
    let removed: DraftEntry["replaced"];
    if (part.words && !range.isEdited) {
      let { start, end } = range;
      if (end < this.#text.length) end++;
      else if (start > 0) start--;
      removed = { start, end };
      this.#text = this.#text.slice(0, start) + this.#text.slice(end);
      for (const entry of this.#ranges) {
        if (entry.start > start) shiftRange(entry, start - Math.min(entry.start, end));
      }
    }
    const draft = {
      text: this.#text,
      extras: this.#withoutPresses(current, [range.extras]),
      removed,
    };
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
  part: DraftHandBack | undefined;
  start: number;
  end: number;
  isEdited: boolean;
  extras: SessionDraftExtras;
}

function shiftRange(range: ReturnedRange, offset: number): void {
  range.start += offset;
  range.end += offset;
}

function retainRange(range: ReturnedRange, dropped: SessionDraftExtras[]): boolean {
  if (range.extras.attachments?.length || (!range.isEdited && range.start < range.end)) return true;
  // Any remaining choices can follow an edit without keeping a receipt alive.
  range.part?.unanswered?.forget();
  range.part = undefined;
  if (!Object.keys(range.extras).length) return false;
  if (range.start < range.end) return true;
  dropped.push(range.extras);
  return false;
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
