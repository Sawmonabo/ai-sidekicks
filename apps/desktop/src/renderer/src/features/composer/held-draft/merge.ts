// How a newer held draft meets typing this composer has not saved yet. Nothing either side wrote is
// lost: words one side already holds are kept once, and two different texts are both kept, the held
// one first. Of what rides with the words, files removed since the last shared draft stay removed, and
// the held draft's speed and repository stand, this composer's filling in only where it named none.

import { pickedFiles } from "#renderer/store/session/mentions.js";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { QueuedAgentPick, QueuedSkillPick } from "@ai-sidekicks/contracts/run/queue";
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
    extras: withPickedMentions(mergeExtras(held.extras, own.extras, previous?.extras), text),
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
function mergeTexts(held: string, own: string): string {
  if (own.includes(held)) {
    return own;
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
