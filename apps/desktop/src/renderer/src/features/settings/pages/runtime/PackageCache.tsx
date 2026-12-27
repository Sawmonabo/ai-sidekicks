import { useSettingsPrerequisite } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { Button } from "@base-ui/react/button";
import { useState, type ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { SettingsFact } from "#renderer/features/settings/components/SettingsFact.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { formatByteQuantity, formatClockTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { CACHE_CHOICES, RUNTIME_CONTROLS } from "./controls.js";
import {
  usePackageCache,
  useRuntimeSetting,
  type RuntimeConfig,
} from "./hooks/useRuntimeResource.js";
import { LimitField } from "#renderer/features/settings/components/LimitField.js";

const UNLIMITED = { value: "unlimited", label: "Unlimited" };

/** Shows on-demand usage and clears only the confirmed cache under the service's install lock. */
export function PackageCache({ config }: { readonly config: RuntimeConfig }): ReactNode {
  const { value, refusal, save, refresh, isReading, pending } = usePackageCache();
  const locale = useClockLocale();
  const [confirm, setConfirm] = useState<(typeof CACHE_CHOICES)[number]>();
  const [custom, setCustom] = useState(false);
  const setting = useRuntimeSetting(config, "packageCacheLimitBytes");
  const limit = config.value?.packageCacheLimitBytes ?? null;
  if (custom && (limit !== null || setting.failure)) setCustom(false);
  const hasSize = custom || limit !== null;
  const limitControl = useSettingsPrerequisite(
    RUNTIME_CONTROLS.cacheLimit,
    hasSize ? [] : [RUNTIME_CONTROLS.cacheSize],
  );
  const cache = useSettingsPrerequisite(RUNTIME_CONTROLS.packageCache, [
    ...(confirm || pending ? [RUNTIME_CONTROLS.cacheCheck, ...CACHE_CHOICES] : []),
    ...(!config.value && config.refusal
      ? [RUNTIME_CONTROLS.cacheLimit, RUNTIME_CONTROLS.cacheSize]
      : []),
  ]);
  const disabled = isReading || pending !== undefined;
  const readAt =
    value &&
    [value.bun.readAt, value.uv.readAt].sort((left, right) =>
      compareInstants(parseInstant(left), parseInstant(right), "newest-first"),
    )[0];
  return (
    <section className="meridian-settings-page__block">
      <h3
        className="meridian-settings-page__section-head"
        {...settingsControlAnchor(cache, "self")}
      >
        {RUNTIME_CONTROLS.packageCache.label}
      </h3>
      <p className="meridian-settings-page__aside">{cache.hint}</p>
      {config.value && (
        <>
          <PreferenceChoiceRow
            control={limitControl}
            options={[UNLIMITED, { value: "custom", label: "Custom…" }]}
            defaultOption={UNLIMITED}
            value={hasSize ? "custom" : "unlimited"}
            isPending={config.pending !== undefined}
            onChoose={(choice) => {
              setting.discardRefusal?.();
              setCustom(choice === "custom");
              if (choice === "unlimited" && limit !== null)
                void setting.save({ packageCacheLimitBytes: null });
            }}
          />
          {hasSize && (
            <LimitField
              kind="size"
              control={RUNTIME_CONTROLS.cacheSize}
              isRequired
              value={limit}
              disabled={config.pending !== undefined}
              discardRefusal={setting.discardRefusal}
              save={(packageCacheLimitBytes) => setting.save({ packageCacheLimitBytes })}
            />
          )}
          {setting.refusal && <InlineRefusal {...setting.refusal} />}
        </>
      )}
      <dl className="meridian-settings-page__facts">
        <SettingsFact control={RUNTIME_CONTROLS.cacheUsage}>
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
      {refusal &&
        (value ? (
          <InlineRefusal code={refusal.code} detail={refusal.detail} />
        ) : (
          <div {...settingsControlAnchor(RUNTIME_CONTROLS.cacheCheck, "self")}>
            <InlineRefusal
              isQuiet
              code={refusal.code}
              detail="Couldn't load package cache usage"
              attempt={refusal}
              onTryAgain={refresh}
            />
          </div>
        ))}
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
          {(value || !refusal) && (
            <Button
              {...settingsControlAnchor(RUNTIME_CONTROLS.cacheCheck)}
              className="meridian-action-button"
              disabled={disabled}
              onClick={refresh}
            >
              {RUNTIME_CONTROLS.cacheCheck.label}
            </Button>
          )}
          {CACHE_CHOICES.map((choice) => (
            <Button
              {...settingsControlAnchor(choice)}
              key={choice.cache}
              className="meridian-action-button"
              disabled={disabled || !value}
              focusableWhenDisabled={!isReading && !value}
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
