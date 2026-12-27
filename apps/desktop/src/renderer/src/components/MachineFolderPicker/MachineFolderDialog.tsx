import { Dialog } from "@base-ui/react/dialog";
import { useContext } from "react";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { FolderPickerContext } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { MachineFolderPicker } from "./MachineFolderPicker.js";

/** Mount alongside other frame overlays, within the window's live announcer. */
export function MachineFolderDialog(): React.JSX.Element | null {
  const request = useContext(FolderPickerContext)?.request;
  if (request?.purpose !== "path" && request?.purpose !== "preference") return null;
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) request.finish(null);
      }}
    >
      <OverlayDialogPopup
        backdropClassName="meridian-palette__backdrop"
        className="meridian-palette__popup"
        label="Choose a folder"
      >
        <MachineFolderPicker key={request.owner} request={request} />
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}
