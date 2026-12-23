import {
  ChatArtifacts,
  useSessionArtifacts,
} from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** Hold the session's file list while the conversation is open, including when scrolled back. */
export function ChatArtifactList({
  session,
  frameStore,
  children,
}: {
  readonly session: SessionStore | undefined;
  readonly frameStore: WindowStore;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const list = useSessionArtifacts(session, frameStore);
  return <ChatArtifacts value={list}>{children}</ChatArtifacts>;
}
