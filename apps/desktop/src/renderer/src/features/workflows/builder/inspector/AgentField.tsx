import { refusedActWords } from "#renderer/lib/code-words.js";
import type { WorkflowLeafParamSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { AxisCombobox } from "#renderer/components/AxisField/AxisCombobox.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import {
  modelKeyOf,
  modelLabel,
  modelsFor,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { useEffect } from "react";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useBindingCatalog } from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import { ActionButton } from "../../components/ActionButton.js";
import type { Inspection } from "./context.js";

/** Keep only the axes changed on this step. Every other axis follows its sidekick. */
export function AgentField(props: {
  readonly inspection: Inspection;
  readonly field: WorkflowLeafParamSpec;
  readonly params: Record<string, unknown>;
  readonly value: unknown;
  readonly update: (params: Record<string, unknown>) => void;
}): React.JSX.Element {
  const { registry } = props.inspection.editing;
  const reading = useBindingCatalog();
  const { catalog, sections } = reading;
  const choices =
    registry.state.status === "served"
      ? registry.state.definitions.filter((agent) => !agent.orphaned)
      : [];
  const selected = choices.find((row) => row.definitionId === props.value);
  const { binding: raw, ...other } = props.params;
  const binding = (raw ?? {}) as Record<string, unknown>;
  const defaults = selected?.bindings.default;
  const general = props.field.required !== true;
  const initialProvider = sections.find((section) =>
    reading.accounts?.some(
      (account) => account.provider === section.provider && account.isDefault === true,
    ),
  )?.provider;
  const prefill =
    general && props.value === undefined && binding["providerName"] === undefined
      ? initialProvider
      : undefined;
  const latest = useLatestRef(props);
  useEffect(() => {
    if (prefill === undefined) return;
    const { params, update } = latest.current;
    update({
      ...params,
      binding: {
        ...(params["binding"] as Record<string, unknown> | undefined),
        providerName: prefill,
      },
    });
  }, [latest, prefill]);
  const provider = sections.find(
    (row) => row.provider === (binding["providerName"] ?? defaults?.providerName),
  );
  const saved =
    selected?.bindings.overrides.find((row) => row.providerName === provider?.provider) ??
    (defaults?.providerName === provider?.provider ? defaults : undefined);
  function resolved(axis: "modelId" | "largerWindow" | "effort" | "providerAccountId"): unknown {
    return Object.hasOwn(binding, axis) ? binding[axis] : saved?.[axis];
  }
  const models = catalog === undefined ? [] : modelsFor(catalog, provider?.provider);
  const ids =
    provider === undefined
      ? []
      : models.map((model) => modelKeyOf(provider.provider, model.id, model.largerWindow));
  const chosen = models.findIndex((model) =>
    resolved("modelId") === undefined
      ? model.isDefault
      : model.id === resolved("modelId") &&
        model.largerWindow === Boolean(resolved("largerWindow")),
  );
  const levels = models[chosen]?.effortLevels;
  const defaultModel = models.find((model) => model.isDefault);
  const accounts = reading.accounts?.filter((row) => row.provider === provider?.provider) ?? [];
  function bind(patch: Record<string, unknown>, reset = false): void {
    const changed = reset ? patch : { ...binding, ...patch };
    const overrides = Object.fromEntries(
      Object.entries(changed).filter(
        ([name, value]) =>
          value !== undefined &&
          (name === "providerName"
            ? value !== defaults?.providerName
            : value !==
              ((saved as Record<string, unknown> | undefined)?.[name] ??
                (name === "modelId" ? defaultModel?.id : null))),
      ),
    );
    props.update(Object.keys(overrides).length > 0 ? { ...other, binding: overrides } : other);
  }
  const input = typeof props.value === "string" ? props.value : "";
  return (
    <fieldset>
      <legend>{props.field.label}</legend>
      <AxisCombobox
        label="Sidekick"
        options={[...(general ? [""] : []), ...choices.map((agent) => agent.definitionId)]}
        value={input === "" && !general ? undefined : input}
        labelOf={(id) =>
          id === ""
            ? "General"
            : (choices.find((agent) => agent.definitionId === id)?.name ?? "Missing sidekick")
        }
        onValueChange={(id) => {
          const changed = { ...other };
          delete changed[props.field.id];
          if (id) changed[props.field.id] = id;
          else if (general && initialProvider !== undefined)
            changed["binding"] = { providerName: initialProvider };
          props.update(changed);
        }}
      />
      {registry.state.status === "failed" && (
        <p role="alert">
          {refusedActWords("load sidekicks", registry.state.refusal)}
          <TryAgainButton onPress={registry.readAgain} />
        </p>
      )}
      {input !== "" && selected === undefined && registry.state.status === "served" && (
        <p role="alert">This sidekick is missing. Choose another sidekick.</p>
      )}
      <AxisCombobox
        label="Provider"
        options={sections.map((section) => section.provider)}
        value={provider?.provider}
        labelOf={(id) => sections.find((row) => row.provider === id)?.name ?? id}
        isOverridden={binding["providerName"] !== undefined}
        onValueChange={(providerName) => {
          bind({ providerName }, true);
        }}
      />
      <AxisCombobox
        label="Model"
        options={ids}
        value={ids[chosen]}
        isOverridden={binding["modelId"] !== undefined}
        labelOf={(id) => {
          const row = models[ids.indexOf(id)];
          return row === undefined ? id : modelLabel(row);
        }}
        onValueChange={(id) => {
          const model = id === undefined ? undefined : models[ids.indexOf(id)];
          bind({
            modelId: model?.id,
            largerWindow: model?.largerWindow ? model.contextWindow : null,
            effort: undefined,
          });
        }}
      />
      {levels !== undefined && levels.length > 0 && (
        <AxisCombobox
          label="Effort"
          options={["", ...levels]}
          labelOf={(value) => (value === "" ? "Default" : effortWord(value))}
          value={String(resolved("effort") ?? "")}
          isOverridden={binding["effort"] !== undefined}
          onValueChange={(effort) => {
            bind({ effort: effort || null });
          }}
        />
      )}
      {provider !== undefined && (
        <AxisCombobox
          label="Account"
          options={["", ...accounts.map((row) => row.accountId)]}
          value={String(resolved("providerAccountId") ?? "")}
          isOverridden={binding["providerAccountId"] !== undefined}
          labelOf={(id) =>
            id === ""
              ? "Default"
              : (accounts.find((row) => row.accountId === id)?.label ?? "Removed account")
          }
          onValueChange={(account) => {
            bind({ providerAccountId: account || null });
          }}
        />
      )}
      {reading.accountError !== undefined && (
        <p role="alert">
          {reading.accountError}
          <TryAgainButton onPress={reading.retryAccounts} />
        </p>
      )}
      {reading.modelError !== undefined && (
        <p role="alert">
          {reading.modelError}
          <TryAgainButton onPress={reading.retryModels} />
        </p>
      )}
      {raw !== undefined && (
        <ActionButton
          onClick={() => {
            props.update(
              props.value === undefined && general && initialProvider !== undefined
                ? { ...other, binding: { providerName: initialProvider } }
                : other,
            );
          }}
        >
          Reset overrides
        </ActionButton>
      )}
    </fieldset>
  );
}
