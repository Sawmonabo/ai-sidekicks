import { memo } from "react";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import type { SentMessage } from "#renderer/services/daemon/session/sent-messages.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useAskRail, useAskPositions } from "../hooks/useAskRail.js";
import type { TranscriptViewportBinding } from "../hooks/useTranscriptViewport.js";

/** A zero-height mount keeps the rail inside the transcript's own wheel and scroll surface. */
export function AskRail(props: {
  readonly session: SessionStore;
  readonly binding: TranscriptViewportBinding;
  readonly rows: readonly ProjectedTranscriptRow[];
  readonly onJump: (message: SentMessage) => void;
}): React.JSX.Element {
  const { host, state, shown } = useAskRail(props.session, props.binding.clock);
  return (
    <div ref={host} className="meridian-transcript-viewport__ask-edge" aria-hidden="true">
      {state.kind === "loaded" && state.value.length >= 2 ? (
        <Ticks {...props} messages={state.value} shown={shown} />
      ) : null}
    </div>
  );
}

function Ticks({
  messages,
  rows,
  binding,
  onJump,
  shown,
}: {
  readonly binding: TranscriptViewportBinding;
  readonly rows: readonly ProjectedTranscriptRow[];
  readonly messages: readonly SentMessage[];
  readonly onJump: (message: SentMessage) => void;
  readonly shown: boolean;
}): React.JSX.Element {
  const { positions, current } = useAskPositions(binding, rows, messages);
  return (
    <Marks
      messages={messages}
      positions={positions}
      current={current}
      shown={shown}
      onJump={onJump}
    />
  );
}

// A scroll sample that leaves the same ask highlighted changes no tick.
const Marks = memo(function Marks({
  messages,
  positions,
  current,
  shown,
  onJump,
}: {
  readonly messages: readonly SentMessage[];
  readonly positions: readonly number[];
  readonly current: number;
  readonly shown: boolean;
  readonly onJump: (message: SentMessage) => void;
}): React.JSX.Element {
  return (
    <div className="meridian-transcript-viewport__asks" data-shown={shown}>
      {messages.map((message, index) => (
        <HoverLabel
          key={message.cursor}
          text={message.text}
          singleLine
          side="left"
          textRole="spoken"
        >
          <span
            className="meridian-transcript-viewport__ask"
            data-current={index === current}
            style={{ insetBlockStart: String((positions[index] ?? 0) * 100) + "%" }}
            onPointerDown={(event) => {
              if (event.button !== 0 || !event.isPrimary) return;
              event.preventDefault();
              onJump(message);
            }}
          />
        </HoverLabel>
      ))}
    </div>
  );
});
