import { useState } from "react";

import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Return to the system's login controls when startup consent was revoked. */
export function OpenLoginItems(): React.JSX.Element {
  const { native } = usePlatformBridge();
  const [failed, setFailed] = useState(false);
  return (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        onClick={() => {
          setFailed(false);
          void native.openExternal({ settings: "loginItems" }).catch(() => setFailed(true));
        }}
      >
        Open Login Items
      </button>
      {failed ? (
        <span role="alert"> Open System Settings › General › Login Items &amp; Extensions.</span>
      ) : null}
    </>
  );
}
