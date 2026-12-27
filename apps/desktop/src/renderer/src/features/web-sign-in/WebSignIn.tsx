import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { DEVICE_LINK_EXPIRED, DEVICE_LINK_UNFINISHED } from "@ai-sidekicks/contracts/device";
import { formatWireString } from "#renderer/lib/wire/figures.js";

import { comparison } from "#renderer/services/web/encoding.js";
import type { WebAccount } from "#renderer/services/web/account.js";
import { connect } from "#renderer/services/web/account/active.js";
import { saved, type Identity } from "#renderer/store/persistence/web-account.js";
import {
  byPasskey,
  redeem,
  type Comparison,
  type Link,
  type Registration,
} from "#renderer/services/web/account/link.js";
import { Expired } from "#renderer/services/web/account/request.js";
import { canScan, ScanCode } from "./ScanCode.js";

import "./WebSignIn.css";

export function WebSignIn({
  version,
  platform,
  children,
}: Registration & { readonly children: (account: WebAccount) => ReactNode }): ReactNode {
  const [view, setView] = useState<Screen>({ kind: "busy" });
  const [camera, setCamera] = useState(false);
  const active = useRef<AbortController | undefined>(undefined);
  const fromUrl = useRef<string | undefined>(undefined);
  const attempt = useCallback(
    async (method: Attempt) => {
      active.current?.abort();
      const controller = new AbortController();
      active.current = controller;
      const { signal } = controller;
      const show = (screen: Screen) => {
        if (!signal.aborted) setView(screen);
      };
      show({ kind: "busy" });
      const address = method.kind === "link" ? method.address : fromUrl.current;
      try {
        const stored = await saved();
        signal.throwIfAborted();
        let identity: Identity | Link;
        fromUrl.current = undefined;
        if (stored) identity = stored;
        else if (method.kind === "passkey")
          identity = await byPasskey({ platform, version }, signal);
        else if (address)
          identity = await redeem(
            address,
            { platform, version },
            (step) => show({ kind: "confirm", step }),
            signal,
          );
        else {
          show({ kind: "start" });
          return;
        }
        signal.throwIfAborted();
        connect(identity, signal, {
          ready(account) {
            if ("enrollment" in identity && identity.enrollment.type === "passkey") {
              const prefix = Number.parseInt(identity.enrollment.hash.slice(0, 8), 16);
              const bytes = new Uint8Array(4);
              new DataView(bytes.buffer).setUint32(0, prefix);
              show({ kind: "linked", digits: comparison(bytes), account });
            } else show({ kind: "active", account });
          },
          ended({ failed, revoked }) {
            const messages = [];
            if (revoked) messages.push("Access for this device was revoked.");
            if (failed) messages.push("Couldn’t clear this browser’s saved sign-in.");
            show(
              messages.length ? { kind: "start", message: messages.join(" ") } : { kind: "start" },
            );
          },
          failed: (unverified) => show({ kind: "waiting", unverified }),
        });
      } catch (error) {
        if (error instanceof DOMException && error.name === "NotAllowedError")
          show({ kind: "start" });
        else
          show({
            kind: "start",
            message:
              error instanceof Expired
                ? DEVICE_LINK_EXPIRED
                : method.kind === "passkey"
                  ? "Couldn't sign in with that passkey."
                  : method.kind === "restore" && !address
                    ? "Couldn't open the saved sign-in."
                    : DEVICE_LINK_UNFINISHED,
          });
      }
    },
    [version, platform],
  );

  useEffect(() => {
    // Remove only our fragment before any account request or render of the app.
    if (location.hash.startsWith("#/link/")) {
      fromUrl.current = location.href;
      history.replaceState(history.state, "", location.pathname + location.search);
    }
    void attempt({ kind: "restore" });
    let watching = true;
    void canScan().then((available) => {
      if (watching) setCamera(available);
    });
    return () => {
      watching = false;
      active.current?.abort();
    };
  }, [attempt]);

  const open = useCallback((address: string) => void attempt({ kind: "link", address }), [attempt]);
  const failed = useCallback(
    () => setView({ kind: "start", message: "Couldn't read the code. Paste the link instead." }),
    [],
  );
  function cancel() {
    active.current?.abort();
    setView({ kind: "start" });
  }

  if (view.kind === "active" || view.kind === "linked")
    return (
      <>
        {children(view.account)}
        {view.kind === "linked" && (
          <aside className="meridian-web-sign-in__receipt">
            <span role="status">
              Signed in · <span className="meridian-web-sign-in__digits">{view.digits}</span>
            </span>
            <button
              type="button"
              className="meridian-action-button"
              onClick={() => setView({ kind: "active", account: view.account })}
            >
              Dismiss
            </button>
          </aside>
        )}
      </>
    );
  return (
    <main className="meridian-web-sign-in">
      <h1>AI Sidekicks</h1>
      {view.kind === "busy" && <p role="status">Signing in…</p>}
      {view.kind === "waiting" && (
        <p role="status">
          {view.unverified
            ? "Couldn't verify the devices on this account."
            : "Waiting to reconnect…"}
        </p>
      )}
      {view.kind === "start" && (
        <>
          {view.message && <p role="alert">{view.message}</p>}
          {camera && (
            <button
              type="button"
              className="meridian-action-button"
              onClick={() => setView({ kind: "scan" })}
            >
              Scan code
            </button>
          )}
          <button
            type="button"
            className="meridian-action-button"
            onClick={() => setView({ kind: "paste" })}
          >
            Paste link
          </button>
          {typeof PublicKeyCredential !== "undefined" &&
            "parseRequestOptionsFromJSON" in PublicKeyCredential && (
              <button
                type="button"
                className="meridian-action-button"
                onClick={() => void attempt({ kind: "passkey" })}
              >
                Sign in with a passkey
              </button>
            )}
        </>
      )}
      {view.kind === "paste" && (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            const address = new FormData(event.currentTarget).get("link");
            if (typeof address === "string") open(address.trim());
          }}
        >
          <label className="meridian-form__field">
            Link for this device
            <input
              className="meridian-form__input"
              name="link"
              required
              autoComplete="off"
              spellCheck={false}
              autoCapitalize="none"
              inputMode="url"
            />
          </label>
          <button type="submit" className="meridian-action-button">
            Continue
          </button>
        </form>
      )}
      {view.kind === "scan" && <ScanCode onLink={open} onFailure={failed} />}
      {view.kind === "confirm" && (
        <div role="status">
          <p>
            Confirm on <bdi>{formatWireString(view.step.name)}</bdi>.
          </p>
          <p className="meridian-web-sign-in__digits">{view.step.digits}</p>
        </div>
      )}
      {(view.kind === "confirm" || view.kind === "scan" || view.kind === "paste") && (
        <button type="button" className="meridian-action-button" onClick={cancel}>
          Cancel
        </button>
      )}
    </main>
  );
}

type Screen =
  | { kind: "busy" | "scan" | "paste" }
  | { kind: "waiting"; unverified: boolean }
  | { kind: "start"; message?: string }
  | { kind: "confirm"; step: Comparison }
  | { kind: "linked"; account: WebAccount; digits: string }
  | { kind: "active"; account: WebAccount };

type Attempt = { kind: "restore" | "passkey" } | { kind: "link"; address: string };
