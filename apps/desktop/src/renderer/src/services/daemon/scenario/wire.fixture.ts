// The fixture daemon: the daemon calls and subscriptions a scripted scenario answers. A method the
// scenario scripts no reply for rejects with a named error rather than resolving `undefined`, so a
// screen is never trained to render an empty state where the live daemon would fail. The reads
// the daemon derives from the log, `transcript.read` and `transcript.body.read`, are answered from
// the delivered log, as the session stream is, unless the scenario scripts them, and the
// `session.read` record names the delivered log's positions and standing events. A scenario's
// daemon always answers, so the status topic reads connected from its first delivery, with the
// handshake a compatible service settles, naming the scenario's own device; its shells take what
// is typed and answer nothing of it. Each stream it opens is acknowledged by an id of its own, as
// the service acknowledges a subscribe, so a terminal's input binds to its output stream. A caller
// that hears the open is told it once the subscribe has returned and handed the stream's values
// after it, as the client helper posts the acknowledgment before the stream's first value; a
// caller that does not hear it is handed the values at once.

import { CURRENT_PROTOCOL_VERSION } from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import { FIXTURE_DEVICE_ID } from "#fixtures/data/this-device.js";
import type {
  DaemonParams,
  DaemonResult,
  RegisteredDaemonMethod,
} from "#shared/daemon/method-bindings.js";
import { DAEMON_STATUS_TOPIC, type MainProcessState } from "#shared/daemon/status-topic.js";
import type {
  DaemonWire,
  DaemonWirePayload,
  DaemonWireRequest,
  DaemonWireTopic,
  ServedDaemonCall,
  Unsubscribe,
} from "#shared/preload-api.js";
import type { ScenarioEngine } from "../engine.fixture.js";
import { refuseAbsentCapability } from "../refusal.fixture.js";
import { resolveScriptedReply } from "../scripted/reply.fixture.js";
import { subscribeToScenario } from "./subscriptions.fixture.js";
import {
  readScenarioTranscript,
  readScenarioTranscriptBody,
  withDeliveredLog,
} from "./transcript-read.fixture.js";

/** The reads the fixture answers from the delivered log when the scenario scripts no reply. */
const LOG_DERIVED_READS: ReadonlyMap<string, (engine: ScenarioEngine, params: unknown) => unknown> =
  new Map([
    ["transcript.read", readScenarioTranscript],
    ["transcript.body.read", readScenarioTranscriptBody],
  ]);

/** The record read whose log positions the fixture reads from the delivered log. */
const SESSION_RECORD_READ = "session.read";

/** The status topic's one delivery: a service this app found running, linked and answering. */
const FIXTURE_SERVICE_STATE: MainProcessState = {
  connection: { kind: "connected" },
  negotiation: {
    compatible: true,
    deviceId: FIXTURE_DEVICE_ID,
    daemonProtocolVersion: CURRENT_PROTOCOL_VERSION,
    appProtocolVersion: CURRENT_PROTOCOL_VERSION,
    daemonSupportedProtocols: [],
    reason: undefined,
    behind: undefined,
  },
  startedByApp: false,
  whileSignedOut: undefined,
  cannotStart: undefined,
  cannotStop: undefined,
};

/** The daemon namespace answered from one scenario's engine. */
export function createFixtureDaemon(scenarioEngine: ScenarioEngine): DaemonWire {
  return {
    // The scenario's untyped reply is cast to `DaemonResult<M>` here, the one place the fixture
    // claims a type.
    call: async <MethodName extends RegisteredDaemonMethod>(
      method: MethodName,
      params: DaemonParams<MethodName>,
    ): Promise<ServedDaemonCall<DaemonResult<MethodName>>> => {
      const logDerivedRead = LOG_DERIVED_READS.get(method);
      const reply =
        logDerivedRead !== undefined && scenarioEngine.replyFor(method) === undefined
          ? logDerivedRead(scenarioEngine, params)
          : await resolveScriptedReply(scenarioEngine, method, params);
      return {
        value: (method === SESSION_RECORD_READ
          ? withDeliveredLog(scenarioEngine, reply)
          : reply) as DaemonResult<MethodName>,
      };
    },
    subscribe: <Topic extends DaemonWireTopic>(
      event: Topic,
      params: DaemonWireRequest<Topic>,
      handler: (payload: DaemonWirePayload<Topic>, attachments: readonly Uint8Array[]) => void,
      onEnded?: Parameters<DaemonWire["subscribe"]>[3],
      onOpened?: Parameters<DaemonWire["subscribe"]>[4],
    ): Unsubscribe => {
      if (event === DAEMON_STATUS_TOPIC) {
        handler(FIXTURE_SERVICE_STATE as DaemonWirePayload<Topic>, []);
        return () => undefined;
      }
      // The delivery is untyped scenario data cast to the topic's payload; the app parses every
      // delivery at its own boundary, as it does the live bridge's. Only a shell's scrollback
      // carries bytes.
      const follow = (): Unsubscribe =>
        subscribeToScenario(
          scenarioEngine,
          event,
          params,
          (delivered, attachments = []) => {
            handler(delivered as DaemonWirePayload<Topic>, attachments);
          },
          onEnded,
        );
      if (onOpened === undefined) {
        return follow();
      }
      // Opened, then followed, once the subscribe has returned; a stream closed before then, or by
      // the caller as it hears the open, is not followed.
      let unsubscribe: Unsubscribe | undefined;
      let isOpen = true;
      queueMicrotask(() => {
        if (isOpen) {
          onOpened(crypto.randomUUID() as SubscriptionId);
        }
        if (isOpen) {
          unsubscribe = follow();
        }
      });
      return () => {
        isOpen = false;
        unsubscribe?.();
      };
    },
    // A scenario's shells play scripted output, so what is typed into them is taken and dropped,
    // and a closed input holds nothing to hand back.
    openShellInput: (_outputSubscriptionId, onAnswer) => ({
      typeKeys: () => undefined,
      pasteText: () => undefined,
      resubmit: () => undefined,
      close: () => {
        onAnswer({ kind: "closed" });
      },
    }),
    requestStop: () => refuseAbsentCapability("daemon.requestStop"),
    requestRestart: () => refuseAbsentCapability("daemon.requestRestart"),
    readBackups: () => refuseAbsentCapability("daemon.readBackups"),
    requestRestore: () => refuseAbsentCapability("daemon.requestRestore"),
    requestErase: () => refuseAbsentCapability("daemon.requestErase"),
    requestStart: async () => {
      // A scenario's daemon always answers, so there is no service to start.
    },
  };
}
