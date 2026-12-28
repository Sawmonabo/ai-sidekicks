import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useState } from "react";

import type { PreloadApi } from "#shared/preload-api.js";

/** Return to the system's login controls when startup consent was revoked. */
export function OpenLoginItems({
  native,
}: {
  readonly native: Pick<PreloadApi["native"], "openExternal">;
}): React.JSX.Element {
  const [failure, setFailure] = useState<{ words: string }>();
  return (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        onClick={() => {
          setFailure(undefined);
          void native
            .openExternal({ settings: "loginItems" })
            .catch(() =>
              setFailure({ words: "Open System Settings › General › Login Items & Extensions" }),
            );
        }}
      >
        Open Login Items
      </button>
      {failure ? (
        <>
          {" "}
          <AnnouncedLine
            element="span"
            words={failure.words}
            attempt={failure}
            politeness="assertive"
          />
        </>
      ) : null}
    </>
  );
}
