import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { QuestionAskedPayload } from "@ai-sidekicks/contracts/question";
import type {
  AgentQueueItemCreateResponse,
  FirstSendDestination,
} from "@ai-sidekicks/contracts/run/queue";
// The session screen mounts the composer and the composer feature fills it; neither imports
// the other. An empty registry renders nothing. The props are a typed contract because the send
// router needs the addressed target and run state from the session store and the route. Until the
// session's store opens, the screen mounts the composer's resting space instead, which needs no
// session, so the conversation above it is already at the height it keeps.

import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionCompactionBound } from "@ai-sidekicks/contracts/session/inspector";
import type { Clock } from "#renderer/lib/clock.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { type WindowStore } from "#renderer/store/window/store.js";
import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import { type DraftStore } from "#renderer/store/drafts.js";
import { type AppRoute } from "#renderer/routing/routes.js";
import { SingleEntryRegistry } from "#renderer/lib/single-entry-registry.js";

/** Open the exact waiting child, and offer answers only for the child on screen. */
export interface DetachedApprovalTarget {
  readonly runId: RunId | undefined;
  readonly open: (runId: RunId) => void;
}

/** The command the session menu opens and the palette lists to send one cloud message. */
export const CLOUD_SEND_COMMAND_ID = "session.sendToCloud";

/** What the session screen hands the composer on every render. */
export interface ComposerProps {
  readonly waitForProject?: () => Promise<DaemonReply<undefined>>;
  /** The session the composer is addressed within. */
  readonly sessionStore: SessionStore;
  readonly bridge: PlatformBridge;
  /** The window that opens sessions and panes from the composer. */
  readonly frameStore: WindowStore;
  /** Where the unsent message body lives; drafts stay out of durable storage. */
  readonly draftStore: DraftStore;
  readonly route: AppRoute;
}

/** The composer body; returns a node so the mount can render it directly. */
export type ComposerRenderer = (props: ComposerProps) => React.ReactNode;

/** The view that owns a new session's unsent draft and first message. */
export interface DraftView {
  readonly draftStore: DraftStore;
  readonly draftId: string;
}

/** The picked destination and lead controls before the session exists. */
export interface DraftComposerProps
  extends DraftView, Omit<ComposerProps, "sessionStore" | "draftStore" | "waitForProject"> {
  readonly projectName: string | undefined;
  readonly projectId: string | undefined;
  readonly providerName: ProviderId | undefined;
  /** An explicit clone may start while its first message is still being written. */
  readonly isStartingSession?: boolean;
  /** A draft without a provider can open the model and sign-in choices on send. */
  readonly chooseModel?: (() => void) | undefined;
  readonly controls: React.ReactNode;
  readonly compaction: SessionCompactionBound | undefined;
  /** Promote the message into the store before navigating. Only a served start permits delivery. */
  readonly start:
    | ((
        promote: (store: SessionStore, agentId: AgentId, provider: ProviderId) => void,
      ) => Promise<DaemonReply<FirstSendDestination | undefined>>)
    | undefined;
}

/** What the composer feature fills the registry with. */
export interface ComposerRenderers {
  /** The message field of this view, never a search or question input. */
  readonly draftLineIn: (region: HTMLElement) => HTMLTextAreaElement | null;
  /** Share approvals and questions across the session once its store opens. */
  readonly approvals: (props: {
    readonly bridge: PlatformBridge;
    readonly frameStore: WindowStore;
    readonly sessionStore: SessionStore | undefined;
    readonly children: React.ReactNode;
  }) => React.JSX.Element;
  /** A separate Sidekicks window has no lead composer to host the active approval. */
  readonly detachedApprovals: (props: {
    readonly bridge: PlatformBridge;
    readonly frameStore: WindowStore;
    readonly sessionStore: SessionStore;
    readonly sessionId: SessionId;
    readonly detachedChild: DetachedApprovalTarget;
    readonly children: React.ReactNode;
  }) => React.JSX.Element;
  /** Session questions and approvals in a workflow session with no chat composer. */
  readonly pending: () => React.ReactNode;
  /** A question in a running conversation is answered as an ordinary message. */
  readonly questionOptions: (props: {
    readonly asked: QuestionAskedPayload;
    readonly pickedLabels: readonly string[] | undefined;
  }) => React.JSX.Element;
  /** The same conversion form for a chat in the strip and in the session list. */
  readonly convert: (props: {
    readonly bridge: PlatformBridge;
    readonly sessionId: SessionId;
    readonly initialPath?: string;
    readonly onClose: () => void;
  }) => React.JSX.Element;
  /** The composer over an open session. */
  readonly open: ComposerRenderer;
  /** A detached pane can be the only open view that can interrupt this session. */
  readonly detachedInterrupt: React.ComponentType<Pick<ComposerProps, "bridge" | "sessionStore">>;
  /** The editable box before the session exists. */
  readonly draft: (props: DraftComposerProps) => React.ReactNode;
  /** Identify the in-memory message to discard when a session is purged. */
  readonly draftKey: (sessionId: string) => string;
  /** An independently restored pane can hand work to a draft before its first view opens. */
  readonly prepareDraft: (
    bridge: PlatformBridge,
    sessionStore: SessionStore,
    draftStore: DraftStore,
    clock: Clock,
  ) => void;
  /** Transfer a draft to a newly created session before its first send. */
  readonly promote: (
    view: DraftView,
    bridge: PlatformBridge,
    sessionStore: SessionStore,
    clock: Clock,
  ) => void;
  /** The first press and any start failure in the draft's conversation. */
  readonly draftMessages: (props: DraftView) => React.ReactNode;
  /** The box the composer takes at rest with nothing drawn in it, for before the session opens. */
  readonly resting: () => React.ReactNode;
}

const composerRegistry = new SingleEntryRegistry<ComposerRenderers>(
  "composer",
  "the session view mounts one composer; a second owner " +
    "would make which one renders depend on import order",
);

/** Fills the registry. A second owner is refused; the same owner replaces its body. */
export function registerComposer(owner: string, render: ComposerRenderers): void {
  composerRegistry.register({ owner, render });
}

/** The composer's bodies, or `undefined` while the registry is empty. */
export function findComposerRenderers(): ComposerRenderers | undefined {
  return composerRegistry.renderer();
}

/** The transcript owns the conversation above an unsent session's composer. */
export const draftConversation: SingleEntryRegistry<(messages: SentMessages) => React.ReactNode> =
  new SingleEntryRegistry("draft conversation", "one transcript draws the first press");

/** The editor hands the scratch conversation to the lead's approval and run controls. */
export interface ScratchControlProps extends ComposerProps {
  readonly interrupt: React.RefObject<(() => void) | undefined>;
  readonly item: AgentQueueItemCreateResponse | undefined;
  readonly renderAction: (running: boolean) => React.ReactNode;
  readonly prompt: React.ReactNode;
  readonly conversation: React.ReactNode;
}

/** A scratch chat uses the same run controls and protects commands before queuing text. */
export const scratchControls: SingleEntryRegistry<{
  readonly open: (props: ScratchControlProps) => React.ReactNode;
  readonly command: (
    bridge: PlatformBridge,
    session: SessionStore,
    agentId: AgentId,
    line: string,
    provider: ProviderSection | undefined,
    selection: {
      readonly providerId: ProviderId;
      readonly firstSend: FirstSendDestination | undefined;
    },
  ) => (() => Promise<DaemonReply<unknown>>) | undefined;
}> = new SingleEntryRegistry("scratch controls", "one composer controls a scratch turn");
