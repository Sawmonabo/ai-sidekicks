import { undoFailureWords } from "#renderer/lib/restore.js";
import { describe, expect, it } from "vitest";
import { readRestoreResult } from "./restore-result-reading.js";

describe("the result beside an undo fold", () => {
  const snapshotName = "Before the refactor";

  it("reports a failed file restore without naming a message hidden by the fold", () => {
    const result = readRestoreResult({
      snapshotName,
      result: {
        outcome: "restoreFinished",
        requested: "conversationAndFiles",
        restored: "conversation",
        failures: { files: { code: "session.restore.failed", reason: "The disk is full" } },
        draft: [],
        draftFiles: [],
      },
    });
    expect(result?.label).toBe("Files not restored · The disk is full");
  });

  it("reports the same cause only once when neither part went back", () => {
    const failure = { code: "session.restore.failed", reason: "Connection lost" };
    const result = undoFailureWords({ files: failure, conversation: failure });
    expect(result).toBe("Undo failed · Connection lost");
  });

  it("reports the failed resend after the restore applied", () => {
    const result = readRestoreResult({
      snapshotName,
      result: {
        outcome: "restoreFinished",
        requested: "conversationAndFiles",
        restored: "conversationAndFiles",
        resend: "returned",
        failures: { resend: { code: "session.restore.failed", reason: "Connection lost" } },
        files: { restoredFileCount: 1, restoredLineCount: 2, skipped: [] },
        draft: [],
        draftFiles: [],
      },
    });
    expect(result?.label).toBe("Resend failed · Connection lost · conversation and files restored");
  });
});
