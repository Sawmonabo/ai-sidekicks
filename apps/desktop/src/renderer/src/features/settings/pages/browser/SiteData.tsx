import "./SiteData.css";
import { useCallback, useEffect, useState } from "react";
import type { BrowserChromiumReadResponse } from "@ai-sidekicks/contracts/browser";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatDate, formatDateTime } from "#renderer/lib/wire/figures.js";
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
  const { reply, retry } = useDaemonRead(read);
  const [confirm, setConfirm] = useState(false);
  const action = useSiteAction(retry);
  const locale = useClockLocale();
  const owner = useOwnerWindow();
  useEffect(() => {
    owner.addEventListener("focus", retry);
    return () => {
      owner.removeEventListener("focus", retry);
    };
  }, [owner, retry]);
  const sites = reply?.status === "served" ? reply.value.sites : [];
  return (
    <section className="meridian-settings-page__block" aria-label="Sites with saved data">
      <h3>Sites with saved data</h3>
      {reply?.status === "refused" ? (
        <InlineRefusal
          code={reply.refusal.code}
          detail={refusedActWords("read saved sites", reply.refusal)}
          onTryAgain={retry}
        />
      ) : null}
      {sites.map(({ origin, hasCookies, lastUsedAt }) => (
        <div key={origin} className="meridian-settings-site">
          <span>
            {new URL(origin).host}
            <small>
              {hasCookies ? "Saved cookies" : "Saved site data"} ·{" "}
              {formatDateTime(lastUsedAt, locale)}
            </small>
          </span>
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
              disabled={action.pending}
              onClick={() => {
                action.perform(hasCookies ? "clear cookies" : "sign in", () =>
                  callDaemon(bridge, hasCookies ? "browser.cookie.clear" : "browser.site.signIn", {
                    origin,
                  }),
                );
              }}
            >
              {hasCookies ? "Clear cookies" : "Sign in"}
            </button>
          </HoverLabel>
          <button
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
      ))}
      {reply?.status === "served" && sites.length === 0 ? <p>No sites have saved data.</p> : null}
      {sites.length > 0 ? (
        <div className="meridian-settings-site">
          {confirm ? (
            <>
              <span>
                Clear site data for {sites.length} {sites.length === 1 ? "site" : "sites"}? Every
                saved login goes with it.
              </span>
              <button
                type="button"
                disabled={action.pending}
                onClick={() => {
                  setConfirm(false);
                }}
              >
                Cancel
              </button>
              <button
                type="button"
                disabled={action.pending}
                onClick={() => {
                  action.perform(
                    "clear site data",
                    () => callDaemon(bridge, "browser.siteData.clear", {}),
                    () => {
                      setConfirm(false);
                    },
                  );
                }}
              >
                Clear
              </button>
            </>
          ) : (
            <button
              type="button"
              disabled={action.pending}
              onClick={() => {
                setConfirm(true);
              }}
            >
              Clear all site data
            </button>
          )}
        </div>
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
  const { reply, retry } = useDaemonRead(read);
  const [started, setStarted] = useState(false);
  const action = useSiteAction(retry);
  const current = reply?.status === "served" ? reply.value : undefined;
  const fault = current?.cannotStart;
  return (
    <section className="meridian-settings-page__block" aria-label="Browser in use">
      <h3>Browser in use</h3>
      {reply?.status === "refused" ? (
        <InlineRefusal
          code={reply.refusal.code}
          detail={refusedActWords("read the browser version", reply.refusal)}
          onTryAgain={retry}
        />
      ) : null}
      {current ? (
        <div className="meridian-settings-site">
          <span>{browserName(current, locale)}</span>
          <button
            type="button"
            disabled={action.pending || current.fetchingVersion !== undefined}
            onClick={() => {
              action.perform(
                "fetch the browser",
                () => callDaemon(bridge, "browser.chromium.fetch", {}),
                () => {
                  setStarted(true);
                },
              );
            }}
          >
            Fetch it again
          </button>
        </div>
      ) : null}
      {fault ? (
        <p>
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
      {started || current?.fetchingVersion ? (
        <p role="status">The browser is being fetched again.</p>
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
