import { useContext, useMemo, useState, useSyncExternalStore } from "react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";
import type { PushDrivenRead, PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { remoteConnectionWords } from "#renderer/store/window/main-process-state.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { AnswerAccess, type CardAccess, type CardBatch } from "../reading.js";

/** Keep the last card of this read through a lost link. The reconnect edge already refreshes
 * the underlying list. Only a reply on that connection can put the answers back. */
export function useCardReading<T>(
  bridge: PlatformBridge,
  frame: WindowStore | undefined,
  read: PushDrivenRead<CardBatch<T>> | undefined,
): CardReading<T> {
  const parent = useContext(AnswerAccess);
  const remote = useSyncExternalStore(
    frame?.readable.subscribe ?? idle,
    () => frame?.getState().mainProcessState.remote,
  );
  const machine = useMachineName(frame ? bridge : undefined);
  const state = read?.state;
  const batch = state?.kind === "loaded" ? state.value : undefined;
  const [held, keep] = useState<{ read: typeof read; batch: CardBatch<T> }>();
  if (remote && batch && batch !== held?.batch) keep({ read, batch });
  else if (held && (!remote || held.read !== read)) keep(undefined);
  const last = batch ?? (held?.read === read ? held?.batch : undefined);
  const connection = bridge.transportReconnect.connection;
  return useMemo<CardReading<T>>(() => {
    function unavailable(status: typeof remote, link: symbol): string | undefined {
      if (!frame || (!status && !bridge.remote)) return undefined;
      const checking = `Checking with ${machine}…`;
      if (!status || (bridge.remote && status.machineId !== bridge.remote.machineId))
        return checking;
      if (status.state !== "connected")
        return remoteConnectionWords(status.state, machine, "answer");
      return last?.connection === link ? undefined : checking;
    }
    const notice = parent?.notice ?? unavailable(remote, connection);
    const access: CardAccess = {
      notice,
      ...(bridge.desktop &&
        remote?.state === "machineBehind" &&
        remote.machineId === bridge.remote?.machineId && {
          approvalWait: `Waiting for approval on ${machine}`,
        }),
      current: () =>
        notice === undefined &&
        read !== undefined &&
        !read.isDisposed &&
        read.state === state &&
        batch !== undefined &&
        parent?.current() !== false &&
        unavailable(
          frame?.getState().mainProcessState.remote,
          bridge.transportReconnect.connection,
        ) === undefined,
    };
    if (state?.kind === "loaded") return { state: { ...state, value: state.value.result }, access };
    if (
      notice &&
      last &&
      !(
        remote?.state === "connected" &&
        state?.kind === "failed" &&
        state.retryStanding === "spent"
      )
    )
      return { state: { kind: "loaded", value: last.result }, access };
    return { state: state ?? { kind: "not-loaded" }, access };
  }, [batch, bridge, connection, frame, last, machine, parent, read, remote, state]);
}

interface CardReading<T> {
  readonly state: PushDrivenReadState<T>;
  readonly access: CardAccess;
}

function idle(): () => void {
  return () => undefined;
}
