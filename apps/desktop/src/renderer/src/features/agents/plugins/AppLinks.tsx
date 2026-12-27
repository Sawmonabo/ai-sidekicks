import { useState } from "react";
import type { PluginAppAccountLink, PluginRef } from "@ai-sidekicks/contracts/plugin";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { usePluginList } from "./hooks/usePluginList.js";

/** Account links belong to the hosted app. Coming back from its page forces a fresh read. */
export function AppLinks({ plugin }: { readonly plugin: PluginRef }): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { provider, id, revision } = plugin;
  const { read, state } = usePluginList(
    structuralKey([provider, id, revision]),
    (signal, forceRefetch) =>
      callDaemon(
        bridge,
        "plugin.app.list",
        { provider, pluginId: id, revision, forceRefetch },
        { signal },
      ),
  );
  if (!read) return null;
  if (state.kind === "not-loaded") return <LoadingNotice clock={clock} title="Loading apps…" />;
  if (state.kind === "failed")
    return (
      <PluginRefusal
        refusal={state.refusal}
        retry={state.retryStanding === "spent" ? () => read.refresh("user-request") : undefined}
      />
    );
  return (
    <dl className="meridian-plugins__items">
      {state.value.apps.map(({ appId, name, accounts }) => (
        <div key={appId}>
          <dt>App</dt>
          <dd>
            <strong>{name}</strong>
            {accounts.map((account) => (
              <div className="meridian-plugins__actions" key={account.providerAccountId}>
                {accounts.length > 1 && <span>{account.name}</span>}
                <AccountLink account={account} appName={name} />
              </div>
            ))}
          </dd>
        </div>
      ))}
    </dl>
  );
}

function AccountLink({
  account,
  appName,
}: {
  readonly account: PluginAppAccountLink;
  readonly appName: string;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const [failure, setFailure] = useState<string>();
  const { linked, connectUrl, unavailable } = account;
  if (linked) return <span>Connected</span>;
  if (unavailable || !connectUrl) return <span>{unavailable ?? "No link available"}</span>;
  return (
    <>
      <button
        type="button"
        className="meridian-link-button"
        onClick={() => {
          setFailure(undefined);
          void bridge.native
            .openExternal(connectUrl)
            .catch(() => setFailure(`Couldn't open the page for ${appName}`));
        }}
      >
        Connect {appName}
      </button>
      {failure && (
        <AnnouncedLine
          element="span"
          className="meridian-plugins__error"
          words={failure}
          politeness="assertive"
        />
      )}
    </>
  );
}
