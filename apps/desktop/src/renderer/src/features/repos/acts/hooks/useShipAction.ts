import { useEffect, useState } from "react";

import type {
  GitActFrame,
  GitActId,
  GitActionExecuteRequest,
  GitActionPreviewRequest,
  GitActionPreviewResponse,
} from "@ai-sidekicks/contracts/git/local";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { GIT_ACTION_STREAM } from "#shared/daemon/streams.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { REFRESH_DEBOUNCE_MS } from "#renderer/lib/reads/refresh/caps.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import {
  callDaemon,
  unwrapDaemonReply,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { ActController } from "../controller.js";
import { useActController } from "./useActController.js";

/** One button's preview, invalidated immediately when its draft changes. */
export function usePreview(
  bridge: PlatformBridge,
  context: object,
  request: GitActionPreviewRequest | undefined,
): {
  readonly preview: GitActionPreviewResponse | undefined;
  readonly failure: string | undefined;
  readonly retry: () => void;
} {
  const clock = useClock();
  const [revision, setRevision] = useState(0);
  type Reply = DaemonReply<GitActionPreviewResponse>;
  const { value } = useSubjectRead<Reply, Reply | undefined>(
    context,
    JSON.stringify(request),
    (_key, signal) => {
      if (request === undefined) return undefined;
      const read = () => callDaemon(bridge, "git.action.preview", request, { signal });
      if (!("formValues" in request)) return read();
      return new Promise<Reply>((resolve) => {
        const handle = clock.scheduleTimeout(() => resolve(read()), REFRESH_DEBOUNCE_MS);
        signal.addEventListener("abort", () => clock.cancel(handle), { once: true });
      });
    },
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  return {
    preview: value?.status === "served" ? value.value : undefined,
    failure:
      value?.status === "refused"
        ? actionFailure(value.refusal, "Couldn't load commands")
        : undefined,
    retry: () => setRevision((n) => n + 1),
  };
}

/** Execute once per press and follow the existing action on reconnect. */
export function useShipAction(
  bridge: PlatformBridge,
  sessionId: SessionId,
  settled: (success: boolean) => void,
): {
  readonly execute: (request: GitActionExecuteRequest) => void;
  readonly active: boolean;
  readonly frame: GitActFrame | undefined;
  readonly streamFailed: boolean;
  readonly error: string | undefined;
  readonly retry: (() => void) | undefined;
  readonly follow: () => void;
  readonly close: () => void;
} {
  const { controller, reading } = useActController(
    bridge,
    sessionId,
    () => new ActController<Started>({ label: "Git action" }),
  );
  const [frame, setFrame] = useState<GitActFrame>();
  const [streamFailed, setStreamFailed] = useState(false);
  const [revision, setRevision] = useState(0);
  const started = reading.status === "started" ? reading : undefined;
  const failure = reading.status === "refused" ? reading.refusal : undefined;
  const failed = frame?.commands.find((command) => command.state === "failed");
  useEffect(() => {
    if (started === undefined || failed !== undefined) return;
    const { actId } = started;
    return openReopeningSubscription<GitActFrame>({
      signal: bridge.transportReconnect,
      subject: GIT_ACTION_STREAM,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, ended) =>
        bridge.daemon.subscribe(GIT_ACTION_STREAM, { actId }, deliver, ended),
      onReopenRefusal: (refusal) => setStreamFailed(refusal !== undefined),
      onFrame: (progress) => {
        setFrame(progress);
        setStreamFailed(false);
        if (progress.commands.some((command) => command.state === "running")) return;
        const success = progress.commands.every((command) => command.state === "done");
        settled(success);
        if (success) {
          controller.clearAct();
          setFrame(undefined);
        }
      },
    });
  }, [bridge, controller, started, failed, settled, revision]);

  function execute(request: GitActionExecuteRequest): void {
    setFrame(undefined);
    setStreamFailed(false);
    void controller.act(
      async () => unwrapDaemonReply(await callDaemon(bridge, "git.action.execute", request)),
      ({ actId }) => ({ status: "started", actId, request }),
    );
  }

  return {
    execute,
    active: started !== undefined || reading.status === "sending",
    frame,
    streamFailed,
    error: failure === undefined ? undefined : actionFailure(failure),
    retry:
      started === undefined || failed?.retryable !== true
        ? undefined
        : () =>
            execute({
              ...started.request,
              retryFromCommand: { actId: started.actId, commandIndex: failed.index },
            }),
    follow: () => setRevision((n) => n + 1),
    close: () => {
      controller.clearAct();
      setFrame(undefined);
      setStreamFailed(false);
    },
  };
}

function actionFailure(refusal: ExtendedRefusal, fallback?: string): string {
  return refusal.code === "git.action.unavailable"
    ? refusal.detail
    : (fallback ?? refusalCause(refusal.code, refusal.reason, refusal.detail));
}

interface Started {
  readonly status: "started";
  readonly request: GitActionExecuteRequest;
  readonly actId: GitActId;
}
