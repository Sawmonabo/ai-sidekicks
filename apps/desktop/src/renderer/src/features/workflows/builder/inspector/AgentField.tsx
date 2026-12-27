import { useDraftProviderFailure } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useEffect, useMemo } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { ProviderLeadReadRequest } from "@ai-sidekicks/contracts/provider/driver/methods";
import type { WorkflowLeafParamSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { AgentIdentity, AgentMark } from "#renderer/components/AgentIdentity/AgentIdentity.js";
import { AxisCombobox } from "#renderer/components/AxisField/AxisCombobox.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import {
  availableLevels,
  LEVEL_WORDS,
  nearestAvailableLevel,
} from "#renderer/components/LeadControls/levels.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { BILLING_MODE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import {
  explicitModelOf,
  modelForBinding,
  modelKeyOf,
  modelLabel,
  modelsFor,
  nativeModelId,
  nativeProviderOf,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { createDriverCatalogRead } from "#renderer/services/provider-models/catalog.js";
import {
  bindingModels,
  type BindingCatalog,
} from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import { createLeadRead } from "#renderer/services/provider-models/lead.js";
import { definitionLoadError } from "#renderer/store/agents/definitions.js";
import { catalogOrigin } from "#renderer/store/catalog-origin.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { agentChoice } from "../agents.js";
import type { Inspection } from "./context.js";

/** Keep only the rows changed on this step. Every other row follows its sidekick. */
export function AgentField(props: {
  readonly inspection: Inspection;
  readonly field: WorkflowLeafParamSpec;
  readonly params: Record<string, unknown>;
  readonly reading: BindingCatalog;
  readonly update: (params: Record<string, unknown>, key?: string) => void;
}): React.JSX.Element {
  const { registry, agents } = props.inspection.editing;
  const { field, params, reading } = props;
  const { sections } = reading;
  const providerFailure = useDraftProviderFailure();
  const { selected, binding, general, providerName, saved, issue, loadError } = agentChoice(
    agents,
    field,
    params,
  );
  const initialProvider = sections.find((section) =>
    reading.accounts?.some(
      (account) => account.provider === section.provider && account.isDefault === true,
    ),
  )?.provider;
  const defaultProvider = general ? initialProvider : selected?.bindings.default.providerName;
  const prefill =
    !providerFailure && general && providerName === undefined ? initialProvider : undefined;
  const latest = useLatestRef({ params, binding, update: props.update });
  useEffect(() => {
    if (prefill === undefined) return;
    const { params, binding, update } = latest.current;
    update({ ...params, binding: { ...binding, providerName: prefill } }, "placement");
  }, [latest, prefill]);
  const section = sections.find((section) => section.provider === providerName);
  const provider = section?.provider;
  const accounts = reading.accounts?.filter((row) => row.provider === provider) ?? [];
  const account = axis("providerAccountId");
  const payer = accounts.find((row) =>
    account.value === "" ? row.isDefault : row.accountId === account.value,
  );
  const { bridge, clock } = props.inspection.location.sources;
  const pinned = account.value !== "";
  const selectedPayer = pinned && loadError === undefined ? payer : undefined;
  const pinnedModels = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([
      selectedPayer?.provider,
      selectedPayer?.accountId,
      selectedPayer?.credentialGeneration,
      selectedPayer?.healthState,
    ]),
    () =>
      selectedPayer === undefined
        ? undefined
        : createDriverCatalogRead(bridge, clock, {
            payer: {
              providerName: selectedPayer.provider,
              providerAccountId: selectedPayer.accountId,
            },
          }),
  );
  const { catalog, modelError, modelRetryFor } = pinned ? bindingModels(pinnedModels) : reading;
  const report = catalog?.models.providers.find((row) => row.providerName === provider);
  const models = catalog === undefined ? [] : modelsFor(catalog, provider);
  const ids =
    provider === undefined
      ? []
      : models.map((model) => modelKeyOf(provider, model.id, model.largerWindow));
  const savedModel = general ? null : explicitModelOf(saved, nativeProviderOf(selected));
  const inherited = modelForBinding(catalog, provider, savedModel, saved?.largerWindow);
  const changedModel = Object.hasOwn(binding, "modelId") || Object.hasOwn(binding, "largerWindow");
  const modelId = binding["modelId"] ?? savedModel;
  const windowSize = Object.hasOwn(binding, "largerWindow")
    ? binding["largerWindow"]
    : saved?.largerWindow;
  const model = changedModel
    ? modelForBinding(
        catalog,
        provider,
        typeof modelId === "string" ? modelId : inherited && nativeModelId(inherited),
        typeof windowSize === "number" ? windowSize : undefined,
      )
    : inherited;
  const levels = model?.effortLevels;
  const speeds = model?.outputSpeedLevels ?? [];
  const speed = axis("outputSpeed");
  const { binding: _binding, ...other } = params;
  function bind(patch: Record<string, unknown>, replace = false): void {
    const changesTarget =
      Object.hasOwn(patch, "modelId") || Object.hasOwn(patch, "providerAccountId");
    const changed = replace
      ? patch
      : {
          ...binding,
          ...(changesTarget && typeof binding["outputSpeed"] === "string"
            ? { outputSpeed: undefined }
            : {}),
          ...patch,
        };
    const overrides = Object.fromEntries(
      Object.entries(changed).filter(([, value]) => value !== undefined),
    );
    props.update(
      general || Object.keys(overrides).length > 0 ? { ...other, binding: overrides } : other,
    );
  }
  function chooseProvider(name: string | undefined): void {
    if (name === providerName) return;
    // Account ids, model rows and options belong to the old provider.
    bind({ providerName: !general && name === defaultProvider ? undefined : name }, true);
  }
  function axis(key: NullableAxis) {
    const edited = Object.hasOwn(binding, key);
    const inheritedValue = key === "outputSpeed" ? undefined : saved?.[key];
    const value = edited ? binding[key] : inheritedValue;
    return {
      value: typeof value === "string" ? value : "",
      onReset: edited ? () => bind({ [key]: undefined }) : undefined,
      onValueChange: (next: string | undefined) => {
        if (next === undefined) return;
        // A present null clears a saved choice. An absent key inherits it.
        const choice = next || null;
        bind({ [key]: choice === (inheritedValue ?? null) ? undefined : choice });
      },
    };
  }
  const origins = useMemo(() => {
    const labels = new Map<string, string>();
    const first = new Map<string, string>();
    for (const definition of agents?.values() ?? []) {
      const origin = catalogOrigin(definition, sections);
      const key = JSON.stringify([definition.name, origin]);
      const previous = first.get(key);
      if (previous === undefined) {
        first.set(key, definition.definitionId);
        labels.set(definition.definitionId, origin);
      } else {
        // Two projects can supply identically named sidekicks from the same source.
        const firstDefinition = agents?.get(previous);
        if (firstDefinition !== undefined)
          labels.set(previous, `${origin} · ${firstDefinition.sourcePath}`);
        labels.set(definition.definitionId, `${origin} · ${definition.sourcePath}`);
      }
    }
    return labels;
  }, [agents, sections]);
  const choice = general ? "" : selected?.definitionId;
  const options = [...(field.required === true ? [] : [""]), ...(agents?.keys() ?? [])];
  const ready = general || (selected !== undefined && !loadError?.sourceUnavailable);
  const project = props.inspection.editing.document.trigger?.params["project"];
  return (
    <fieldset
      key={providerFailure ? "unavailable" : "ready"}
      inert={!!providerFailure}
      disabled={!!providerFailure}
    >
      <legend>
        {field.label}
        {field.required === true ? " *" : ""}
      </legend>
      <AxisCombobox
        label="Run as"
        showSelectedOption
        options={options}
        disabledReason={(id) => {
          const row = agents?.get(id);
          const error = row && definitionLoadError(row);
          return error?.sourceUnavailable ? error.reason : undefined;
        }}
        value={choice}
        labelOf={(id) => (id === "" ? "General" : (agents?.get(id)?.name ?? "Missing sidekick"))}
        renderOption={(id) => {
          if (id === "")
            return (
              <span className="meridian-agent-identity">
                <AgentMark definition={undefined} />
                General
              </span>
            );
          const definition = agents?.get(id);
          const origin = origins.get(id);
          return definition === undefined || origin === undefined ? undefined : (
            <AgentIdentity definition={definition} origin={origin} />
          );
        }}
        onValueChange={(id) => {
          if (id === undefined || id === choice) return;
          const changed = { ...other };
          delete changed[field.id];
          if (id !== "") changed[field.id] = id;
          else
            changed["binding"] =
              initialProvider === undefined ? {} : { providerName: initialProvider };
          props.update(changed);
        }}
      />
      {registry.state.status === "failed" && (
        <CatalogFailure
          words={refusedActWords("load sidekicks", registry.state.refusal)}
          attempt={registry.state.refusal}
          retry={registry.state.retryStanding === "spent" ? registry.readAgain : undefined}
        />
      )}
      {issue !== undefined && registry.state.status === "served" && <small>{issue}</small>}
      {ready && (
        <AxisCombobox
          label="Provider"
          options={sections.map((section) => section.provider)}
          disabledReason={(id) => selected && definitionLoadError(selected, id)?.reason}
          value={provider}
          labelOf={(id) => sections.find((row) => row.provider === id)?.name ?? id}
          onReset={
            binding["providerName"] !== undefined &&
            providerName !== defaultProvider &&
            (selected === undefined || definitionLoadError(selected) === undefined)
              ? () => chooseProvider(defaultProvider)
              : undefined
          }
          onValueChange={(name) => {
            if (name !== undefined) chooseProvider(name);
          }}
        />
      )}
      {ready && provider !== undefined && loadError === undefined && (
        <>
          {report?.failure !== undefined ? (
            <CatalogFailure
              words="Couldn’t load models"
              attempt={report.failure}
              retry={modelRetryFor(report.failure)}
            />
          ) : (
            <div className="meridian-workflow-line">
              <AxisCombobox
                label="Model"
                options={ids}
                value={
                  model === undefined
                    ? undefined
                    : modelKeyOf(provider, model.id, model.largerWindow)
                }
                onReset={
                  changedModel
                    ? () => bind({ modelId: undefined, largerWindow: undefined })
                    : undefined
                }
                labelOf={(id) => {
                  const row = models[ids.indexOf(id)];
                  return row === undefined ? "" : modelLabel(row);
                }}
                advisory={
                  model === undefined && typeof modelId === "string"
                    ? `Stored model · ${modelId}`
                    : undefined
                }
                onValueChange={(id) => {
                  const row = id === undefined ? undefined : models[ids.indexOf(id)];
                  if (row === undefined || row === model) return;
                  const larger = row.largerWindow ? row.contextWindow : undefined;
                  bind({
                    modelId: row === inherited ? undefined : nativeModelId(row),
                    largerWindow:
                      row === inherited
                        ? undefined
                        : (larger ?? (saved?.largerWindow === undefined ? undefined : null)),
                  });
                }}
              />
              {catalog !== undefined && models.length === 0 && <small>No models available</small>}
            </div>
          )}
          {(speeds.length > 1 || speed.value !== "" || speed.onReset !== undefined) && (
            <AxisCombobox
              label="Output speed"
              options={["", ...speeds.map(({ id }) => id)]}
              labelOf={(value) =>
                speeds.find(({ id }) => id === value)?.name ?? (value || "Default")
              }
              {...speed}
              advisory={
                speed.value !== "" && !speeds.some(({ id }) => id === speed.value)
                  ? `Stored speed · ${speed.value}`
                  : undefined
              }
            />
          )}
          {levels !== undefined && levels.length > 0 && (
            <AxisCombobox
              label="Effort"
              options={["", ...levels]}
              labelOf={(value) => (value === "" ? "Not set" : effortWord(value))}
              {...axis("effort")}
            />
          )}
          {reading.accounts !== undefined && (
            <AxisCombobox
              label="Account"
              options={["", ...accounts.map((row) => row.accountId)]}
              {...account}
              advisory={
                account.value !== "" && payer === undefined
                  ? "This account is no longer available."
                  : undefined
              }
              labelOf={(id) =>
                id === ""
                  ? "Default"
                  : (accounts.find((row) => row.accountId === id)?.label ?? "Removed account")
              }
              renderOption={(id) => {
                const row = accounts.find((row) => row.accountId === id);
                if (row === undefined) return "Default";
                return (
                  <span className="meridian-workflow-line">
                    {row.label}
                    <Chip label={BILLING_MODE_WORDS[row.billingMode]} />
                    {row.isDefault && <Chip label="Default" tone="accent" glyph="check" />}
                  </span>
                );
              }}
            />
          )}
          {props.inspection.editing.saved?.permissionLevel === "reviewed" &&
            section !== undefined &&
            model !== undefined &&
            payer !== undefined && (
              <ReviewedAvailability
                inspection={props.inspection}
                payer={payer}
                request={{
                  provider,
                  providerAccountId: payer.accountId,
                  modelId: nativeModelId(model),
                  ...(model.largerWindow && model.contextWindow !== undefined
                    ? { largerWindow: model.contextWindow }
                    : {}),
                  ...(typeof project === "string" && project !== "" && !project.startsWith("=")
                    ? { projectId: project as ProjectId }
                    : {}),
                }}
              />
            )}
        </>
      )}
      {reading.accountError && <InlineRefusal {...reading.accountError} />}
      {modelError !== undefined && <CatalogFailure {...modelError} retry={modelRetryFor()} />}
    </fieldset>
  );
}

type NullableAxis = "effort" | "providerAccountId" | "outputSpeed";

function ReviewedAvailability(props: {
  readonly inspection: Inspection;
  readonly request: ProviderLeadReadRequest;
  readonly payer: ListedProviderAccount;
}): React.JSX.Element | null {
  const { bridge, clock } = props.inspection.location.sources;
  const { state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([props.request, props.payer.credentialGeneration, props.payer.healthState]),
    () => createLeadRead(bridge, clock, props.request),
  );
  // An unanswered capability read retries on its own. Admission still checks at execution.
  if (state.kind !== "loaded") return null;
  const level = nearestAvailableLevel("reviewed", availableLevels(state.value));
  return level === undefined ? null : <small>Permission level · {LEVEL_WORDS[level]}</small>;
}
