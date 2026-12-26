import { useMemo } from "react";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { useSearchResults } from "#renderer/services/daemon/session/hooks/useSearchResults.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { FILE_PREFIX, fileMention, sessionMentions } from "#renderer/store/session/mentions.js";
import type { CommandListEntry } from "../entries.js";

/** Read the folder at the current prefix only. Sessions stay available during a slow file read. */
export function useMentionEntries(
  bridge: PlatformBridge,
  directory: SessionDirectoryState,
  store: SessionStore | undefined,
  query: string | undefined,
): MentionEntries | undefined {
  const sender = store?.sessionId;
  const session = sender === undefined ? undefined : readSessionId(sender);
  const filesOnly = query?.startsWith(FILE_PREFIX);
  const request = useMemo(
    () =>
      session === undefined || query === undefined
        ? undefined
        : { sessionId: session, query: filesOnly ? query.slice(FILE_PREFIX.length) : query },
    [session, query, filesOnly],
  );
  const search = useSearchResults(bridge, "session.file.search", request, store);
  if (query === undefined) return undefined;
  const sessions = filesOnly ? [] : sessionMentions(directory, sender);
  const entries: CommandListEntry[] = sessions
    .filter(({ name }) => query !== "" && name.toLowerCase().includes(query.toLowerCase()))
    .map(({ id, text, activity }) => ({
      source: "argument",
      group: "Sessions",
      key: "session:" + id,
      text,
      name: text,
      description: activity === "waiting" ? "waiting on you" : activity,
    }));
  const files: CommandListEntry[] = [];
  if (search.results) {
    for (const entry of search.results.entries) {
      files.push({
        source: "argument",
        group: "Files",
        key: "file:" + entry.path,
        text: fileMention(entry.path),
        name: entry.path,
        description: entry.kind,
      });
    }
  }
  if (!search.searching) entries.push(...files);
  return {
    entries,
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

interface MentionEntries {
  readonly entries: readonly CommandListEntry[];
  readonly pendingEntries: readonly CommandListEntry[] | undefined;
  readonly status: string | undefined;
  readonly refusal: ExtendedRefusal | undefined;
  readonly retry: () => void;
}
