import type { ReactNode } from "react";
import type { AccountSelection } from "@ai-sidekicks/contracts/account/sign-in";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatDate, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { ADD_PASSKEY, DEVICES_CONTROLS } from "./controls.js";
import type { BrowserSettings } from "#renderer/services/web/account/settings.js";
import type { Clock } from "#renderer/lib/clock.js";
import { usePasskeys, useWebPasskeys } from "./hooks/usePasskeys.js";

/** Registration belongs to the browser or phone that will hold the new passkey. */
export function Passkeys({
  account,
  head,
  changed,
}: {
  readonly account: AccountSelection;
  readonly head?: string | null;
  readonly changed?: () => void;
}): ReactNode {
  const keys = usePasskeys(account, head, changed);
  const locale = useClockLocale();
  const clock = useClock();
  return <Rows keys={keys} clock={clock} locale={locale} />;
}

export function WebPasskeys({
  settings,
  clock,
  locale,
  changed,
}: {
  readonly settings: BrowserSettings;
  readonly clock: Clock;
  readonly locale: string;
  readonly changed: () => void;
}): ReactNode {
  const keys = useWebPasskeys(settings, changed);
  return <Rows keys={keys} clock={clock} locale={locale} />;
}

function Rows({
  keys,
  clock,
  locale,
}: {
  readonly keys: ReturnType<typeof usePasskeys>;
  readonly clock: Clock;
  readonly locale: string;
}): ReactNode {
  const { state, selected, removed } = keys;
  return (
    <section
      className="meridian-settings-page__block"
      {...settingsControlAnchor(DEVICES_CONTROLS.passkeys, "self")}
    >
      <h3 className="meridian-settings-page__section-head">{DEVICES_CONTROLS.passkeys.label}</h3>
      <p className="meridian-settings-page__aside">
        Sign in on a new phone or browser with a face scan, fingerprint or screen lock, with no
        other device needed.
      </p>
      {keys.canAdd && (
        <div className="meridian-settings-page__actions" {...settingsControlAnchor(ADD_PASSKEY)}>
          <button
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            disabled={state.kind !== "loaded" || selected !== undefined || keys.pending}
            onClick={keys.add}
          >
            {keys.adding ? "Adding…" : ADD_PASSKEY.label}
          </button>
          {keys.addRefusal && (
            <InlineRefusal
              code={keys.addRefusal.code}
              detail={refusedActWords("add passkey", keys.addRefusal)}
            />
          )}
        </div>
      )}
      {state.kind === "not-loaded" ? (
        <LoadingNotice clock={clock} title="Loading…" />
      ) : state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail="Couldn't load passkeys"
          isQuiet
          onTryAgain={state.retryStanding === "spent" ? keys.refresh : undefined}
        />
      ) : (
        state.value.passkeys.map((key) =>
          key.addition === removed?.addition ? null : (
            <div key={key.addition}>
              <div className="meridian-settings-page__actions">
                <bdi>{key.platform}</bdi>
                <span className="meridian-settings-page__state">
                  Added{" "}
                  <WireFigure
                    value={formatDate(key.addedAt, locale, "monthDay")}
                    hoverLabel={formatZonedDateTime(key.addedAt, locale)}
                  />
                </span>
                {selected?.key.addition !== key.addition && (
                  <button
                    className="meridian-settings-page__action meridian-action-button"
                    type="button"
                    disabled={selected !== undefined || keys.pending}
                    aria-label={`Remove the ${key.platform} passkey`}
                    onClick={() => keys.ask(key)}
                  >
                    Remove
                  </button>
                )}
              </div>
              {key.revokedDevice !== undefined && (
                <p className="meridian-settings-page__state">
                  Added from <bdi>{key.revokedDevice}</bdi>, which you revoked. Remove it if that
                  device was lost.
                </p>
              )}
              {selected?.key.addition === key.addition && <Confirmation keys={keys} />}
            </div>
          ),
        )
      )}
      {selected !== undefined &&
        (state.kind !== "loaded" ||
          !state.value.passkeys.some((key) => key.addition === selected.key.addition)) && (
          <Confirmation keys={keys} />
        )}
      {removed !== undefined && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words={`Passkey removed. You can also delete it from ${removed.platform}.`}
          politeness="polite"
        />
      )}
    </section>
  );
}

function Confirmation({ keys }: { readonly keys: ReturnType<typeof usePasskeys> }): ReactNode {
  const confirm = useInlineConfirm(keys.cancel, "last-button");
  const { selected, state, refusal, pending } = keys;
  if (selected === undefined) return null;
  const changed = state.kind !== "loaded" || selected.head !== state.value.head;
  const question =
    `Remove the ${selected.key.platform} passkey? It can no longer link a new device.` +
    (selected.last ? " New devices will need a link from one you already use." : "");
  return (
    <div {...confirm} role="group" aria-label="Remove passkey">
      <AnnouncedLine
        element="p"
        className="meridian-settings-page__state"
        words={question}
        politeness="polite"
      />
      <div className="meridian-settings-page__actions">
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          disabled={pending}
          onClick={keys.cancel}
        >
          Cancel
        </button>
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button meridian-settings-page__action--destructive"
          disabled={pending || changed || refusal !== undefined}
          onClick={keys.remove}
        >
          {pending ? "Removing…" : "Remove passkey"}
        </button>
      </div>
      {changed && !pending ? (
        <InlineRefusal
          code="account-passkeys-changed"
          detail="Passkeys changed · Check the list again"
        />
      ) : (
        refusal !== undefined && (
          <InlineRefusal code={refusal.code} detail={refusedActWords("remove passkey", refusal)} />
        )
      )}
    </div>
  );
}
