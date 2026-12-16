// A run's or a step's cost as the screen reads it: the cost itself in the one money format, and
// the account that paid. A run or step that spent nothing reads `$0.00` and names no account. The
// daemon sums a run's cost from its steps' stored amounts; nothing here adds figures. A cost the
// daemon sent is a wire figure; the `$0.00` of a run nothing was billed for is the app's own,
// since the daemon sends no cost for it.

import type { WorkflowCost } from "@ai-sidekicks/contracts/workflow/run/step/record";

import { payerWords, type PayerReading } from "#renderer/lib/provider-accounts/listing.js";
import { formatUsdMicros } from "#renderer/lib/wire/figures.js";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";

/** The cost alone, `$0.1865` or `$7.30`; a plain `$0.00` where nothing was spent. */
export function costFigure(cost: WorkflowCost | undefined): FigureSentencePart {
  const amount = formatUsdMicros(cost?.usdMicros ?? 0);
  return cost === undefined ? amount : { wire: amount };
}

/**
 * The cost and the account that paid, `$7.30 · sam@example.com · Max`, or `$7.30 · Removed
 * account` for a payer the read registry no longer carries. Never the account's id: before the
 * registry is read, and while the payer has no name, it is the cost alone.
 */
export function costWithPayer(
  cost: WorkflowCost | undefined,
  payerOf: (providerAccountId: string) => PayerReading,
): readonly FigureSentencePart[] {
  if (cost === undefined) {
    return [costFigure(undefined)];
  }
  const payer = payerOf(cost.providerAccountId);
  const name = payerWords(payer);
  return name === undefined ? [costFigure(cost)] : [costFigure(cost), ` · ${name}`];
}
