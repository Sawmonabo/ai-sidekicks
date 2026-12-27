import { useContext, useMemo } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { FullBodyReadsContext } from "../full-body-reads.js";

/** An open disclosure reads its own event without replacing the transcript row's output. */
export function FullBody({
  rowId,
  name,
  children,
}: {
  readonly rowId: string;
  readonly name: string;
  readonly children: (text: string) => React.JSX.Element;
}): React.JSX.Element {
  const reads = useContext(FullBodyReadsContext);
  const clock = useClock();
  const request = useMemo(
    () => reads && ((signal: AbortSignal) => reads.readFullBody(rowId, signal)),
    [reads, rowId],
  );
  const { reply, retry } = useDaemonRead(request);
  const unavailable = <span>The {name} is unavailable on this device.</span>;
  if (reads === undefined) return unavailable;
  if (reply === undefined) {
    return <LoadingNotice clock={clock} placement="block" title={`Loading ${name}…`} />;
  }
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail={`Couldn't load the ${name}`}
        isQuiet
        onTryAgain={retry}
      />
    );
  }
  return reply.value.status === "unavailable" ? unavailable : children(reply.value.body);
}
