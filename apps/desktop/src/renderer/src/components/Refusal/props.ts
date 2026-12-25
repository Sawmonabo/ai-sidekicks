// A control keeps its own eligibility and action. Its refusal sits beside it or on a strip
// with a retry once the read has exhausted its automatic attempts. A pane using a banner
// owns its lifetime. The wire code is available as data-refusal-code for diagnostics.

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { RefusalExtensions } from "#renderer/lib/refusal/extensions.js";

/** Shared presentation fields. A refusal's origin belongs to diagnostics. */
export interface RefusalProps extends Pick<Refusal, "code" | "detail"> {
  /** Which of the code's listed reasons applies, read as words after the code's. */
  readonly reason?: RefusalExtensions["reason"];
  /** The person's next move, when one exists. */
  readonly action?: React.ReactNode;
}
