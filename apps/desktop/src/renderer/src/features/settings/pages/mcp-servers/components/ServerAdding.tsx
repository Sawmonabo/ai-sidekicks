import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { MCP_CONTROLS } from "../controls.js";
import { useState, type ReactNode } from "react";

import type {
  McpServerConfigInput,
  McpWritableBindingRef,
} from "@ai-sidekicks/contracts/mcp/server";
import type { Clock } from "#renderer/lib/clock.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import {
  addServerRefusalLine,
  type McpMutationOutcome,
  type SearchMcpRegistry,
} from "../mutation.js";
import { EMPTY_SERVER_DRAFT, serverDraftOf, type ServerDraft } from "../server-draft.js";
import { AddServerForm, type RetainedValues } from "./AddServerForm.js";
import { BrowseServers } from "./BrowseServers.js";
import { MutationOutcomeLine } from "./MutationOutcomeLine.js";
import type { ProjectListReading } from "#renderer/features/settings/components/ProjectListStatus.js";

/**
 * Add a server directly or from the registry. A pending request stays visible after the
 * form closes, and its answer can settle only the form that sent it.
 */
export function ServerAdding(props: {
  readonly statusCheck: ReactNode;
  /** Hands out the number of a new opening of the form, never one handed out before. */
  readonly mintOpening: () => number;
  /** The outcome of the send made from one opening of the form. */
  readonly outcomeFor: (opening: number) => McpMutationOutcome;
  readonly onAdd: (
    opening: number,
    binding: McpWritableBindingRef,
    config: McpServerConfigInput,
    keep?: RetainedValues,
  ) => void;
  /** Lets go of the outcome of an opening whose send has settled or was never made. */
  readonly onDropOutcome: (opening: number) => void;
  readonly searchRegistry: SearchMcpRegistry;
  readonly projects: ProjectListReading;
  readonly sessionDirectory: SessionDirectoryState;
  readonly clock: Clock;
}): ReactNode {
  const { mintOpening, outcomeFor, onAdd, onDropOutcome } = props;
  const { searchRegistry, projects, sessionDirectory, clock } = props;
  const [adding, setAdding] = useState<ServerAddingState>(CLOSED_ADDING);
  const { opened, formOpening, standingOpening } = adding;
  // The outcomes held are the latest opening's and, while its send is on its way or until the
  // next opening once it settled, one earlier opening's that closed mid-send.
  const retire = (isOpening: boolean): number | undefined => {
    let standing: number | undefined;
    for (const opening of [formOpening, standingOpening]) {
      if (opening === undefined) {
        continue;
      }
      const { kind } = outcomeFor(opening);
      if (kind === "sending" || (!isOpening && kind === "refused" && standing === undefined)) {
        standing = opening;
      } else {
        onDropOutcome(opening);
      }
    }
    return standing;
  };
  const openForm = (draft: ServerDraft): void => {
    const standing = retire(true);
    // A new opening remounts the form, so nothing an earlier form held is carried over.
    const opening = mintOpening();
    setAdding({ opened: { kind: "form", draft }, formOpening: opening, standingOpening: standing });
  };
  const show = (shown: OpenedAdding): void => {
    const standing = retire(false);
    setAdding({ opened: shown, formOpening: undefined, standingOpening: standing });
  };
  const formOutcome = formOpening === undefined ? undefined : outcomeFor(formOpening);
  const isFormShown = opened.kind === "form" && formOutcome?.kind !== "serverSent";
  const standingOutcome = standingOpening === undefined ? undefined : outcomeFor(standingOpening);
  return (
    <section className="meridian-mcp__adding" aria-label={MCP_CONTROLS.add.label}>
      <div className="meridian-mcp__adding-head">
        {props.statusCheck}
        <span className="meridian-mcp__add-actions">
          <button
            {...settingsControlAnchor(MCP_CONTROLS.add)}
            type="button"
            className="meridian-settings-page__action meridian-settings-page__action--primary meridian-action-button"
            onClick={() => {
              openForm(EMPTY_SERVER_DRAFT);
            }}
          >
            {MCP_CONTROLS.add.label}
          </button>
          <button
            {...settingsControlAnchor(MCP_CONTROLS.browse)}
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            onClick={() => {
              show({ kind: "browsing" });
            }}
          >
            {MCP_CONTROLS.browse.label}
          </button>
        </span>
      </div>
      {standingOutcome === undefined ? null : (
        <MutationOutcomeLine
          outcome={standingOutcome}
          sessionDirectory={sessionDirectory}
          clock={clock}
          refusalLineFor={addServerRefusalLine}
        />
      )}
      {opened.kind === "browsing" ? (
        <BrowseServers
          searchRegistry={searchRegistry}
          clock={clock}
          onPick={(server) => {
            openForm(serverDraftOf(server));
          }}
          onCancel={() => {
            show({ kind: "closed" });
          }}
        />
      ) : null}
      {opened.kind === "form" && formOpening !== undefined && formOutcome !== undefined ? (
        isFormShown ? (
          <AddServerForm
            key={formOpening}
            draft={opened.draft}
            outcome={formOutcome}
            projects={projects}
            isAnotherSendInFlight={standingOutcome?.kind === "sending"}
            onSend={(binding, config, keep) => {
              if (standingOpening !== undefined) {
                onDropOutcome(standingOpening);
                setAdding({ opened, formOpening, standingOpening: undefined });
              }
              onAdd(formOpening, binding, config, keep);
            }}
            onCancel={() => {
              show({ kind: "closed" });
            }}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        ) : (
          <MutationOutcomeLine
            outcome={formOutcome}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        )
      ) : null}
    </section>
  );
}

/** Which of `Add a server` and `Browse servers` is open, the form with what it opened with. */
type OpenedAdding =
  | { readonly kind: "closed" }
  | { readonly kind: "browsing" }
  | { readonly kind: "form"; readonly draft: ServerDraft };

/**
 * What is open, the latest opening of the form, and an earlier opening whose outcome stands under
 * the line because its form closed while its send was on its way.
 */
interface ServerAddingState {
  readonly opened: OpenedAdding;
  readonly formOpening: number | undefined;
  readonly standingOpening: number | undefined;
}

/** Nothing open, and no form opened yet. */
const CLOSED_ADDING: ServerAddingState = {
  opened: { kind: "closed" },
  formOpening: undefined,
  standingOpening: undefined,
};
