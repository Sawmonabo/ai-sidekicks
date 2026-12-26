// The driver catalog's shape, the answer of `provider.model.list`, and the selectors every axis
// control asks of it. A row is found by its model id and whether it is the larger window, since a
// model's two rows share the id. Effort levels are per model, and an absent list (`undefined`) is
// a different answer from an empty one. Speed levels are per model where the provider publishes
// them so, else the one list its section in the service's provider list carries.

import {
  PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE,
  PROVIDER_ACCOUNT_NOT_REGISTERED_CODE,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type {
  ProviderModelListResponse,
  ProviderReadFailure,
} from "@ai-sidekicks/contracts/provider/driver/methods";
import { findProviderModelRow } from "@ai-sidekicks/contracts/provider/driver/model-row";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { formatCompactCount } from "../wire/figures.js";

/** The catalog read's answer: each installed provider's models, or why they could not be read. */
export interface DriverCatalogReading {
  readonly models: ProviderModelListResponse;
}

/** The row a choice names: its model id, and whether it is that model's larger window. */
export interface ModelRowChoice {
  readonly modelId: string;
  readonly largerWindow: boolean;
}

/** A catalog waiting for a login is refreshed by account changes, outside the retry timer. */
export function modelAccountRequirement(
  failure: ProviderReadFailure,
): "register" | "signIn" | undefined {
  switch (failure.code) {
    case PROVIDER_ACCOUNT_NOT_REGISTERED_CODE:
    case "provider.account.notFound":
      return "register";
    case PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE:
    case "provider.account.credentialHome.unavailable":
      return "signIn";
    default:
      return undefined;
  }
}

/** The driver names the catalog answered for, in the daemon's own order. */
export function driverNamesOf(catalog: DriverCatalogReading): readonly string[] {
  return catalog.models.providers.map((report) => report.providerName);
}

/** One driver's models. Empty where the catalog named no such driver or could not read it. */
export function modelsFor(
  catalog: DriverCatalogReading,
  driverName: string | undefined,
): readonly ProviderModel[] {
  if (driverName === undefined) {
    return [];
  }
  return (
    catalog.models.providers.find((report) => report.providerName === driverName)?.models ?? []
  );
}

/** A larger window with its own id stays selected when its token figure arrives after the pick. */
export function modelForBinding(
  catalog: DriverCatalogReading | undefined,
  driverName: ProviderId | undefined,
  modelId: string | undefined,
  largerWindow: number | undefined,
): ProviderModel | undefined {
  if (catalog === undefined || modelId === undefined) {
    return undefined;
  }
  const rows = modelsFor(catalog, driverName);
  if (largerWindow === undefined) {
    const standard = findProviderModelRow(rows, modelId, false);
    if (standard !== undefined) return standard;
  }
  return findProviderModelRow(rows, modelId, true);
}

/** A key stable across reordered reports and distinct for both windows of the same model. */
export function modelKeyOf(provider: ProviderId, modelId: string, largerWindow: boolean): string {
  return JSON.stringify([provider, modelId, largerWindow]);
}

/** Name a model with its reported context window, if known. */
export function modelLabel(model: Pick<ProviderModel, "name" | "contextWindow">): string {
  return model.contextWindow === undefined
    ? model.name
    : `${model.name} · ${formatCompactCount(model.contextWindow)}`;
}

/**
 * One model's effort vocabulary, on the row the choice names. `undefined` means the model
 * publishes none, so a form shows no effort control rather than an empty select.
 */
export function effortLevelsFor(
  catalog: DriverCatalogReading,
  driverName: string | undefined,
  choice: ModelRowChoice | undefined,
): readonly string[] | undefined {
  return findModelRow(catalog, driverName, choice)?.effortLevels;
}

/**
 * Whether the catalog lists the row the choice names under this driver, its larger window
 * included. An unread catalog answers no; callers that must tell "not carried" from "not yet
 * read" test the catalog itself.
 */
export function catalogCarriesModel(
  catalog: DriverCatalogReading | undefined,
  driverName: string | undefined,
  choice: ModelRowChoice,
): boolean {
  return catalog !== undefined && findModelRow(catalog, driverName, choice) !== undefined;
}

/**
 * Whether the row the choice names publishes this effort level. Unread catalog: no. An absent
 * vocabulary and an empty one answer the same: nothing vouches for the level.
 */
export function catalogCarriesEffortLevel(
  catalog: DriverCatalogReading | undefined,
  driverName: string | undefined,
  choice: ModelRowChoice | undefined,
  effort: string,
): boolean {
  if (catalog === undefined) {
    return false;
  }
  return effortLevelsFor(catalog, driverName, choice)?.includes(effort) === true;
}

/**
 * One model's output-speed vocabulary, on the row the choice names: the model's own list where
 * its provider publishes one, else the list its section in `providerSections` carries.
 * `undefined` where neither publishes one or the row is not listed, so a form shows no speed
 * control.
 */
export function outputSpeedLevelsFor(
  catalog: DriverCatalogReading,
  providerSections: readonly ProviderSection[],
  driverName: string | undefined,
  choice: ModelRowChoice | undefined,
): readonly string[] | undefined {
  const model = findModelRow(catalog, driverName, choice);
  if (model === undefined) {
    return undefined;
  }
  return (
    model.outputSpeedLevels ??
    providerSections.find((section) => section.provider === driverName)?.outputSpeedLevels
  );
}

// The driver's row a choice names, or `undefined` with no choice or no such row.
function findModelRow(
  catalog: DriverCatalogReading,
  driverName: string | undefined,
  choice: ModelRowChoice | undefined,
): ProviderModel | undefined {
  return choice === undefined
    ? undefined
    : findProviderModelRow(modelsFor(catalog, driverName), choice.modelId, choice.largerWindow);
}
