import { useMemo } from "react";

import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import type { SubjectKey } from "#renderer/lib/subject-scoped/holder.js";
import { CONTROLLER_DISPOSAL } from "#renderer/lib/subject-scoped/disposal.js";
import type { TransportReconnectObservable } from "#renderer/lib/transport-reconnect.js";
import type { PushDrivenRead, PushDrivenReadState } from "../push-driven.js";
import { NO_TRIGGERING_EVENT_KINDS, type ReadTriggerTarget } from "../triggers.js";
import { usePushDrivenRead } from "./usePushDrivenRead.js";
import { useWindowReadTriggers } from "./useWindowReadTriggers.js";

/** A held read and the state it publishes; `read` is absent while nothing draws it. */
export interface WindowTriggeredReadHold<TValue> {
  readonly read: PushDrivenRead<TValue> | undefined;
  readonly state: PushDrivenReadState<TValue>;
}

/** A held read whose `open` always builds one, so `read` is always there. */
export interface AlwaysOpenWindowTriggeredReadHold<TValue> extends WindowTriggeredReadHold<TValue> {
  readonly read: PushDrivenRead<TValue>;
}

/**
 * Hold a read for this subject and key, refreshing it on mount, window focus and reconnect.
 * A hidden view can pause work while keeping its answer until the next visible refresh.
 * A live subscription can also stop following the window independently of the whole view.
 * An absent read holds no listeners and stays `not-loaded` until the subject or key changes.
 */
export function useWindowTriggeredRead<TValue>(
  transportReconnect: TransportReconnectObservable,
  subject: object,
  key: SubjectKey,
  open: () => PushDrivenRead<TValue>,
  followWindow?: boolean,
): AlwaysOpenWindowTriggeredReadHold<TValue>;
/** The same hold where `open` may answer `undefined`, and `read` is then absent. */
export function useWindowTriggeredRead<TValue>(
  transportReconnect: TransportReconnectObservable,
  subject: object,
  key: SubjectKey,
  open: () => PushDrivenRead<TValue> | undefined,
  followWindow?: boolean,
): WindowTriggeredReadHold<TValue>;
export function useWindowTriggeredRead<TValue>(
  transportReconnect: TransportReconnectObservable,
  subject: object,
  key: SubjectKey,
  open: () => PushDrivenRead<TValue> | undefined,
  followWindow = true,
): WindowTriggeredReadHold<TValue> {
  const { value: read } = useSubjectScopedResource<PushDrivenRead<TValue> | undefined>(
    subject,
    key,
    open,
    CONTROLLER_DISPOSAL,
  );
  const triggerTarget = useMemo<ReadTriggerTarget | undefined>(
    () =>
      read === undefined
        ? undefined
        : {
            triggeringEventKinds: NO_TRIGGERING_EVENT_KINDS,
            setPaused: (paused) => read.setPaused(paused),
            requestRead: (reason) => read.refresh(reason),
          },
    [read],
  );
  useWindowReadTriggers(followWindow ? triggerTarget : undefined, transportReconnect);
  return { read, state: usePushDrivenRead(read) };
}
