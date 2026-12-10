import { useState } from "react";

import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";

/**
 * Whether two reads have each settled, loaded or failed, since the view mounted. It stays true
 * once both have, so a read asked again later loads in its own place rather than taking the
 * other's back to a shared loading line.
 */
export function useHaveBothSettled(
  first: PushDrivenReadState<unknown>,
  second: PushDrivenReadState<unknown>,
): boolean {
  const areSettledNow = first.kind !== "not-loaded" && second.kind !== "not-loaded";
  const [haveSettled, setHaveSettled] = useState(areSettledNow);
  // Latched, so a read asked again later loads in its own part.
  if (areSettledNow && !haveSettled) {
    setHaveSettled(true);
  }
  return haveSettled || areSettledNow;
}
