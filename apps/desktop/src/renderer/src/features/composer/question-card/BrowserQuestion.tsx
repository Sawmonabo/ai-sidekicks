import { useEffect, useRef, useState } from "react";

import type { QuestionClose, QuestionPrompt } from "@ai-sidekicks/contracts/question";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { AnswerDelivery } from "#renderer/store/session/events/question-reading.js";
import { QuestionHeader } from "./QuestionHeader.js";

/** Opening the browser leaves the question pending until the person confirms completion. */
export function BrowserQuestion(props: {
  readonly unavailable: string | undefined;
  readonly prompt: QuestionPrompt;
  readonly delivery: AnswerDelivery;
  readonly waiting: boolean;
  readonly onDone: () => void;
  readonly onClose: (choice: QuestionClose) => void;
}): React.JSX.Element | null {
  const { prompt, delivery, waiting, onClose } = props;
  const bridge = usePlatformBridge();
  const primary = useRef<HTMLButtonElement>(null);
  const [status, setStatus] = useState<"ready" | "opening" | "opened" | "failed">("ready");
  useEffect(() => {
    const button = primary.current;
    if (button && button.ownerDocument.activeElement === button.ownerDocument.body) {
      button.focus({ preventScroll: true });
    }
  }, [waiting, delivery.status, status]);
  if (delivery.status === "accepted" || (!props.unavailable && delivery.status === "delivering"))
    return null;
  // Use the same serialized address for the display and the browser, including the ASCII host.
  const address = new URL(prompt.description!);
  const opened = status === "opened";
  const open = (): void => {
    if (status === "opening") return;
    setStatus("opening");
    void bridge.native.openExternal(address.href).then(
      () => setStatus("opened"),
      () => setStatus("failed"),
    );
  };
  return (
    <section
      className="meridian-composer-prompt meridian-input-ask"
      onKeyDown={(event) => {
        if (
          event.key === "Escape" &&
          !props.unavailable &&
          !waiting &&
          !event.nativeEvent.isComposing
        ) {
          event.preventDefault();
          event.stopPropagation();
          onClose("canceled");
        }
      }}
    >
      <QuestionHeader header={prompt.header} title={prompt.text} />
      <p dir="ltr" className="meridian-input-ask__heading meridian-input-ask__address">
        {address.protocol + "//"}
        <strong>{address.host}</strong>
        {address.href.slice(address.origin.length)}
      </p>
      {waiting && <p className="meridian-input-ask__heading">Waiting for the run</p>}
      {status === "failed" && (
        <AnnouncedLine
          element="p"
          className="meridian-input-ask__issue"
          politeness="assertive"
          words="Couldn't open the link"
        />
      )}
      {props.unavailable ? (
        <p role="status">{props.unavailable}</p>
      ) : (
        <div className="meridian-input-ask__actions">
          <button
            ref={primary}
            type="button"
            className="meridian-action-button meridian-action-button--compact meridian-accent-fill"
            disabled={waiting}
            aria-disabled={status === "opening"}
            onClick={opened ? props.onDone : open}
          >
            {opened ? "Done" : "Open link"}
          </button>
          {!opened && (
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={waiting}
              onClick={() => onClose("declined")}
            >
              Decline
            </button>
          )}
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={waiting}
            onClick={() => onClose("canceled")}
          >
            Cancel
          </button>
        </div>
      )}
      {!props.unavailable && delivery.status === "refused" ? (
        <InlineRefusal {...delivery.refusal} />
      ) : null}
    </section>
  );
}
