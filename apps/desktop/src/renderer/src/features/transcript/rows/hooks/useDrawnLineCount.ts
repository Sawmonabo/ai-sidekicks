import { getWindow } from "@floating-ui/utils/dom";
import { useLayoutEffect, useRef, useState } from "react";

import { requestLayoutRead } from "#renderer/components/TranscriptBodyViewport/layout-reads.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";

/** Report a wrapped line count only when it can change the disclosure. */
export function useDrawnLineCount(
  isWatching: boolean,
  limit = 0,
): {
  readonly contentRef: React.RefObject<HTMLDivElement | null>;
  readonly lineCount: number;
} {
  const contentRef = useRef<HTMLDivElement>(null);
  const [lineCount, setLineCount] = useState(0);
  useLayoutEffect(() => {
    const content = contentRef.current;
    if (!isWatching || content === null) return;
    const view = getWindow(content);
    let reported: number | undefined;
    const measure = (height: number): void => {
      const lineHeight = parseFloat(view.getComputedStyle(content).lineHeight);
      if (lineHeight <= 0) return;
      const lines = Math.round(height / lineHeight);
      const count = lines > limit ? lines : 0;
      if (count !== reported) {
        reported = count;
        setLineCount(count);
      }
    };
    const cancelRead = requestLayoutRead(() => measure(content.getBoundingClientRect().height));
    const stop = observeElementResize(content, (entries) => {
      for (const entry of entries) measure(entry.contentRect.height);
    });
    return () => {
      stop();
      cancelRead();
    };
  }, [isWatching, limit]);
  return { contentRef, lineCount };
}
