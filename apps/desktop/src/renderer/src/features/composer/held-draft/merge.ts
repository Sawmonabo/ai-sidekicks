// How a newer held draft meets typing this composer has not saved yet. Nothing either side wrote is
// lost: a queue return prepends to the current local edit, while independent edits keep both texts.
// Of what rides with the words, files removed since the last shared draft stay removed, and
// the held draft's speed and repository stand, this composer's filling in only where it named none.

import { matchedMentions, pickedFiles } from "#renderer/store/session/mentions.js";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type {
  QueuedAgentPick,
  QueuedSkillPick,
  SessionMention,
} from "@ai-sidekicks/contracts/run/queue";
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
  prepended: boolean,
): SessionDraft {
  const text = mergeTexts(held.text, own.text, previous.text, prepended);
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

/** Whether a change to the line can affect an existing pick. */
export function hasPickedMentions(extras: SessionDraftExtras | undefined): boolean {
  return Boolean(extras?.recipients || extras?.mentions || extras?.fileMentions || extras?.agents);
}

/** Retain picks with their words, including the address of a partly edited recipient ID. */
export function withPickedMentions(
  extras: SessionDraftExtras,
  text: string,
  ...added: readonly (SessionDraftExtras | undefined)[]
): SessionDraftExtras {
  const sources = [extras, ...added];
  if (!sources.some(hasPickedMentions)) return extras;
  const recipients = sessionPicks(text, sources, "recipients");
  const mentions = sessionPicks(text, sources, "mentions");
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
    sameList(recipients.map(mentionKey), (extras.recipients ?? []).map(mentionKey)) &&
    sameList(mentions.map(mentionKey), (extras.mentions ?? []).map(mentionKey)) &&
    sameList(fileMentions, extras.fileMentions ?? []) &&
    sameList([...agents].map(agentPickKey), (extras.agents ?? []).map(agentPickKey))
  )
    return extras;
  const {
    recipients: _recipients,
    mentions: _mentions,
    fileMentions: _removed,
    agents: _dropped,
    ...rest
  } = extras;
  return {
    ...rest,
    ...(recipients.length ? { recipients } : {}),
    ...(mentions.length ? { mentions } : {}),
    ...(fileMentions.length ? { fileMentions } : {}),
    ...(agents.size ? { agents: [...agents] } : {}),
  };
}

/** Release consumed agent and file picks. Keep the identity of an address in edited words. */
export function unsentMentions(
  text: string,
  extras: SessionDraftExtras,
  sent: readonly SessionDraftExtras[],
  remaining?: readonly SessionDraftExtras[],
): SessionDraftExtras {
  if (!sent.some((each) => each.agents?.length || (remaining && each.fileMentions?.length)))
    return withPickedMentions({}, text, extras);
  const taken = new Set(sent.flatMap((each) => each.agents ?? []).map(agentPickKey));
  const retained = new Map<string, QueuedAgentPick>();
  const removedPaths = new Set(remaining ? sent.flatMap((each) => each.fileMentions ?? []) : []);
  for (const source of remaining ?? []) {
    for (const path of source.fileMentions ?? []) removedPaths.delete(path);
    for (const pick of source.agents ?? []) {
      if (!retained.has(pick.form.text)) retained.set(pick.form.text, pick);
    }
  }
  // Only an existing selection can transfer to another return. Retyping a name is not a pick.
  const agents = (extras.agents ?? []).flatMap((pick) =>
    taken.has(agentPickKey(pick)) ? (retained.get(pick.form.text) ?? []) : pick,
  );
  const fileMentions = (extras.fileMentions ?? []).filter((path) => !removedPaths.has(path));
  return withPickedMentions({}, text, {
    agents,
    fileMentions,
    mentions: extras.mentions ?? [],
    recipients: extras.recipients ?? [],
  });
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
    sameList(
      (leftExtras.recipients ?? []).map(mentionKey),
      (rightExtras.recipients ?? []).map(mentionKey),
    ) &&
    sameList(
      (leftExtras.mentions ?? []).map(mentionKey),
      (rightExtras.mentions ?? []).map(mentionKey),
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

/** Keep concurrent picks without resurrecting a removed file or a submitted choice. */
export function mergeExtras(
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
  const recipients = retainedPicks(held.recipients, own.recipients, undefined, mentionKey);
  const mentions = retainedPicks(held.mentions, own.mentions, undefined, mentionKey);
  const agents = retainedPicks(held.agents, own.agents, previous?.agents, agentPickKey);
  const fileMentions = [...new Set([...(held.fileMentions ?? []), ...(own.fileMentions ?? [])])];
  const skills = retainedPicks(held.skills, own.skills, previous?.skills, skillPickKey);
  const outputSpeedForTurn =
    held.outputSpeedForTurn === previous?.outputSpeedForTurn
      ? own.outputSpeedForTurn
      : (held.outputSpeedForTurn ?? own.outputSpeedForTurn);
  const workspaceId =
    held.workspaceId === previous?.workspaceId
      ? own.workspaceId
      : (held.workspaceId ?? own.workspaceId);
  return {
    ...(attachments.length === 0 ? {} : { attachments }),
    ...(recipients.length === 0 ? {} : { recipients }),
    ...(mentions.length === 0 ? {} : { mentions }),
    ...(agents.length === 0 ? {} : { agents }),
    ...(fileMentions.length === 0 ? {} : { fileMentions }),
    ...(skills.length === 0 ? {} : { skills }),
    ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
    ...(workspaceId === undefined ? {} : { workspaceId }),
  };
}

function mentionKey(pick: SessionMention): string {
  return JSON.stringify([pick.sessionId, pick.text]);
}

// Keep conflicting choices from separate returns. Only the person can resolve them.
function sessionPicks(
  text: string,
  sources: readonly (SessionDraftExtras | undefined)[],
  field: "recipients" | "mentions",
): SessionMention[] {
  const entries = sources.flatMap((source) => source?.[field] ?? []);
  if (!entries.length) return [];
  // Keep the original ID for refusal while the name and separator remain. A complete
  // new choice outranks the shorter marker, just as it does in the picker.
  const forms = entries.map(({ text }) => ({ text, token: text }));
  if (field === "recipients") {
    for (const pick of entries) {
      const suffix = " " + pick.sessionId;
      if (pick.text.endsWith(" ·" + suffix)) {
        forms.push({ text: pick.text.slice(0, -suffix.length), token: pick.text });
      }
    }
  }
  const tokens = new Set<string>();
  for (const { entry } of matchedMentions(text, forms)) tokens.add(entry.token);
  return [
    ...new Map(
      entries.filter((pick) => tokens.has(pick.text)).map((pick) => [mentionKey(pick), pick]),
    ).values(),
  ];
}

/** Only the service's return revision establishes that a prefix was added to the shared line.
 * An edited, sent or cleared suffix stays exactly as the person left it. */
function mergeTexts(held: string, own: string, previous: string, prepended: boolean): string {
  if (prepended) {
    if (!previous) return wordsAheadOf(held, own);
    if (held === previous) return own;
    if (held.endsWith(`\n${previous}`)) {
      return wordsAheadOf(held.slice(0, -previous.length - 1), own);
    }
  }
  if (!held || held === previous || own === held) return own;
  if (!own || own === previous) return held;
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
