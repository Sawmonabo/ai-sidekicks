import { createContext } from "react";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import { SingleEntryRegistry } from "#renderer/lib/single-entry-registry.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PaneContext } from "../panes/context.js";

/** A conversation's dispatch roots. An activity group supplies its own heading and fold. */
export interface ChildDispatchProps {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly sessionStore: SessionStore;
  readonly foldStore: SessionStore;
  readonly links: readonly ChildRunLink[];
  readonly childRunIds: readonly string[];
  readonly disclosure: { readonly isOpen: boolean; readonly onToggle: () => void } | undefined;
}

type DispatchRenderer = (props: ChildDispatchProps) => React.ReactNode;

/** Read-only conversations keep their dispatches when the session has no pane layout. */
export const ChildNavigationContext: React.Context<boolean> = createContext(true);

/** The same child rows as the pane, grouped under their dispatch in the transcript. */
export const childDispatches: SingleEntryRegistry<DispatchRenderer> = new SingleEntryRegistry(
  "child dispatches",
  "one tree draws a dispatch and all of its descendants",
);

/** One child's own log and queue. The pane's session holds its parent's controls and stream. */
export interface ChildConversationProps {
  readonly context: PaneContext;
  readonly child: ChildRunLink;
  readonly isFocused: boolean;
  readonly sessionStore: SessionStore;
  /** The tree still offers this child as a stop target, including a held helper. */
  readonly isStopTarget?: boolean;
  /** Descendants still active after this child was interrupted. */
  readonly liveChildren?: number;
  /** A steer was accepted onto this child's queue. */
  readonly onSteerQueued?: (() => void) | undefined;
  readonly messageAnchorCursor?: string | undefined;
  /** The displayed page ends before this child's newest activity. */
  readonly hasLaterChildPage?: boolean;
  readonly readChildPage?: (afterCursor: EventCursor) => void;
}

type ChildRenderer = (props: ChildConversationProps) => React.ReactNode;

/** The transcript feature draws a child's conversation with its usual row renderer. */
export const childConversation: SingleEntryRegistry<ChildRenderer> = new SingleEntryRegistry(
  "child conversation",
  "one transcript draws each child's rows",
);

/** The composer feature owns each child's run controls and steer box. */
export const childControls: SingleEntryRegistry<ChildRenderer> = new SingleEntryRegistry(
  "child controls",
  "one composer handles the presses on each child",
);
