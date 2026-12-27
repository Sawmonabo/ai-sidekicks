import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import { REOPEN_FAILED_FALLBACK } from "#renderer/services/transport/reopening-subscription.js";

/** One line at the failed control. An unrecognized cause never exposes a service identifier. */
export function WorkflowRefusal(props: {
  readonly action: string;
  readonly refusal: ExtendedRefusal;
  readonly nodes?: readonly { readonly id: string; readonly name: string }[];
  readonly onTryAgain?: (() => void) | undefined;
}): React.JSX.Element {
  const { refusal } = props;
  const fallback = [CALL_REJECTED_FALLBACK, REOPEN_FAILED_FALLBACK].find(
    (entry) => entry.code === refusal.code,
  );
  const detail =
    fallback?.detail ??
    (refusal.origin === "workflows" ? refusal.detail : refusedActWords(props.action, refusal));
  const names = props.nodes
    ?.filter(({ id }) => refusal.workflowNodes?.includes(id))
    .map(({ name }) => name);
  return (
    <InlineRefusal
      isQuiet
      code={refusal.code}
      detail={names?.length ? `${detail} · ${names.join(", ")}` : detail}
      attempt={refusal}
      onTryAgain={props.onTryAgain}
    />
  );
}
