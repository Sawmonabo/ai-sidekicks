import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** Preserve the provider's own words for a failed read, install or change. */
export function PluginRefusal({
  refusal,
  retry,
  onDismiss,
}: {
  readonly refusal: ExtendedRefusal;
  readonly retry?: () => void;
  readonly onDismiss?: (() => void) | undefined;
}): React.JSX.Element {
  return (
    <InlineRefusal
      code={refusal.code}
      detail={refusal.providerFailureDetail ?? refusal.detail}
      providerFailureDetail={refusal.providerFailureDetail}
      onTryAgain={retry}
      action={
        onDismiss && (
          <button type="button" className="meridian-clickable-word" onClick={onDismiss}>
            Dismiss
          </button>
        )
      }
      attempt={refusal}
    />
  );
}
