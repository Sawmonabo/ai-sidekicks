import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ToolCallStatusUpdate } from "@ai-sidekicks/contracts/tool-call-status";
import { transcriptToolCallIdOf } from "@ai-sidekicks/contracts/transcript/turn-attribution";
import { Emitter } from "#renderer/lib/emitter.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { ProjectedTranscriptRow } from "./entities/vocabulary.js";

/** A session and its child views share each live line without adding it to the transcript. */
export class SessionToolStatuses {
  readonly #sessionId: SessionId;
  readonly #changes = new Emitter<void>("tool call status");
  readonly #lines = new Map<string, ToolCallStatusUpdate>();

  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  public readonly publish = (update: ToolCallStatusUpdate | undefined): void => {
    if (update === undefined) {
      if (!this.#lines.size) return;
      this.#lines.clear();
    } else {
      const key = structuralKey([update.runId, update.toolCallId]);
      if (update.status === null) {
        if (!this.#lines.delete(key)) return;
      } else {
        this.#lines.set(key, update);
      }
    }
    this.#changes.emit();
  };

  public constructor(sessionId: SessionId) {
    this.#sessionId = sessionId;
  }

  /** A provider may reuse its id in the lead and several child runs. */
  public read(row: ProjectedTranscriptRow): ToolCallStatusUpdate | undefined {
    if (row.kind !== "run" || row.sessionId !== this.#sessionId || row.superseded !== undefined)
      return undefined;
    const id = transcriptToolCallIdOf(row.category, row.payload);
    return id === undefined ? undefined : this.#lines.get(structuralKey([row.runId, id]));
  }
}
