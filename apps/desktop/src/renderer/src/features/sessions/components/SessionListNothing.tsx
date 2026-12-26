// A list still loading, an empty directory and a refused read each get their own line.

import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { SessionListRefusal } from "./SessionListRefusal.js";

/**
 * What stands in for an empty list: a read in flight, a failed read, or a served list with no rows.
 */
export function SessionListNothing(props: SessionListNothingProps): React.JSX.Element {
  const { directory } = props;
  const clock = useClock();
  if (directory.status === "reading") {
    return <LoadingNotice clock={clock} title="Loading…" />;
  }
  if (directory.status === "failed" && !directory.lastListing) {
    // A first read that failed with no row drawn: no refresh, so it names the list and no cause.
    return (
      <SessionListRefusal
        code={directory.refusal.code}
        detail="Couldn't load sessions"
        refusalRef={props.refusalRef}
        sessions={{ state: directory, retry: props.onReadAgain }}
      />
    );
  }
  return <p className="meridian-session-list__empty">No sessions yet</p>;
}

interface SessionListNothingProps {
  readonly directory: SessionDirectoryState;
  readonly refusalRef: React.RefCallback<HTMLDivElement>;
  /** Reads the list again after a failed first read, once the app's own retries are spent. */
  readonly onReadAgain: () => void;
}
