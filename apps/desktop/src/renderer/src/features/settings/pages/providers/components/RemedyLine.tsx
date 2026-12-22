import type {
  ProviderAccount,
  ProviderRemedy,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ReactNode } from "react";

import type { SecretsPlace } from "../secrets-place.js";
import type { ProviderAccountProbeCall, ProviderAccountRegisterCall } from "../sign-in/flow.js";
import { AccountCheckNow } from "./Account/AccountCheckNow.js";
import { TokenResupplyForm } from "./Token/TokenResupplyForm.js";

/** Draw the remedy the service chose for the account, including a missing home. */
export function RemedyLine(props: {
  readonly remedy: ProviderRemedy;
  readonly signIn: ReactNode;
  /** The account a token remedy names, as the registry carries it, where it carries it. */
  readonly remedyAccount: ProviderAccount | undefined;
  readonly register: ProviderAccountRegisterCall;
  /** Asks for a fresh registry read once a fresh token is stored or the account was checked. */
  readonly requestRegistryRead: () => void;
  readonly onTokenStored: (account: ProviderAccount) => void;
  readonly probe: ProviderAccountProbeCall;
  /** Where the service keeps a pasted token, which the token field names. */
  readonly secretsPlace: SecretsPlace | undefined;
}): ReactNode {
  const { remedy } = props;
  if (remedy.kind === "pasteToken") {
    return (
      <div className="meridian-settings-page__state">
        {props.remedyAccount === undefined ? null : (
          <TokenResupplyForm
            key={props.remedyAccount.accountId}
            account={props.remedyAccount}
            register={props.register}
            secretsPlace={props.secretsPlace}
            onTokenStored={props.onTokenStored}
          />
        )}
      </div>
    );
  }
  if (remedy.kind === "lookAgain") {
    return (
      <div className="meridian-settings-page__state">
        <AccountCheckNow
          key={remedy.accountId}
          accountId={remedy.accountId}
          probe={props.probe}
          onChecked={props.requestRegistryRead}
        />
      </div>
    );
  }
  return remedy.kind === "signIn" ? props.signIn : null;
}
