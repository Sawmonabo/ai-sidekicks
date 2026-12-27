import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { useEffect, useRef, useState } from "react";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type { SessionRestoreScope } from "@ai-sidekicks/contracts/session/restore";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { RestorePrompt } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import { WindowedListRow } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { useWindowedRovingIndex } from "#renderer/hooks/useWindowedRovingIndex.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useViewDismissal } from "#renderer/hooks/useViewDismissal.js";
import { useCanInterrupt } from "#renderer/registries/keybindings/hooks/useSessionDismissals.js";
import { isPlainEscape, isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { useRestorePrompt } from "#renderer/services/daemon/session/hooks/useRestorePrompt.js";
import { sessionRestore } from "#renderer/services/daemon/session/restore.js";
import { draftLineIn } from "../draft-line/caret.js";
import { composerDraftKey } from "../draft-line/draft-key.js";
import { readComposerTarget } from "../target.js";
import {
  readSentMessages,
  type SentMessage,
} from "#renderer/services/daemon/session/sent-messages.js";
import "./RewindMenu.css";

const SECOND_ESCAPE_MS = 500;
const REWIND = "rewind";
const SCOPES: Readonly<Record<SessionRestoreScope, string>> = {
  conversationAndFiles: "Restore conversation and files",
  conversation: "Restore conversation",
  files: "Restore files",
};

/** Only two unclaimed Escapes in the idle line reach rewind. Text gets the gesture first. */
export function RewindMenu({
  sessionStore,
  draftStore,
  bridge,
  region,
}: RewindProps): React.JSX.Element | null {
  const [open, setOpen] = useState(false);
  const canInterrupt = useCanInterrupt();
  useBindComposerControls({
    rewind: {
      press: (argument) => {
        if (argument !== "" || sessionStore.composerRequests.editSnapshot() !== undefined)
          return false;
        setOpen(true);
        return true;
      },
    },
  });
  useEffect(() => {
    const element = region.current;
    if (open || element === null) {
      return;
    }
    let first: number | undefined;
    function keyDown(event: KeyboardEvent): void {
      if (
        element === null ||
        !isPlainEscape(event) ||
        event.repeat ||
        event.target !== draftLineIn(element) ||
        !canInterrupt(event, element.ownerDocument) ||
        sessionStore.composerRequests.editSnapshot() !== undefined ||
        readComposerTarget(sessionStore).kind === "run"
      ) {
        first = undefined;
        return;
      }
      if (first === undefined || event.timeStamp - first > SECOND_ESCAPE_MS) {
        first = event.timeStamp;
        return;
      }
      first = undefined;
      event.preventDefault();
      event.stopPropagation();
      const key = composerDraftKey(sessionStore.sessionId);
      if (draftStore.read(key)?.text) {
        draftStore.write(key, "");
      } else if (!sessionStore.composerRequests.hasDraft()) {
        setOpen(true);
      }
    }
    element.addEventListener("keydown", keyDown);
    return () => element.removeEventListener("keydown", keyDown);
  }, [sessionStore, draftStore, region, open, canInterrupt]);

  function close(): void {
    setOpen(false);
    if (region.current !== null) {
      draftLineIn(region.current)?.focus();
    }
  }
  return open ? <RewindChoices sessionStore={sessionStore} bridge={bridge} close={close} /> : null;
}

type RewindProps = Pick<ComposerProps, "sessionStore" | "draftStore" | "bridge"> & {
  readonly region: React.RefObject<HTMLElement | null>;
};

interface Choice {
  readonly key: string;
  readonly label: string;
  readonly press: () => void;
}

function RewindChoices({
  sessionStore,
  bridge,
  close,
}: Pick<RewindProps, "sessionStore" | "bridge"> & {
  readonly close: () => void;
}): React.JSX.Element {
  const [messages, setMessages] = useState<readonly SentMessage[]>([]);
  const [page, setPage] = useState<{ before?: EventCursor }>({});
  const [earlier, setEarlier] = useState<EventCursor>();
  const [reading, setReading] = useState(true);
  const [failure, setFailure] = useState<string>();
  const [selected, setSelected] = useState<SentMessage>();
  const [requested, setRequested] = useState(false);
  const prompt = useRestorePrompt(sessionStore, REWIND);
  const restore = sessionRestore(sessionStore, bridge);
  useEffect(() => {
    const controller = new AbortController();
    void readSentMessages(
      bridge,
      sessionStore,
      page.before === undefined ? undefined : { next: page.before },
      controller.signal,
      {
        direction: "older",
        field: "firstWords",
      },
    ).then((reply) => {
      if (controller.signal.aborted) {
        return;
      }
      setReading(false);
      if (reply.status === "refused") {
        const { code, reason, detail } = reply.refusal;
        setFailure(refusalCause(code, reason, detail));
        return;
      }
      setMessages((prior) => [...prior, ...reply.value.messages]);
      setEarlier(reply.value.next);
    });
    return () => controller.abort();
  }, [sessionStore, bridge, page]);

  useEffect(() => {
    if (requested && prompt === undefined) {
      close();
    }
  }, [requested, prompt, close]);

  function dismiss(): void {
    if (prompt?.reading.phase === "restoring") {
      return;
    }
    prompt?.onCancel();
    if (!prompt?.reading.question?.interrupted || prompt.reading.phase === "failed") {
      close();
    }
  }

  const choices: Choice[] = [];
  if (selected === undefined) {
    for (const message of messages) {
      choices.push({
        key: message.cursor,
        label: message.text,
        press: () => setSelected(message),
      });
    }
    if (!reading && (earlier !== undefined || failure !== undefined)) {
      choices.push({
        key: "earlier",
        label: failure === undefined ? "Earlier messages" : "Try again",
        press: () => {
          setFailure(undefined);
          setReading(true);
          setPage(earlier === undefined ? {} : { before: earlier });
        },
      });
    }
  } else if (prompt === undefined) {
    function offer(scope: SessionRestoreScope): void {
      choices.push({
        key: scope,
        label: SCOPES[scope],
        press: () => {
          if (selected !== undefined) {
            setRequested(true);
            void restore.begin({
              location: REWIND,
              target: { kind: "message", anchorCursor: selected.cursor },
              scope,
            });
          }
        },
      });
    }
    offer("conversationAndFiles");
    offer("conversation");
    offer("files");
  }
  if (prompt === undefined || prompt.reading.phase === "failed") {
    choices.push({ key: "cancel", label: "Never mind", press: dismiss });
  }
  const containerRef = useRef<HTMLDivElement>(null);
  const dismissRewind = useViewDismissal("rewind", () =>
    isVisibleKeyTarget(containerRef.current) ? dismiss : undefined,
  );
  const cursor = useWindowedRovingIndex({
    containerRef,
    rowCount: choices.length,
    anchorIndex: 0,
    windowRevision: choices.length,
    rowSetIdentity: selected,
  });
  useEffect(() => {
    const element = containerRef.current;
    if (element === null) {
      return;
    }
    const first = element.querySelector<HTMLElement>("button:not(:disabled)");
    (first ?? element).focus();
  }, [selected, prompt?.reading.phase, page, reading]);
  return (
    <div
      className="meridian-rewind"
      aria-label="Rewind"
      role="group"
      ref={containerRef}
      tabIndex={-1}
      aria-busy={reading}
      onKeyDown={(event) => {
        dismissRewind?.(event);
        if (!event.defaultPrevented && choices.length > 0) {
          cursor.onKeyDown(event);
        }
      }}
    >
      {selected === undefined ? null : <div>{selected.text}</div>}
      {failure === undefined ? null : (
        <AnnouncedLine element="div" words={failure} politeness="assertive" />
      )}
      {prompt === undefined ? null : <RestorePrompt {...prompt} onCancel={dismiss} />}
      <ul className="meridian-rewind__choices">
        {choices.map((choice, index) => (
          <WindowedListRow
            key={choice.key}
            as="li"
            rowIndex={index}
            totalRowCount={choices.length}
            isTabbable={cursor.activeIndex === index}
          >
            {(target) => (
              <button
                type="button"
                className="meridian-disclosure-trigger"
                {...target}
                onClick={choice.press}
              >
                {choice.label}
              </button>
            )}
          </WindowedListRow>
        ))}
      </ul>
    </div>
  );
}
