import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useSettingsPrerequisite } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { BROWSER_CONTROLS } from "./controls.js";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import { SignInPage } from "./SignInPage.js";
import type { BrowserChromiumReadResponse } from "@ai-sidekicks/contracts/browser";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import {
  formatCount,
  formatDate,
  formatDateTime,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** A cookie is evidence of saved data. Only the site knows if it represents a login. */
export function SiteData({ bridge }: BrowserProps): React.JSX.Element {
  const read = useCallback(
    (signal: AbortSignal) => callDaemon(bridge, "browser.siteData.list", {}, { signal }),
    [bridge],
  );
  const { reply, retry, refresh } = useDaemonRead(read);
  const [confirm, setConfirm] = useState(false);
  const action = useSiteAction(refresh);
  const locale = useClockLocale();
  const owner = useOwnerWindow();
  useEffect(() => {
    owner.addEventListener("focus", refresh);
    return () => {
      owner.removeEventListener("focus", refresh);
    };
  }, [owner, refresh]);
  const [signIn, setSignIn] = useState<{
    origin: string;
    pageId: PreviewPageId;
    owner: PlatformBridge;
  }>();
  const access = useRef<AbortController | undefined>(undefined);
  useLayoutEffect(() => {
    access.current = new AbortController();
    return () => {
      access.current?.abort();
    };
  }, [bridge]);
  const sites = reply?.status === "served" ? reply.value.sites : [];
  const canClear = sites.length > 0 && !confirm;
  const heading = useSettingsPrerequisite(
    BROWSER_CONTROLS.sites,
    reply && !canClear ? [BROWSER_CONTROLS.clear] : [],
  );
  return (
    <section className="meridian-settings-page__block" aria-label={BROWSER_CONTROLS.sites.label}>
      <div className="meridian-settings-site">
        <h3
          className="meridian-settings-page__section-head"
          {...settingsControlAnchor(heading, "self")}
        >
          {BROWSER_CONTROLS.sites.label}
        </h3>
        {canClear && (
          <button
            {...settingsControlAnchor(BROWSER_CONTROLS.clear)}
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            disabled={action.pending}
            onClick={() => setConfirm(true)}
          >
            {BROWSER_CONTROLS.clear.label}
          </button>
        )}
      </div>
      {sites.length > 0 && confirm && (
        <div className="meridian-settings-site">
          <span className="meridian-settings-site__identity">
            Clear site data for {formatCount(sites.length)} {sites.length === 1 ? "site" : "sites"}?
            Every saved login goes with it.
          </span>
          <div className="meridian-settings-page__actions">
            <button
              type="button"
              className="meridian-settings-page__action meridian-action-button"
              disabled={action.pending}
              onClick={() => setConfirm(false)}
            >
              Cancel
            </button>
            <button
              type="button"
              className="meridian-settings-page__action meridian-settings-page__action--destructive meridian-action-button"
              disabled={action.pending}
              onClick={() => {
                action.perform(
                  "clear site data",
                  () => callDaemon(bridge, "browser.siteData.clear", {}),
                  () => setConfirm(false),
                );
              }}
            >
              Clear
            </button>
          </div>
        </div>
      )}
      {reply?.status === "refused" ? (
        <InlineRefusal
          code={reply.refusal.code}
          detail={refusedActWords("read saved sites", reply.refusal)}
          isQuiet
          onTryAgain={retry}
        />
      ) : null}
      {sites.map(({ origin, hasCookies, lastUsedAt }) => (
        <div key={origin} className="meridian-settings-site">
          <div className="meridian-settings-site__identity">
            <WireFigure value={new URL(origin).host} />
            <span className="meridian-settings-page__aside">
              {hasCookies ? "Saved cookies" : "Saved site data"} ·{" "}
              <WireFigure
                value={formatDateTime(lastUsedAt, locale)}
                hoverLabel={formatZonedDateTime(lastUsedAt, locale)}
              />
            </span>
          </div>
          <div className="meridian-settings-page__actions">
            <HoverLabel
              textRole="description"
              text={
                hasCookies
                  ? "Clears this site's cookies, its parent domain's included. The site's other saved data stays."
                  : "Signing in opens the site in a page of its own, and the login is kept here."
              }
            >
              <button
                type="button"
                className="meridian-settings-page__action meridian-action-button"
                disabled={action.pending}
                onClick={() => {
                  if (hasCookies) {
                    action.perform("clear cookies", () =>
                      callDaemon(bridge, "browser.cookie.clear", { origin }),
                    );
                    return;
                  }
                  const signal = access.current?.signal;
                  action.perform("sign in", async () => {
                    const result = await callDaemon(bridge, "browser.site.signIn", { origin });
                    if (bridge.remote && result.status === "served") {
                      const { pageId } = result.value;
                      const close = (): void => {
                        void callDaemon(bridge, "preview.signInPage.close", { pageId });
                      };
                      if (!signal || signal.aborted || bridge.remote.view.aborted) close();
                      else {
                        signal.addEventListener("abort", close, { once: true });
                        setSignIn({ origin, pageId, owner: bridge });
                      }
                    }
                    return result;
                  });
                }}
              >
                {hasCookies ? "Clear cookies" : "Sign in"}
              </button>
            </HoverLabel>
            <button
              className="meridian-clickable-word"
              type="button"
              disabled={action.pending}
              onClick={() => {
                action.perform("forget this site", () =>
                  callDaemon(bridge, "browser.siteData.forget", { origin }),
                );
              }}
            >
              Forget
            </button>
          </div>
        </div>
      ))}
      {reply?.status === "served" && sites.length === 0 ? (
        <p className="meridian-settings-page__state">No site data is saved.</p>
      ) : null}
      {signIn?.owner === bridge ? (
        <SignInPage
          bridge={bridge}
          {...signIn}
          close={() => {
            setSignIn(undefined);
            access.current?.abort();
            access.current = new AbortController();
            refresh();
          }}
        />
      ) : null}
      {action.failure}
    </section>
  );
}

/** Show the version actually in use and a repair command only when Chromium supplies one. */
export function BrowserInUse({ bridge }: BrowserProps): React.JSX.Element {
  const locale = useClockLocale();
  const read = useCallback(
    (signal: AbortSignal) => callDaemon(bridge, "browser.chromium.read", {}, { signal }),
    [bridge],
  );
  const { reply, retry, refresh } = useDaemonRead(read);
  const action = useSiteAction(refresh);
  const current = reply?.status === "served" ? reply.value : undefined;
  const isFetching = action.pending || current?.fetchingVersion !== undefined;
  const fault = current?.cannotStart;
  const control = BROWSER_CONTROLS.fetch;
  return (
    <section className="meridian-settings-page__block" aria-label={control.heading}>
      <h3
        className="meridian-settings-page__section-head"
        {...(reply?.status === "refused" || isFetching
          ? settingsControlAnchor(control, "self")
          : {})}
      >
        {control.heading}
      </h3>
      {reply?.status === "refused" ? (
        <InlineRefusal
          code={reply.refusal.code}
          detail={refusedActWords("read the browser version", reply.refusal)}
          isQuiet
          onTryAgain={retry}
        />
      ) : null}
      {current ? (
        <div className="meridian-settings-site">
          <span className="meridian-settings-page__aside">{browserName(current, locale)}</span>
          <button
            {...(isFetching ? {} : settingsControlAnchor(control))}
            className="meridian-settings-page__action meridian-action-button"
            type="button"
            disabled={isFetching}
            onClick={() => {
              action.perform("fetch the browser", () =>
                callDaemon(bridge, "browser.chromium.fetch", {}),
              );
            }}
          >
            {control.label}
          </button>
        </div>
      ) : null}
      {fault ? (
        <p className="meridian-settings-page__state meridian-settings-page__state--failed">
          {fault.reason === "sandboxAsRoot" ? (
            "Chromium’s sandbox cannot run as root."
          ) : (
            <>
              The background browser cannot start. Run this command to repair it.{" "}
              <code>{fault.installStep}</code>
            </>
          )}
        </p>
      ) : null}
      {isFetching ? (
        <AnnouncedLine
          className="meridian-settings-page__state"
          element="p"
          politeness="polite"
          words="The browser is being fetched again."
        />
      ) : null}
      {action.failure}
    </section>
  );
}

interface BrowserProps {
  readonly bridge: PlatformBridge;
}

function useSiteAction(refresh: () => void) {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<{ refusal: ExtendedRefusal; action: string }>();
  return {
    pending,
    failure: failure ? (
      <InlineRefusal
        code={failure.refusal.code}
        detail={refusedActWords(failure.action, failure.refusal)}
      />
    ) : null,
    perform: (
      action: string,
      request: () => Promise<DaemonReply<unknown>>,
      done?: () => void,
    ): void => {
      if (pending) return;
      setPending(true);
      setFailure(undefined);
      void request().then((reply) => {
        setPending(false);
        if (reply.status === "refused") setFailure({ action, refusal: reply.refusal });
        else {
          done?.();
          refresh();
        }
      });
    },
  };
}

function browserName(reading: BrowserChromiumReadResponse, locale: string): string {
  switch (reading.source) {
    case "desktop":
      return `Uses the desktop browser · ${reading.version}`;
    case "chromeForTesting":
      return `Uses the browser fetched on ${formatDate(reading.fetchedAt, locale)} · ${reading.version}`;
    case "edge":
      return `Uses the installed Microsoft Edge ${reading.version}`;
    case "chrome":
      return `Uses the installed Google Chrome ${reading.version}`;
  }
}
