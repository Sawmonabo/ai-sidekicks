// An account-plane refusal, and the one place a person can do something about it.
//
// The refusal is never suppressed: it renders first through the inline shape in its code's words,
// and whatever this adds comes after it and is about navigation. The handoff opens the settings
// section where the act lives; it runs no sign-in command, renders no credential-home path and
// re-derives no eligibility. It fires on a refusal that already happened, so a run that would
// have been admitted is never interrupted by an offer.

import "./AccountPlaneRefusal.css";

import type { ProviderCredentialRemedy } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ReactNode } from "react";

import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { type SettingsPageId } from "#renderer/routing/settings-page-ids.js";
import { SETTINGS_PAGE_LABELS } from "../../labels.js";
import { accountPlaneHandoffFor } from "../account-plane-handoff.js";
import { ACCOUNT_PLANE_REMEDY_SENTENCES } from "#renderer/lib/provider-accounts/sentences.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";

/** A refusal line plus, where a console act answers it, a handoff to the settings section. */
export function AccountPlaneRefusal(props: {
  readonly refusal: ExtendedRefusal;
  /** The provider the refused request was about, which the remedy sentence names. */
  readonly provider: ProviderId;
  /**
   * The remedy the refusal's own data named, read from it at the wire boundary. A refused account
   * move carries the account's own; a code routed by it offers no handoff without one.
   */
  readonly carriedRemedy?: ProviderCredentialRemedy | undefined;
  /**
   * Opens the settings section the handoff names. Absent where the refusal renders on that very
   * section, which `currentSection` then names.
   */
  readonly openPage?: ((section: SettingsPageId) => void) | undefined;
  /**
   * The section this refusal is rendered on, if any, so the handoff never offers to open the
   * page a person is already reading. Its control is already there.
   */
  readonly currentSection?: SettingsPageId | undefined;
}): ReactNode {
  const handoff = accountPlaneHandoffFor(props.refusal.code, props.carriedRemedy);
  const { openPage } = props;
  const providerName = useProviderName(props.provider);
  const isAlreadyThere = handoff !== undefined && handoff.section === props.currentSection;
  const remedySentence =
    handoff === undefined || isAlreadyThere
      ? undefined
      : ACCOUNT_PLANE_REMEDY_SENTENCES[handoff.remedyKind](providerName);
  return (
    <>
      {/* The remedy is read out after the reason, as it is drawn; its button is not. */}
      <InlineRefusal
        code={props.refusal.code}
        detail={props.refusal.detail}
        providerFailureDetail={props.refusal.providerFailureDetail}
        attempt={props.refusal}
        remedyWords={remedySentence}
      />
      {handoff === undefined || isAlreadyThere ? null : (
        <p className="meridian-account-handoff">
          {remedySentence !== undefined && (
            <span className="meridian-account-handoff__sentence">{remedySentence}</span>
          )}
          {openPage === undefined ? null : (
            <button
              type="button"
              className="meridian-account-handoff__action"
              onClick={() => {
                openPage(handoff.section);
              }}
            >
              Open {SETTINGS_PAGE_LABELS[handoff.section]}
            </button>
          )}
        </p>
      )}
    </>
  );
}
