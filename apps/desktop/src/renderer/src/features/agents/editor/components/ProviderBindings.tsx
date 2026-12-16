import type { AgentListedProviderBinding } from "@ai-sidekicks/contracts/agent/definition";
import { AxisCombobox } from "#renderer/components/AxisField/AxisCombobox.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import {
  modelForBinding,
  modelKeyOf,
  modelLabel,
  modelsFor,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import type { BindingCatalog } from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import { emptyBinding, type DefinitionDraft } from "../draft.js";

/** Each provider appears once. An override is a complete binding, independent of the default. */
export function ProviderBindings(props: {
  readonly reading: BindingCatalog;
  readonly bindings: DefinitionDraft["bindings"];
  readonly onChange: ((bindings: DefinitionDraft["bindings"]) => void) | undefined;
}): React.JSX.Element {
  const { reading, bindings, onChange } = props;
  const { catalog, sections } = reading;
  const clock = useClock();
  const free = sections.filter(
    (provider) => !bindings.some((binding) => binding?.providerName === provider.provider),
  );
  return (
    <section className="meridian-agent-stack">
      <h2>Provider bindings</h2>
      {reading.accountError !== undefined && (
        <CatalogFailure words={reading.accountError} retry={reading.retryAccounts} />
      )}
      {reading.modelError !== undefined ? (
        <CatalogFailure words={reading.modelError} retry={reading.retryModels} />
      ) : (
        catalog === undefined && <LoadingNotice clock={clock} title="Loading…" />
      )}
      {bindings.map((binding, index) => {
        const choices = sections.filter(
          (section) => section.provider === binding?.providerName || free.includes(section),
        );
        const change =
          onChange === undefined
            ? undefined
            : (next: AgentListedProviderBinding) => onChange(bindings.with(index, next));
        return (
          <div key={index} className="meridian-agent-binding">
            <div className="meridian-agent-inline">
              <strong>{index === 0 ? "Default" : "Override"}</strong>
              {index > 0 && onChange !== undefined && (
                <button
                  type="button"
                  className="meridian-clickable-word"
                  onClick={() => onChange(bindings.filter((_, at) => at !== index))}
                >
                  Remove override
                </button>
              )}
            </div>
            {binding?.unsupportedProviderName !== undefined ? (
              <div className="meridian-agent-stack">
                <span>Provider · {binding.unsupportedProviderName}</span>
                <span className="meridian-agent-warning">
                  This sidekick names {binding.unsupportedProviderName}, which this app doesn’t run.
                  {change !== undefined && " Use another provider instead?"}
                </span>
                {change !== undefined && (
                  <div className="meridian-agent-inline">
                    {free.map((section) => (
                      <button
                        type="button"
                        key={section.provider}
                        className="meridian-link-button"
                        onClick={() => change(emptyBinding(section.provider))}
                      >
                        Use {section.name}
                      </button>
                    ))}
                  </div>
                )}
                <span>Model · {binding.modelId}</span>
                {binding.effort !== null && <span>Effort · {effortWord(binding.effort)}</span>}
              </div>
            ) : (
              <div className="meridian-agent-axes">
                {change === undefined ? (
                  <span>
                    Provider · {binding !== null && providerNameOf(sections, binding.providerName)}
                  </span>
                ) : (
                  <AxisCombobox
                    label="Provider"
                    options={choices.map((choice) => choice.provider)}
                    labelOf={(id) => choices.find((choice) => choice.provider === id)?.name ?? ""}
                    value={binding?.providerName}
                    onValueChange={(id) => {
                      const section = choices.find((choice) => choice.provider === id);
                      if (section !== undefined && section.provider !== binding?.providerName)
                        change(emptyBinding(section.provider));
                    }}
                  />
                )}
                {binding === null ? (
                  <span className="meridian-agent-note">Choose a provider first</span>
                ) : (
                  <BindingAxes binding={binding} reading={reading} change={change} />
                )}
              </div>
            )}
          </div>
        );
      })}
      {sections.length === 0 && <span>No provider installed</span>}
      {onChange !== undefined && free[0] !== undefined && !bindings.includes(null) && (
        <button
          type="button"
          className="meridian-link-button"
          onClick={() => {
            const only = free.length === 1 ? free[0] : undefined;
            onChange([...bindings, only === undefined ? null : emptyBinding(only.provider)]);
          }}
        >
          Add override
        </button>
      )}
    </section>
  );
}

/** The saved or resolved model, effort and account for one provider. */
export function BindingAxes({
  binding,
  reading,
  change,
}: {
  readonly binding: Extract<AgentListedProviderBinding, { providerName: string }>;
  readonly reading: BindingCatalog;
  readonly change: ((binding: AgentListedProviderBinding) => void) | undefined;
}): React.JSX.Element {
  const { catalog } = reading;
  const { providerName, modelId, largerWindow, effort, providerAccountId } = binding;
  const report = catalog?.models.providers.find((entry) => entry.providerName === providerName);
  const models = catalog === undefined ? [] : modelsFor(catalog, providerName);
  const current = modelForBinding(catalog, providerName, modelId, largerWindow);
  const ids = models.map((model) => modelKeyOf(providerName, model.id, model.largerWindow));
  const levels = current?.effortLevels ?? [];
  const accounts = reading.accounts?.filter((account) => account.provider === providerName) ?? [];
  const account = accounts.find((row) => row.accountId === providerAccountId);
  const unknownAccount =
    providerAccountId !== null && reading.accounts !== undefined && account === undefined;
  const missing = report?.models !== undefined && modelId !== "" && current === undefined;
  const fallbackAccount =
    providerAccountId === null
      ? "Default"
      : (account?.label ?? (unknownAccount ? "Removed account" : "Loading…"));
  if (change === undefined)
    return (
      <>
        <span>Model · {current === undefined ? modelId : modelLabel(current)}</span>
        <span>Effort · {effort === null ? "Default" : effortWord(effort)}</span>
        <span>Account · {fallbackAccount}</span>
      </>
    );
  return (
    <>
      {report?.failure !== undefined ? (
        <CatalogFailure
          words={`Couldn't load models for ${providerNameOf(reading.sections, providerName)}`}
          retry={reading.retryModels}
        />
      ) : models.length === 0 ? (
        <span>
          {modelId || "Model"}
          {catalog !== undefined && " · No models available"}
        </span>
      ) : (
        <AxisCombobox
          label="Model"
          options={ids}
          value={
            current === undefined
              ? undefined
              : modelKeyOf(providerName, current.id, current.largerWindow)
          }
          labelOf={(id) => {
            const model = models[ids.indexOf(id)];
            return model === undefined ? "" : modelLabel(model);
          }}
          advisory={missing ? `${modelId} is no longer available` : undefined}
          onValueChange={(id) => {
            const model = id === undefined ? undefined : models[ids.indexOf(id)];
            if (model === undefined || model === current) return;
            const { largerWindow: _previous, ...rest } = binding;
            change({
              ...rest,
              modelId: model.id,
              ...(model.largerWindow && model.contextWindow !== undefined
                ? { largerWindow: model.contextWindow }
                : {}),
            });
          }}
        />
      )}
      {levels.length > 0 && (
        <AxisCombobox
          label="Effort"
          options={["", ...levels]}
          labelOf={(value) => (value === "" ? "Default" : effortWord(value))}
          value={effort ?? ""}
          onValueChange={(next) => change({ ...binding, effort: next || null })}
        />
      )}
      {current !== undefined && effort !== null && !levels.includes(effort) && (
        <span className="meridian-agent-warning">
          Stored effort · {effortWord(effort)}.{" "}
          {levels.length === 0
            ? "This model lists no effort levels"
            : `Available · ${levels.map(effortWord).join(", ")}.`}{" "}
          <button
            type="button"
            className="meridian-link-button"
            onClick={() => change({ ...binding, effort: null })}
          >
            Use default
          </button>
        </span>
      )}
      {reading.accounts !== undefined && (
        <AxisCombobox
          label="Account"
          options={["", ...accounts.map((row) => row.accountId)]}
          value={providerAccountId ?? ""}
          labelOf={(id) => {
            if (!id) return "Default";
            const selected = accounts.find((row) => row.accountId === id);
            return selected === undefined
              ? "Removed account"
              : selected.label + (selected.isDefault ? " · Default" : "");
          }}
          advisory={unknownAccount ? "This account is no longer available" : undefined}
          onValueChange={(id) =>
            change({
              ...binding,
              providerAccountId: accounts.find((row) => row.accountId === id)?.accountId ?? null,
            })
          }
        />
      )}
    </>
  );
}
