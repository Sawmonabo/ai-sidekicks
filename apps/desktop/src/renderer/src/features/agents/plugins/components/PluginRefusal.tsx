import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** Preserve the provider's own words for a failed read, install or change. */
export function PluginRefusal(props: {
  readonly refusal: ExtendedRefusal;
  readonly retry?: (() => void) | undefined;
  readonly onDismiss?: (() => void) | undefined;
}): React.JSX.Element {
  const { refusal, retry, onDismiss } = props;
  return (
    <InlineRefusal
      code={refusal.code}
      detail={refusal.providerFailureDetail ?? refusal.detail}
      providerFailureDetail={refusal.providerFailureDetail}
      isQuiet={"retry" in props}
      onTryAgain={retry}
      action={
        onDismiss && (
          <button type="button" className="meridian-clickable-word" onClick={onDismiss}>
            Dismiss
          </button>
        )
      }
      attempt={"retry" in props ? undefined : refusal}
    />
  );
}
