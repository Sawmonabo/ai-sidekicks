import { useCallback, useContext, useEffect, useLayoutEffect, useMemo, useState } from "react";
import { useBrowserBack } from "#renderer/hooks/useBrowserBack.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { ComposerControlsContext } from "#renderer/hooks/useComposerControls.js";
import type { DraftStore } from "#renderer/store/drafts.js";
import { mentionAtCaret } from "#renderer/store/session/mentions.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { readCommandListPrefix } from "../../slash-command-syntax.js";

/** The popup can handle a draft keystroke without moving focus off the line. */
export type LineChoice = React.RefObject<((event: KeyboardEvent) => boolean) | undefined>;

/** A dismissal follows the complete word, even when the caret moves through its prefix. */
export function useCommandListTrigger(
  region: React.RefObject<HTMLElement | null>,
  draftStore: DraftStore,
  draftKey: string,
  text: string,
  lineChoice: LineChoice,
  dismissAnswer: (() => void) | undefined,
): {
  readonly prefix: string | undefined;
  readonly mention: ReturnType<typeof mentionAtCaret>;
  readonly dismiss: () => void;
} {
  const controls = useContext(ComposerControlsContext);
  const [dismissed, setDismissed] = useState<Dismissed>();
  const closed = useMemo(
    () => afterEdit(dismissed, draftStore, draftKey, text),
    [dismissed, draftStore, draftKey, text],
  );
  useLayoutEffect(() => {
    if (closed !== dismissed) setDismissed(closed);
  }, [closed, dismissed]);
  const [selection, setSelection] = useState<MentionSelection>();
  useEffect(() => {
    const line = region.current === null ? null : draftLineIn(region.current);
    if (line === null) return;
    // End of line is the default. An override either opens a midline mention
    // or suppresses the final word's picker while the caret is elsewhere.
    let previous: MentionSelection | undefined;
    const changed = () => {
      const value = line.value;
      const end = line.selectionStart;
      let next: MentionSelection | undefined;
      if (end !== value.length && value.includes("@")) {
        if (mentionAtCaret(value, end)) next = { text: value, end };
        else if (mentionAtCaret(value, value.length)) next = { text: value, end: 0 };
      }
      if (previous?.text === next?.text && previous?.end === next?.end) return;
      previous = next;
      setSelection(next);
    };
    changed();
    line.addEventListener("input", changed);
    line.addEventListener("selectionchange", changed);
    return () => {
      line.removeEventListener("input", changed);
      line.removeEventListener("selectionchange", changed);
    };
  }, [region]);
  const end = selection?.text === text ? selection.end : text.length;
  const candidate = text.includes("@") ? mentionAtCaret(text, end) : undefined;
  const start = candidate?.start;
  const mention = start !== undefined && closed?.starts.includes(start) ? undefined : candidate;
  const prefix = closed?.command || candidate ? undefined : readCommandListPrefix(text);
  const dismiss = useCallback(() => {
    const value = draftStore.read(draftKey)?.text ?? "";
    setDismissed((previous) => {
      const starts = [...(afterEdit(previous, draftStore, draftKey, value)?.starts ?? [])];
      const command = readCommandListPrefix(value) !== undefined;
      if (start !== undefined && value[start] === "@" && !starts.includes(start))
        starts.push(start);
      if (!command && !starts.length) return undefined;
      return { draftStore, draftKey, text: value, starts, command };
    });
    dismissAnswer?.();
  }, [draftStore, draftKey, start, dismissAnswer]);
  const isOpen = mention !== undefined || prefix !== undefined || dismissAnswer !== undefined;
  useBrowserBack(
    "list",
    isOpen ? () => (isVisibleKeyTarget(region.current) ? dismiss : undefined) : undefined,
  );
  useLayoutEffect(
    () => (isOpen ? controls?.onCardOpen(dismiss) : undefined),
    [controls, dismiss, isOpen],
  );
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
  return { prefix, dismiss, mention };
}

interface MentionSelection {
  readonly text: string;
  readonly end: number;
}

interface Dismissed {
  readonly draftStore: DraftStore;
  readonly draftKey: string;
  readonly text: string;
  readonly starts: readonly number[];
  readonly command: boolean;
}

/** Keep only words wholly outside the changed range, shifting those after the edit. */
function afterEdit(
  previous: Dismissed | undefined,
  draftStore: DraftStore,
  draftKey: string,
  text: string,
): Dismissed | undefined {
  if (!previous || previous.draftStore !== draftStore || previous.draftKey !== draftKey) return;
  const before = previous.text;
  if (before === text) return previous;
  // Slash and skill completions consume the line, including their arguments.
  if (!previous.starts.length) return;
  let left = 0;
  while (left < before.length && before[left] === text[left]) left++;
  const shift = text.length - before.length;
  let right = before.length;
  while (right > left && right + shift > left && before[right - 1] === text[right + shift - 1])
    right--;
  const starts: number[] = [];
  for (const start of previous.starts) {
    if (start >= right) {
      const next = start + shift;
      if (!next || /\s/u.test(text.charAt(next - 1))) starts.push(next);
    } else if (start < left) {
      let end = start + 1;
      while (end < before.length && !/\s/u.test(before.charAt(end))) end++;
      if (end <= left && (end === text.length || /\s/u.test(text.charAt(end)))) starts.push(start);
    }
  }
  if (starts.length > 0) return { draftStore, draftKey, text, starts, command: false };
}
