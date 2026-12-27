import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ToolCallStatusUpdate } from "@ai-sidekicks/contracts/tool-call-status";
import { transcriptToolCallIdOf } from "@ai-sidekicks/contracts/transcript/turn-attribution";
import { Emitter } from "#renderer/lib/emitter.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import type { ProjectedTranscriptRow } from "./entities/vocabulary.js";

/** A session and its child views share each live line without adding it to the transcript. */
export class SessionToolStatuses {
  readonly #sessionId: SessionId;
  readonly #changes = new Emitter<void>("tool call status");
  readonly #lines = new Map<string, Map<string, ToolCallStatusUpdate>>();

  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  public readonly publish = (update: ToolCallStatusUpdate | undefined): void => {
    if (update === undefined) {
      if (!this.#lines.size) return;
      this.#lines.clear();
    } else {
      const { runId, toolCallId, taskId } = update.call;
      const key = structuralKey([runId, toolCallId]);
      const tasks = this.#lines.get(key);
      if (update.status === null) {
        if (!tasks?.delete(taskId)) return;
        if (!tasks.size) this.#lines.delete(key);
      } else if (tasks) {
        tasks.set(taskId, update);
      } else {
        this.#lines.set(key, new Map([[taskId, update]]));
      }
    }
    this.#changes.emit();
  };

  public constructor(sessionId: SessionId) {
    this.#sessionId = sessionId;
  }

  /** A handoff names its exact task. Before that, only a unique opening can take a line. */
  public read(row: ProjectedTranscriptRow): ToolCallStatusUpdate | undefined {
    if (row.kind !== "run" || row.sessionId !== this.#sessionId || row.superseded !== undefined)
      return undefined;
    const id = transcriptToolCallIdOf(row.category, row.payload);
    if (id === undefined) return undefined;
    const tasks = this.#lines.get(structuralKey([row.runId, id]));
    if (!tasks) return undefined;
    const server = readWireString(row.payload["mcpServerLabel"]);
    if (row.toolHandoff) {
      const task = tasks.get(row.toolHandoff.taskId);
      if (server && task?.call.openingServer) {
        return task.call.openingServer === server ? task : undefined;
      }
      return row.toolStatusNeedsServer === "always" ? undefined : task;
    }
    // Some drivers learn the name only at handoff. Keep ordinary early progress,
    // but never guess between servers, even if only one has reported so far.
    let match: ToolCallStatusUpdate | undefined;
    for (const line of tasks.values()) {
      if (server && line.call.openingServer) {
        if (server !== line.call.openingServer) continue;
      } else if (row.toolStatusNeedsServer) continue;
      if (match) return undefined;
      match = line;
    }
    return match;
  }
}
