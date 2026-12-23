import { useEffect, useRef, useState } from "react";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import {
  readSentMessages,
  type SentMessage,
} from "#renderer/services/daemon/session/sent-messages.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useQuestionForMessage } from "../../question-card/QueuedQuestions.js";
import { useHasWaitingQuestion } from "../../question-card/SessionQuestions.js";
import { caretAtEnd, caretAtStart } from "../caret.js";

/** Walk one session without caching its transcript. Search leaves the draft untouched until accepted. */
export function useSentMessageRecall(
  props: Pick<ComposerProps, "draftStore"> & {
    readonly sessionStore?: ComposerProps["sessionStore"];
    readonly bridge?: ComposerProps["bridge"];
    readonly draftKey: string;
  },
  line: React.RefObject<HTMLTextAreaElement | null>,
): {
  readonly search: Search | undefined;
  readonly searchInput: React.RefObject<HTMLInputElement | null>;
  readonly failure: string | undefined;
  readonly onDraftKey: React.KeyboardEventHandler<HTMLTextAreaElement>;
  readonly onSearchKey: React.KeyboardEventHandler<HTMLInputElement>;
  readonly find: (query: string) => void;
  readonly cancel: () => void;
} {
  const { draftStore, draftKey, sessionStore, bridge } = props;
  const matchesSearch = useLocalKeybinding("composer.searchSent");
  const [search, setSearch] = useState<Search>();
  const [failure, setFailure] = useState<string>();
  const walk = useRef<Walk | undefined>(undefined);
  const pending = useRef<AbortController | undefined>(undefined);
  const waiting = useHasWaitingQuestion();
  const queued = useQuestionForMessage();
  const searchInput = useRef<HTMLInputElement>(null);
  const searching = search !== undefined;
  useEffect(() => {
    if (searching) searchInput.current?.focus();
  }, [searching]);
  useEffect(() => {
    return () => {
      pending.current?.abort();
      walk.current = undefined;
    };
  }, [draftKey, sessionStore]);

  function cancel(): void {
    pending.current?.abort();
    walk.current = undefined;
    setFailure(undefined);
    setSearch(undefined);
  }

  function load(
    from: EventCursor | undefined,
    direction: "older" | "newer",
    query: string,
    receive: (message: SentMessage | undefined) => void,
  ): void {
    if (!bridge || !sessionStore) return;
    pending.current?.abort();
    const controller = new AbortController();
    pending.current = controller;
    setFailure(undefined);
    void readSentMessages(bridge, sessionStore.sessionId, from, controller.signal, {
      direction,
      field: "message",
      query,
    }).then((reply) => {
      if (controller.signal.aborted) return;
      if (reply.status === "refused") {
        setFailure(reply.refusal.detail);
        return;
      }
      receive(reply.value.messages[0]);
    });
  }

  function find(query: string, before?: SentMessage): void {
    setSearch({ query });
    load(before?.cursor, "older", query, (match) => {
      if (match) setSearch({ query, match });
      else if (before) setSearch({ query, match: before, exhausted: true });
      else setSearch({ query, exhausted: true });
    });
  }

  function onDraftKey(event: React.KeyboardEvent<HTMLTextAreaElement>): void {
    const field = event.currentTarget;
    if (
      !bridge ||
      !sessionStore ||
      field.readOnly ||
      event.defaultPrevented ||
      event.nativeEvent.isComposing
    )
      return;
    if (matchesSearch(event.nativeEvent)) {
      event.preventDefault();
      event.stopPropagation();
      if (!event.repeat) find("");
      return;
    }
    if (
      waiting ||
      queued ||
      event.ctrlKey ||
      event.metaKey ||
      event.altKey ||
      event.shiftKey ||
      (event.key !== "ArrowUp" && event.key !== "ArrowDown")
    )
      return;
    const text = field.value;
    const current = walk.current?.message.text === text ? walk.current : undefined;
    const older = event.key === "ArrowUp";
    if (!current && (!older || text !== "")) return;
    const caret = {
      selectionStart: field.selectionStart,
      selectionEnd: field.selectionEnd,
      textLength: text.length,
    };
    if (!caretAtStart(caret) && !caretAtEnd(caret)) return;
    event.preventDefault();
    event.stopPropagation();
    const draft = current?.draft ?? text;
    load(current?.message.cursor, older ? "older" : "newer", "", (message) => {
      if (
        (draftStore.read(draftKey)?.text ?? "") !== text ||
        field !== field.ownerDocument.activeElement
      ) {
        return;
      }
      if (message) {
        walk.current = { draft, message };
        draftStore.write(draftKey, message.text);
      } else if (!older) {
        walk.current = undefined;
        draftStore.write(draftKey, draft);
      }
    });
  }

  function onSearchKey(event: React.KeyboardEvent<HTMLInputElement>): void {
    if (!search || event.nativeEvent.isComposing) return;
    const next = matchesSearch(event.nativeEvent);
    const accept = event.key === "Enter" || event.key === "ArrowRight";
    if (!next && !accept && event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    if (event.repeat) return;
    if (next) {
      if (search.match && !search.exhausted) find(search.query, search.match);
      return;
    }
    if (accept) {
      if (!search.match) return;
      draftStore.write(draftKey, search.match.text);
    }
    cancel();
    line.current?.focus();
  }

  return { search, searchInput, failure, onDraftKey, onSearchKey, find, cancel };
}

interface Search {
  readonly query: string;
  readonly match?: SentMessage;
  readonly exhausted?: boolean;
}

interface Walk {
  readonly draft: string;
  readonly message: SentMessage;
}
