import type { GitDiffSummaryResponse } from "@ai-sidekicks/contracts/git/local";

/** One action shared by the session header, command palette and keyboard. */
export interface SessionPaneControl {
  readonly button?: React.RefObject<HTMLButtonElement | null>;
  readonly reason: string | undefined;
  /** Only a header press supplies its button. A command keeps its own opener. */
  readonly run: (opener?: HTMLButtonElement) => void;
}

/** The header button and the command share the same checkout and availability. */
export interface ReviewMenu extends SessionPaneControl {
  readonly summary: GitDiffSummaryResponse | undefined;
  readonly failure:
    | { readonly label: string; readonly retry: (() => void) | undefined }
    | undefined;
  readonly request: { readonly label: string; readonly open: () => void } | undefined;
}

/** A missing control has no target in this session. A disabled one explains how to enable it. */
export interface SessionPaneControls {
  readonly sessionId: string;
  readonly review: ReviewMenu | undefined;
  readonly preview: SessionPaneControl;
  readonly terminal: SessionPaneControl | undefined;
}
