import { useContext, useEffect } from "react";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";

import {
  WorkflowCommandsVisibleContext,
  type WorkflowCommandOffer,
  type WorkflowCommandRole,
  type WorkflowCommandTarget,
} from "../command-target.js";

/**
 * Offers a keyed act while the component is mounted and `isOffered` holds, as a control or as the
 * fallback behind the controls; a control whose answer is not ready yet, such as a form still
 * being read, passes `false` until it is. The offer is read through a ref when the act is listed
 * or pressed, since a component rebuilds its callbacks every render and adopting them directly
 * would re-adopt each pass or keep the first render's.
 */
export function useWorkflowCommandTarget(
  act: WorkflowCommandTarget | undefined,
  offer: WorkflowCommandOffer,
  role: WorkflowCommandRole = "control",
  isOffered = true,
): void {
  const ownerDocument = useOwnerWindow().document;
  const isVisible = useContext(WorkflowCommandsVisibleContext);
  const offerRef = useLatestRef(offer);
  const { subject } = offer;
  useEffect(
    () =>
      isVisible && isOffered && act !== undefined
        ? act.adopt(
            {
              subject,
              unavailable: () => offerRef.current.unavailable(),
              take: () => {
                offerRef.current.take();
              },
            },
            ownerDocument,
            role,
          )
        : undefined,
    [act, ownerDocument, role, isVisible, isOffered, offerRef, subject],
  );
}
