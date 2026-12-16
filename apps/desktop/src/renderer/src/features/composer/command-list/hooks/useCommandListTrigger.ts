import { useCallback, useEffect, useState } from "react";
import type { DraftStore } from "#renderer/store/drafts.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { readCommandListPrefix } from "../../slash-command-syntax.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";

/** The popup can handle a draft keystroke without moving focus off the line. */
export type LineChoice = React.RefObject<((event: KeyboardEvent) => boolean) | undefined>;

/** Follow this draft and dismiss only the current text. A later edit can offer new completions. */
export function useCommandListTrigger(
  region: React.RefObject<HTMLElement | null>,
  draftStore: DraftStore,
  draftKey: string,
  lineChoice: LineChoice,
  dismissAnswer: (() => void) | undefined,
): {
  readonly text: string;
  readonly prefix: string | undefined;
  readonly mention:
    | { readonly query: string; readonly start: number; readonly end: number }
    | undefined;
  readonly dismiss: () => void;
} {
  const { text, read } = useComposerDraftText(draftStore, draftKey);
  const [dismissed, setDismissed] = useState<string>();
  useEffect(() => {
    if (text !== dismissed) setDismissed(undefined);
  }, [text, dismissed]);
  const [selection, setSelection] = useState<{ text: string; end: number }>();
  useEffect(() => {
    const line = region.current === null ? null : draftLineIn(region.current);
    if (line === null) return;
    const changed = () => setSelection({ text: line.value, end: line.selectionStart });
    line.addEventListener("selectionchange", changed);
    return () => line.removeEventListener("selectionchange", changed);
  }, [region]);
  const end = selection?.text === text ? selection.end : text.length;
  const token = dismissed === text ? undefined : /(?<!\S)@([^\s@]*)$/u.exec(text.slice(0, end));
  const mention = token == null ? undefined : { query: token[1]!, start: token.index, end };
  const prefix = dismissed === text ? undefined : readCommandListPrefix(text);
  const dismiss = useCallback(() => {
    setDismissed(read());
    dismissAnswer?.();
  }, [read, dismissAnswer]);
  const isOpen = mention !== undefined || prefix !== undefined || dismissAnswer !== undefined;
  useEffect(() => {
    const host = region.current;
    if (!isOpen || host === null) return;
    const line = draftLineIn(host);
    if (line === null) return;
    const document = host.ownerDocument;
    function outside(target: EventTarget | null): boolean {
      return (
        target !== line &&
        !(
          target instanceof Element &&
          host?.querySelector(".meridian-command-discovery")?.contains(target)
        )
      );
    }
    function press(event: Event): void {
      if (outside(event.target)) dismiss();
    }
    function blur(event: FocusEvent): void {
      if (outside(event.relatedTarget)) dismiss();
    }
    function key(event: KeyboardEvent): void {
      if (
        event.target !== line ||
        event.isComposing ||
        event.shiftKey ||
        event.ctrlKey ||
        event.metaKey ||
        event.altKey
      )
        return;
      if (event.key === "Escape") dismiss();
      else if (!lineChoice.current?.(event)) return;
      event.preventDefault();
      event.stopPropagation();
    }
    host.addEventListener("keydown", key, { capture: true });
    document.addEventListener("pointerdown", press, true);
    document.addEventListener("focusin", press, true);
    line.addEventListener("blur", blur);
    return () => {
      host.removeEventListener("keydown", key, { capture: true });
      document.removeEventListener("pointerdown", press, true);
      document.removeEventListener("focusin", press, true);
      line.removeEventListener("blur", blur);
    };
  }, [isOpen, region, lineChoice, dismiss]);
  return { prefix, text, dismiss, mention };
}
