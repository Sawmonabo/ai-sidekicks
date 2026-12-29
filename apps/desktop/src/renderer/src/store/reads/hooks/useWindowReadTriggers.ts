import { useContext, useEffect, useLayoutEffect } from "react";

import { requestReadOnWindowFocus, type ReadTriggerTarget } from "../triggers.js";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { TransportReconnectObservable } from "#renderer/lib/transport-reconnect.js";

/**
 * Follow the window's three triggers only while a reader is open.
 *
 * A machine-scoped reading (the provider accounts, declared driver capabilities, this
 * machine's health) holds no session, so no session's transcript bears on it.
 *
 * The transport signal is required: the session store's repair edge was the console's only
 * reconnect producer, so a session-less reading would stay on screen through a wire outage with
 * nothing saying it was old. Required rather than optional so a reading added later cannot ship
 * with two of the three. The signal emits on an edge, so a reading whose transport never went
 * away pays nothing for it.
 */
export function useWindowReadTriggers(
  target: ReadTriggerTarget | undefined,
  transportReconnect: TransportReconnectObservable,
): void {
  const ownerWindow = useOwnerWindow();
  const visible = useContext(ReadVisibilityContext);
  const reader = visible ? target : undefined;
  useLayoutEffect(() => {
    target?.setPaused?.(!visible);
  }, [target, visible]);
  useEffect(() => {
    // In an effect, not the render body: a discarded render would otherwise call the wire for a
    // view nobody saw.
    reader?.requestRead("subscribe");
  }, [reader]);

  useEffect(() => {
    if (reader === undefined) return;
    return requestReadOnWindowFocus(reader, ownerWindow);
  }, [reader, ownerWindow]);

  useEffect(() => {
    if (reader === undefined) return;
    return transportReconnect.subscribe(() => {
      reader.requestRead("reconnect");
    });
  }, [reader, transportReconnect]);
}
