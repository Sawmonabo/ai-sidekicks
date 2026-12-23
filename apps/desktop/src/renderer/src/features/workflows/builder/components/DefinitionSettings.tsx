import { EnabledSwitch } from "../../definitions/components/EnabledSwitch.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useId, useState } from "react";
import type { PermissionLevel } from "@ai-sidekicks/contracts/session/controls/methods";
import type { WorkflowBackgroundBrowser } from "@ai-sidekicks/contracts/workflow/definition/builder";
import { LEVEL_WORDS, PERMISSION_ORDER } from "#renderer/components/LeadControls/levels.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { scheduledFire } from "../../definitions/rows.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import type { BuilderLocation } from "../author.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";

const BROWSERS: Readonly<Record<WorkflowBackgroundBrowser, string>> = {
  settingsDefault: "Settings default",
  sandboxed: "Sandboxed",
  notSandboxed: "Not sandboxed",
};

/** Definition settings persist independently of the immutable version body. */
export function DefinitionSettings(props: {
  readonly location: BuilderLocation;
  readonly editing: WorkflowEditing;
}): React.JSX.Element {
  const { editing, location } = props;
  const { saved, document, change, setting } = editing;
  const { bridge } = location.sources;
  const id = saved?.id;
  const summary = location.definitions.find((row) => row.id === id);
  const sections = useProviderSections();
  const locale = useClockLocale();
  const { settings } = useMachineSettings(bridge);
  const [tag, setTag] = useState("");
  const tagChoices = useId();
  const tags = document.tags ?? [];
  const choices = [...new Set(location.definitions.flatMap((row) => row.tags))].filter(
    (value) => !tags.includes(value),
  );
  const changeTags = useWorkflowCall(
    (next: string[]) =>
      callDaemon(bridge, "workflow.tags.update", { definitionId: saved!.id, tags: next }),
    (_result, next) => {
      editing.metadata({ tags: next });
      setTag("");
      location.refresh();
    },
  );
  const level = useWorkflowCall(
    (value: PermissionLevel) =>
      callDaemon(bridge, "workflow.permissionLevel.update", {
        definitionId: saved!.id,
        level: value,
      }),
    (value) => {
      setting({ permissionLevel: value.level });
    },
  );
  const browser = useWorkflowCall(
    (pick: WorkflowBackgroundBrowser) =>
      callDaemon(bridge, "workflow.backgroundBrowser.update", { definitionId: saved!.id, pick }),
    (value) => {
      setting({ backgroundBrowser: value.pick });
    },
  );
  const provider = useWorkflowCall(
    (value: (typeof sections)[number]["provider"]) =>
      callDaemon(bridge, "workflow.provider.update", { definitionId: saved!.id, provider: value }),
    (value) => {
      setting({ provider: value.provider });
    },
  );
  function updateTags(next: string[]): void {
    if (saved !== undefined) {
      changeTags.take(next);
      return;
    }
    change({ ...document, tags: next });
    setTag("");
  }
  const schedule = summary?.schedule;
  return (
    <>
      {tags.map((value) => (
        <ActionButton
          key={value}
          aria-label={`Remove tag ${value}`}
          disabled={changeTags.state.kind === "sending"}
          onClick={() => {
            updateTags(tags.filter((item) => item !== value));
          }}
        >
          {value} ×
        </ActionButton>
      ))}
      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (tag.trim() !== "") updateTags([...tags, tag.trim()]);
        }}
      >
        <input
          className="meridian-workflow-tag-field"
          list={tagChoices}
          aria-label="Add tag"
          placeholder="Add tag"
          disabled={changeTags.state.kind === "sending"}
          value={tag}
          onChange={(event) => {
            setTag(event.target.value);
          }}
        />
        <datalist id={tagChoices}>
          {choices.map((value) => (
            <option key={value} value={value} />
          ))}
        </datalist>
      </form>
      <ActionButton
        disabled={document.trigger === undefined}
        onClick={() => {
          if (document.trigger !== undefined) editing.select([document.trigger.id]);
        }}
      >
        Schedule ·{" "}
        {schedule?.nextFireAt === undefined
          ? "off"
          : scheduledFire(schedule.nextFireAt, locale, schedule.timeZone)}
      </ActionButton>
      {summary !== undefined && (
        <label>
          <EnabledSwitch bridge={bridge} definition={summary} refresh={location.refresh} /> Enabled
        </label>
      )}
      <select
        aria-label="Permission level"
        disabled={saved === undefined || level.state.kind === "sending"}
        value={saved?.permissionLevel ?? "yolo"}
        onChange={(event) => {
          level.take(event.target.value as PermissionLevel);
        }}
      >
        {PERMISSION_ORDER.map((value) => (
          <option key={value} value={value}>
            {LEVEL_WORDS[value]}
          </option>
        ))}
      </select>
      <select
        aria-label="Background browser"
        disabled={saved === undefined || browser.state.kind === "sending"}
        value={saved?.backgroundBrowser ?? "settingsDefault"}
        onChange={(event) => {
          browser.take(event.target.value as WorkflowBackgroundBrowser);
        }}
      >
        {Object.entries(BROWSERS).map(([value, words]) => (
          <option key={value} value={value}>
            Browser · {words}
            {value === "settingsDefault"
              ? ` · ${settings.sandboxBackgroundBrowser ? BROWSERS.sandboxed : BROWSERS.notSandboxed}`
              : ""}
          </option>
        ))}
      </select>
      <select
        aria-label="Provider"
        disabled={saved === undefined || provider.state.kind === "sending"}
        value={saved?.provider ?? ""}
        onChange={(event) => {
          provider.take(event.target.value as (typeof sections)[number]["provider"]);
        }}
      >
        <option value="" disabled>
          Provider
        </option>
        {sections.map((section) => (
          <option key={section.provider} value={section.provider}>
            {section.name}
          </option>
        ))}
      </select>
      {[level, browser, provider, changeTags].map(({ state }, index) =>
        state.kind === "refused" ? (
          <small role="alert" key={index}>
            {refusedActWords("save this setting", state.refusal)}
          </small>
        ) : null,
      )}
    </>
  );
}
