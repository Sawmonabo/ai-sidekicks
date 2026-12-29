import { useCallback, useLayoutEffect, useRef } from "react";
import type { DraftEntry, DraftStore } from "#renderer/store/drafts.js";
import { useComposerDraft } from "../../hooks/useComposerDraft.js";
import { lineSelection, restoreSelection } from "../caret.js";

/** Capture the actual selection before paste, typing or deletion, including identical lines.
 * A collapsed selection can delete on either side, so also read the caret after the edit. */
export function useDraftInput(
  store: DraftStore,
  draftKey: string,
): {
  fieldRef: React.RefObject<HTMLTextAreaElement | null>;
  value: string;
  onChange: React.ChangeEventHandler<HTMLTextAreaElement>;
} {
  const fieldRef = useRef<HTMLTextAreaElement | null>(null);
  // Equal text can belong to separate edits with different selections.
  const rendered = useComposerDraft(store, draftKey, (entry) => entry);
  useLayoutEffect(() => {
    const field = fieldRef.current;
    if (field && rendered && field.value === rendered.text)
      restoreSelection(store.selectionFor(rendered), field);
  }, [store, rendered]);
  const remember = useCallback(() => {
    const field = fieldRef.current;
    const entry = store.read(draftKey);
    if (field && entry && field.value === entry.text)
      store.rememberSelection(entry, lineSelection(field));
  }, [store, draftKey]);
  const selection = useRef<{ entry: DraftEntry; start: number; end: number } | undefined>(
    undefined,
  );
  useLayoutEffect(() => {
    const field = fieldRef.current;
    if (!field) return;
    const capture = (): void => {
      const entry = store.read(draftKey);
      selection.current =
        entry && field.value === entry.text
          ? { entry, start: field.selectionStart, end: field.selectionEnd }
          : undefined;
    };
    field.addEventListener("beforeinput", capture);
    field.addEventListener("selectionchange", remember);
    return () => {
      field.removeEventListener("beforeinput", capture);
      field.removeEventListener("selectionchange", remember);
      selection.current = undefined;
    };
  }, [store, draftKey, remember]);
  const onChange = useCallback(
    (event: React.ChangeEvent<HTMLTextAreaElement>) => {
      const { value, selectionStart: caret } = event.currentTarget;
      const entry = store.read(draftKey);
      const selected = selection.current;
      selection.current = undefined;
      let replaced: DraftEntry["replaced"];
      if (selected && entry === selected.entry) {
        const start = Math.min(selected.start, caret);
        const end = entry.text.length - (value.length - caret);
        if (end >= selected.end) replaced = { start, end };
      }
      store.write(draftKey, value, replaced);
      remember();
    },
    [store, draftKey, remember],
  );
  return { fieldRef, onChange, value: rendered?.text ?? "" };
}
