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
import type {
  GitDiffPageRequest,
  GitDiffPageResponse,
  GitDiffReadRequest,
} from "@ai-sidekicks/contracts/git/local";
import type { ScenarioComparison } from "#fixtures/scenario.js";
import { DIFF_STREAM } from "#shared/daemon/streams.js";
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
import { isWireRecord } from "#renderer/lib/wire/record.js";
import type { ScenarioEngine } from "../engine.fixture.js";
import { FixtureBridgeError, refuseAbsentCapability } from "../refusal.fixture.js";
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
  const comparisons = new Map<SubscriptionId, ScenarioComparison>();
  const playback = (request: unknown) =>
    scenarioEngine.sessionFor(isWireRecord(request) ? request["sessionId"] : undefined);
  return {
    // The scenario's untyped reply is cast to `DaemonResult<M>` here, the one place the fixture
    // claims a type.
    call: async <MethodName extends RegisteredDaemonMethod>(
      method: MethodName,
      params: DaemonParams<MethodName>,
    ): Promise<ServedDaemonCall<DaemonResult<MethodName>>> => {
      if (method === "git.diff.page") {
        const request = params as GitDiffPageRequest;
        return {
          value: comparisonPage(
            comparisons.get(request.subscriptionId),
            request,
          ) as DaemonResult<MethodName>,
        };
      }
      const session = playback(params);
      if (!session)
        throw new FixtureBridgeError(
          method,
          "reply-unscripted",
          "No such session in this scenario.",
        );
      const logDerivedRead = LOG_DERIVED_READS.get(method);
      const reply =
        logDerivedRead !== undefined && session.replyFor(method) === undefined
          ? logDerivedRead(session, params)
          : await resolveScriptedReply(session, method, params);
      return {
        value: (method === SESSION_RECORD_READ
          ? withDeliveredLog(session, reply)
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
      const subscriptionId = crypto.randomUUID() as SubscriptionId;
      const follow = (): Unsubscribe => {
        const session = playback(params);
        if (!session) {
          onEnded?.({ reason: "failed", message: "No such session in this scenario." });
          return () => undefined;
        }
        if (event === DIFF_STREAM) {
          const comparison = session.scenario.comparison;
          const selected = comparison?.select(params as GitDiffReadRequest);
          if (!selected) {
            onEnded?.({
              reason: "failed",
              message: "No comparison was scripted for this request.",
            });
            return () => undefined;
          }
          comparisons.set(subscriptionId, selected);
          const { files, ...frame } = selected;
          const deliver = (): void =>
            handler(
              {
                ...frame,
                fileCount: files.length,
                bandCount: files.filter((file) => file.patch).length,
                additions: files.reduce((sum, file) => sum + file.additions, 0),
                deletions: files.reduce((sum, file) => sum + file.deletions, 0),
              } as DaemonWirePayload<Topic>,
              [],
            );
          if (comparison?.afterMs) {
            void session.holdReply(comparison.afterMs).then((outcome) => {
              if (!comparisons.has(subscriptionId)) return;
              if (outcome === "due") deliver();
              else {
                comparisons.delete(subscriptionId);
                onEnded?.({ reason: "failed", message: "The comparison could not be delivered." });
              }
            });
          } else deliver();
          return () => {
            comparisons.delete(subscriptionId);
          };
        }
        return subscribeToScenario(
          session,
          event,
          params,
          (delivered, attachments = []) => {
            handler(delivered as DaemonWirePayload<Topic>, attachments);
          },
          onEnded,
        );
      };
      if (onOpened === undefined) {
        return follow();
      }
      // Opened, then followed, once the subscribe has returned; a stream closed before then, or by
      // the caller as it hears the open, is not followed.
      let unsubscribe: Unsubscribe | undefined;
      let isOpen = true;
      queueMicrotask(() => {
        if (isOpen) {
          onOpened(subscriptionId);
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

function comparisonPage(
  selected: ScenarioComparison | undefined,
  { window }: GitDiffPageRequest,
): GitDiffPageResponse {
  const encoder = new TextEncoder();
  if (selected && window.kind === "find") {
    const file = selected.files.findIndex((item) => item.path === window.path);
    return { kind: "find", ...(file >= 0 && { file }) };
  }
  if (selected && window.kind === "files") {
    let next = selected.files.slice(0, window.start).filter((file) => file.patch).length;
    return {
      kind: "files",
      files: selected.files
        .slice(window.start, window.start + window.count)
        .map(({ patch, firstLine: _firstLine, ...file }) => {
          const firstBand = next;
          if (patch) next++;
          return {
            file: {
              ...file,
              ...(patch !== undefined && { patchBytes: encoder.encode(patch).length }),
            },
            firstBand,
            bandCount: next - firstBand,
            editor: false,
            picture: false,
          };
        }),
    };
  }
  if (selected && (window.kind === "layout" || window.kind === "blocks")) {
    // Each scripted comparison has one hunk per changed file and a single
    // change group. Its two path headers and range precede the signed body.
    const blocks = selected.files.flatMap(
      ({ patch, firstLine = 1, additions, deletions }, file) => {
        if (!patch) return [];
        const header = patch.split("\n", 3).join("\n") + "\n";
        const body = patch.slice(header.length);
        const lines = body.split("\n").length - 1;
        return [
          {
            file,
            offset: encoder.encode(header).length,
            length: encoder.encode(body).length,
            oldStart: firstLine,
            newStart: firstLine,
            oldLines: lines - additions,
            newLines: lines - deletions,
            lines,
            split: lines - Math.min(additions, deletions),
            hunk: true,
            generated: false,
            unterminated: false,
          },
        ];
      },
    );
    if (window.kind === "blocks")
      return { kind: "blocks", blocks: blocks.slice(window.start, window.start + window.count) };
    return {
      kind: "layout",
      bands: blocks
        .map((block, start) => ({
          file: block.file,
          start,
          count: 1,
          hunk: 0,
          hunks: 1,
          gaps: 0,
          oldStart: block.oldStart,
          newStart: block.newStart,
          oldEnd: block.oldStart + block.oldLines,
          newEnd: block.newStart + block.newLines,
          unified: block.lines,
          split: block.split,
          pieces: [],
          generated: false,
          unterminated: false,
        }))
        .slice(window.start),
    };
  }
  if (selected && window.kind === "patch") {
    const patch = selected.files[window.file]?.patch;
    if (patch !== undefined)
      return {
        kind: "patch",
        data: encoder.encode(patch).slice(window.offset, window.offset + window.length),
      };
  }
  throw new FixtureBridgeError(
    "git.diff.page",
    "reply-unscripted",
    "This comparison page was not scripted.",
  );
}
