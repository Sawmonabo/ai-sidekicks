// The lead's live run's controls in the palette, contributed while mounted. It alone follows where
// the composer is addressed and the session's runs, so an event the store takes re-renders this and
// not the composer around it; it draws nothing on screen.

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useMemo } from "react";

import { useComposerAddress } from "#renderer/features/composer/hooks/useComposerAddress.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useRunControlCommands } from "../hooks/useRunControlCommands.js";
import { useInterruptKeybinding } from "../hooks/useInterruptKeybinding.js";
import type { RunControlDispatchState } from "../hooks/useRunControlDispatch.js";
import { leadRunOf } from "../lead-run.js";

/** Contributes the lead's live run's controls to the palette, through the composer's dispatcher. */
export function LeadRunControlCommands(props: {
  readonly sessionStore: SessionStore;
  /** The one dispatcher `Send now` shares, so both hold one in-flight latch per control. */
  readonly dispatchState: RunControlDispatchState;
}): null {
  const target = useComposerAddress(props.sessionStore);
  const runs = useSessionPartition(props.sessionStore, "run");
  const run = useMemo(() => leadRunOf(target, runs), [target, runs]);
  const locked = useConversationLock() !== undefined;
  const interrupt = useRunControlCommands({ run, locked, dispatchState: props.dispatchState });
  useInterruptKeybinding("lead", props.sessionStore, interrupt);
  return null;
}
