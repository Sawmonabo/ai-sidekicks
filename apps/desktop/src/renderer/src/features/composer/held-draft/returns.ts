// Each original press owns one range, even when two people sent the same words. The
// selection never moves to another occurrence of the message by searching its text.

import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import type { DraftEntry } from "#renderer/store/drafts.js";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import { wordsAheadOf } from "../draft-line/returned-words.js";
import { skillPickKey, unsentMentions } from "./merge.js";

/** Hand-backs remain individually withdrawable while their own text is untouched. */
export class DraftReturns {
  #ranges: ReturnedRange[] = [];
  #text = "";

  public get parts(): readonly DraftHandBack[] {
    return this.#ranges.map(({ part }) => part);
  }

  public clear(): void {
    for (const { part } of this.#ranges) part.unanswered?.forget();
    this.#ranges = [];
    this.#text = "";
  }

  /** Move the ranges over a known prepend, including a second identical press. */
  public prepend(text: string): void {
    if (this.#ranges.length === 0) return;
    const offset = text.length - this.#text.length;
    for (const range of this.#ranges) range.start += offset;
    this.#text = text;
  }

  /** Only the changed region loses its original press. An edit can leave both sides intact. */
  public edited(text: string, replaced: DraftEntry["replaced"]): void {
    const before = this.#text;
    if (this.#ranges.length === 0 || text === before) return;
    const { start: left, end: changedEnd } = changedRange(before, text, replaced);
    this.#ranges = this.#ranges.filter((range) => {
      const { start, part } = range;
      if (!part.words) {
        range.start = Math.min(start, text.length);
        return true;
      }
      const end = start + part.words.length;
      if (end <= left && (end === text.length || text[end] === "\n")) return true;
      if (start >= changedEnd) {
        range.start += text.length - before.length;
        if (range.start === 0 || text[range.start - 1] === "\n") return true;
      }
      part.unanswered?.forget();
      return false;
    });
    this.#text = text;
  }

  /** Insert after earlier returns, before the person's newer typing. */
  public add(part: DraftHandBack, current: string): { text: string; start: number } {
    const last = this.#ranges.findLast(({ part }) => part.words.length > 0);
    const end = last === undefined ? 0 : last.start + last.part.words.length;
    const start = end === 0 ? 0 : end + 1;
    this.#text = !part.words
      ? current
      : end === 0
        ? wordsAheadOf(part.words, current)
        : current.slice(0, end) + "\n" + part.words + current.slice(end);
    this.#ranges.push({ part, start: part.words ? start : end });
    return { text: this.#text, start };
  }

  /** Remove just the confirmed message and its line break, leaving neighboring edits alone. */
  public withdraw(part: DraftHandBack): string | undefined {
    const range = this.#ranges.find((entry) => entry.part === part);
    if (!range) return undefined;
    this.#ranges = this.#ranges.filter((entry) => entry !== range);
    if (!part.words) return this.#text;
    let { start } = range;
    let end = start + part.words.length;
    if (end < this.#text.length) end++;
    else if (start > 0) start--;
    this.#text = this.#text.slice(0, start) + this.#text.slice(end);
    for (const entry of this.#ranges) {
      if (entry.start > start) entry.start = Math.max(start, entry.start - (end - start));
    }
    return this.#text;
  }
}

/** A confirmed press cannot reclaim another return's files or the draft's original choices. */
export function withoutPress(
  text: string,
  extras: SessionDraftExtras,
  before: SessionDraftExtras,
  others: readonly DraftHandBack[],
  sent: SessionDraftExtras | undefined,
  calls: Map<string, string>,
): SessionDraftExtras {
  const keptFiles = new Set([
    ...(before.attachments ?? []),
    ...others.flatMap((each) => each.sent?.extras.attachments ?? []),
  ]);
  const keptSkills = new Set(
    [...(before.skills ?? []), ...others.flatMap((each) => each.sent?.extras.skills ?? [])].map(
      skillPickKey,
    ),
  );
  const attachments = (extras.attachments ?? []).filter(
    (id) => keptFiles.has(id) || !sent?.attachments?.includes(id),
  );
  const skills = (extras.skills ?? []).filter((pick) => {
    const key = skillPickKey(pick);
    if (keptSkills.has(key) || !sent?.skills?.some((each) => skillPickKey(each) === key))
      return true;
    calls.delete(key);
    return false;
  });
  const outputSpeedForTurn =
    extras.outputSpeedForTurn === sent?.outputSpeedForTurn
      ? (before.outputSpeedForTurn ??
        others.find((each) => each.sent?.extras.outputSpeedForTurn !== undefined)?.sent?.extras
          .outputSpeedForTurn)
      : extras.outputSpeedForTurn;
  const workspaceId =
    extras.workspaceId === sent?.workspaceId
      ? (before.workspaceId ??
        others.find((each) => each.sent?.extras.workspaceId !== undefined)?.sent?.extras
          .workspaceId)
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
  start: number;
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
