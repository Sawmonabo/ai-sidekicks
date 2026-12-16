import { createElement, lazy, Suspense } from "react";
import { draftConversation } from "#renderer/registries/composer/registry.js";
import { type PaneRegistry } from "#renderer/registries/panes/registry.js";
import { childConversation } from "#renderer/registries/transcript/child.js";
import { TRANSCRIPT_OWNER } from "./screens.js";

const ChildConversation = lazy(async () => ({
  default: (await import("./pane-body.js")).ChildTranscript,
}));

const DraftConversation = lazy(async () => ({
  default: (await import("../queue/components/DraftConversation.js")).DraftConversation,
}));

/**
 * Claim the pane layout's `transcript` kind. The body mounts with no close handler: closing is
 * the pane layout's act and reaches the chrome through the host context, and a control nobody
 * can perform is left out rather than drawn disabled.
 */
export function registerTranscriptPanes(registry: PaneRegistry): void {
  childConversation.register({
    owner: TRANSCRIPT_OWNER,
    render: (props) =>
      createElement(Suspense, { fallback: null }, createElement(ChildConversation, props)),
  });
  draftConversation.register({
    owner: TRANSCRIPT_OWNER,
    render: (messages) =>
      createElement(Suspense, { fallback: null }, createElement(DraftConversation, { messages })),
  });
  registry.register({
    kind: "transcript",
    owner: TRANSCRIPT_OWNER,
    // Loader-backed: the pane is reached by opening a session, so its chunk loads on demand.
    // The specifier sits here so the chunk boundary shows where the claim is made; the pane
    // layout's reserved chrome stands in while the module is in flight.
    body: () => import("./pane-body.js"),
  });
}
