import { useEffect, useState } from "react";
import type { SessionFileSearchResponse } from "@ai-sidekicks/contracts/session/methods";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { sessionMentions } from "#renderer/store/session/mentions.js";
import type { CommandListEntry } from "../entries.js";

/** Read the folder at the current prefix only. Sessions stay available during a slow file read. */
export function useMentionEntries(
  bridge: PlatformBridge,
  directory: SessionDirectoryState,
  sender: string | undefined,
  query: string | undefined,
): MentionEntries | undefined {
  const [files, setFiles] = useState<{
    readonly session: string;
    readonly prefix: string;
    readonly reply: DaemonReply<SessionFileSearchResponse>;
  }>();
  const session = sender === undefined ? undefined : readSessionId(sender);
  useEffect(() => {
    if (session === undefined || query === undefined) return;
    const controller = new AbortController();
    const { signal } = controller;
    void callDaemon(bridge, "session.file.search", { sessionId: session, query }, { signal }).then(
      (reply) => {
        if (!signal.aborted) setFiles({ session, prefix: query, reply });
      },
    );
    return () => controller.abort();
  }, [bridge, session, query]);
  if (query === undefined) return undefined;
  const sessions = sessionMentions(directory, sender);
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
  const reply =
    files !== undefined && files.session === session && files.prefix === query
      ? files.reply
      : undefined;
  if (reply?.status === "served") {
    const names = new Set(sessions.map(({ name }) => name));
    for (const entry of reply.value.entries) {
      entries.push({
        source: "argument",
        group: "Files",
        key: "file:" + entry.path,
        text: (names.has(entry.path) ? "@./" : "@") + entry.path,
        name: entry.path,
        description: entry.kind,
      });
    }
  }
  return { entries, refusal: reply?.status === "refused" ? reply.refusal : undefined };
}

interface MentionEntries {
  readonly entries: readonly CommandListEntry[];
  readonly refusal: ExtendedRefusal | undefined;
}
