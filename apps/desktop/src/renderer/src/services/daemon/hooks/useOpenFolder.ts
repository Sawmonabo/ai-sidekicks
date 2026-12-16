import { useLayoutEffect, useRef, useState } from "react";

import type { PickedFolder } from "#shared/preload-api.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openPickedFolder, pickFolder, type FolderDestination } from "../folder.js";

/** Keep one chooser or confirmed operation in flight until this control closes or changes owner. */
export function useOpenFolder(options: {
  readonly bridge: PlatformBridge;
  readonly lostMountId?: string;
  readonly onPicked?: () => void;
  readonly onOpened: (destination: FolderDestination) => void;
  readonly onRefused: (refusal: ExtendedRefusal) => void;
}): OpenFolderBinding {
  const { bridge, lostMountId } = options;
  const buttonRef = useRef<HTMLButtonElement>(null);
  const [flight] = useState(() => new GenerationLatch());
  const { value, publish } = useSubjectScopedState<FolderChoice>(bridge, lostMountId, () => READY);
  useLayoutEffect(() => () => flight.supersedeAll(), [flight, bridge, lostMountId]);

  function returnToButton(): void {
    publish(READY);
    buttonRef.current?.focus({ preventScroll: true });
  }

  async function choose(): Promise<void> {
    const claim = flight.claim(bridge, "folder");
    if (claim === undefined) {
      return;
    }
    publish(BUSY);
    try {
      const result = await pickFolder(bridge);
      claim.settle(() => {
        if (result.status === "refused") {
          returnToButton();
          options.onRefused(result.refusal);
        } else if (result.value === null) {
          returnToButton();
        } else {
          options.onPicked?.();
          publish({ isBusy: false, picked: result.value });
        }
      });
    } finally {
      claim.release();
    }
  }

  async function confirm(): Promise<void> {
    if (value.picked === undefined) {
      return;
    }
    const claim = flight.claim(bridge, "folder");
    if (claim === undefined) {
      return;
    }
    publish(BUSY);
    buttonRef.current?.focus({ preventScroll: true });
    try {
      const reply = await openPickedFolder(bridge, value.picked, lostMountId);
      claim.settle(() => {
        publish(READY);
        if (reply.status === "refused") {
          options.onRefused(reply.refusal);
        } else {
          options.onOpened(reply.value);
        }
      });
    } finally {
      claim.release();
    }
  }

  return {
    ...value,
    buttonRef,
    openFolder: () => {
      if (value.picked === undefined) {
        void choose();
      }
    },
    cancel: returnToButton,
    confirm: () => {
      void confirm();
    },
  };
}

/** A folder question and its trigger. Only confirm can use the chooser token. */
interface OpenFolderBinding {
  readonly buttonRef: React.RefObject<HTMLButtonElement | null>;
  readonly isBusy: boolean;
  readonly picked: PickedFolder | undefined;
  readonly openFolder: () => void;
  readonly cancel: () => void;
  readonly confirm: () => void;
}

type FolderChoice = Pick<OpenFolderBinding, "isBusy" | "picked">;

const READY: FolderChoice = { isBusy: false, picked: undefined };
const BUSY: FolderChoice = { isBusy: true, picked: undefined };
