import { getWindow } from "@floating-ui/utils/dom";
import { useLayoutEffect, useRef, useState, type RefObject } from "react";

import { watchElementsResize } from "#renderer/lib/element-resize.js";

/** Follow the actual words and the room left beside Attach and the context ring. */
export function useChipOverflow(): ChipOverflow {
  const space = useRef<HTMLDivElement>(null);
  const row = useRef<HTMLDivElement>(null);
  const [isFolded, setFolded] = useState(false);
  const [isOpen, setOpen] = useState(false);
  useLayoutEffect(() => {
    const available = space.current;
    const chips = row.current;
    if (available === null || chips === null) {
      return;
    }
    const measure = (): void => {
      const folded = chips.getBoundingClientRect().width > available.getBoundingClientRect().width;
      setFolded(folded);
      if (!folded) {
        setOpen(false);
      }
    };
    const watch = watchElementsResize(getWindow(available), measure);
    watch.observe(available);
    watch.observe(chips);
    measure();
    return () => watch.disconnect();
  }, []);
  return { space, row, isFolded, isOpen, setOpen };
}

interface ChipOverflow {
  readonly space: RefObject<HTMLDivElement | null>;
  readonly row: RefObject<HTMLDivElement | null>;
  readonly isFolded: boolean;
  readonly isOpen: boolean;
  readonly setOpen: (open: boolean) => void;
}
