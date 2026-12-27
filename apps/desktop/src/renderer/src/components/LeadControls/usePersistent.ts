import { useLayoutEffect, useState } from "react";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { LastLeadModel } from "@ai-sidekicks/contracts/machine/settings";

import type { ComposerControl } from "#renderer/hooks/useComposerControls.js";
import { modelsFor } from "#renderer/lib/provider-binding/driver-catalog.js";
import type { LeadControlsProps } from "./LeadControls.js";

/** Choose an eligible alternative without touching the ordinary model selection. */
export interface AlternativeMenu {
  readonly rows: readonly ProviderModel[];
  readonly cancel: () => void;
  readonly choose: (row: ProviderModel) => void;
}

/** Defer the command until the person picks a compatible model or dismisses the menu. */
export function usePersistent(
  props: LeadControlsProps,
  target: (provider: ProviderId, row: ProviderModel) => Omit<LastLeadModel, "effort">,
): {
  readonly control: ComposerControl;
  readonly menu: AlternativeMenu | undefined;
} {
  const { history, sessionMode, provider, modelId, model, effort, catalog, onToggle } = props;
  const scope = props.resolved?.effortScope;
  const toggle = model?.effortToggle;
  const [picker, setPicker] = useState<{
    readonly finish: (accepted: boolean | Promise<boolean>) => void;
    readonly source: string;
    readonly history: LeadControlsProps["history"];
  }>();
  const source = JSON.stringify([
    provider,
    scope,
    sessionMode,
    modelId,
    props.largerWindow,
    effort,
  ]);
  const active = toggle !== undefined && effort === toggle.level;
  const rows =
    catalog === undefined || active || toggle?.canEnable
      ? []
      : modelsFor(catalog, provider).filter(
          (row) => row.effortToggle?.canEnable && row.effortToggle.level === toggle?.level,
        );
  const available =
    scope &&
    sessionMode &&
    provider &&
    model &&
    modelId &&
    toggle &&
    !toggle.requiresOrdinaryUsage &&
    (active || toggle.canEnable || rows.length > 0) &&
    props.onEffort &&
    onToggle &&
    !props.disabled;
  useLayoutEffect(() => {
    if (scope && sessionMode && toggle) history.observe(scope, sessionMode, effort, toggle.level);
  }, [history, scope, sessionMode, effort, toggle]);
  const stale =
    picker !== undefined &&
    (!available || picker.history !== history || picker.source !== source || rows.length === 0);
  if (stale) setPicker(undefined);
  useLayoutEffect(() => () => picker?.finish(false), [picker]);
  if (!available) {
    return {
      control: {
        unavailable: toggle?.requiresOrdinaryUsage
          ? "Persistent effort isn’t available while using Reserve"
          : onToggle === undefined
            ? "Wait for the current model change"
            : "Persistent effort isn’t available here",
      },
      menu: undefined,
    };
  }
  function change(row: ProviderModel): boolean | Promise<boolean> {
    const selected = row.effortToggle;
    if (!selected || !scope || !sessionMode || !modelId || !onToggle || !provider) return false;
    const level = active ? history.restore(scope, sessionMode, row) : selected.level;
    if (level === undefined) return false;
    return (
      onToggle(
        {
          scope,
          mode: sessionMode,
          sourceModelId: modelId,
          model: selected.model,
          level: selected.level,
        },
        level,
        row === model && selected.model === modelId ? undefined : target(provider, row),
      ) ?? true
    );
  }
  const control: ComposerControl = {
    description: active ? "Turn off persistent effort" : "Turn on persistent effort",
    empty: "No other effort level is available for this model",
    press: (argument) => {
      if (argument !== "" || picker !== undefined || !model) return false;
      if (rows.length === 0) return change(model);
      return new Promise<boolean>((finish) => setPicker({ finish, source, history }));
    },
  };
  return {
    control,
    menu:
      picker === undefined || stale
        ? undefined
        : {
            rows,
            cancel: () => setPicker(undefined),
            choose: (row) => {
              picker.finish(change(row));
              setPicker(undefined);
            },
          },
  };
}
