import { useState } from "react";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Only draw a link for a host-provided address. */
export function HostingLink({
  url,
  label,
}: {
  readonly url: string | undefined;
  readonly label: string;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const [failed, setFailed] = useState(false);
  if (url === undefined) return null;
  return (
    <button
      type="button"
      className="meridian-link-button"
      onClick={() => {
        setFailed(false);
        void bridge.native.openExternal(url).catch(() => setFailed(true));
      }}
    >
      {label}
      {failed ? " · Couldn't open in browser" : ""}
    </button>
  );
}
