import { useState } from "react";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";

/** Opens the provider's release notes in the system browser, with any refusal beside the link. */
export function ReleaseNotesButton(props: {
  readonly onOpen: () => Promise<void>;
  readonly className?: string;
  /** In a list, the row owns the tab stop and its arrows reach the link. */
  readonly tabIndex?: number;
}): React.JSX.Element {
  const [refusal, setRefusal] = useState<Refusal | undefined>(undefined);
  return (
    <>
      <button
        type="button"
        tabIndex={props.tabIndex}
        className={props.className ?? "meridian-clickable-word"}
        onClick={() => {
          setRefusal(undefined);
          // The rejection's own message crosses IPC with the channel's name in it, so it goes to
          // the window's diagnostics and the screen shows the refusal instead.
          props.onOpen().catch((failure: unknown) => {
            recordRejectedRequest(
              RELEASE_NOTES_UNOPENED.origin,
              RELEASE_NOTES_UNOPENED.code,
              failure,
            );
            setRefusal(RELEASE_NOTES_UNOPENED);
          });
        }}
      >
        {"What's new"}
      </button>
      {refusal === undefined ? null : <InlineRefusal {...refusal} />}
    </>
  );
}

/** What a refused open says. */
const RELEASE_NOTES_UNOPENED = refuse(
  "provider-release-notes",
  "open-release-notes-failed",
  "Couldn't open the browser",
);
