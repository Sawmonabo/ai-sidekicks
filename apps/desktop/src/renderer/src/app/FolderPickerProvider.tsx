import type { MachineFolderListRequest } from "@ai-sidekicks/contracts/repo/folders";
import { MachineFolderView } from "#renderer/components/MachineFolderPicker/context.js";
import { MachineFolderPicker } from "#renderer/components/MachineFolderPicker/MachineFolderPicker.js";
import { useMachineFolders } from "#renderer/services/daemon/hooks/useMachineFolders.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";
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
  const picker = request ? (
    <FolderBrowser key={request.owner} bridge={bridge} request={request} />
  ) : null;
  return (
    <FolderPickerContext value={chooser}>
      <MachineFolderView value={picker}>{children}</MachineFolderView>
    </FolderPickerContext>
  );
}

function FolderBrowser({
  bridge,
  request,
}: {
  readonly bridge: PlatformBridge;
  readonly request: FolderRequest;
}): React.JSX.Element {
  const [location, setLocation] = useState<MachineFolderListRequest>({});
  const [hidden, setHidden] = useState(false);
  const [filter, setFilter] = useState("");
  const listing = useMachineFolders(bridge, location, hidden, filter);
  const name = useMachineName(bridge);
  const clock = useBridgeClock();
  return (
    <MachineFolderPicker
      {...listing}
      name={name}
      clock={clock}
      finish={request.finish}
      placed={request.purpose === "attach" || request.purpose === "preference"}
      location={location}
      setLocation={setLocation}
      hidden={hidden}
      setHidden={setHidden}
      filter={filter}
      setFilter={setFilter}
    />
  );
}
