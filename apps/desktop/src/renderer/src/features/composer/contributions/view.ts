// The composer's claim on the composer registry. It is a call, not a module side effect, so
// importing the file (a test, a graph walk) never fills the registry and collides with the real
// owner; the composition calls it.

import { createElement } from "react";

import { draftConversation, registerComposer } from "#renderer/registries/composer/registry.js";
import { firstComposition, promoteDraft } from "../draft-line/send/first.js";
import { DraftComposer, MessageComposer } from "../Composer.js";
import { ComposerRestingSpace } from "../components/ComposerRestingSpace.js";

/** Fill the composer registry. The owner string appears in duplicate-claim errors. */
export function registerComposerView(): void {
  registerComposer("composer", {
    open: (props) => createElement(MessageComposer, props),
    promote: promoteDraft,
    draft: (props) => createElement(DraftComposer, props),
    draftMessages: (props) => {
      const composition = firstComposition(props);
      return composition === undefined
        ? null
        : draftConversation.renderer()?.(composition.messages);
    },
    resting: () => createElement(ComposerRestingSpace),
  });
}
