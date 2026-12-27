import { useMemo } from "react";

/** Register a row and return its ref cleanup. */
export type ObserveRow = (row: HTMLElement, publish: Visibility) => () => void;

/** Share one observer across rows in a scrolling list. Pages can start loading just ahead. */
export function useRowVisibility(scrollSelector: string, ahead = false): ObserveRow {
  return useMemo(() => observeRows(scrollSelector, ahead), [scrollSelector, ahead]);
}

function observeRows(scrollSelector: string, ahead: boolean): ObserveRow {
  const readers = new WeakMap<Element, Visibility>();
  let observer: IntersectionObserver | undefined;
  return (row, publish) => {
    const owner = row.ownerDocument.defaultView;
    if (!owner) throw new Error("A list row needs its window.");
    observer ??= new owner.IntersectionObserver(
      (entries) => {
        for (const entry of entries)
          readers.get(entry.target)?.(entry.isIntersecting, entry.boundingClientRect);
      },
      { root: row.closest(scrollSelector), rootMargin: ahead ? "25% 0px" : "0px" },
    );
    readers.set(row, publish);
    const current = observer;
    current.observe(row);
    return () => {
      readers.delete(row);
      current.unobserve(row);
    };
  };
}
type Visibility = (visible: boolean, bounds: DOMRectReadOnly) => void;
