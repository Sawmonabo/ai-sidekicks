// How a newer held draft meets typing this composer has not saved yet. Nothing either side wrote is
// lost: words one side already holds are kept once, and two different texts are both kept, the held
// one first. Of what rides with the words, files removed since the last shared draft stay removed, and
// the held draft's speed and repository stand, this composer's filling in only where it named none.

import { pickedFiles } from "#renderer/store/session/mentions.js";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { QueuedSkillPick } from "@ai-sidekicks/contracts/run/queue";
import type { SessionDraft, SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";

/** Every queued pick keeps its original disk and folder across edits and restores. */
export function skillPickKey(pick: QueuedSkillPick): string {
  return JSON.stringify([pick.place?.distro, pick.folderPath, pick.name]);
}

/** The draft that keeps both the held draft and this composer's unsaved one. */
export function mergeDrafts(
  held: SessionDraft,
  own: SessionDraft,
  previous?: SessionDraft,
): SessionDraft {
  const text = mergeTexts(held.text, own.text);
  return {
    text,
    extras: withFileMentions(mergeExtras(held.extras, own.extras, previous?.extras), text, [
      ...(held.extras.fileMentions ?? []),
      ...(own.extras.fileMentions ?? []),
    ]),
  };
}

/** A retry fills a hole in one server response. Rejoin only siblings still on this line. */
export function orderedAttachments(
  ids: readonly ArtifactId[],
  groups: Iterable<readonly (ArtifactId | undefined)[]>,
): ArtifactId[] {
  let ordered = [...new Set(ids)];
  for (const group of new Set(groups)) {
    const present = new Set(ordered);
    const siblings = new Set(
      group.filter((id): id is ArtifactId => id !== undefined && present.has(id)),
    );
    if (siblings.size < 2) continue;
    const position = ordered.findIndex((id) => siblings.has(id));
    ordered = ordered.filter((id) => !siblings.has(id));
    ordered.splice(position, 0, ...siblings);
  }
  return ordered;
}

/** Merge only the picked paths that still occur in these words. */
export function withFileMentions(
  extras: SessionDraftExtras,
  text: string,
  added: readonly string[] = [],
): SessionDraftExtras {
  if (!extras.fileMentions && added.length === 0) return extras;
  const fileMentions = pickedFiles(text, [...(extras.fileMentions ?? []), ...added]);
  if (sameList(fileMentions, extras.fileMentions ?? [])) return extras;
  const { fileMentions: _removed, ...rest } = extras;
  return fileMentions.length ? { ...rest, fileMentions } : rest;
}

/** Whether two drafts carry the same words and the same extras. */
export function sameDraft(left: SessionDraft, right: SessionDraft): boolean {
  const [leftExtras, rightExtras] = [left.extras, right.extras];
  return (
    left.text === right.text &&
    sameList(leftExtras.fileMentions ?? [], rightExtras.fileMentions ?? []) &&
    sameList(leftExtras.attachments ?? [], rightExtras.attachments ?? []) &&
    sameList(
      (leftExtras.skills ?? []).map(skillPickKey),
      (rightExtras.skills ?? []).map(skillPickKey),
    ) &&
    leftExtras.outputSpeedForTurn === rightExtras.outputSpeedForTurn &&
    leftExtras.workspaceId === rightExtras.workspaceId
  );
}

/** Both texts, each kept once: one that holds the other stands for both. */
function mergeTexts(held: string, own: string): string {
  if (own.includes(held)) {
    return own;
  }
  if (held.includes(own)) {
    return held;
  }
  return `${held}\n\n${own}`;
}

/** Keep concurrent picks without resurrecting a removed or covered file. */
function mergeExtras(
  held: SessionDraftExtras,
  own: SessionDraftExtras,
  previous: SessionDraftExtras | undefined,
): SessionDraftExtras {
  const before = new Set(previous?.attachments);
  const theirs = new Set(held.attachments);
  const ours = new Set(own.attachments);
  const attachments = [...new Set([...theirs, ...ours])].filter(
    (id) => !before.has(id) || (theirs.has(id) && ours.has(id)),
  );
  const skills = [...(held.skills ?? [])];
  for (const pick of own.skills ?? []) {
    if (!skills.some((kept) => skillPickKey(kept) === skillPickKey(pick))) {
      skills.push(pick);
    }
  }
  const outputSpeedForTurn = held.outputSpeedForTurn ?? own.outputSpeedForTurn;
  const workspaceId = held.workspaceId ?? own.workspaceId;
  return {
    ...(attachments.length === 0 ? {} : { attachments }),
    ...(skills.length === 0 ? {} : { skills }),
    ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
    ...(workspaceId === undefined ? {} : { workspaceId }),
  };
}

/** Whether two lists hold the same values in the same order. */
function sameList(left: readonly string[], right: readonly string[]): boolean {
  return left.length === right.length && left.every((value, index) => value === right[index]);
}
