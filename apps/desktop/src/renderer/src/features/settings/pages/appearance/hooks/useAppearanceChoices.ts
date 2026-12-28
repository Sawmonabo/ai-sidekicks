import { useLayoutEffect, useRef, useState } from "react";

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import {
  DEFAULT_APPEARANCE_RECORD,
  type AppearanceChoice,
  type AppearanceRecord,
  type SchemeSaveFailure,
} from "#shared/appearance.js";

/** The applied record and the write refusals that belong under the page's controls. */
export interface AppearanceChoices {
  readonly record: AppearanceRecord;
  readonly schemeFailure: SchemeSaveFailure | null;
  readonly isStanding: boolean;
  readonly attempts: Attempts;
  readonly previewWidth: (width: number) => void;
  readonly cancelPreview: () => void;
  readonly save: <Member extends keyof Choice>(
    member: Member,
    value: Choice[Member],
  ) => Promise<void>;
}

/** A scheme failure already present when the page opens is drawn without being announced. */
export function useAppearanceChoices(client: AppearanceClient): AppearanceChoices {
  const [reading, setReading] = useState(() => ({ painted: client.painted, isStanding: true }));
  const [attempts, setAttempts] = useState<Attempts>({});
  const preview = useRef<(() => void) | undefined>(undefined);
  useLayoutEffect(() => {
    const unsubscribe = client.subscribe((painted) => {
      setReading((previous) => ({
        painted,
        isStanding:
          previous.painted === undefined ||
          (previous.isStanding && previous.painted.schemeSaveFailure === painted.schemeSaveFailure),
      }));
    });
    return () => {
      unsubscribe();
      cancelPreview();
    };
  }, [client]);

  function cancelPreview(): void {
    preview.current?.();
    preview.current = undefined;
  }

  async function save<Member extends keyof Choice>(
    member: Member,
    value: Choice[Member],
  ): Promise<void> {
    // A later press supersedes only this control, even when two edits share a write.
    const attempt = { value, refused: false };
    setAttempts((current) => ({ ...current, [member]: attempt }));
    const change: Partial<Choice> = { [member]: value };
    // After release the write owns the preview, even if this page closes before it settles.
    const finish =
      change.transcriptWidth === undefined
        ? undefined
        : client.previewTranscriptWidth(change.transcriptWidth);
    if (finish) preview.current = undefined;
    try {
      await client.choose(change);
    } catch (failure) {
      recordRejectedRequest("settings/appearance", "appearance-choice-refused", failure);
      setAttempts((current) =>
        current[member] === attempt ? { ...current, [member]: { value, refused: true } } : current,
      );
    } finally {
      finish?.();
    }
  }

  return {
    record: reading.painted?.record ?? DEFAULT_APPEARANCE_RECORD,
    schemeFailure: reading.painted?.schemeSaveFailure ?? null,
    isStanding: reading.isStanding,
    attempts,
    previewWidth: (width) => {
      preview.current = client.previewTranscriptWidth(width);
    },
    cancelPreview,
    save,
  };
}

// Main owns the scheme refusal, including one from the View menu.
type Choice = Omit<AppearanceChoice, "scheme">;

type Attempts = {
  readonly [Member in keyof Choice]?: {
    readonly value: Choice[Member];
    readonly refused: boolean;
  };
};
