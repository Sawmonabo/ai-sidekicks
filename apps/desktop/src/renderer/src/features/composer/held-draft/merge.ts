// How a newer held draft meets typing this composer has not saved yet. Nothing either side wrote is
// lost: words one side already holds are kept once, and two different texts are both kept, the held
// one first. Of what rides with the words, files removed since the last shared draft stay removed, and
// the held draft's speed and repository stand, this composer's filling in only where it named none.

import { pickedFiles } from "#renderer/store/session/mentions.js";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { QueuedAgentPick, QueuedSkillPick } from "@ai-sidekicks/contracts/run/queue";
import type { SessionDraft, SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import { wordsAheadOf } from "../draft-line/returned-words.js";

/** Every queued pick keeps its original disk and folder across edits and restores. */
export function skillPickKey(pick: QueuedSkillPick): string {
  return JSON.stringify([pick.place?.distro, pick.folderPath, pick.name]);
}

/** Match a whole block of returned notes, including at either edge of the draft. */
export function hasBlock(text: string, words: string): boolean {
  return `\n${text}\n`.includes(`\n${words}\n`);
}

/** Each returning press adds its own line unless it carried files alone. */
export function returnedWords(parts: readonly DraftHandBack[]): string {
  return parts
    .map((part) => part.words)
    .filter(Boolean)
    .join("\n");
}

/** Insert a hand-back after earlier returns and before the draft's own picks, each once. */
export function returnedPicks<T>(
  previous: readonly T[],
  restored: readonly T[] | undefined,
  current: readonly T[] | undefined,
  key: (pick: T) => string,
): T[] {
  const earlier = new Set(previous.map(key));
  const picks = [
    ...(current ?? []).filter((pick) => earlier.has(key(pick))),
    ...(restored ?? []),
    ...(current ?? []),
  ];
  return [...new Map(picks.map((pick) => [key(pick), pick])).values()];
}

/** The draft that keeps both the held draft and this composer's unsaved one. */
export function mergeDrafts(
  held: SessionDraft,
  own: SessionDraft,
  previous: SessionDraft,
  returned: string,
): SessionDraft {
  // A concurrent return from the queue must leave unsaved presses at the front, where
  // confirmation can still withdraw each one without touching the incoming message.
  const separate =
    returned.length > 0 &&
    !previous.text.startsWith(returned) &&
    (own.text === returned || own.text.startsWith(`${returned}\n`));
  const typed = separate ? own.text.slice(returned.length + 1) : own.text;
  const merged = mergeTexts(held.text, typed, previous.text);
  const text = separate ? wordsAheadOf(returned, merged) : merged;
  return {
    text,
    extras: withPickedMentions(mergeExtras(held.extras, own.extras, previous.extras), text),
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

/** Keep explicit file and binding choices only while their complete spelling remains. */
export function withPickedMentions(
  extras: SessionDraftExtras,
  text: string,
  ...added: readonly (SessionDraftExtras | undefined)[]
): SessionDraftExtras {
  const sources = [extras, ...added];
  if (!sources.some((source) => source?.fileMentions || source?.agents)) return extras;
  const paths = sources.flatMap((source) => source?.fileMentions ?? []);
  const fileMentions = paths.length ? pickedFiles(text, paths) : [];
  const selected = new Map<string, QueuedAgentPick>();
  for (const source of sources) {
    for (const pick of source?.agents ?? []) selected.set(pick.form.text, pick);
  }
  const agents = new Set<QueuedAgentPick>();
  if (selected.size) {
    for (const match of text.matchAll(/\S+/gu)) {
      const pick = selected.get(match[0]);
      if (pick) agents.add(pick);
    }
  }
  if (
    sameList(fileMentions, extras.fileMentions ?? []) &&
    sameList([...agents].map(agentPickKey), (extras.agents ?? []).map(agentPickKey))
  )
    return extras;
  const { fileMentions: _removed, agents: _dropped, ...rest } = extras;
  return {
    ...rest,
    ...(fileMentions.length ? { fileMentions } : {}),
    ...(agents.size ? { agents: [...agents] } : {}),
  };
}

/** A consumed choice cannot grant another send even if the same words are still present. */
export function unsentMentions(
  text: string,
  extras: SessionDraftExtras,
  sent: SessionDraftExtras | undefined,
): SessionDraftExtras {
  if (!sent?.agents?.length) return withPickedMentions({}, text, extras);
  const taken = new Set(sent.agents.map(agentPickKey));
  const agents = (extras.agents ?? []).filter((pick) => !taken.has(agentPickKey(pick)));
  return withPickedMentions({}, text, { ...extras, agents });
}

/** Whether two drafts carry the same words and the same extras. */
export function sameDraft(left: SessionDraft, right: SessionDraft): boolean {
  const [leftExtras, rightExtras] = [left.extras, right.extras];
  return (
    left.text === right.text &&
    sameList(
      (leftExtras.agents ?? []).map(agentPickKey),
      (rightExtras.agents ?? []).map(agentPickKey),
    ) &&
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
function mergeTexts(held: string, own: string, previous: string): string {
  if (own.includes(held)) {
    return own;
  }
  // A queue return prepends to the saved line. Keep the editor's version of that line once.
  if (previous && held.endsWith(`\n${previous}`) && own.startsWith(previous)) {
    return held.slice(0, -previous.length) + own;
  }
  if (held.includes(own)) {
    return held;
  }
  return `${held}\n\n${own}`;
}

/** An explicit removal in either window wins over the other's older copy. */
function retainedPicks<T>(
  held: readonly T[] | undefined,
  own: readonly T[] | undefined,
  previous: readonly T[] | undefined,
  key: (item: T) => string,
): T[] {
  const before = new Set(previous?.map(key));
  const theirs = new Map(held?.map((item) => [key(item), item] as const));
  const ours = new Map(own?.map((item) => [key(item), item] as const));
  return [...new Map([...theirs, ...ours])]
    .filter(([id]) => !before.has(id) || (theirs.has(id) && ours.has(id)))
    .map(([, item]) => item);
}

/** Keep concurrent picks without resurrecting a removed file or a submitted choice. */
function mergeExtras(
  held: SessionDraftExtras,
  own: SessionDraftExtras,
  previous: SessionDraftExtras | undefined,
): SessionDraftExtras {
  const attachments = retainedPicks(
    held.attachments,
    own.attachments,
    previous?.attachments,
    (id) => id,
  );
  const agents = retainedPicks(held.agents, own.agents, previous?.agents, agentPickKey);
  const fileMentions = [...(held.fileMentions ?? []), ...(own.fileMentions ?? [])];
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
    ...(agents.length === 0 ? {} : { agents }),
    ...(fileMentions.length === 0 ? {} : { fileMentions }),
    ...(skills.length === 0 ? {} : { skills }),
    ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
    ...(workspaceId === undefined ? {} : { workspaceId }),
  };
}

function agentPickKey(pick: QueuedAgentPick): string {
  return JSON.stringify([
    pick.callerProvider,
    pick.definitionId,
    pick.updatedAt,
    pick.form.targetProvider,
    pick.form.identifier,
    pick.form.text,
  ]);
}

/** Whether two lists hold the same values in the same order. */
function sameList(left: readonly string[], right: readonly string[]): boolean {
  return left.length === right.length && left.every((value, index) => value === right[index]);
}
