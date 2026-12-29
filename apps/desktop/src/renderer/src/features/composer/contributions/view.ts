// The composer's claim on the composer registry. It is a call, not a module side effect, so
// importing the file (a test, a graph walk) never fills the registry and collides with the real
// owner; the composition calls it.

import { createElement, type ComponentType } from "react";

import {
  draftConversation,
  registerComposer,
  scratchControls,
  type ScratchControlProps,
} from "#renderer/registries/composer/registry.js";
import { ConvertToProjectForm } from "../strip/components/ConvertToProjectForm.js";
import { ApprovalProvider } from "../approval/components/PendingApprovals.js";
import { QuestionOptions } from "../question-card/QueuedQuestions.js";
import { QuestionProvider, SessionPrompts } from "../question-card/SessionQuestions.js";
import { childControls } from "#renderer/registries/transcript/child.js";
import { ChildControls } from "../steer/components/ChildControls.js";
import { composerDraftKey } from "../draft-line/draft-key.js";
import { draftLineIn } from "../draft-line/caret.js";
import { sessionComposition } from "../hooks/useHeldDraft.js";
import { DetachedInterrupt } from "../components/LeadWorkingLine.js";
import { goalCommand } from "../command-list/goal.js";
import { blockedSecondaryCommand } from "../command-list/console/recognizer.js";
import { firstComposition, promoteDraft } from "../draft-line/send/first.js";
import { DraftComposer, MessageComposer } from "../Composer.js";
import { ComposerRestingSpace } from "../components/ComposerRestingSpace.js";

/** Fill the composer registry. The owner string appears in duplicate-claim errors. */
export function registerComposerView(
  runningCommands: ComponentType<
    Pick<ScratchControlProps, "bridge" | "sessionStore"> & { readonly children: React.ReactNode }
  >,
): void {
  scratchControls.register({
    owner: "composer",
    render: {
      open: (props) =>
        createElement(runningCommands, {
          key: props.sessionStore.sessionId,
          bridge: props.bridge,
          sessionStore: props.sessionStore,
          children: createElement(MessageComposer, { ...props, scratch: props }),
        }),
      command: (bridge, session, agent, line, provider, selection) => {
        const refusal = blockedSecondaryCommand(
          line,
          provider,
          "This command isn’t available in Try it",
        );
        if (refusal) return () => Promise.resolve({ status: "refused" as const, refusal });
        return goalCommand(bridge, session, agent, line, provider, selection);
      },
    },
  });
  childControls.register({
    owner: "composer",
    render: (props) => createElement(ChildControls, props),
  });
  registerComposer("composer", {
    draftLineIn,
    approvals: QuestionProvider,
    detachedApprovals: ApprovalProvider,
    convert: ConvertToProjectForm,
    pending: SessionPrompts,
    questionOptions: QuestionOptions,
    open: (props) => createElement(MessageComposer, props),
    detachedInterrupt: DetachedInterrupt,
    draftKey: composerDraftKey,
    prepareDraft: sessionComposition,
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
