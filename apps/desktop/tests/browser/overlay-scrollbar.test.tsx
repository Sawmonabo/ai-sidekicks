// Verify keyboard scrolling, deferred scrollbar startup, and the native fallback when
// the overlay library fails in a real browser.

import { cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";

import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import {
  SESSION_ID,
  TRANSCRIPT_STATES_SCENARIO_ID,
} from "#fixtures/scenarios/transcript-states.js";
import { installMeridianTokens } from "#renderer/app/token-installation.js";
import { PaneFrame } from "#renderer/components/PaneFrame/PaneFrame.js";
import { ArtifactPayloadSection } from "#renderer/features/inspector/artifacts/components/ArtifactPayloadSection.js";
import { PayloadRowWindow } from "#renderer/features/workflows/runs/page/step/components/StepPayload/PayloadRowWindow.js";
import type { ArtifactPayloadReading } from "#renderer/store/artifact-payload.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { collectSentDiagnostics } from "#test/helpers/sent-diagnostics.js";
import {
  installOverlayScrollbarLibrary,
  waitForOverlayScrollbarLibrary,
} from "#renderer/lib/overlay-scrollbar-library.js";
import { formatRoute } from "#renderer/routing/routes.js";
import {
  letFramesPassUntil,
  letFramesPassUntilStill,
  nextFrame,
} from "../helpers/animation-frame.js";
import { liveBridgeWrapper } from "../helpers/app/frame-fixtures.js";
import { renderAppSettled } from "../helpers/app/harness.js";
import { advanceScenarioUntil, runningScenario } from "../helpers/scenario/manual-clock.js";
import { untilInsideAct } from "../helpers/settle.js";

/**
 * A window short enough that every screen holds more than it shows: shorter than a desktop
 * window's floor, as a Remote Control surface may be.
 */
const SHORT_WINDOW = { width: 1024, height: 360 };

/** The conversation's scroller, the one that draws no bar at all. */
const CONVERSATION_SCROLLER = ".meridian-transcript-viewport__scroll-container";

/** A row of the conversation, laid out while the conversation is still hidden. */
const CONVERSATION_ROW = `${CONVERSATION_SCROLLER} .meridian-transcript-viewport__row`;

/** The terminal's own emulator, which draws its own bar inside the terminal. */
const TERMINAL_EMULATOR = ".xterm";

/** The marker the library puts on the element it scrolls. */
const OVERLAY_VIEWPORT_ATTRIBUTE = "data-overlayscrollbars-viewport";

/** Longer than an idle start's deadline, so a bar started when idle has started by then. */
const IDLE_START_DEADLINE_PASSED_MS = 1000;

/**
 * A bar the library draws: it marks a bar with something to scroll this way, and a bar without
 * it stays transparent whatever its fade.
 */
const DRAWN_BAR = ".os-scrollbar-visible";

/** The library's marker for an element whose bar has not started. */
const AWAITING_OVERLAY_ATTRIBUTE = "data-overlayscrollbars-initialize";

/**
 * The scrollers whose bar waits for a first interaction: an artifact's payload, a step's payload
 * rows and a pane's body.
 */
const WAITING_SCROLLERS = [
  ".meridian-artifact-payload__preview",
  ".meridian-workflow-payload__window",
  ".meridian-pane--inspector > .meridian-pane__body",
] as const;

/** How long each task holds a busy window's main thread, in milliseconds. */
const BUSY_TASK_MS = 20;

/** Past the idle start's deadline, with room for a busy window's task in front of it. */
const BUSY_WINDOW_START_TIMEOUT_MS = 3000;

/**
 * The most frames the conversation's faces may take to load before the wait gives up: five
 * seconds of frames at 60 a second, a ceiling rather than a wait.
 */
const FACES_LOAD_FRAME_LIMIT = 300;

/** The frames the conversation holds still for once its rows are measured in their faces. */
const CONVERSATION_STILL_FRAME_COUNT = 3;

/** How long a bar may take to start: the library's load plus its window's idle time. */
const OVERLAY_START_TIMEOUT_MS = 5000;

/**
 * How long a key's smooth scroll may take to move a scroller before the wait gives up: a ceiling,
 * not a wait, since a loaded host draws the scroll's first frame late.
 */
const KEYBOARD_SCROLL_TIMEOUT_MS = 5000;

/** How long a first PageDown may leave a scroller still before the key is pressed again. */
const KEYBOARD_SCROLL_RETRY_MS = 1000;
const SESSION_ROUTE = formatRoute({ kind: "session", sessionId: SESSION_ID });

const tierViewport = { width: window.innerWidth, height: window.innerHeight };

/** Every element under `root` that scrolls content it does not show, by its classes. */
function scrollingElements(root: Document): HTMLElement[] {
  const view = viewOf(root);
  return Array.from(root.body.querySelectorAll<HTMLElement>("*")).filter((element) => {
    if (element.closest(TERMINAL_EMULATOR) !== null) {
      return false;
    }
    const style = view.getComputedStyle(element);
    const scrollsInline =
      isScrollingOverflow(style.overflowX) && element.scrollWidth > element.clientWidth;
    const scrollsBlock =
      isScrollingOverflow(style.overflowY) && element.scrollHeight > element.clientHeight;
    return scrollsInline || scrollsBlock;
  });
}

/**
 * One line per scroller drawn wrong: one showing the platform's bar, the conversation carrying an
 * overlay, or any other scroller without one, or with one the library will not draw.
 */
function scrollersDrawnWrong(root: Document): string[] {
  const view = viewOf(root);
  return scrollingElements(root).flatMap((element) => {
    const showsPlatformBar = view.getComputedStyle(element).scrollbarWidth !== "none";
    const hasOverlay = element.hasAttribute(OVERLAY_VIEWPORT_ATTRIBUTE);
    const drawsOverlay = element.querySelector(`:scope > ${DRAWN_BAR}`) !== null;
    const isConversation = element.matches(CONVERSATION_SCROLLER);
    if (!showsPlatformBar && hasOverlay !== isConversation && drawsOverlay !== isConversation) {
      return [];
    }
    return [
      `${describeElement(element)} (platform bar ${String(showsPlatformBar)}, ` +
        `overlay ${String(hasOverlay)}, drawn ${String(drawsOverlay)})`,
    ];
  });
}

/**
 * {@link scrollersDrawnWrong} after a pointer move over every scroller, as a person reaching for
 * a bar makes, which starts a bar that waits for one.
 */
function scrollersDrawnWrongOnceReached(root: Document): string[] {
  for (const element of scrollingElements(root)) {
    element.dispatchEvent(new PointerEvent("pointermove", { bubbles: true }));
  }
  return scrollersDrawnWrong(root);
}

function viewOf(root: Document): Window {
  const view = root.defaultView;
  if (view === null) {
    throw new Error("the window under test has no view");
  }
  return view;
}

function isScrollingOverflow(overflow: string): boolean {
  return overflow === "auto" || overflow === "scroll";
}

function describeElement(element: Element): string {
  return `${element.localName}${Array.from(element.classList, (name) => `.${name}`).join("")}`;
}

/** Plants a scroller that draws the platform's bar, which the sweep must report. */
function plantPlainScroller(root: Document): void {
  const plainScroller = root.createElement("div");
  plainScroller.className = "plain-scroller";
  plainScroller.style.cssText = "overflow: auto; block-size: 4rem";
  const tallContent = root.createElement("div");
  tallContent.style.blockSize = "20rem";
  plainScroller.append(tallContent);
  root.body.append(plainScroller);
}

beforeEach(async () => {
  document.location.hash = "";
  await page.viewport(SHORT_WINDOW.width, SHORT_WINDOW.height);
});

afterEach(async () => {
  cleanup();
  await page.viewport(tierViewport.width, tierViewport.height);
});

describe("the overlay scrollbar", () => {
  it("draws no bar on the conversation", async () => {
    document.location.hash = SESSION_ROUTE;
    const appWindow = await renderAppSettled(TRANSCRIPT_STATES_SCENARIO_ID);
    // The conversation's rows are read from the scenario's log on its clock. They are shown once
    // their faces load and then measured in them, both in real time, so frames pass outside `act`
    // until it is shown and holds still, so no measurement lands after the height set below.
    await advanceScenarioUntil(runningScenario(), () => {
      expect(appWindow.document.querySelector(CONVERSATION_ROW)).not.toBeNull();
    });
    const conversation = appWindow.document.querySelector<HTMLElement>(CONVERSATION_SCROLLER);
    if (conversation === null) {
      throw new Error("the session screen drew no conversation");
    }
    await letFramesPassUntil(
      () => getComputedStyle(conversation).visibility === "visible",
      FACES_LOAD_FRAME_LIMIT,
      "the conversation was not shown once its faces loaded",
    );
    await letFramesPassUntilStill(conversation, CONVERSATION_STILL_FRAME_COUNT);
    // The log's height is set from outside, as the virtualizer sets it, to make the conversation
    // hold more than it shows.
    const sizer = conversation.querySelector<HTMLElement>(".meridian-transcript-viewport__sizer");
    if (sizer === null) {
      throw new Error("the conversation drew no sizer");
    }
    sizer.style.height = "100rem";
    expect(scrollingElements(appWindow.document)).toContain(conversation);

    // It still scrolls from the keyboard.
    conversation.focus();
    expect(appWindow.document.activeElement, "the conversation took no focus").toBe(conversation);
    // Chromium drops about one first key scroll in a hundred in a newly made window, though the
    // key reaches the focused conversation uncanceled; a second press has scrolled it every time.
    await untilInsideAct(async () => {
      await userEvent.keyboard("{PageDown}");
      if (!(await isScrolledWithin(conversation, KEYBOARD_SCROLL_RETRY_MS))) {
        await userEvent.keyboard("{PageDown}");
      }
      await expect
        .poll(() => conversation.scrollTop, { timeout: KEYBOARD_SCROLL_TIMEOUT_MS })
        .toBeGreaterThan(0);
    });
    await untilInsideAct(() =>
      expect
        .poll(() => scrollersDrawnWrongOnceReached(appWindow.document), {
          timeout: OVERLAY_START_TIMEOUT_MS,
        })
        .toStrictEqual([]),
    );

    // Negative controls: a plain scroller is reported, and so is the conversation once an
    // overlay is forced onto it.
    plantPlainScroller(appWindow.document);
    const library = await waitForOverlayScrollbarLibrary(appWindow.document);
    if (library === undefined) {
      throw new Error("the app window loaded no overlay scrollbar library");
    }
    // Called without options the library only looks an instance up; with them it starts one.
    const forced = library.OverlayScrollbars(
      { target: conversation, elements: { viewport: conversation } },
      {},
    );
    expect(scrollersDrawnWrong(appWindow.document)).toStrictEqual([
      "div.meridian-transcript-viewport__scroll-container.meridian-focus-inset (platform bar false, " +
        "overlay true, drawn true)",
      "div.plain-scroller (platform bar true, overlay false, drawn false)",
    ]);
    forced.destroy();
  });

  it("starts no payload's or pane body's bar until a person reaches for it", async () => {
    installMeridianTokens(document);
    installOverlayScrollbarLibrary(document);
    const BridgeHost = liveBridgeWrapper();
    const { container } = render(
      <BridgeHost>
        <div style={{ inlineSize: "30rem" }}>
          <ArtifactPayloadSection payload={textPayload("a payload line\n".repeat(200))} />
          <PayloadRowWindow
            rowCount={200}
            label="Output of a step"
            className=""
            renderRow={(rowIndex) => <span>row {rowIndex}</span>}
          />
          <div style={{ display: "flex", blockSize: "12rem" }}>
            <PaneFrame kind="inspector" sessionId="session-overlay-scrollbar">
              <div style={{ blockSize: "40rem" }}>an inspector body taller than its pane</div>
            </PaneFrame>
            <PaneFrame kind="transcript" sessionId="session-overlay-scrollbar">
              <div style={{ blockSize: "40rem" }}>a conversation taller than its pane</div>
            </PaneFrame>
          </div>
        </div>
      </BridgeHost>,
    );
    const waiting = WAITING_SCROLLERS.map((selector) => requireElement(container, selector));
    const transcriptBody = requireElement(
      container,
      ".meridian-pane--transcript > .meridian-pane__body",
    );

    // Past the deadline an idle start keeps, each still waits, with the platform's bar hidden.
    await waitForOverlayScrollbarLibrary(document);
    await new Promise((resolve) => setTimeout(resolve, IDLE_START_DEADLINE_PASSED_MS));
    expect(waiting.map(describeStart)).toStrictEqual(WAITING_SCROLLERS.map(() => "waiting"));
    // The conversation draws no bar, so the transcript's pane body attaches none at all.
    expect(describeStart(transcriptBody)).toBe("none");

    // A pointer move over each starts its bar inside that event.
    for (const scroller of [...waiting, transcriptBody]) {
      scroller.dispatchEvent(new PointerEvent("pointermove", { bubbles: true }));
    }
    expect(waiting.map(describeStart)).toStrictEqual(WAITING_SCROLLERS.map(() => "started"));
    expect(describeStart(transcriptBody)).toBe("none");
  });

  it("starts a bar by its deadline in a window that never idles", async () => {
    installMeridianTokens(document);
    installOverlayScrollbarLibrary(document);
    await waitForOverlayScrollbarLibrary(document);
    const busyWindow = keepTheWindowBusy();
    try {
      // Negative control: an idle callback with no deadline, asked for beside the bar's start.
      let idleCallbackRan = false;
      const idleCallback = requestIdleCallback(() => {
        idleCallbackRan = true;
      });
      const { container } = render(<ScrollerUnderTest />);
      const scroller = requireElement(container, ".scroller-under-test");
      await untilInsideAct(() =>
        expect
          .poll(() => describeStart(scroller), { timeout: BUSY_WINDOW_START_TIMEOUT_MS })
          .toBe("started"),
      );
      // The window never idled, so the bar started on its deadline and not on an idle period.
      expect(idleCallbackRan).toBe(false);
      cancelIdleCallback(idleCallback);
    } finally {
      busyWindow.stop();
    }
  });

  it("keeps a payload's bar when its text changes", async () => {
    installMeridianTokens(document);
    installOverlayScrollbarLibrary(document);
    const { container, rerender } = render(
      <ArtifactPayloadSection payload={textPayload("first line\n".repeat(200))} />,
    );
    const preview = requireElement(container, ".meridian-artifact-payload__preview");
    await waitForOverlayScrollbarLibrary(document);
    preview.dispatchEvent(new PointerEvent("pointermove", { bubbles: true }));
    expect(preview.hasAttribute(OVERLAY_VIEWPORT_ATTRIBUTE)).toBe(true);
    const barCount = preview.querySelectorAll(".os-scrollbar").length;
    expect(barCount).toBeGreaterThan(0);

    rerender(<ArtifactPayloadSection payload={textPayload("second line\n".repeat(200))} />);

    expect(preview.textContent).toContain("second line");
    expect(preview.querySelectorAll(".os-scrollbar").length).toBe(barCount);
  });

  it("gives the platform's bar back and records one failure when the library cannot load", async () => {
    // A window document whose policy refuses every script, so the library's script fails there.
    const frame = document.createElement("iframe");
    document.body.append(frame);
    const frameDocument = frame.contentDocument;
    if (frameDocument === null) {
      throw new Error("the frame has no document");
    }
    const scriptPolicy = frameDocument.createElement("meta");
    scriptPolicy.httpEquiv = "Content-Security-Policy";
    scriptPolicy.content = "script-src 'none'";
    frameDocument.head.append(scriptPolicy);
    installOverlayScrollbarLibrary(frameDocument);
    const diagnostics = await collectSentDiagnostics();
    try {
      const mountPoint = frameDocument.createElement("div");
      frameDocument.body.append(mountPoint);
      render(
        <>
          <ScrollerUnderTest />
          <ScrollerUnderTest />
        </>,
        { container: mountPoint },
      );
      const scrollers = Array.from(
        mountPoint.querySelectorAll<HTMLElement>(".scroller-under-test"),
      );
      expect(scrollers).toHaveLength(2);
      await untilInsideAct(() =>
        expect
          .poll(
            () => scrollers.map((scroller) => scroller.hasAttribute(AWAITING_OVERLAY_ATTRIBUTE)),
            {
              timeout: OVERLAY_START_TIMEOUT_MS,
            },
          )
          .toStrictEqual([false, false]),
      );
      expect(
        scrollers.map((scroller) => frame.contentWindow?.getComputedStyle(scroller).scrollbarWidth),
      ).toStrictEqual(["auto", "auto"]);
      expect(
        (await diagnostics.records()).filter(
          (record) => record.source === "lib/overlay-scrollbar-library",
        ),
      ).toStrictEqual([expect.objectContaining({ kind: "overlay-scrollbar-library-unloaded" })]);
    } finally {
      diagnostics.stop();
      cleanup();
      frame.remove();
    }
  });
});

/** Whether `scroller`'s bar has started, waits to start, or was never attached. */
function describeStart(scroller: Element): "started" | "waiting" | "none" {
  if (scroller.hasAttribute(OVERLAY_VIEWPORT_ATTRIBUTE)) {
    return "started";
  }
  return scroller.hasAttribute(AWAITING_OVERLAY_ATTRIBUTE) ? "waiting" : "none";
}

/**
 * Whether `scroller` has left its top within `timeoutMs`, read every animation frame and once more
 * at the deadline, so a window that stops drawing cannot hold the wait past it.
 */
async function isScrolledWithin(scroller: HTMLElement, timeoutMs: number): Promise<boolean> {
  const ownerWindow = viewOf(scroller.ownerDocument);
  const deadline = ownerWindow.performance.now() + timeoutMs;
  while (scroller.scrollTop === 0) {
    const remainingMs = deadline - ownerWindow.performance.now();
    if (remainingMs <= 0) {
      break;
    }
    await Promise.race([
      nextFrame(ownerWindow),
      new Promise((resolve) => ownerWindow.setTimeout(resolve, remainingMs)),
    ]);
  }
  return scroller.scrollTop > 0;
}

function requireElement(root: ParentNode, selector: string): HTMLElement {
  const element = root.querySelector<HTMLElement>(selector);
  if (element === null) {
    throw new Error(`nothing drew ${selector}`);
  }
  return element;
}

/** A payload of text, as an artifact's payload section reads it. */
function textPayload(text: string): ArtifactPayloadReading {
  return {
    status: "text",
    artifactId: "artifact-overlay-scrollbar" as ArtifactId,
    text,
  };
}

/**
 * Keeps a task queued on the window at every moment, each holding the main thread for a while, so
 * no idle period ever comes, until `stop` is called.
 */
function keepTheWindowBusy(): { readonly stop: () => void } {
  const channel = new MessageChannel();
  let isBusy = true;
  channel.port1.onmessage = () => {
    const holdUntil = performance.now() + BUSY_TASK_MS;
    while (performance.now() < holdUntil) {
      /* hold the main thread, as a window streaming without a pause does */
    }
    if (isBusy) {
      channel.port2.postMessage(undefined);
    }
  };
  channel.port2.postMessage(undefined);
  return {
    stop: () => {
      isBusy = false;
      channel.port1.close();
    },
  };
}

/** A plain scroller drawing its bar through the hook. */
function ScrollerUnderTest(): React.JSX.Element {
  const scrollbarRef = useDrawOverlayScrollbar<HTMLDivElement>();
  return (
    <div
      className="scroller-under-test"
      ref={scrollbarRef}
      style={{ overflow: "auto", blockSize: "4rem" }}
    >
      <div style={{ blockSize: "20rem" }} />
    </div>
  );
}
