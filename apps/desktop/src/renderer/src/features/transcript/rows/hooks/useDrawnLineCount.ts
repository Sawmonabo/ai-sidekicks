import { getWindow } from "@floating-ui/utils/dom";
import { useLayoutEffect, useRef, useState } from "react";

import { requestLayoutRead } from "#renderer/components/TranscriptBodyViewport/layout-reads.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";

/** Count wrapped lines inside a clipped reading, including when the type or column width changes. */
export function useDrawnLineCount(isWatching: boolean): {
  readonly contentRef: React.RefObject<HTMLDivElement | null>;
  readonly lineCount: number;
} {
  const contentRef = useRef<HTMLDivElement>(null);
  const [lineCount, setLineCount] = useState(0);
  useLayoutEffect(() => {
    const content = contentRef.current;
    if (!isWatching || content === null) return;
    const view = getWindow(content);
    const measure = (height: number): void => {
      const lineHeight = parseFloat(view.getComputedStyle(content).lineHeight);
      if (lineHeight > 0) setLineCount(Math.round(height / lineHeight));
    };
    const cancelRead = requestLayoutRead(() => measure(content.getBoundingClientRect().height));
    const stop = observeElementResize(content, (entries) => {
      for (const entry of entries) measure(entry.contentRect.height);
    });
    return () => {
      stop();
      cancelRead();
    };
  }, [isWatching]);
  return { contentRef, lineCount };
}
