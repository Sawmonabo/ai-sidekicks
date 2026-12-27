import type { SessionLimitKind } from "#renderer/lib/wire/limits.js";
import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { SessionCostReceipt } from "@ai-sidekicks/contracts/session/cost";
import { payerWords, readPayer } from "#renderer/lib/provider-accounts/listing.js";
import { formatCount, formatUsdMicros } from "#renderer/lib/wire/figures.js";

/** The service's order, labels and figures are also the plain lines on the clipboard. */
export interface CostLine {
  readonly name: string;
  readonly quantity?: string;
  readonly amount?: string;
  readonly heading?: boolean;
  readonly explanation?: string;
  readonly key: string;
}

/** The three bounds a person can change on the active session. */
export interface SessionLimit {
  readonly kind: SessionLimitKind;
  readonly name: string;
  readonly value: number | null;
  readonly label: string;
}

/** A missing model price leaves the row's dollars blank until the service has priced it. */
export function costLines(
  receipt: SessionCostReceipt,
  sections: readonly ProviderSection[],
  accounts: readonly ProviderAccount[] | undefined,
): CostLine[] {
  const lines: CostLine[] = [];
  for (const provider of receipt.providers) {
    const id = provider.providerName;
    const section = sections.find((candidate) => candidate.provider === id);
    lines.push({ name: section?.name ?? "Unavailable provider", heading: true, key: id });
    for (const row of provider.accounts) {
      const payer = readPayer(accounts, sections, row.providerAccountId);
      const name = payerWords(payer) ?? "Account";
      lines.push({
        name,
        quantity: formatCount(row.tokens),
        key: `${id}-${row.providerAccountId}`,
        ...(row.usdMicros === null ? {} : { amount: formatUsdMicros(row.usdMicros) }),
      });
    }
    const { voice } = provider;
    if (voice) {
      lines.push({
        name: "Voice",
        quantity: `${formatCount(voice.seconds / 60)} min`,
        key: `${id}-voice`,
        ...(voice.usdMicros === null ? {} : { amount: formatUsdMicros(voice.usdMicros) }),
      });
    }
    if (provider.accounts.length + (voice ? 1 : 0) > 1) {
      lines.push({
        name: "Subtotal",
        amount: formatUsdMicros(provider.subtotalUsdMicros),
        key: `${id}-subtotal`,
      });
    }
  }
  if (receipt.hasUnpricedPermissionChecks) {
    lines.push({
      name: "Unpriced requests",
      explanation: "Permission checks made while the cost feed was down.",
      key: "permission-checks",
    });
  }
  lines.push({
    name: "Total",
    amount: formatUsdMicros(receipt.sessionTotal.committedSpendUsdMicros),
    key: "total",
  });
  return lines;
}

/** The inspector shows the session override, without substituting a machine's default. */
export function sessionLimits(
  receipt: SessionCostReceipt,
  steps: number | undefined,
): SessionLimit[] {
  const { spendLimitUsdMicros, tokensPerRun } = receipt.sessionTotal;
  return [
    {
      kind: "steps",
      name: "Max steps",
      value: steps ?? null,
      label: steps === undefined ? "Unlimited" : formatCount(steps),
    },
    {
      kind: "spend",
      name: "Spend limit",
      value: spendLimitUsdMicros,
      label: spendLimitUsdMicros === null ? "Unlimited" : formatUsdMicros(spendLimitUsdMicros),
    },
    {
      kind: "tokens",
      name: "Tokens per run",
      value: tokensPerRun,
      label: tokensPerRun === null ? "Unlimited" : formatCount(tokensPerRun),
    },
  ];
}
