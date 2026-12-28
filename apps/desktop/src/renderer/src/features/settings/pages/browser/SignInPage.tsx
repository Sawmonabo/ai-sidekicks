import "./SignInPage.css";
import { Dialog } from "@base-ui/react/dialog";
import { useContext, useState } from "react";
import type { PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { CoarsePointerContext } from "#renderer/components/OwnerWindow/context.js";
import type { PageMenu } from "#renderer/components/RemotePage/source.js";
import { useExternalAddress } from "#renderer/services/daemon/preview/hooks/useExternalAddress.js";
import { RemotePage } from "#renderer/components/RemotePage/RemotePage.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useRemotePage } from "#renderer/services/daemon/preview/hooks/useRemotePage.js";
import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";

/** The machine keeps site data in its own browser partition. This page belongs to no session. */
export function SignInPage({
  bridge,
  pageId,
  origin,
  close,
}: {
  readonly bridge: PlatformBridge;
  readonly pageId: PreviewPageId;
  readonly origin: string;
  readonly close: () => void;
}): React.JSX.Element | null {
  const machine = useMachineName(bridge);
  const source = useRemotePage(bridge, pageId);
  const [menu, showMenu] = useState<PageMenu>();
  const openAddress = useExternalAddress(bridge, source, menu?.linkUrl);
  const coarse = useContext(CoarsePointerContext);
  if (!source) return null;
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <OverlayDialogPopup
        className="meridian-dialog meridian-sign-in-page"
        backdropClassName="meridian-dialog__backdrop"
      >
        <Dialog.Title className="meridian-dialog__title">
          Sign in to {new URL(origin).host}
        </Dialog.Title>
        <div className="meridian-settings-page__actions">
          <span className="meridian-settings-page__aside">Runs on {machine}</span>
          {coarse ? (
            <button type="button" className="meridian-action-button" onClick={source.type}>
              Type
            </button>
          ) : null}
          <Dialog.Close className="meridian-action-button">Close</Dialog.Close>
        </div>
        <RemotePage
          source={source}
          machine={machine}
          menu={menu}
          showMenu={showMenu}
          openAddress={openAddress}
        />
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}
