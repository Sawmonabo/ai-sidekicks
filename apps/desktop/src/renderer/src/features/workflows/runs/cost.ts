// The daemon sums the original amounts for each payer, each billing mode and the whole
// receipt. A request contributes either its price or its exact tokens until a price arrives.

import type { WorkflowCost, WorkflowSpend } from "@ai-sidekicks/contracts/workflow/run/step/record";

import {
  payerWords,
  SPEND_MODE_WORDS,
  type PayerReading,
} from "#renderer/lib/provider-accounts/listing.js";
import { BILLING_MODE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { formatCount, formatUsdMicros } from "#renderer/lib/wire/figures.js";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";

/** The total so far, with the share of each billing mode when several contributed. */
export function costFigures(
  cost: WorkflowCost | undefined,
  payerOf?: (providerAccountId: string) => PayerReading,
): readonly FigureSentencePart[] {
  if (cost === undefined) return [formatUsdMicros(0)];
  const parts: FigureSentencePart[] = [];
  if (cost.modes.length > 1) parts.push(...figures(cost.total));
  for (const mode of cost.modes) {
    if (parts.length > 0) parts.push(" · ");
    const label =
      mode.billingMode === "unknown"
        ? BILLING_MODE_WORDS.unknown
        : SPEND_MODE_WORDS[mode.billingMode];
    parts.push(...figures(mode.total), ` ${label}`);
    if (payerOf === undefined) continue;
    for (const payer of mode.payers) {
      const name = payerWords(payerOf(payer.providerAccountId));
      if (name === undefined) continue;
      parts.push(` · ${name}`);
      if (mode.payers.length > 1) parts.push(" ", ...figures(payer.spend));
    }
  }
  return parts;
}

function figures(spend: WorkflowSpend): readonly FigureSentencePart[] {
  const parts: FigureSentencePart[] = [];
  if (spend.usdMicros !== null) parts.push({ wire: formatUsdMicros(spend.usdMicros) });
  if (spend.unpricedTokens !== null) {
    if (parts.length > 0) parts.push(" + ");
    parts.push(
      { wire: formatCount(spend.unpricedTokens) },
      spend.unpricedTokens === 1 ? " token" : " tokens",
    );
  }
  return parts;
}
