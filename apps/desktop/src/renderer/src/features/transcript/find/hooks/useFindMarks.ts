import { createContext, useContext, useLayoutEffect, useRef, type Context } from "react";
import type { TranscriptViewportBinding } from "../../viewport/hooks/useTranscriptViewport.js";

interface FindMarks {
  readonly query: string;
  readonly currentRow: string | undefined;
  readonly viewport: Pick<TranscriptViewportBinding, "scrollController" | "rowStartPx">;
  readonly visit: object;
}

/** Only the virtual rows of this feed draw these marks. */
export const FindMarksContext: Context<FindMarks | undefined> = createContext<
  FindMarks | undefined
>(undefined);

// A virtual row can mount again after the reader has scrolled past it. Only a new step lands.
const revealed = new WeakSet<object>();

/** Mark text without replacing nodes, so selection, links and the virtualizer keep their anchors. */
export function useFindMarks(rowKey: string): React.RefObject<HTMLElement | null> {
  const marks = useContext(FindMarksContext);
  const row = useRef<HTMLElement | null>(null);
  useLayoutEffect(() => {
    const element = row.current;
    const view = element?.ownerDocument.defaultView;
    if (!element || !view?.CSS?.highlights || !marks) return;
    const { currentRow, query, visit, viewport } = marks;
    const registry = view.CSS.highlights;
    const current = currentRow === rowKey;
    const name = current ? "meridian-find-current" : "meridian-find-match";
    const ranges: Range[] = [];
    const clear = (): void => {
      const highlight = registry.get(name);
      for (const range of ranges) highlight?.delete(range);
      ranges.length = 0;
      if (highlight?.size === 0) registry.delete(name);
    };
    const draw = (): void => {
      clear();
      const highlight = registry.get(name) ?? new view.Highlight();
      for (const range of rangesIn(element, query)) {
        highlight.add(range);
        ranges.push(range);
      }
      if (ranges.length === 0) return;
      registry.set(name, highlight);
      if (current && !revealed.has(visit)) {
        // The ordinary landing centers a row. In a row taller than a screen, center its words.
        viewport.scrollController.requestGlide("find-match", ({ viewportHeight }) => {
          const first = ranges[0];
          const top = viewport.rowStartPx(rowKey);
          if (!first || top === undefined || !element.isConnected) return undefined;
          const box = element.getBoundingClientRect();
          revealed.add(visit);
          if (box.height <= viewportHeight) return undefined;
          return top + first.getBoundingClientRect().top - box.top - viewportHeight / 2;
        });
      }
    };
    draw();
    const observer = new view.MutationObserver(draw);
    observer.observe(element, { childList: true, characterData: true, subtree: true });
    return () => {
      observer.disconnect();
      clear();
    };
  }, [marks, rowKey]);
  return row;
}

// A word can span the inline elements of a markdown paragraph or a highlighted line of code.
function* rangesIn(row: HTMLElement, query: string): Iterable<Range> {
  const document = row.ownerDocument;
  const walker = document.createTreeWalker(row, NodeFilter.SHOW_TEXT);
  const parts: { node: Node; offset: number; end: number }[] = [];
  let text = "";
  let block: Element | null = null;
  for (let node = walker.nextNode(); node !== null; node = walker.nextNode()) {
    const parent = node.parentElement;
    if (!parent || parent.closest('[aria-hidden="true"], [hidden]')) continue;
    const next = parent.closest("div, p, li, pre, button, td, th, tr, header, footer");
    if (block !== next) text += " ";
    block = next;
    const offset = text.length;
    text += node.nodeValue;
    parts.push({ node, offset, end: text.length });
  }
  let part = 0;
  for (const { start, end } of matchingWords(text, query)) {
    while (parts[part]!.end <= start) part++;
    const first = parts[part]!;
    while (parts[part]!.end < end) part++;
    const last = parts[part]!;
    const range = document.createRange();
    range.setStart(first.node, start - first.offset);
    range.setEnd(last.node, end - last.offset);
    yield range;
  }
}

const WORD = /[\p{L}\p{N}][\p{L}\p{N}\p{M}]*/gu;

function fold(word: string): string {
  return word
    .normalize("NFD")
    .replace(/\p{Diacritic}/gu, "")
    .toUpperCase()
    .toLowerCase();
}

// Search words can occur in any order. Within one word, punctuation separates neighboring
// tokens. Only the unfinished last token is a prefix. Keep the rendered UTF-16 offsets.
function matchingWords(text: string, query: string): { start: number; end: number }[] {
  const tokens = Array.from(text.matchAll(WORD), (match) => ({
    start: match.index,
    end: match.index + match[0].length,
    folded: fold(match[0]),
    marked: false,
  }));
  const words = query.split(/\s+/u);
  for (const [index, word] of words.entries()) {
    const phrase = Array.from(word.matchAll(WORD), (part) => fold(part[0]));
    if (phrase.length === 0) continue;
    let found = false;
    for (let first = 0; first <= tokens.length - phrase.length; first++) {
      const matches = phrase.every((part, offset) => {
        const token = tokens[first + offset]!.folded;
        return index === words.length - 1 && offset === phrase.length - 1
          ? token.startsWith(part)
          : token === part;
      });
      if (!matches) continue;
      for (let offset = 0; offset < phrase.length; offset++) tokens[first + offset]!.marked = true;
      found = true;
    }
    if (!found) return [];
  }
  return tokens.filter((token) => token.marked);
}
