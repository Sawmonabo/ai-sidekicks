import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { accountControls } from "../../targets.js";
import type {
  ProviderAccountProbeOutcome,
  ProviderAccountProbeResponse,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import { useState, type ReactNode } from "react";

import { formatDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ProviderAccountProbeCall } from "../../sign-in/flow.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";

/** The subsystem name a refused check carries when the call raised no refusal of its own. */
const ACCOUNT_CHECK_REFUSAL_ORIGIN = "provider-account-check";

const CHECK_WORDS: Readonly<Record<ProviderAccountProbeOutcome, string>> = {
  checked: "Account checked.",
  busy: "This account is busy. Try again after the turn ends.",
  held: "The provider asked us to wait before checking again.",
  unanswered: "The provider gave no new reading.",
  unavailable: "This sign-in has no usage reading.",
};

/** Check the named account without changing which account a session uses. */
export function AccountCheckNow(props: {
  readonly accountId: ProviderAccountId;
  readonly probe: ProviderAccountProbeCall;
  readonly onChecked: () => void;
}): ReactNode {
  const { accountId, probe, onChecked } = props;
  const control = accountControls(accountId).check;
  const locale = useClockLocale();
  const [check, setCheck] = useState<AccountCheck>({ kind: "idle" });
  return (
    <div className="meridian-settings-page__state">
      <button
        {...settingsControlAnchor(control)}
        type="button"
        className="meridian-clickable-word"
        disabled={check.kind === "checking"}
        onClick={() => {
          setCheck({ kind: "checking" });
          probe({ accountId }).then(
            (reply) => {
              setCheck({ kind: "checked", reply });
              onChecked();
            },
            (error: unknown) => {
              setCheck({
                kind: "refused",
                refusal: coerceToRefusal(error, ACCOUNT_CHECK_REFUSAL_ORIGIN, "check-failed"),
              });
            },
          );
        }}
      >
        {check.kind === "checking" ? "Checking…" : control.label}
      </button>
      {check.kind === "checked" ? (
        <AnnouncedLine
          element="p"
          words={
            check.reply.heldUntil === undefined
              ? CHECK_WORDS[check.reply.outcome]
              : `The provider asked us to wait until ${formatDateTime(check.reply.heldUntil, locale)}.`
          }
          politeness="polite"
        />
      ) : null}
      {check.kind === "refused" ? (
        // No live role: the refusal announces itself through the app's announcer.
        <p className="meridian-settings-page__state meridian-settings-page__state--failed">
          <InlineRefusal {...check.refusal} />
        </p>
      ) : null}
    </div>
  );
}

/** Where one press of `Check now` has got to. */
type AccountCheck =
  | { readonly kind: "idle" }
  | { readonly kind: "checking" }
  | { readonly kind: "checked"; readonly reply: ProviderAccountProbeResponse }
  | { readonly kind: "refused"; readonly refusal: Refusal };
