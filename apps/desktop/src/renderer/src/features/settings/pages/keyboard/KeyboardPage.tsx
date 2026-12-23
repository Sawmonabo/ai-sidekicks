import "./KeyboardPage.css";

import { useCallback, useEffect, useState } from "react";
import type { ReactNode } from "react";

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { formatChordForPlatform } from "#renderer/lib/chord/format.js";
import { BoundChordHint, ChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useFuzzyMatcher } from "#renderer/hooks/useFuzzyMatcher.js";
import { SettingsSearchField } from "../../components/SettingsSearchField.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { CHORDS_HEADING, KEYBOARD_CONTROLS } from "./controls.js";
import { KeybindingRowBody } from "./components/KeybindingRowBody.js";
import { ResetAllKeybindings } from "./components/ResetAllKeybindings.js";
import {
  composeKeybindingRows,
  matchKeybindingRows,
  type AppliedChordRecording,
  type KeybindingRow,
} from "./keybinding-map.js";

/** The shortcuts a person can change and the outcome of the latest change. */
export function KeyboardPage(): ReactNode {
  const [query, setQuery] = useState("");
  const [recordingCommandId, setRecordingCommandId] = useState<string | undefined>(undefined);
  const [report, setReport] = useState<KeyboardActReport | undefined>(undefined);
  const announce = useAnnounce();
  // A plain title match gives way to ranking when the matcher is ready.
  useFuzzyMatcher(query);

  // The effective table and whether the app keyboard is suspended, read through the same
  // accessor as the frame so the page cannot draw a different keyboard.
  const keybindingSnapshot = useKeybindingSnapshot(keybindingOverrides);

  // The keyboard snapshot changes on every contribution, including the app's own commands
  // registered after the page's first render.
  const shipped = new Set(keybindingSnapshot.shippedBindings.map(({ commandId }) => commandId));
  const commands = commandRegistry.all().filter((command) => shipped.has(command.id));
  const mac = HOST_KEYBOARD_CONVENTION.applicationModifier === "Meta";
  const rows = composeKeybindingRows({
    commands,
    bindings: keybindingSnapshot.bindings,
    // The shipped table, so each row can name the chord its reset restores; the effective
    // table already has the overrides composed onto it.
    shippedBindings: keybindingSnapshot.shippedBindings,
    overrides: keybindingOverrides.overrides,
  });
  const visibleRows = matchKeybindingRows(rows, query);
  const changedRows = rows.filter((row) => row.overridden);
  // What a person reads for a command: its name, never its id.
  const titleOf = (commandId: string): string =>
    rows.find((row) => row.commandId === commandId)?.title ?? "another command";

  // A recorder still armed when the page goes away would leave the app keyboard suspended.
  useEffect(() => () => keybindingOverrides.endRecording(), []);

  const stopRecording = useCallback(() => {
    keybindingOverrides.endRecording();
    setRecordingCommandId(undefined);
  }, []);

  const startRecording = useCallback((commandId: string) => {
    keybindingOverrides.beginRecording();
    setRecordingCommandId(commandId);
    setReport(undefined);
  }, []);

  function reportFailure(
    commandId: string | undefined,
    refusal: Refusal,
    retry: () => Promise<void>,
  ): void {
    setReport({
      commandId,
      refusal,
      retry: refusal.code === "keyboard-map-unsaved" ? () => void retry() : undefined,
    });
  }

  async function settleRecording(
    row: KeybindingRow,
    recording: AppliedChordRecording,
    event?: KeyboardEvent,
  ): Promise<void> {
    const result =
      recording.outcome === "cleared"
        ? await keybindingOverrides.unbind(row.commandId)
        : await keybindingOverrides.bind(row.commandId, recording.chord, event);
    if (result.outcome === "refused") {
      reportFailure(row.commandId, result.refusal, () => settleRecording(row, recording, event));
      return;
    }
    const answer =
      result.chord === null
        ? "no chord at all"
        : formatChordForPlatform(result.chord, HOST_KEYBOARD_CONVENTION);
    const message = `${row.title} now answers to ${answer}.`;
    setReport({ commandId: row.commandId, message });
    announce(message);
  }

  async function reset(row?: KeybindingRow): Promise<void> {
    const failure = row
      ? await keybindingOverrides.reset(row.commandId)
      : await keybindingOverrides.resetAll();
    if (failure) {
      reportFailure(row?.commandId, failure, () => reset(row));
      return;
    }
    setReport(undefined);
    announce(
      row
        ? `${row.title} is back to the chord the app ships.`
        : "Every chord is back to the one the app ships.",
    );
  }

  return (
    <div className="meridian-settings-page">
      <section className="meridian-settings-page__block" aria-label={CHORDS_HEADING}>
        <div className="meridian-keymap__toolbar">
          <div
            className="meridian-keymap__filter"
            {...settingsControlAnchor(KEYBOARD_CONTROLS.shortcutSearch)}
          >
            <SettingsSearchField
              label={KEYBOARD_CONTROLS.shortcutSearch.label}
              query={query}
              onQueryChange={setQuery}
            />
          </div>
          <div className="meridian-keymap__instructions">
            <p className="meridian-settings-page__row-description">
              Press Rebind on a row and then the chord to use. Escape leaves the chord alone, and
              Backspace or Delete leaves that act with no chord at all. The rest of the keyboard
              stops answering while a chord is being recorded.
            </p>
            <p className="meridian-settings-page__row-description">
              In the terminal, keys with {mac ? "⌘" : "Ctrl+Shift"} act here. Everything else goes
              to the program.
            </p>
          </div>
        </div>
        {rows.length > 0 && visibleRows.length === 0 ? (
          <p className="meridian-keymap__empty">No shortcut matches that.</p>
        ) : (
          [...new Set(visibleRows.map((row) => row.group))].map((group) => (
            <section key={group} className="meridian-keymap__group" aria-label={group}>
              <h3 className="meridian-settings-page__section-head">{group}</h3>
              <ul className="meridian-keymap">
                {visibleRows
                  .filter((row) => row.group === group)
                  .map((row) => (
                    <li key={row.commandId} className="meridian-keymap__row">
                      <KeybindingRowBody
                        row={row}
                        recording={recordingCommandId === row.commandId}
                        message={report?.commandId === row.commandId ? report.message : undefined}
                        refusal={report?.commandId === row.commandId ? report.refusal : undefined}
                        onTryAgain={report?.commandId === row.commandId ? report.retry : undefined}
                        onStartRecording={() => {
                          startRecording(row.commandId);
                        }}
                        onRecorded={(recording, event) => {
                          stopRecording();
                          if (recording.outcome !== "canceled") {
                            void settleRecording(row, recording, event);
                          }
                        }}
                        onReset={() => {
                          void reset(row);
                        }}
                      />
                    </li>
                  ))}
              </ul>
            </section>
          ))
        )}
        <p className="meridian-keymap__note meridian-settings-page__row-description">
          Claude Code and Codex keep their own keys. In the terminal, type /keybindings or /keymap
          to change them.
        </p>
        <ResetAllKeybindings
          changedRows={changedRows}
          onResetAll={() => {
            void reset();
          }}
        />
        {report?.commandId === undefined && report?.refusal ? (
          <InlineRefusal {...report.refusal} isQuiet onTryAgain={report.retry} />
        ) : null}
      </section>

      {keybindingOverrides.hydrationRefusals.map(({ commandId, refusal }) => (
        <InlineRefusal
          key={commandId}
          code={refusal.code}
          detail={`${titleOf(commandId)} kept its shipped chord. ${refusal.detail}`}
        />
      ))}
      <section className="meridian-keymap__system">
        <h3 className="meridian-settings-page__section-head">Keys this page does not hold</h3>
        <p className="meridian-settings-page__row-description">
          <BoundChordHint commandId="window.close" /> closes the focused session view. When it is
          the only view, it closes the window.
          {mac ? null : (
            <>
              {" "}
              <ChordHint chord="Alt+F4" /> closes the window.
            </>
          )}
        </p>
      </section>
    </div>
  );
}

interface KeyboardActReport {
  readonly commandId: string | undefined;
  readonly message?: string;
  readonly refusal?: Refusal;
  readonly retry?: (() => void) | undefined;
}
