import { useLayoutEffect, useRef, useState } from "react";

import { useFolderPicker, type FolderRequest } from "./useFolderPicker.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openPickedFolder, type FolderSelection, type FolderDestination } from "../folder.js";

/** Keep one chooser or confirmed operation in flight until this control closes or changes owner. */
export function useOpenFolder(options: {
  readonly bridge: PlatformBridge;
  readonly lostMountId?: string;
  readonly onPicked?: () => void;
  readonly onOpened: (destination: FolderDestination) => void;
  readonly onRefused: (refusal: ExtendedRefusal) => void;
}): OpenFolderBinding {
  const { bridge, lostMountId } = options;
  const picker = useFolderPicker(bridge, "attach");
  const buttonRef = useRef<HTMLButtonElement>(null);
  const [flight] = useState(() => new GenerationLatch());
  const { value, publish } = useSubjectScopedState<FolderChoice>(bridge, lostMountId, () => READY);
  useLayoutEffect(() => () => flight.supersedeAll(), [flight, bridge, lostMountId]);

  const restore = useRef(false);
  useLayoutEffect(() => {
    if (restore.current && buttonRef.current && !value.isBusy) {
      restore.current = false;
      buttonRef.current.focus({ preventScroll: true });
    }
  }, [picker.request, value.isBusy, value.picked]);

  function returnToButton(): void {
    publish(READY);
    restore.current = true;
  }

  async function choose(): Promise<void> {
    const claim = flight.claim(bridge, "folder");
    if (claim === undefined) {
      return;
    }
    publish(BUSY);
    try {
      const result = await picker.pick();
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
    request: picker.request,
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

/** A folder question and its trigger. Only confirm can attach the picked folder. */
interface OpenFolderBinding {
  readonly buttonRef: React.RefObject<HTMLButtonElement | null>;
  readonly isBusy: boolean;
  readonly request: FolderRequest | undefined;
  readonly picked: FolderSelection | undefined;
  readonly openFolder: () => void;
  readonly cancel: () => void;
  readonly confirm: () => void;
}

type FolderChoice = Pick<OpenFolderBinding, "isBusy" | "picked">;

const READY: FolderChoice = { isBusy: false, picked: undefined };
const BUSY: FolderChoice = { isBusy: true, picked: undefined };
