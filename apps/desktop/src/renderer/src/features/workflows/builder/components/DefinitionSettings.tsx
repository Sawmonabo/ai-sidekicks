import { EnabledSwitch } from "../../definitions/components/EnabledSwitch.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useContext, useId, useState } from "react";
import { WorkflowServiceReadyContext } from "../../service-ready.js";
import { Menu } from "@base-ui/react/menu";
import type { PermissionLevel } from "@ai-sidekicks/contracts/session/controls/methods";
import type { WorkflowBackgroundBrowser } from "@ai-sidekicks/contracts/workflow/definition/builder";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { LEVEL_WORDS, PERMISSION_ORDER } from "#renderer/components/LeadControls/levels.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import type { GlyphName } from "#renderer/styles/glyphs.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import {
  useDraftProviderFailure,
  useProviderSections,
} from "#renderer/store/providers/hooks/useProviderSections.js";
import { scheduledFire } from "../../definitions/rows.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import type { BuilderLocation } from "../author.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";

const SANDBOXED = { value: "sandboxed", label: "Sandboxed" } as const;
const NOT_SANDBOXED = { value: "notSandboxed", label: "Not sandboxed" } as const;

/** Definition settings persist independently of the immutable version body. */
export function DefinitionSettings(props: {
  readonly location: BuilderLocation;
  readonly editing: WorkflowEditing;
  readonly summary: WorkflowDefinitionSummary | undefined;
  readonly locale: string;
}): React.JSX.Element {
  const { editing, location, summary, locale } = props;
  const { saved, document, change, setting } = editing;
  const { bridge } = location.sources;
  const sections = useProviderSections();
  const providerFailure = useDraftProviderFailure();
  const [tag, setTag] = useState("");
  const tagChoices = useId();
  const tags = document.tags ?? [];
  const choices = [...new Set(location.definitions?.flatMap((row) => row.tags))].filter(
    (value) => !tags.includes(value),
  );
  const changeTags = useWorkflowCall(
    (next: string[]) =>
      callDaemon(bridge, "workflow.tags.update", { definitionId: saved!.id, tags: next }),
    (_result, next) => {
      editing.tagsChanged(next);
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
  const ready = useContext(WorkflowServiceReadyContext);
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
        className="meridian-workflow-setting"
        disabled={document.trigger === undefined}
        onClick={() => {
          if (document.trigger !== undefined) editing.select([document.trigger.id]);
        }}
      >
        <Glyph name="clock" />
        {saved !== undefined && summary === undefined
          ? "Schedule"
          : schedule?.nextFireAt === undefined
            ? "Schedule · off"
            : scheduledFire(schedule.nextFireAt, locale, schedule.timeZone)}
      </ActionButton>
      {location.definitionsFailure !== undefined ? (
        <InlineRefusal {...location.definitionsFailure} />
      ) : saved !== undefined && location.definitions === undefined ? (
        <LoadingNotice
          clock={location.sources.clock}
          placement="inline"
          title="Loading workflows…"
        />
      ) : null}
      {summary !== undefined && (
        <label>
          <EnabledSwitch bridge={bridge} definition={summary} refresh={location.refresh} /> Enabled
        </label>
      )}
      {ready && (
        <>
          <SettingPicker
            name="Permission level"
            glyph="lock"
            disabled={saved === undefined || level.state.kind === "sending"}
            value={saved?.permissionLevel ?? "yolo"}
            choices={PERMISSION_ORDER.map((value) => ({ value, label: LEVEL_WORDS[value] }))}
            change={level.take}
          />
          <BrowserPicker
            bridge={bridge}
            value={saved?.backgroundBrowser ?? "settingsDefault"}
            disabled={saved === undefined || browser.state.kind === "sending"}
            change={browser.take}
          />
          <SettingPicker
            name="Provider"
            glyph="plug"
            disabled={
              !!providerFailure ||
              saved === undefined ||
              provider.state.kind === "sending" ||
              sections.length === 0
            }
            value={saved?.provider}
            choices={sections.map(({ provider, name }) => ({ value: provider, label: name }))}
            change={provider.take}
          />
        </>
      )}
      {[level, browser, provider, changeTags].map(({ state }, index) =>
        state.kind === "refused" ? (
          <small key={index}>
            <AnnouncedLine
              element="span"
              words={refusedActWords("save this setting", state.refusal)}
              attempt={state.refusal}
              politeness="assertive"
            />
          </small>
        ) : null,
      )}
    </>
  );
}

function BrowserPicker(props: {
  readonly bridge: PlatformBridge;
  readonly value: WorkflowBackgroundBrowser;
  readonly disabled: boolean;
  readonly change: (value: WorkflowBackgroundBrowser) => void;
}): React.JSX.Element {
  const { settings } = useMachineSettings(props.bridge);
  const defaultBrowser = settings.sandboxBackgroundBrowser ? SANDBOXED : NOT_SANDBOXED;
  return (
    <SettingPicker<WorkflowBackgroundBrowser>
      name="Browser"
      showName
      glyph="browser"
      disabled={props.disabled}
      value={props.value}
      choices={[
        { value: "settingsDefault", label: "Settings default", detail: defaultBrowser.label },
        SANDBOXED,
        NOT_SANDBOXED,
      ]}
      change={props.change}
    />
  );
}

function SettingPicker<Value extends string>(props: {
  readonly name: string;
  readonly showName?: boolean;
  readonly glyph: GlyphName;
  readonly disabled: boolean;
  readonly value: Value | undefined;
  readonly choices: readonly { value: Value; label: string; detail?: string }[];
  readonly change: (value: Value) => void;
}): React.JSX.Element {
  const selected = props.choices.find((choice) => choice.value === props.value);
  const label = selected?.label ?? props.value ?? props.name;
  const fullName = [props.name, label === props.name ? undefined : label, selected?.detail]
    .filter(Boolean)
    .join(" · ");
  const visible = props.showName && label !== props.name ? `${props.name} · ${label}` : label;
  return (
    <Menu.Root>
      <HoverLabel
        text={fullName}
        textRole={fullName === visible ? "visible-text" : "spoken"}
        side="bottom"
      >
        <Menu.Trigger
          className="meridian-workflow-setting"
          aria-label={fullName}
          disabled={props.disabled}
        >
          <Glyph name={props.glyph} />
          {visible}
        </Menu.Trigger>
      </HoverLabel>
      <OverlayMenuPopup className="meridian-workflow-popup meridian-workflows-actions">
        <Menu.RadioGroup value={props.value ?? null} aria-label={props.name}>
          {props.choices.map(({ value, label, detail }) => (
            <Menu.RadioItem
              key={value}
              value={value}
              disabled={props.disabled}
              label={label}
              onClick={() => {
                if (!props.disabled && value !== props.value) props.change(value);
              }}
              closeOnClick
            >
              {label}
              {detail === undefined ? null : ` · ${detail}`}
              <Menu.RadioItemIndicator>
                <Glyph name="check" />
              </Menu.RadioItemIndicator>
            </Menu.RadioItem>
          ))}
        </Menu.RadioGroup>
      </OverlayMenuPopup>
    </Menu.Root>
  );
}
