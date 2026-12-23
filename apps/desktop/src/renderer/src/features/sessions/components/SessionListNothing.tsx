// A list still loading, an empty directory and a refused read each get their own line.

import { useState } from "react";

import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";

/**
 * What stands in for an empty list: a read in flight, a failed read, or a served list with no rows.
 */
export function SessionListNothing(props: SessionListNothingProps): React.JSX.Element {
  const { directory } = props;
  const clock = useClock();
  // A read's `Try again` can end in the same words; the press count says them again.
  const [readAgainCount, setReadAgainCount] = useState(0);
  if (directory.status === "reading") {
    return <LoadingNotice clock={clock} title="Loading…" />;
  }
  if (directory.status === "failed") {
    // A first read that failed with no row drawn: no refresh, so it names the list and no cause.
    return (
      <InlineRefusal
        code={directory.refusal.code}
        detail="Couldn't load sessions"
        isQuiet
        onTryAgain={
          directory.retryStanding === "spent"
            ? () => {
                setReadAgainCount((count) => count + 1);
                props.onReadAgain();
              }
            : undefined
        }
        attempt={readAgainCount}
      />
    );
  }
  return <p className="meridian-session-list__empty">No sessions yet</p>;
}

interface SessionListNothingProps {
  readonly directory: SessionDirectoryState;
  /** Reads the list again after a failed first read, once the app's own retries are spent. */
  readonly onReadAgain: () => void;
}
