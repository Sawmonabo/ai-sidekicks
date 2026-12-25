import { isElement } from "@floating-ui/utils/dom";

/** The text a plan lets the reader quote, excluding its controls and provenance. */
export const PLAN_BODY_ATTRIBUTE = "data-plan-body";

/** A selection in one plan offers a quote. A range crossing its edge belongs to the feed. */
export function selectedPlanBody(range: Range): Element | undefined {
  const common = range.commonAncestorContainer;
  const element = isElement(common) ? common : common.parentElement;
  return element?.closest(`[${PLAN_BODY_ATTRIBUTE}]`) ?? undefined;
}
