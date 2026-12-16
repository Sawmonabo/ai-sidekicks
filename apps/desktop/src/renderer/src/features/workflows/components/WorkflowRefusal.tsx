import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import { REOPEN_FAILED_FALLBACK } from "#renderer/services/transport/reopening-subscription.js";

/** One line at the failed control. An unrecognized cause never exposes a service identifier. */
export function WorkflowRefusal(props: {
  readonly action: string;
  readonly refusal: ExtendedRefusal;
  readonly onTryAgain?: () => void;
}): React.JSX.Element {
  const { refusal } = props;
  const fallback = [CALL_REJECTED_FALLBACK, REOPEN_FAILED_FALLBACK].find(
    (entry) => entry.code === refusal.code,
  );
  return (
    <InlineRefusal
      isQuiet
      code={refusal.code}
      detail={
        fallback?.detail ??
        (refusal.origin === "workflows" ? refusal.detail : refusedActWords(props.action, refusal))
      }
      attempt={refusal}
      onTryAgain={props.onTryAgain}
    />
  );
}
