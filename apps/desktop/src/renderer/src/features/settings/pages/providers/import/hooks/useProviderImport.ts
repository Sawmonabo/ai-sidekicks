import {
  ProviderImportCall,
  useProviderImportCall,
  type ProviderImportCallSettlement,
} from "./useProviderImportCall.js";
import type {
  ImportProgressReading,
  ImportProgressSubscribeCall,
  ImportStopCall,
} from "../progress.js";
import { useImportProgress } from "./useImportProgress.js";
import type {
  ProviderImportId,
  SessionImportPreviewResponse,
  SessionImportRequest,
  SessionImportStartRequest,
  SessionImportStartResponse,
  SessionImportStopRequest,
} from "@ai-sidekicks/contracts/provider/import";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";

/** The calls for one provider's import. Their identity scopes the lifetime of a preview. */
export interface ProviderImportCalls {
  readonly preview: (request: SessionImportRequest) => Promise<SessionImportPreviewResponse>;
  readonly begin: (request: SessionImportStartRequest) => Promise<SessionImportStartResponse>;
  readonly subscribe: ImportProgressSubscribeCall;
  readonly stop: ImportStopCall;
}

/** Everything a view needs to render one provider's import, and the acts that drive it. */
export interface ProviderImportModel {
  readonly provider: ProviderId;
  /** Where the provider's import stream got to, in the service's own words. */
  readonly progress: ImportProgressReading;
  /** A non-empty project attachment preview requires a second press. */
  readonly confirmation:
    | {
        readonly count: number;
        readonly accept: () => void;
        readonly cancel: () => void;
      }
    | undefined;
  /** The refusal the last start was answered with, or `undefined` where none was. */
  readonly startRefusal: ExtendedRefusal | undefined;
  /** The refusal the last stop was answered with, or `undefined` where none was. */
  readonly stopRefusal: ExtendedRefusal | undefined;
  /** The daemon's import is still being read, so it can be stopped. */
  readonly isReading: boolean;
  /** The preview or its accepted start is awaiting an answer. */
  readonly isStarting: boolean;
  /** A stop is out. */
  readonly isStopping: boolean;
  /**
   * The start press the row reports, counted from one, or `0` before any: a new press is a new
   * attempt for the row's words, even where they read as the last press's did.
   */
  readonly startPressOrdinal: number;
  /**
   * The row shows what the stream replayed as it opened and no import this screen started: what
   * was already true when the person arrived.
   */
  readonly isShowingReplay: boolean;
  /** Start an import. A rejected start settles as {@link startRefusal}. */
  readonly start: () => void;
  /** Stop the running import; its stopped outcome arrives on the stream. */
  readonly stop: () => void;
  /** Open the import stream again after it failed. */
  readonly reopen: () => void;
}

interface StartPress {
  readonly previousId: ProviderImportId | undefined;
  readonly previewId?: ProviderImportId;
}

type StartAnswer = (SessionImportPreviewResponse | SessionImportStartResponse) & {
  readonly previousId: ProviderImportId | undefined;
};

/** The code a rejected start that carried none of its own is reported under. */
const START_FAILED_CODE = "import-start-failed";

/** The code a rejected stop that carried none of its own is reported under. */
const STOP_FAILED_CODE = "import-stop-failed";

/**
 * Hold one provider's import for as long as this component is mounted.
 *
 * Call it above the disclosure, never inside the panel: that placement is what keeps the
 * import alive when the panel unmounts, and only the caller knows which children are
 * conditional.
 */
export function useProviderImport(
  provider: ProviderId,
  calls: ProviderImportCalls,
): ProviderImportModel {
  // Keyed on the calls and the provider, the whole subject: an act in a mount-lifetime cell
  // would stay bound to calls the window has since replaced.
  const startCall = useSubjectScopedState(
    calls,
    provider,
    () =>
      new ProviderImportCall<StartPress, StartAnswer>(async (press) => {
        const { previousId } = press;
        let { previewId } = press;
        if (previewId === undefined) {
          const preview = await calls.preview({ provider });
          if (preview.projectsToAttach > 0) {
            return { ...preview, previousId };
          }
          previewId = preview.previewId;
        }
        const accepted = await calls.begin({ provider, previewId });
        return { ...accepted, previousId };
      }, START_FAILED_CODE),
  ).value;
  const started = useProviderImportCall(startCall);
  // An accepted start bridges only the gap until the provider stream names the next import.
  // A reconnect can skip the entire run and replay a later window's settled outcome.
  const pendingAnswer = (reading: ImportProgressReading) =>
    started.status === "settled" && started.answer.previousId === reading.newest?.importId
      ? started.answer
      : undefined;
  const { reading: progress, reopen } = useImportProgress(calls.subscribe, provider, (reading) => {
    const pending = pendingAnswer(reading);
    return started.status === "running" || (pending !== undefined && "importId" in pending);
  });
  const previousId = progress.newest?.importId;
  const answer = pendingAnswer(progress);
  const runningImportId =
    progress.status === "failed"
      ? undefined
      : progress.newest?.kind === "progress"
        ? progress.newest.importId
        : answer !== undefined && "importId" in answer
          ? answer.importId
          : undefined;
  const stopCall = useSubjectScopedState(
    startCall,
    runningImportId,
    () => new ProviderImportCall<SessionImportStopRequest, void>(calls.stop, STOP_FAILED_CODE),
  ).value;
  const stopped = useProviderImportCall(stopCall);
  const canStart = progress.status === "open" && runningImportId === undefined;
  return {
    provider,
    progress,
    confirmation:
      answer !== undefined && "previewId" in answer && canStart
        ? {
            count: answer.projectsToAttach,
            accept: () => {
              void startCall.run({ previousId, previewId: answer.previewId });
            },
            cancel: () => {
              startCall.dismiss();
            },
          }
        : undefined,
    startRefusal: canStart ? refusalOf(started) : undefined,
    stopRefusal: refusalOf(stopped),
    isReading: runningImportId !== undefined,
    isStarting: started.status === "running",
    isStopping: stopped.status === "running",
    startPressOrdinal: started.status === "unattempted" ? 0 : started.pressOrdinal,
    isShowingReplay: isShowingReplayOf(progress, started, runningImportId),
    start: () => {
      if (canStart) void startCall.run({ previousId });
    },
    stop: () => {
      if (runningImportId !== undefined) {
        void stopCall.run({ importId: runningImportId });
      }
    },
    reopen,
  };
}

/**
 * Whether the row draws only what this opening of the stream replayed: before any start, and
 * after a start that began no import, the row shows it again. A start still out, or a replayed
 * message about the import this screen started, is this screen's own news.
 */
function isShowingReplayOf(
  progress: ImportProgressReading,
  started: ProviderImportCallSettlement<StartAnswer>,
  runningImportId: ProviderImportId | undefined,
): boolean {
  if (
    progress.status === "failed" ||
    progress.newest === undefined ||
    progress.newest !== progress.replayed ||
    started.status === "running"
  ) {
    return false;
  }
  if (started.status !== "settled" || !("importId" in started.answer)) {
    return true;
  }
  const startedImportId = started.answer.importId;
  return progress.newest.importId !== startedImportId && runningImportId !== startedImportId;
}

function refusalOf<TAnswer>(
  settlement: ProviderImportCallSettlement<TAnswer>,
): ExtendedRefusal | undefined {
  return settlement.status === "refused" ? settlement.refusal : undefined;
}
