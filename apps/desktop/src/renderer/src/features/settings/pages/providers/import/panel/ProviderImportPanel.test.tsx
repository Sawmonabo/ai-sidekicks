// One provider's session import from its panel, end to end.
//
// The panel and the model above it are the real modules; the three calls are stubs. Asserts the
// stream opens on the section's provider before anything is pressed, what the action and `Stop`
// send, that the one progress row says how the import stands in the service's own counts, and
// that only what changed while the panel was open is said: the outcome the stream replays as it
// opens is drawn and left to browsing.

import { act, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type {
  ProviderImportId,
  ProviderImportOutcome,
  ProviderImportProgress,
} from "@ai-sidekicks/contracts/provider/import";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import { ProviderImportPanel } from "./ProviderImportPanel.js";
import { useProviderImport, type ProviderImportCalls } from "../hooks/useProviderImport.js";
import { DrivenProgressStream } from "../progress.test-support.js";
import { settle } from "#test/helpers/settle.js";
import { spiedAnnouncer, type SpiedAnnouncer } from "#test/helpers/spied-announcer.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { ServedProviderSections } from "#renderer/store/providers/ServedProviderSections.test-support.js";

/** The two providers the sections fixture lists. */
const CLAUDE = "claude" as ProviderId;
const CODEX = "codex" as ProviderId;

/** The id the stubbed start answers the first press with. */
const IMPORT_ID = "provider-import-3" as ProviderImportId;

/** The id the stubbed start answers every later press with: the daemon starts a new import. */
const RETRIED_IMPORT_ID = "provider-import-4" as ProviderImportId;

/** An import that found nothing new, and the row's words for it. */
const NOTHING_NEW: ProviderImportOutcome = {
  outcome: "nothingNew",
  alreadyHere: 4,
  unreadableFiles: [],
};

const NOTHING_NEW_SENTENCE = "Nothing new to import from Codex · 4 already here.";

/** What each call received, in order. */
interface SentRequests {
  readonly preview: unknown[];
  readonly begin: unknown[];
  readonly subscribe: unknown[];
  readonly stop: unknown[];
}

/** What the stubbed start answers when a case has it refuse. */
const START_REFUSAL = refuse("daemon", "connection.unavailable", "The import service is down.");

/** The three calls, each recording what it was sent; every subscription opens a fresh stream. */
function recordingCalls(options: { readonly isStartRefused: boolean }): {
  readonly calls: ProviderImportCalls;
  readonly sent: SentRequests;
  readonly opened: readonly DrivenProgressStream[];
} {
  const sent: SentRequests = { preview: [], begin: [], subscribe: [], stop: [] };
  const opened: DrivenProgressStream[] = [];
  return {
    sent,
    opened,
    calls: {
      preview: async (request) => {
        sent.preview.push(request);
        return await Promise.resolve({
          provider: request.provider,
          previewId: RETRIED_IMPORT_ID,
          projectsToAttach: request.provider === CLAUDE ? sent.preview.length : 0,
        });
      },
      begin: async (request) => {
        sent.begin.push(request);
        if (options.isStartRefused) {
          throw new RefusalError(START_REFUSAL);
        }
        return await Promise.resolve({
          importId: sent.begin.length === 1 ? IMPORT_ID : RETRIED_IMPORT_ID,
        });
      },
      subscribe: (request, receive, refused) => {
        sent.subscribe.push(request);
        const stream = new DrivenProgressStream();
        opened.push(stream);
        return stream.follow(receive, refused);
      },
      stop: async (request) => {
        sent.stop.push(request);
        await Promise.resolve();
      },
    },
  };
}

function ImportHarness(props: {
  readonly provider: ProviderId;
  readonly calls: ProviderImportCalls;
}): React.JSX.Element {
  return <ProviderImportPanel model={useProviderImport(props.provider, props.calls)} />;
}

/** Mount one provider's panel and let its stream open; `opened` holds every stream opened. */
async function renderPanel(
  provider: ProviderId,
  options: { readonly isStartRefused: boolean } = { isStartRefused: false },
): Promise<{
  readonly stream: DrivenProgressStream;
  readonly opened: readonly DrivenProgressStream[];
  readonly sent: SentRequests;
  readonly said: SpiedAnnouncer;
}> {
  const { calls, sent, opened } = recordingCalls(options);
  const said = spiedAnnouncer();
  render(
    <ServedProviderSections>
      <LiveAnnouncerProvider announcer={said.announcer}>
        <ImportHarness provider={provider} calls={calls} />
      </LiveAnnouncerProvider>
    </ServedProviderSections>,
  );
  await settle();
  const [stream] = opened;
  if (stream === undefined) {
    throw new Error("the panel opened no import stream");
  }
  return { stream, opened, sent, said };
}

async function emit(stream: DrivenProgressStream, message: ProviderImportProgress): Promise<void> {
  stream.emit(message);
  await settle();
}

function settledMessage(
  provider: ProviderId,
  settlement: ProviderImportOutcome,
  importId: ProviderImportId = IMPORT_ID,
): ProviderImportProgress {
  return { kind: "settled", provider, importId, settlement };
}

function importAction(label: string): HTMLButtonElement {
  return screen.getByRole<HTMLButtonElement>("button", { name: label });
}

/** What the one progress row says: the panel's last part, under its head. */
function rowText(): string {
  const row = document.querySelector(".meridian-provider-import")?.lastElementChild;
  if (row === null || row === undefined) {
    throw new Error("the import panel drew no progress row");
  }
  return row.textContent;
}

describe("one provider's import", () => {
  it("confirms the fresh project count before starting and stops only the running import", async () => {
    const { stream, sent, said } = await renderPanel(CLAUDE);
    // Negative control: nothing is running, so there is nothing to stop.
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();

    act(() => {
      importAction("Import sessions from Claude Code").click();
    });
    await settle();
    expect(sent.preview).toStrictEqual([{ provider: CLAUDE }]);
    expect(sent.begin).toStrictEqual([]);
    expect(screen.getByText("Attaches 1 project")).toBeTruthy();
    act(() => {
      importAction("Cancel").click();
    });
    act(() => {
      importAction("Import sessions from Claude Code").click();
    });
    await settle();
    expect(screen.getByText("Attaches 2 projects")).toBeTruthy();
    expect(sent.begin).toStrictEqual([]);
    act(() => {
      importAction("Import").click();
    });
    await settle();
    expect(sent.begin).toStrictEqual([{ provider: CLAUDE, previewId: RETRIED_IMPORT_ID }]);
    expect(importAction("Import sessions from Claude Code").disabled).toBe(true);

    await emit(stream, { kind: "progress", provider: CLAUDE, importId: IMPORT_ID, read: 128 });
    await emit(stream, { kind: "progress", provider: CLAUDE, importId: IMPORT_ID, read: 256 });
    expect(rowText()).toContain("Importing from Claude Code… 256 read.");
    // The bar measures nothing: the stream sent no total to measure against.
    expect(screen.getByRole("progressbar").hasAttribute("value")).toBe(false);

    act(() => {
      screen.getByRole("button", { name: "Stop" }).click();
    });
    await settle();
    expect(sent.stop).toStrictEqual([{ importId: IMPORT_ID }]);

    await emit(stream, settledMessage(CLAUDE, { outcome: "stopped" }));
    expect(rowText()).toBe("Import stopped. The sessions already read are in the sessions list.");
    expect(screen.queryByRole("progressbar")).toBeNull();
    // The running import is said once, never its counts, and the outcome it reached once.
    expect(said.spoken()).toStrictEqual([
      "Importing from Claude Code…",
      "Import stopped. The sessions already read are in the sessions list.",
    ]);
    // The import can be started again.
    expect(importAction("Import sessions from Claude Code").disabled).toBe(false);
  });

  it("keeps a settled import ended, and unsaid, while its failed stream opens again", async () => {
    const { stream, opened, said } = await renderPanel(CODEX);
    act(() => {
      importAction("Import sessions from Codex").click();
    });
    await settle();
    await emit(stream, settledMessage(CODEX, NOTHING_NEW));
    stream.fail(new Error("The import stream was dropped."));
    await settle();
    act(() => {
      screen.getByRole("button", { name: "Try again" }).click();
    });
    await settle();
    // Before the new opening speaks, the import already seen to end is not running again.
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
    expect(rowText()).toBe(NOTHING_NEW_SENTENCE);

    const [, reopened] = opened;
    if (reopened === undefined) {
      throw new Error("Try again opened no second stream");
    }
    await emit(reopened, settledMessage(CODEX, NOTHING_NEW));
    // The opening re-read what was already said.
    expect(said.spokenOn("polite")).toStrictEqual(["Importing from Codex…", NOTHING_NEW_SENTENCE]);
  });
});
