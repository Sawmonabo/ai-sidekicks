import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ProviderCommandReadState } from "#renderer/services/daemon/session/provider-commands.js";

/** Only a failed provider read needs a message. Other groups remain usable. */
export function EnumerationState(props: {
  readonly enumeration: ProviderCommandReadState;
}): React.JSX.Element | null {
  if (props.enumeration.phase === "not-loaded")
    return <div className="meridian-command-discovery__state">Loading…</div>;
  return props.enumeration.phase === "refused" ? (
    <div className="meridian-command-discovery__state">
      <InlineRefusal {...props.enumeration.refusal} />
    </div>
  ) : null;
}
