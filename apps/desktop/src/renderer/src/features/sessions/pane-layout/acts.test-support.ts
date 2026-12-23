import { vi, type Mock } from "vitest";

import type { PaneLayoutActs } from "./acts.js";

/** A fresh set of spying acts. */
export function createSpyingPaneLayoutActs(): SpyingPaneLayoutActs {
  return {
    focusNextPane: vi.fn<() => void>(),
    focusPreviousPane: vi.fn<() => void>(),
    closeFocusedPane: vi.fn<() => void>(),
    moveFocusedPaneLeft: vi.fn<() => void>(),
    moveFocusedPaneRight: vi.fn<() => void>(),
    moveTerminalUp: vi.fn<() => void>(),
    moveTerminalDown: vi.fn<() => void>(),
    toggleAgents: vi.fn<() => void>(),
    toggleTerminal: vi.fn<() => void>(),
    toggleReview: vi.fn<() => void>(),
    openPreview: vi.fn<() => void>(),
    openInspector: vi.fn<() => void>(),
  };
}

/** One pane layout's acts, each a spy, so a case can say which layout performed. */
interface SpyingPaneLayoutActs extends PaneLayoutActs {
  readonly focusNextPane: Mock<() => void>;
  readonly focusPreviousPane: Mock<() => void>;
  readonly closeFocusedPane: Mock<() => void>;
  readonly moveFocusedPaneLeft: Mock<() => void>;
  readonly moveFocusedPaneRight: Mock<() => void>;
  readonly moveTerminalUp: Mock<() => void>;
  readonly moveTerminalDown: Mock<() => void>;
  readonly toggleAgents: Mock<() => void>;
  readonly toggleTerminal: Mock<() => void>;
  readonly toggleReview: Mock<() => void>;
  readonly openPreview: Mock<() => void>;
  readonly openInspector: Mock<() => void>;
}
