// Which provider accounts a view lists, and the label it lists each under, worded from the
// account's provider's section in the service's provider list. An account still signing in that
// its provider has not named yet has no label, so it has no row until its sign-in ends.

import type { AgentProviderBinding } from "@ai-sidekicks/contracts/agent/definition";
import { accountLabel } from "@ai-sidekicks/contracts/provider/account/label";
import type {
  BillingMode,
  CredentialGeneration,
  ProviderAccount,
  ProviderAccountId,
  ProviderAccountListResponse,
  ProviderReadinessState,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { SWITCH_REMOVED_ACCOUNT_LABEL } from "@ai-sidekicks/contracts/transcript/search";

/** How a cost was paid, beside the account figure and each share of the total. */
export const SPEND_MODE_WORDS: Readonly<Record<BillingMode, string>> = {
  subscription: "on the plan",
  metered: "metered",
  unknown: "billing not set",
};

/** A provider account as a view lists it, with the label every surface names it by. */
export type ListedProviderAccount = ProviderAccount & { readonly label: string };

/**
 * What the account registry says about the account a cost was paid from: not read yet, read
 * without it because it was removed, carrying it with no name its provider reported yet, or
 * carrying it with the label it is named by.
 */
export type PayerReading =
  | { readonly kind: "unread" }
  | { readonly kind: "removed" }
  | { readonly kind: "unnamed" }
  | { readonly kind: "named"; readonly label: string };

/** The account facts that can change a provider's catalog or settings. */
export interface CatalogAccount {
  readonly provider: ProviderId;
  readonly accountId: ProviderAccountId | undefined;
  readonly state: ProviderReadinessState;
  readonly credentialGeneration: CredentialGeneration | undefined;
  readonly needsLogin: boolean;
}

/**
 * `account` as a view lists it, or `undefined` while its provider has not named it. `section` is
 * the account's provider's section, whose name and plan words the label is worded in.
 */
export function listedAccount(
  account: ProviderAccount,
  section: ProviderSection,
): ListedProviderAccount | undefined {
  const label = accountLabel(account, section.name, section.planWords);
  return label === undefined ? undefined : { ...account, label };
}

/** Only the lead's provider can have a pinned account. The rest follow their current accounts. */
export function accountIdentity(
  registry: ProviderAccountListResponse,
  binding?: AgentProviderBinding,
): readonly CatalogAccount[] {
  return registry.readiness.map(({ provider, resolvedAccountId, state }) => {
    const pin = binding?.providerName === provider ? binding.providerAccountId : null;
    const id = pin ?? resolvedAccountId;
    const account = registry.accounts.find(
      (row) =>
        row.provider === provider && (id === undefined ? row.isDefault : row.accountId === id),
    );
    const readiness = pin === null ? state : (account?.healthState ?? "noAccount");
    return {
      provider,
      accountId: id ?? account?.accountId,
      state: readiness,
      credentialGeneration: account?.credentialGeneration,
      needsLogin:
        readiness === "noAccount" || readiness === "reauthRequired" || readiness === "homeMissing",
    };
  });
}

/**
 * What `accounts`, the registry as read or `undefined` before the read, says about the account
 * `providerAccountId` names, its label worded from its provider's section in `sections`. A payer
 * whose provider the sections lack, one no installed driver serves, has no name to word.
 */
export function readPayer(
  accounts: readonly ProviderAccount[] | undefined,
  sections: readonly ProviderSection[],
  providerAccountId: string,
): PayerReading {
  if (accounts === undefined) {
    return { kind: "unread" };
  }
  const payer = accounts.find((account) => account.accountId === providerAccountId);
  if (payer === undefined) {
    return { kind: "removed" };
  }
  const section = sections.find((held) => held.provider === payer.provider);
  const listed = section === undefined ? undefined : listedAccount(payer, section);
  return listed === undefined ? { kind: "unnamed" } : { kind: "named", label: listed.label };
}

/** No account id is substituted for an account missing from the registry. */
export function payerWords(payer: PayerReading): string | undefined {
  return payer.kind === "removed"
    ? SWITCH_REMOVED_ACCOUNT_LABEL
    : payer.kind === "named"
      ? payer.label
      : undefined;
}
