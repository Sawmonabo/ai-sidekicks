import { useEffect, useRef, useState, type RefObject } from "react";

/** Follow a selection wholly within the Markdown, keeping its offer beside the final line. */
export function usePlanSelection(onQuote: (text: string) => void): PlanQuote {
  const body = useRef<HTMLDivElement>(null);
  const [selection, setSelection] = useState<PlanSelection>();
  useEffect(() => {
    const content = body.current;
    if (content === null) return;
    const owner = content.ownerDocument;
    const readSelection = (): void => {
      const selected = owner.getSelection();
      if (
        !selected ||
        selected.isCollapsed ||
        !content.contains(selected.anchorNode) ||
        !content.contains(selected.focusNode)
      ) {
        setSelection(undefined);
        return;
      }
      const rectangles = selected.getRangeAt(0).getClientRects();
      const last = rectangles.item(rectangles.length - 1);
      const text = selected.toString();
      if (last === null || text.trim() === "") {
        setSelection(undefined);
        return;
      }
      const bounds = content.getBoundingClientRect();
      const end = last.right - bounds.left;
      const anchor =
        end < bounds.width / 2
          ? { left: Math.max(0, end) }
          : { right: Math.max(0, bounds.width - end) };
      setSelection({ text, position: { top: last.bottom - bounds.top, ...anchor } });
    };
    owner.addEventListener("selectionchange", readSelection);
    return () => owner.removeEventListener("selectionchange", readSelection);
  }, []);
  return {
    body,
    selection,
    quote() {
      if (!selection) return;
      body.current?.ownerDocument.getSelection()?.removeAllRanges();
      onQuote(selection.text);
    },
  };
}

interface PlanSelection {
  readonly text: string;
  readonly position: React.CSSProperties;
}

interface PlanQuote {
  readonly body: RefObject<HTMLDivElement | null>;
  readonly selection: PlanSelection | undefined;
  readonly quote: () => void;
}
