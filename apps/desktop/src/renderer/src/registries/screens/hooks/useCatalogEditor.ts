import { useState } from "react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Only an already open editor on this bridge can keep its mount key under the boot cover. */
export function useCatalogEditor(
  bridge: PlatformBridge,
  subject: string | undefined,
  canOpen: boolean,
): string | undefined {
  const [visit, setVisit] = useState({
    bridge,
    revision: 0,
    opened: canOpen ? subject : undefined,
  });
  const sameMachine = visit.bridge === bridge;
  const revision = sameMachine ? visit.revision : visit.revision + 1;
  const opened = canOpen || (sameMachine && visit.opened === subject) ? subject : undefined;
  if (!sameMachine || visit.opened !== opened) setVisit({ bridge, revision, opened });
  return opened === undefined ? undefined : `${revision}/${opened}`;
}
