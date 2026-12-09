// What the composer shows about an act while it travels, held under the draft the act was
// issued from, and the writers a settlement reaches it by. The status and the settled refusals are
// held by `useSubjectScopedWriters` under `(bridge, draftKey)`, so a switch of session drops them
// and a replaced bridge takes them along, rather than hiding them behind a read-time key
// comparison. This hook writes them and reads none: the bar reads them through `readings`
// (`useSendControllerReading.ts`), so an act's change re-renders the bar alone.
//
// `settle` and `clearSentDraft` take the act's identity and consult
// the predicate from `useSettlementIdentities.ts`, and a settlement whose identity moved on is
// discarded. A refusal an act's answer brings after the act settled is held apart, on the
// session's composer requests rather than this visit, so the session's composer draws it whenever
// the session is in view, until the person's next key or edit in the line or the next act settles.
// It is not measured against the newest attempt, so a message sent while the answer traveled does
// not hide it.

import { useCallback, useMemo } from "react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DraftStore } from "#renderer/store/drafts.js";
import type { ComposerRequests } from "#renderer/store/session/composer-requests.js";
import { useSubjectScopedWriters } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { type SubjectScopedPublish } from "#renderer/lib/subject-scoped/holder.js";
import type { SendControllerReadings, SendControllerStatus } from "../send/controller-contract.js";
import {
  NO_COMPOSER_REFUSALS,
  withSettledRefusal,
  type ComposerRefusalsByOperation,
  type ComposerSettlementIdentity,
} from "../send/settlement.js";
import type { SettlementIdentities } from "./useSettlementIdentities.js";

/** Where the bar reads the acts on one session's draft, and what may write them. */
export interface ComposerActState {
  /** What the bar subscribes to, so a publish re-renders only the bar. */
  readonly readings: SendControllerReadings;
  /** Publish what the send path is doing. Dropped once the session has changed. */
  readonly publishStatus: SubjectScopedPublish<SendControllerStatus>;
  /** Write one act's settlement, or discard it because its identity has moved on. */
  readonly settle: (
    identity: ComposerSettlementIdentity,
    settledRefusal: Refusal | undefined,
  ) => void;
  /**
   * Clear the line the act was issued on, only while that act is current. The draft store is
   * keyed by session, not visit, so an unconditional clear would erase text typed since.
   */
  readonly clearSentDraft: (identity: ComposerSettlementIdentity, sentDraftKey: string) => void;
  /** Draw a refusal that an act's answer brought after the act settled, for its session. */
  readonly postLateRefusal: (lateRefusal: ExtendedRefusal) => void;
  /** Clear a late refusal, as the person's next key or edit in the line does; leaves any other. */
  readonly dismissLateRefusal: () => void;
}

/** Hold one session draft's act readings unread, and the writers a settlement reaches them by. */
export function useComposerActState(
  bridge: PlatformBridge,
  draftKey: string,
  draftStore: DraftStore,
  composerRequests: ComposerRequests,
  isCurrent: SettlementIdentities["isCurrent"],
): ComposerActState {
  const { source: statusSource, publish: publishStatus } =
    useSubjectScopedWriters<SendControllerStatus>(bridge, draftKey, () => "idle");
  const { source: refusalsSource, publish: publishRefusalsByOperation } =
    useSubjectScopedWriters<ComposerRefusalsByOperation>(
      bridge,
      draftKey,
      () => NO_COMPOSER_REFUSALS,
    );
  // The late refusal has its own slot on the session's composer requests, so the key or edit that
  // clears it never clears a refusal that stays until the next act.
  const readings = useMemo<SendControllerReadings>(
    () => ({ status: statusSource, refusals: refusalsSource, composerRequests }),
    [statusSource, refusalsSource, composerRequests],
  );

  const clearSentDraft = useCallback(
    (identity: ComposerSettlementIdentity, sentDraftKey: string): void => {
      if (isCurrent(identity)) {
        draftStore.clear(sentDraftKey);
      }
    },
    [draftStore, isCurrent],
  );

  const settle = useCallback(
    (identity: ComposerSettlementIdentity, settledRefusal: Refusal | undefined): void => {
      if (!isCurrent(identity)) {
        return;
      }
      composerRequests.dismissLateRefusal();
      publishRefusalsByOperation((held) => withSettledRefusal(held, identity, settledRefusal));
    },
    [composerRequests, isCurrent, publishRefusalsByOperation],
  );

  const postLateRefusal = useCallback(
    (refusal: ExtendedRefusal): void => {
      composerRequests.postLateRefusal(refusal);
    },
    [composerRequests],
  );

  const dismissLateRefusal = useCallback((): void => {
    composerRequests.dismissLateRefusal();
  }, [composerRequests]);

  return {
    readings,
    publishStatus,
    settle,
    clearSentDraft,
    postLateRefusal,
    dismissLateRefusal,
  };
}
