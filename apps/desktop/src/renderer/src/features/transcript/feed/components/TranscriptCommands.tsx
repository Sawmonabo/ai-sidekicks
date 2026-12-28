import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { COPY_OUTCOME_WORDS } from "#renderer/components/CopyButton/CopyButton.js";
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type { SessionStore } from "#renderer/store/session/store.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { TRANSCRIPT_COMMAND_GROUP } from "../../contributions/commands.js";
import { ForkPrompt } from "../../rows/ForkPrompt.js";
import { classifyTranscriptRow } from "../../rows/kind.js";
import { joinReplyText, drawnFlavorOf } from "../../copy/hooks/useReplyText.js";
import { replyCopyFlavorOf, type DrawnRowText } from "../../copy/drawn-reply-text.js";
import { replyClipboardContent } from "../../copy/clipboard-flavors.js";
import { replyRowTextOf } from "../../copy/row-text.js";
import type { RowRevealContextValue } from "../../reveal/components/RowRevealProvider.js";
import type { TranscriptWindowModel } from "../../window/transcript-window.js";

/** A command addresses the same visible replies and latest forkable message as the transcript. */
export function TranscriptCommands({
  session,
  copyConversation,
  transcript,
  reveal,
}: {
  readonly session: SessionStore;
  readonly copyConversation: (() => Promise<void>) | undefined;
  readonly transcript: TranscriptWindowModel;
  readonly reveal: RowRevealContextValue;
}): React.JSX.Element | null {
  const palette = useMemo<readonly CommandDefinition[]>(
    () =>
      copyConversation === undefined
        ? []
        : [
            {
              id: "transcript.copyConversation",
              title: "Copy conversation",
              group: TRANSCRIPT_COMMAND_GROUP,
              when: WHEN_SESSION_ACTIVE,
              takesChord: false,
              run: copyConversation,
            },
          ],
    [copyConversation],
  );
  useRegisterCommands("transcript-copy", palette);
  const locked = useConversationLock() !== undefined;
  const [fork, setFork] = useState<{ cursor: EventCursor; name: string }>();
  const sessionId = readSessionId(session.sessionId);
  const parts = useRef<readonly DrawnRowText[]>([]);
  const clipboard = useClipboardCopy(() => {
    const held = parts.current;
    parts.current = [];
    const text = joinReplyText(held);
    return drawnFlavorOf(held) === "markdown" ? replyClipboardContent(text) : { text };
  });
  useLayoutEffect(() => {
    const commands = {
      fork: (name: string) => {
        if (locked) return false;
        const row = transcript.rows.findLast((item) => {
          if (transcript.supersededRowIds.has(item.id)) return false;
          const kind = classifyTranscriptRow(item)?.kind;
          return kind === "user-message" || kind === "agent-message";
        });
        if (row === undefined || sessionId === undefined) return false;
        setFork({ cursor: row.cursor, name });
        return true;
      },
      copy: (ordinal: number) => {
        let remaining = ordinal;
        const row = transcript.rows.findLast((item) => {
          if (
            transcript.supersededRowIds.has(item.id) ||
            !transcript.replyRowIdsByFootRowId.has(item.id)
          )
            return false;
          remaining -= 1;
          return remaining === 0;
        });
        if (row === undefined) return false;
        const ids = transcript.replyRowIdsByFootRowId.get(row.id) ?? [];
        const selected = ids.flatMap((key): DrawnRowText[] => {
          const drawn = replyRowTextOf(key, reveal);
          if (drawn !== undefined) return [drawn];
          const item = transcript.rowsByKey.get(key);
          if (item?.content?.status !== "available") return [];
          const text = item.content.body;
          return [
            {
              text,
              flavor: replyCopyFlavorOf(
                text,
                readWireString(projectedPayload(item)["contentType"]),
              ),
            },
          ];
        });
        if (selected.length !== ids.length || selected.length === 0) return false;
        parts.current = selected;
        clipboard.copy();
        return true;
      },
    };
    const requests = session.composerRequests;
    requests.transcript = commands;
    return () => {
      if (requests.transcript === commands) requests.transcript = undefined;
    };
  }, [session, sessionId, clipboard, transcript, reveal, locked]);
  if (fork !== undefined && sessionId !== undefined)
    return (
      <ForkPrompt
        key={fork.cursor}
        sessionId={sessionId}
        anchorCursor={fork.cursor}
        name={fork.name}
        onCancel={() => setFork(undefined)}
      />
    );
  return clipboard.status === "rest" ? null : (
    <AnnouncedLine
      element="div"
      politeness={clipboard.status === "copied" ? "polite" : "assertive"}
      words={COPY_OUTCOME_WORDS[clipboard.status]}
    />
  );
}
