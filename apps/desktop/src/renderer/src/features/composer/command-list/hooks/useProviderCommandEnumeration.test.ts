// The enumeration hook asks the provider nothing until the command list opens, so a person who
// never types a slash costs no provider round trip, and a newly addressed session is read again
// rather than served the list in hand.

import { act, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { ProviderCommandEnumeration } from "../provider/enumeration.js";
import { useProviderCommandEnumeration } from "./useProviderCommandEnumeration.js";
import { enumerationCalls, recordingBridge } from "../provider/enumeration.test-support.js";
import { type RecordedDaemonCall } from "#test/helpers/fixture/bridge.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";

const FIRST_SESSION = "019b7a11-1100-7a6e-8110-ada11a5a3301";
const SECOND_SESSION = "019b7a11-1100-7a6e-8110-ada11a5a3302";

describe("useProviderCommandEnumeration", () => {
  it("asks nothing until the command list is open", async () => {
    const recorded: RecordedDaemonCall[] = [];
    const bridge = recordingBridge(recorded);
    const enumeration = new ProviderCommandEnumeration();
    const { result } = renderHook(() =>
      useProviderCommandEnumeration({
        enumeration,
        bridge,
        target: { kind: "session", sessionId: FIRST_SESSION },
        isOpen: false,
      }),
    );
    await act(async () => {
      await crossMacrotaskBoundary();
    });

    expect(result.current.phase).toBe("not-checked");
    expect(enumerationCalls(recorded)).toHaveLength(0);
  });

  it("re-reads for a newly addressed session rather than reusing the list in hand", async () => {
    const recorded: RecordedDaemonCall[] = [];
    const bridge = recordingBridge(recorded);
    const enumeration = new ProviderCommandEnumeration();
    const { result, rerender } = renderHook(
      (sessionId: string) =>
        useProviderCommandEnumeration({
          enumeration,
          bridge,
          target: { kind: "session", sessionId },
          isOpen: true,
        }),
      { initialProps: FIRST_SESSION },
    );
    await act(async () => {
      await crossMacrotaskBoundary();
    });
    expect(result.current.phase).toBe("served");

    rerender(SECOND_SESSION);

    // The previous session's groups are gone before the new read answers.
    expect(result.current.phase).toBe("not-loaded");
    await act(async () => {
      await crossMacrotaskBoundary();
    });
    expect(
      enumerationCalls(recorded).map((entry) => (entry.params as { sessionId: string }).sessionId),
    ).toEqual([FIRST_SESSION, SECOND_SESSION]);
  });

  it("negative control: re-rendering at the same address asks nothing a second time", async () => {
    const recorded: RecordedDaemonCall[] = [];
    const bridge = recordingBridge(recorded);
    const enumeration = new ProviderCommandEnumeration();
    const { rerender } = renderHook(
      (sessionId: string) =>
        useProviderCommandEnumeration({
          enumeration,
          bridge,
          target: { kind: "session", sessionId },
          isOpen: true,
        }),
      { initialProps: FIRST_SESSION },
    );
    await act(async () => {
      await crossMacrotaskBoundary();
    });

    rerender(FIRST_SESSION);
    await act(async () => {
      await crossMacrotaskBoundary();
    });

    expect(enumerationCalls(recorded)).toHaveLength(1);
  });
});
