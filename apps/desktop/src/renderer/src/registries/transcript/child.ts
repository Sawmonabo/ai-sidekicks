import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import { SingleEntryRegistry } from "#renderer/lib/single-entry-registry.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PaneContext } from "../panes/context.js";

/** One child's own log and queue. The pane's session holds its parent's controls and stream. */
export interface ChildConversationProps {
  readonly context: PaneContext;
  readonly child: ChildRunLink;
  readonly isFocused: boolean;
  readonly sessionStore: SessionStore;
  readonly messageAnchorCursor?: string | undefined;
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
