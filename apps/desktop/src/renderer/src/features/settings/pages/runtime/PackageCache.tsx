import { Button } from "@base-ui/react/button";
import { useState, type ReactNode } from "react";
import type { PackageCacheClearTarget } from "@ai-sidekicks/contracts/daemon/config";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { SettingsFact } from "#renderer/features/settings/components/SettingsFact.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { formatByteQuantity, formatClockTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { RUNTIME_CONTROLS } from "./controls.js";
import { usePackageCache, type RuntimeConfig } from "./hooks/useRuntimeResource.js";
import { LimitField } from "#renderer/features/settings/components/LimitField.js";

const CACHE_CHOICES = [
  { cache: "bun", label: "Clear Bun cache", question: "Clear the Bun package cache?" },
  { cache: "uv", label: "Clear uv cache", question: "Clear the uv package cache?" },
  { cache: "all", label: "Clear all caches", question: "Clear both package caches?" },
] as const satisfies readonly { cache: PackageCacheClearTarget; label: string; question: string }[];
const UNLIMITED = { value: "unlimited", label: "Unlimited" };

/** Shows on-demand usage and clears only the confirmed cache under the service's install lock. */
export function PackageCache({ config }: { readonly config: RuntimeConfig }): ReactNode {
  const { value, refusal, save, refresh, isReading, pending } = usePackageCache();
  const locale = useClockLocale();
  const [confirm, setConfirm] = useState<(typeof CACHE_CHOICES)[number]>();
  const [custom, setCustom] = useState(false);
  const limit = config.value?.packageCacheLimitBytes ?? null;
  const disabled = isReading || pending !== undefined;
  const readAt =
    value &&
    [value.bun.readAt, value.uv.readAt].sort((left, right) =>
      compareInstants(parseInstant(left), parseInstant(right), "newest-first"),
    )[0];
  return (
    <section
      className="meridian-settings-page__block"
      {...settingsControlAnchor(RUNTIME_CONTROLS.packageCache)}
    >
      <h3 className="meridian-settings-page__section-head">
        {RUNTIME_CONTROLS.packageCache.label}
      </h3>
      <p className="meridian-settings-page__aside">
        Packages workflow steps download, kept so each is fetched once. Clearing them never breaks a
        step already installed.
      </p>
      {config.value && (
        <>
          <PreferenceChoiceRow
            control={RUNTIME_CONTROLS.cacheLimit}
            options={[UNLIMITED, { value: "custom", label: "Custom…" }]}
            defaultOption={UNLIMITED}
            value={custom || limit !== null ? "custom" : "unlimited"}
            isPending={config.pending !== undefined}
            onChoose={(choice) => {
              setCustom(choice === "custom");
              if (choice === "unlimited" && limit !== null)
                void config.save({ packageCacheLimitBytes: null });
            }}
          />
          {(custom || limit !== null) && (
            <LimitField
              kind="size"
              control={{ id: "cache-size", label: "Size per cache" }}
              isRequired
              value={limit}
              hint="Enter bytes or a size such as 2 GiB."
              disabled={config.pending !== undefined}
              save={(packageCacheLimitBytes) => config.save({ packageCacheLimitBytes })}
            />
          )}
        </>
      )}
      <dl className="meridian-settings-page__facts">
        <SettingsFact term="Current usage">
          {value && readAt ? (
            <>
              Bun {formatByteQuantity(value.bun.bytes, locale).text} · uv{" "}
              {formatByteQuantity(value.uv.bytes, locale).text} · Total{" "}
              {formatByteQuantity(value.bun.bytes + value.uv.bytes, locale).text} · Last updated{" "}
              {formatClockTime(readAt, locale)}
            </>
          ) : (
            "Not read yet"
          )}
        </SettingsFact>
      </dl>
      {refusal && <InlineRefusal code={refusal.code} detail={refusal.detail} />}
      {pending ? (
        <AnnouncedLine element="p" words="Waiting for an install to finish…" politeness="polite" />
      ) : confirm ? (
        <>
          <p className="meridian-settings-page__aside">
            {confirm.question} Steps already installed keep working. A version not yet installed
            downloads its packages again.
          </p>
          <div className="meridian-settings-page__actions">
            <Button className="meridian-action-button" onClick={() => setConfirm(undefined)}>
              Cancel
            </Button>
            <Button
              className="meridian-action-button"
              disabled={disabled}
              onClick={() => {
                void save(confirm.cache);
                setConfirm(undefined);
              }}
            >
              {confirm.label}
            </Button>
          </div>
        </>
      ) : (
        <div className="meridian-settings-page__actions">
          <Button className="meridian-action-button" disabled={disabled} onClick={refresh}>
            Check again
          </Button>
          {CACHE_CHOICES.map((choice) => (
            <Button
              key={choice.cache}
              className="meridian-action-button"
              disabled={disabled || !value}
              onClick={() => setConfirm(choice)}
            >
              {choice.label}
            </Button>
          ))}
        </div>
      )}
    </section>
  );
}
