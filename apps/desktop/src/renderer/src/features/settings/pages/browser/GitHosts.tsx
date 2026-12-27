import { useCallback, useState } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { BROWSER_CONTROLS } from "./controls.js";

/** Only the service can confirm which installed, signed-in tool answers for a host. */
export function GitHosts({ bridge }: { readonly bridge: PlatformBridge }): React.JSX.Element {
  const read = useCallback(
    (signal: AbortSignal) => callDaemon(bridge, "git.host.list", {}, { signal }),
    [bridge],
  );
  const { reply, retry, refresh } = useDaemonRead(read);
  const [host, setHost] = useState("");
  const [pending, setPending] = useState(false);
  const [refused, setRefused] = useState<{ host: string; refusal: ExtendedRefusal }>();
  const change = async (
    action: "git.host.add" | "git.host.remove",
    name: string,
  ): Promise<void> => {
    if (pending || !name) return;
    setPending(true);
    setRefused(undefined);
    const result = await callDaemon(bridge, action, { host: name });
    setPending(false);
    if (result.status === "refused") {
      setRefused({ host: name, refusal: result.refusal });
      return;
    }
    if (action === "git.host.add") setHost("");
    refresh();
  };
  const control = BROWSER_CONTROLS.host;
  return (
    <section className="meridian-settings-page__block" aria-label={control.heading}>
      <h3 className="meridian-settings-page__section-head">{control.heading}</h3>
      <p className="meridian-settings-page__aside">{control.hint}</p>
      {reply?.status === "served" ? (
        reply.value.hosts.map((item) => (
          <div className="meridian-settings-site" key={item.host}>
            <WireFigure value={item.host} />
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={pending}
              onClick={() => {
                void change("git.host.remove", item.host);
              }}
            >
              Remove
            </button>
          </div>
        ))
      ) : reply ? (
        <InlineRefusal
          code={reply.refusal.code}
          detail={refusedActWords("read git hosts", reply.refusal)}
          isQuiet
          onTryAgain={retry}
        />
      ) : null}
      <form
        {...settingsControlAnchor(control)}
        className="meridian-settings-site"
        onSubmit={(event) => {
          event.preventDefault();
          void change("git.host.add", host.trim());
        }}
      >
        <input
          className="meridian-form__input"
          type="text"
          aria-label="Add a host"
          placeholder="Add a host, such as gitlab.internal.lan"
          spellCheck={false}
          value={host}
          disabled={pending}
          onChange={(event) => {
            setHost(event.target.value);
          }}
        />
        <button
          className="meridian-settings-page__action meridian-action-button"
          type="submit"
          disabled={pending || host.trim() === ""}
        >
          {control.label}
        </button>
      </form>
      {refused ? (
        <InlineRefusal
          code={refused.refusal.code}
          detail={
            refused.refusal.reason === "notAHostName"
              ? "That is not a host name."
              : refused.refusal.reason === "notAnswered"
                ? `${refused.host} didn't answer as GitHub or GitLab. Sign in to it with gh or glab, then add it again.`
                : refusedActWords("update git hosts", refused.refusal)
          }
        />
      ) : null}
    </section>
  );
}
