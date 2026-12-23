import { useLayoutEffect, useRef, useState } from "react";

/** Measure the visible line so a short message has no disclosure unless a resize clips it. */
export function useClippedSubject(
  subject: string,
  measureSubject: boolean,
): {
  readonly subjectLine: React.RefObject<HTMLSpanElement | null>;
  readonly clipped: boolean;
} {
  const subjectLine = useRef<HTMLSpanElement>(null);
  const [clipped, setClipped] = useState(false);
  useLayoutEffect(() => {
    const line = subjectLine.current;
    if (line === null || !measureSubject) return;
    const measure = () => setClipped(line.scrollWidth > line.clientWidth);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(line);
    return () => observer.disconnect();
  }, [measureSubject, subject]);
  return { subjectLine, clipped };
}
