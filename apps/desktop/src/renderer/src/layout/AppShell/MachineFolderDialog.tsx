import { Dialog } from "@base-ui/react/dialog";
import { useContext } from "react";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { FolderPickerContext } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { MachineFolderView } from "#renderer/components/MachineFolderPicker/context.js";

/** Mount alongside other frame overlays, within the window's live announcer. */
export function MachineFolderDialog(): React.JSX.Element | null {
  const picker = useContext(MachineFolderView);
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
        {picker}
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}
