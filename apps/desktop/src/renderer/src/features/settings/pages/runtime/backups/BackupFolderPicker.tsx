import { Button } from "@base-ui/react/button";
import { useState } from "react";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { desktopFolder, pickFolder } from "#renderer/services/daemon/folder.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { FilePathRef } from "#shared/preload-api.js";

/** Hands the token for a chosen folder to a settings write or to the offline backup reader. */
export function BackupFolderPicker(props: {
  readonly id?: string;
  readonly disabled: boolean;
  readonly onPick: (folder: FilePathRef) => void;
  readonly describedBy?: string | undefined;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const latch = useGenerationLatch();
  const [isPicking, setPicking] = useState(false);
  const [failure, setFailure] = useState<Refusal>();
  const choose = (): void => {
    const claim = latch.claim(bridge, "choose");
    if (claim === undefined) return;
    setPicking(true);
    setFailure(undefined);
    void pickFolder(() => desktopFolder(bridge)).then((reply) => {
      claim.settle(() => {
        setPicking(false);
        if (reply.status === "refused") setFailure(reply.refusal);
        else if (reply.value !== null) props.onPick(reply.value.ref);
      });
      claim.release();
    });
  };
  return (
    <>
      <Button
        className="meridian-settings-page__action meridian-action-button"
        id={props.id}
        aria-describedby={props.describedBy}
        disabled={props.disabled || isPicking}
        focusableWhenDisabled
        onClick={choose}
      >
        Choose…
      </Button>
      {failure === undefined ? null : <InlineRefusal {...failure} />}
    </>
  );
}
