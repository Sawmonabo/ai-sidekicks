import { act, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { HeldValues } from "#renderer/store/session/held-values.js";
import { useSessionStartFlight } from "./useSessionStartFlight.js";

describe("one create at a time per draft", () => {
  it("holds through a burst of presses and leaving and returning to the draft", () => {
    const held = new HeldValues();
    const first = renderHook(() => useSessionStartFlight(held));

    act(() => {
      expect(first.result.current.admit()).toBe(true);
      expect(first.result.current.admit()).toBe(false);
    });
    first.unmount();
    const { result } = renderHook(() => useSessionStartFlight(held));
    expect(result.current.isOutstanding).toBe(true);
    expect(result.current.admit()).toBe(false);

    act(() => {
      first.result.current.settle();
    });
    expect(result.current.isOutstanding).toBe(false);
    act(() => {
      expect(result.current.admit()).toBe(true);
    });
  });
});
