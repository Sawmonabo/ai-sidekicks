import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** Preserve the provider's own words for a failed read, install or change. */
export function PluginRefusal({
  refusal,
  retry,
}: {
  readonly refusal: ExtendedRefusal;
  readonly retry?: () => void;
}): React.JSX.Element {
  return (
    <InlineRefusal
      code={refusal.code}
      detail={refusal.providerFailureDetail ?? refusal.detail}
      providerFailureDetail={refusal.providerFailureDetail}
      onTryAgain={retry}
      attempt={refusal}
    />
  );
}
