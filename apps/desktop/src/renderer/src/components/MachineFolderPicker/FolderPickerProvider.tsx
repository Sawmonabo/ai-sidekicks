import { useState, useRef, useCallback } from "react";

import {
  FolderPickerContext,
  type FolderChooser,
  type FolderRequest,
} from "#renderer/services/daemon/hooks/useFolderPicker.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Session choices browse in place. Fields embedded in other forms borrow the same picker as a dialog. */
export function FolderPickerProvider({
  bridge,
  children,
}: {
  readonly bridge: PlatformBridge;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const current = useRef<FolderRequest | undefined>(undefined);
  const [request, setRequest] = useState<FolderRequest>();
  const cancel = useCallback((owner: string) => {
    if (current.current?.owner === owner) current.current.finish(null);
  }, []);
  const remote = bridge.remote;
  if (!remote) return <>{children}</>;
  const chooser: FolderChooser = {
    request,
    cancel,
    begin(owner, purpose) {
      const { machineId, view } = remote;
      const account = bridge.web?.account;
      const links = account?.links(machineId);
      if (view.aborted || (account && !links))
        return Promise.reject(new Error("This computer is no longer available."));
      current.current?.finish(null);
      return new Promise((resolve) => {
        const close = () => cancel(owner);
        const next: FolderRequest = {
          owner,
          purpose,
          finish(folder) {
            if (current.current !== next) return;
            view.removeEventListener("abort", close);
            current.current = undefined;
            setRequest(undefined);
            resolve(
              !view.aborted && (!account || (links && account.current(links))) ? folder : null,
            );
          },
        };
        current.current = next;
        view.addEventListener("abort", close, { once: true });
        setRequest(next);
      });
    },
  };
  return <FolderPickerContext value={chooser}>{children}</FolderPickerContext>;
}
