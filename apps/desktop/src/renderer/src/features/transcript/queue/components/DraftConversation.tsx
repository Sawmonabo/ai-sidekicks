import { useSyncExternalStore } from "react";

import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import {
  TranscriptRowLayout,
  hueStepOf,
} from "../../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { SystemMessage } from "../../system-messages/components/SystemMessage.js";
import { EmptyTranscript } from "../../viewport/components/EmptyTranscript.js";
import { MessageFiles } from "./MessageFiles.js";
import "./DraftConversation.css";

/** The new session's conversation, from the pick until its store opens. */
export function DraftConversation({
  messages,
}: {
  readonly messages: SentMessages;
}): React.JSX.Element {
  const entries = useSyncExternalStore(messages.subscribe, messages.snapshot);
  const last = entries.at(-1);
  useAnnounceWhenChanged(last?.kind === "failed" ? last.label : undefined, "assertive", {
    attempt: last,
  });
  return entries.length === 0 ? (
    <EmptyTranscript isDraft />
  ) : (
    <div className="meridian-transcript-draft">
      {entries.map((entry) =>
        entry.kind === "failed" ? (
          <SystemMessage
            key={entry.key}
            systemMessage={{
              kind: "send-failed",
              label: entry.label,
              rowId: entry.key,
              timestamp: entry.failedAt,
            }}
            failures={messages}
            isSummaryOpen={false}
            onToggleSummary={() => undefined}
          />
        ) : (
          <TranscriptRowLayout
            key={entry.key}
            agentHueStep={hueStepOf(undefined)}
            occurredAtIso={entry.sentAt}
            authorLabel="You"
          >
            <div className="meridian-transcript-draft__message">
              {entry.content}
              <MessageFiles files={entry.files} />
            </div>
          </TranscriptRowLayout>
        ),
      )}
    </div>
  );
}
