import { waitFor } from "@testing-library/react";
import { expect } from "vitest";

/** The feed lays out hidden rows first. Wait until they can be seen and focused. */
export async function visibleTranscriptViewport(container: HTMLElement): Promise<Element> {
  const viewport =
    container.querySelector(".meridian-transcript-viewport") ??
    expect.fail("the feed draws its viewport");
  await waitFor(
    () => {
      expect(getComputedStyle(viewport).visibility).toBe("visible");
    },
    { timeout: 5_000 },
  );
  return viewport;
}
