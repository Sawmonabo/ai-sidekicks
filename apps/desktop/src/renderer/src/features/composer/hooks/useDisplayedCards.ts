import { useContext, useLayoutEffect } from "react";
import type { AnswerCard } from "@ai-sidekicks/contracts/question";
import { ComposerAnswers } from "../card-answers.js";

/** Only displayed cards can leave a device receipt in this window. */
export function useDisplayedCards(
  site: Exclude<AnswerCard["kind"], "wait">,
  cards: readonly AnswerCard[],
) {
  const answers = useContext(ComposerAnswers);
  const screen = answers?.screen;
  useLayoutEffect(() => {
    screen?.display(site, cards);
  }, [screen, site, cards]);
  return { screen, receipt: answers?.receipts[site] };
}
