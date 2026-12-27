import { Activity } from "react";
import {
  AGENT_ACCENT_HUES,
  type AgentDefinitionListEntry,
  type AgentMemoryScope,
} from "@ai-sidekicks/contracts/agent/definition";
import { AgentMark } from "#renderer/components/AgentIdentity/AgentIdentity.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { MarkdownField } from "#renderer/components/Markdown/MarkdownField.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { ProjectScope } from "#renderer/registries/screens/ProjectScope.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { CATALOG_ICONS } from "#renderer/styles/catalog-icons.js";
import { formatHueWheelTokenName, tokenReference } from "#renderer/styles/tokens.js";
import { estimatedTokens, type DefinitionDraft } from "../draft.js";
import { HandlerList } from "./HandlerList.js";
import { ToolAllowlist } from "./ToolAllowlist.js";

const MEMORY: Record<AgentMemoryScope, string> = {
  user: "All projects",
  project: "This project · in the repo",
  local: "This project · not in the repo",
};
const ICONS = [["agent", "Sidekick"], ...CATALOG_ICONS] as const;

/** The definition's provider-independent fields, values alone when a plugin owns the file. */
export function DefinitionFields(props: {
  readonly hasServiceAnswered: boolean;
  readonly draft: DefinitionDraft;
  readonly change: ((patch: Partial<DefinitionDraft>) => void) | undefined;
  readonly isNew: boolean;
  readonly source: AgentDefinitionListEntry | undefined;
  readonly frameStore: WindowStore;
}): React.JSX.Element {
  const { draft, change, frameStore } = props;
  const count = estimatedTokens(draft.instructions);
  const clock = useClock();
  const codeSpanReader = useCodeSpanReader();
  function textField(
    label: string,
    key: "name" | "description" | "goal" | "turnCap",
  ): React.JSX.Element {
    const value = draft[key] ?? "";
    const onChange = (event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>): void => {
      const next = event.currentTarget.value;
      change?.({ [key]: key === "goal" && !next ? null : next });
    };
    return (
      <label className="meridian-form__field">
        <strong>{label}</strong>
        {change === undefined ? (
          <span className="meridian-agent-value">{value || "None"}</span>
        ) : key === "goal" ? (
          <TextBox
            className="meridian-form__input meridian-agent-text"
            rows={2}
            maxRows={24}
            value={value}
            onChange={onChange}
          />
        ) : (
          <input
            type={key === "turnCap" ? "number" : "text"}
            min={key === "turnCap" ? 1 : undefined}
            className="meridian-form__input meridian-agent-input"
            value={value}
            onChange={onChange}
          />
        )}
      </label>
    );
  }
  return (
    <>
      {textField("Name", "name")}
      {props.hasServiceAnswered && props.isNew && change !== undefined && (
        <ProjectScope
          label="Global or project"
          description="Global · On this computer · Project · In the repository"
          frameStore={frameStore}
          projectId={draft.projectId}
          onPick={(projectId) => change({ projectId })}
        />
      )}
      {textField("Role", "description")}
      <div className="meridian-agent-stack">
        <div className="meridian-agent-inline meridian-agent-palette">
          <strong>Icon</strong>
          {change === undefined ? (
            <AgentMark definition={draft} />
          ) : (
            ICONS.map(([name, label]) => (
              <HoverLabel key={name} textRole="name" text={label}>
                <button
                  type="button"
                  className="meridian-agent-choice"
                  aria-pressed={(draft.icon ?? "agent") === name}
                  onClick={() => change({ icon: name === "agent" ? null : name })}
                >
                  <AgentMark definition={{ ...draft, icon: name }} />
                </button>
              </HoverLabel>
            ))
          )}
        </div>
        <div className="meridian-agent-inline meridian-agent-palette">
          <strong>Accent</strong>
          {change === undefined ? (
            draft.accentHue === null ? (
              "None"
            ) : (
              <AgentMark definition={draft} />
            )
          ) : (
            <>
              <button
                type="button"
                className="meridian-agent-choice"
                aria-pressed={draft.accentHue === null}
                onClick={() => change({ accentHue: null })}
              >
                None
              </button>
              {AGENT_ACCENT_HUES.map((hue, index) => (
                <button
                  type="button"
                  aria-label={`Accent ${index + 1}`}
                  aria-pressed={draft.accentHue === hue}
                  key={hue}
                  className="meridian-agent-choice"
                  onClick={() => change({ accentHue: hue })}
                >
                  <span
                    className="meridian-agent-hue"
                    style={{ backgroundColor: tokenReference(formatHueWheelTokenName(index)) }}
                  />
                </button>
              ))}
            </>
          )}
        </div>
        {!props.isNew && props.source?.origin === "provider" && (
          <span className="meridian-agent-note">
            Icon and accent saved on this computer · Provider file unchanged
          </span>
        )}
      </div>
      <div className="meridian-agent-stack">
        <Activity mode={props.hasServiceAnswered ? "visible" : "hidden"}>
          <MarkdownField
            heading={<strong>Instructions</strong>}
            text={draft.instructions}
            clock={clock}
            codeSpanReader={codeSpanReader}
          >
            {change && (
              <TextBox
                aria-label="Instructions"
                className="meridian-form__input meridian-agent-text"
                rows={5}
                maxRows={24}
                value={draft.instructions}
                onChange={(event) => change({ instructions: event.currentTarget.value })}
              />
            )}
          </MarkdownField>
        </Activity>
        <span className="meridian-agent-note">≈ {quantity(count, "token")}</span>
      </div>
      {textField("Goal", "goal")}
      <div className="meridian-agent-stack">
        {textField("Max turns", "turnCap")}
        <span className="meridian-agent-note">
          Stops the sidekick after this many turns · Leave empty for no limit
        </span>
      </div>
      <ToolAllowlist
        hasServiceAnswered={props.hasServiceAnswered}
        value={draft.toolAllowlist}
        bindings={draft.bindings}
        saved={props.source}
        onChange={change === undefined ? undefined : (toolAllowlist) => change({ toolAllowlist })}
      />
      <HandlerList
        value={draft.hooks}
        onChange={change === undefined ? undefined : (hooks) => change({ hooks })}
      />
      <div className="meridian-agent-stack">
        <label className="meridian-form__field">
          <strong>Memory</strong>
          {change === undefined ? (
            <span>{draft.memoryScope === null ? "None" : MEMORY[draft.memoryScope]}</span>
          ) : (
            <select
              className="meridian-form__input meridian-agent-input"
              value={draft.memoryScope ?? ""}
              onChange={(event) =>
                change({
                  memoryScope: (event.currentTarget.value || null) as AgentMemoryScope | null,
                })
              }
            >
              <option value="">None</option>
              {Object.entries(MEMORY).map(([scope, label]) => (
                <option key={scope} value={scope}>
                  {label}
                </option>
              ))}
            </select>
          )}
        </label>
        <span className="meridian-agent-note">
          Notes this sidekick keeps for itself · Reads the first 200 lines when it starts
        </span>
      </div>
      <div className="meridian-agent-stack">
        <strong>Skills</strong>
        <span className="meridian-agent-note">
          All skills available on the provider when the session starts ·{" "}
          <button
            type="button"
            className="meridian-link-button"
            onClick={() => frameStore.navigate({ kind: "skills" })}
          >
            Open Skills
          </button>
        </span>
      </div>
    </>
  );
}
