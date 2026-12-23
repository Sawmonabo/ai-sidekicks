import "./ArtifactDialog.css";

import { Dialog } from "@base-ui/react/dialog";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { ArtifactContents } from "./ArtifactContents.js";

/** Show a file from a result in the conversation or from a binary field in a table. */
export function ArtifactDialog(props: {
  readonly bridge: PlatformBridge;
  readonly artifactId: ArtifactId;
  readonly label: string;
  readonly onClose: () => void;
}): React.JSX.Element {
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) props.onClose();
      }}
    >
      <OverlayDialogPopup
        backdropClassName="meridian-dialog__backdrop"
        className="meridian-dialog meridian-workflow-artifact"
      >
        <div className="meridian-workflow-artifact__heading">
          <Dialog.Title className="meridian-dialog__title">{props.label}</Dialog.Title>
          <Dialog.Close className="meridian-clickable-word">Close</Dialog.Close>
        </div>
        <ArtifactContents
          active
          bridge={props.bridge}
          artifactId={props.artifactId}
          label={props.label}
        />
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}
