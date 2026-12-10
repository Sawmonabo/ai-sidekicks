// Whether a pane draws `Couldn't finish paste · Terminal taken`: the service refused a part of the
// pane's paste because it ended that paste. The line stands until the person's next act in the
// pane: a write taken, which clears the refusal itself, or this device taking the shell back after
// the refusal came. A refusal that comes while this device holds the shell still draws its line.
// A paste an interrupt key cut draws no line: the program stopping is what the person sees.

import { useEffect, useRef, useState } from "react";

import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";

import type { Refusal } from "#renderer/lib/refusal/contract.js";

/** Whether the pane's write refusal is a paste the service ended, and whether its line shows. */
export interface PasteEndedLine {
  /** The refusal is a part of a paste ended or cut, so no other refusal line is drawn for it. */
  readonly isPasteDropped: boolean;
  /** The line shows: nothing has cleared that refusal since it came. */
  readonly isShown: boolean;
}

/** The paste-ended line of the pane whose newest write refusal is `refusal`. */
export function usePasteEndedLine(
  refusal: Refusal | undefined,
  isHeldHere: boolean,
): PasteEndedLine {
  const pasteEnded = refusal?.code === PASTE_ENDED_CODE ? refusal : undefined;
  const isPasteInterrupted = refusal?.code === PASTE_INTERRUPTED_CODE;
  const [cleared, setCleared] = useState<Refusal | undefined>(undefined);
  const wasHeldHere = useRef(isHeldHere);
  useEffect(() => {
    const hasTakenBack = isHeldHere && !wasHeldHere.current;
    wasHeldHere.current = isHeldHere;
    if (hasTakenBack && pasteEnded !== undefined) {
      setCleared(pasteEnded);
    }
  }, [isHeldHere, pasteEnded]);
  return {
    isPasteDropped: pasteEnded !== undefined || isPasteInterrupted,
    isShown: pasteEnded !== undefined && pasteEnded !== cleared,
  };
}

/** The refusal of a paste's part once the service ended that paste. */
const PASTE_ENDED_CODE: RefusalCode = "terminal.paste.ended";

/** The refusal of a paste's part once an interrupt key interrupted that paste. */
const PASTE_INTERRUPTED_CODE: RefusalCode = "terminal.paste.interrupted";
