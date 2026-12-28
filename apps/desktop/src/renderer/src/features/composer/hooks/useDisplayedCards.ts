import { useContext, useLayoutEffect } from "react";
import type { AnswerCard } from "@ai-sidekicks/contracts/question";
import { ComposerAnswers, type ComposerAnswerState } from "../card-answers.js";

/** Only displayed cards can leave a device receipt in this window. */
export function useDisplayedCards(
  site: Site,
  cards: readonly AnswerCard[],
): {
  readonly screen: Pick<ComposerAnswerState["screen"], "press"> | undefined;
  readonly receipt: ComposerAnswerState["receipts"][Site];
} {
  const answers = useContext(ComposerAnswers);
  const screen = answers?.screen;
  useLayoutEffect(() => {
    screen?.display(site, cards);
  }, [screen, site, cards]);
  return { screen, receipt: answers?.receipts[site] };
}

type Site = keyof ComposerAnswerState["receipts"];
