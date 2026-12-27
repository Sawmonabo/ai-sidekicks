import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useCallback, useContext, useMemo, useRef, useState, useSyncExternalStore } from "react";
import type { CloudTaskAvailability, CloudWorkKind } from "@ai-sidekicks/contracts/cloud";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import {
  CLOUD_SEND_COMMAND_ID,
  type ComposerProps,
} from "#renderer/registries/composer/registry.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import { composerDraftKey } from "../../draft-line/draft-key.js";
import { blockedCommand } from "../../command-list/console/recognizer.js";
import type { ConsoleCommandPredicate } from "../../draft-line/send/resolutions.js";
import { requestComposerFocus } from "../../focus-requests.js";

/** Options for one message. Cancel and a successful send both return to the ordinary composer. */
export interface CloudMessage {
  readonly kind: CloudWorkKind;
  readonly attempts: number;
  readonly environment?: string;
}

/** The cloud control and the one draft submission its composer can run. */
export interface CloudSubmission {
  readonly options: CloudMessage | undefined;
  readonly setOptions: React.Dispatch<React.SetStateAction<CloudMessage | undefined>>;
  readonly send: () => Promise<void>;
  readonly busy: boolean;
  readonly failure: string | undefined;
  readonly cancel: () => void;
}

/** The menu and palette arm the same send. A rejected start leaves the words in the box. */
export function useCloudMessage(
  { bridge, sessionStore, draftStore }: ComposerProps,
  recognizeConsoleCommand: ConsoleCommandPredicate,
): CloudSubmission {
  const clock = useClock();
  const locked = useConversationLock() !== undefined;
  const { sessionId, composerRequests } = sessionStore;
  const sections = useContext(ProviderSectionsContext)?.state;
  const { state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    sections ?? bridge,
    sessionId,
    () =>
      new PushDrivenRead<CloudTaskAvailability>({
        clock,
        origin: "cloud-availability",
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(
              bridge,
              "cloud.task.availability.read",
              { sessionId: heldIdAsWireId(sessionId) },
              { signal },
            ),
          ),
        subscribe: (refresh) =>
          subscribeToSessionEventKinds(
            sessionStore,
            ["session.converted", "agent.providerBinding.changed"],
            refresh,
          ),
      }),
  );
  const edit = useSyncExternalStore(composerRequests.subscribe, composerRequests.editSnapshot);
  const [options, setOptions] = useState<CloudMessage>();
  const [failure, setFailure] = useState<string>();
  const [busy, setBusy] = useState(false);
  const sending = useRef(false);
  const commands = useMemo((): readonly CommandDefinition[] => {
    if (locked || edit !== undefined || state.kind !== "loaded" || state.value.state === "absent") {
      return [];
    }
    const available = state.value;
    return [
      {
        id: CLOUD_SEND_COMMAND_ID,
        title: "Send to the cloud…",
        group: "Session",
        when: WHEN_SESSION_ACTIVE,
        ...(available.state === "available"
          ? {}
          : {
              isUnavailable: true,
              description:
                available.state === "accountNotEntitled"
                  ? available.message
                  : "Cloud tasks need a GitHub remote.",
            }),
        run: () => {
          if (available.state === "available" && !sending.current) {
            setOptions({ kind: available.kind, attempts: 1 });
            setFailure(undefined);
            requestComposerFocus();
          }
        },
      },
    ];
  }, [locked, edit, state]);
  useRegisterCommands("session-cloud", commands);

  const send = useCallback(async (): Promise<void> => {
    if (
      locked ||
      options === undefined ||
      sending.current ||
      composerRequests.editSnapshot() !== undefined
    ) {
      return;
    }
    const key = composerDraftKey(sessionId);
    const prompt = draftStore.read(key)?.text ?? "";
    const refusal = blockedCommand(
      prompt,
      "Cancel the cloud message to use session controls",
      recognizeConsoleCommand,
    );
    if (refusal) {
      setFailure(refusal.detail);
      return;
    }
    if (prompt.trim().length === 0) {
      setFailure("Enter a message to send to the cloud");
      return;
    }
    if (options.kind === "task" && !options.environment?.trim()) {
      setFailure("Enter a cloud environment");
      return;
    }
    sending.current = true;
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "cloud.task.start", {
      sessionId: heldIdAsWireId(sessionId),
      prompt,
      ...(options.kind === "task"
        ? {
            attempts: options.attempts,
            ...(options.environment === undefined ? {} : { environment: options.environment }),
          }
        : {}),
    });
    sending.current = false;
    setBusy(false);
    if (reply.status === "refused") {
      setFailure(reply.refusal.detail);
      return;
    }
    if (draftStore.read(key)?.text === prompt) {
      draftStore.write(key, "");
    }
    setOptions(undefined);
  }, [locked, bridge, composerRequests, draftStore, sessionId, options, recognizeConsoleCommand]);

  return {
    options: edit === undefined ? options : undefined,
    send,
    busy,
    setOptions,
    failure:
      state.kind === "failed"
        ? refusalCause(state.refusal.code, state.refusal.reason, state.refusal.detail)
        : failure,
    cancel: () => {
      setOptions(undefined);
      setFailure(undefined);
      requestComposerFocus();
    },
  };
}
