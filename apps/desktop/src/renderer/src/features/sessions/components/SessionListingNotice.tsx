import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";

/** A restored transcript can arrive before its editing rights. */
export function SessionListingNotice(): React.JSX.Element {
  const { directory, recheckDirectory } = useAttention();
  const clock = useClock();
  return (
    <div className="meridian-session-screen__status">
      {directory.status === "failed" ? (
        <InlineRefusal
          isQuiet
          code={directory.refusal.code}
          detail="Couldn't load sessions"
          onTryAgain={directory.retryStanding === "spent" ? recheckDirectory : undefined}
        />
      ) : (
        <LoadingNotice clock={clock} placement="inline" title="Loading session…" />
      )}
    </div>
  );
}
