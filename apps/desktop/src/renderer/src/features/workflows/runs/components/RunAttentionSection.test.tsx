import { fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it } from "vitest";
import { ManualClock } from "#renderer/lib/clock.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { RunAttentionSection } from "./RunAttentionSection.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { spiedAnnouncer } from "#test/helpers/spied-announcer.js";

// Local calendar instants, so every figure below falls on the same day as now.
const NOW_MS = new Date(2026, 0, 1, 14, 20).getTime();
const CLOCK_LOCALE = "en-US";

describe("the attention list", () => {
  it("says the failure again when `Try again` fails the same way", () => {
    // The read stays failed across the retry and settles a new refusal in the same words, so
    // only the new refusal can tell the announcer it is a second failure.
    const clock = new ManualClock(NOW_MS);
    const said = spiedAnnouncer(clock);
    const section = (
      <LiveAnnouncerProvider announcer={said.announcer}>
        <SectionRefusedOnEveryRead clock={clock} />
      </LiveAnnouncerProvider>
    );
    const { rerender } = render(section);
    // A re-render of the same failure is not a new one.
    rerender(section);
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));

    const failure = "Couldn't load pending runs. Background service unavailable";
    expect(said.spokenOn("assertive")).toStrictEqual([failure, failure]);
  });
});

/** A read of what is waiting, refused in the same words every time it is asked. */
function refusedRead(): React.ComponentProps<typeof RunAttentionSection>["state"] {
  return { kind: "failed", refusal: refuse("daemon", "daemon.unavailable", "Not running.") };
}

/** The section over a read that `Try again` asks again and that is refused again. */
function SectionRefusedOnEveryRead(props: { readonly clock: ManualClock }): React.JSX.Element {
  const [state, setState] = useState(refusedRead);
  return (
    <RunAttentionSection
      state={state}
      onOpenRun={() => undefined}
      nowMs={NOW_MS}
      clockLocale={CLOCK_LOCALE}
      clock={props.clock}
      readAgain={() => {
        setState(refusedRead());
      }}
      answeredCount={0}
    />
  );
}
