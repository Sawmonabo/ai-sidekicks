import type { ProjectId } from "@ai-sidekicks/contracts/project";
import { useMemo } from "react";
import { mentionActivityWords } from "#renderer/lib/conversation-status.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { ProjectListState } from "#renderer/store/projects/list.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { heldIdAsWireId, readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useSearchResults } from "#renderer/services/daemon/session/hooks/useSearchResults.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import {
  FILE_PREFIX,
  fileLabels,
  fileMention,
  sessionMentions,
} from "#renderer/store/session/mentions.js";
import type { CommandListEntry } from "../entries.js";

/** Read the folder at the current prefix only. Sessions stay available during a slow file read. */
export function useMentionEntries(
  bridge: PlatformBridge,
  directory: SessionDirectoryState,
  store: SessionStore | undefined,
  query: string | undefined,
  projectId: string | undefined,
  drafts: ProjectListState,
): MentionEntries | undefined {
  const sender = store?.sessionId;
  const session = sender === undefined ? undefined : readSessionId(sender);
  const filesOnly = query?.startsWith(FILE_PREFIX);
  const draft = sender === undefined && query !== undefined ? projectId : undefined;
  const request = useMemo(() => {
    if (query === undefined) return undefined;
    const text = filesOnly ? query.slice(FILE_PREFIX.length) : query;
    if (session !== undefined) return { sessionId: session, query: text };
    if (draft !== undefined) return { projectId: heldIdAsWireId<ProjectId>(draft), query: text };
    return undefined;
  }, [session, draft, query, filesOnly]);
  const search = useSearchResults(
    bridge,
    "session.file.search",
    request,
    store,
    draft === undefined ? undefined : draftFolderKey(draft, drafts),
  );
  if (query === undefined) return undefined;
  const feed = sessionDirectoryFeedFor(bridge);
  const sessionsAreCurrent = () => sessionDirectoryFeeds.isCurrent(feed, directory);
  const sessions = filesOnly || !sessionsAreCurrent() ? [] : sessionMentions(directory, sender);
  const entries: CommandListEntry[] = sessions
    .filter(({ name }) => query !== "" && name.toLowerCase().includes(query.toLowerCase()))
    .map(({ id, text, activity }) => ({
      source: "argument",
      group: "Sessions",
      key: "session:" + id,
      sessionId: id,
      text,
      name: text,
      description: mentionActivityWords(activity),
    }));
  const files: CommandListEntry[] = [];
  if (search.results) {
    const labels = fileLabels(search.results.entries.map(({ path }) => path));
    for (const entry of search.results.entries) {
      files.push({
        source: "argument",
        group: "Files",
        key: "file:" + entry.path,
        text: fileMention(entry.path),
        path: entry.path,
        name: labels.get(entry.path) ?? entry.path,
        description: entry.kind,
      });
    }
  }
  if (!search.searching) entries.push(...files);
  return {
    entries,
    sessionsAreCurrent,
    pendingEntries: search.searching ? files : undefined,
    refusal: search.refusal,
    retry: search.retry,
    status: search.searching
      ? "Searching…"
      : search.results && files.length === 0
        ? search.results.searchedFileCount === 0
          ? "No files available"
          : "No matching files"
        : undefined,
  };
}

// A clone can attach or a folder move without changing the project ID. These fields only
// invalidate the previous rows. The daemon alone resolves the folder for a search.
function draftFolderKey(projectId: string, drafts: ProjectListState): string {
  const project =
    drafts.status === "served"
      ? drafts.projects.find((entry) => entry.projectId === projectId)
      : undefined;
  return structuralKey([
    projectId,
    drafts.status,
    project?.repoMountId ?? "",
    project?.folderPath ?? "",
    project?.state ?? "",
    project?.isFolderGone ? "gone" : "",
    project?.isDistributionRemoved ? "removed" : "",
  ]);
}

interface MentionEntries {
  readonly entries: readonly CommandListEntry[];
  readonly sessionsAreCurrent: () => boolean;
  readonly pendingEntries: readonly CommandListEntry[] | undefined;
  readonly status: string | undefined;
  readonly refusal: ExtendedRefusal | undefined;
  readonly retry: () => void;
}
