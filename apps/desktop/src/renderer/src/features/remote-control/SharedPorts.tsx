import { useId, useRef, useState, type ReactNode } from "react";
import {
  PREVIEW_PORT_SHARE_ALREADY_EXISTS_CODE,
  type PreviewSharedPort,
} from "@ai-sidekicks/contracts/preview/port";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { PORT_FIELD, readPort } from "#renderer/lib/port.js";
import type { DevicesPageProps } from "#renderer/registries/devices.js";
import { useSharedPorts } from "#renderer/services/daemon/hooks/useSharedPorts.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Only the registered computer in view supplies ports. The list stands without a listener. */
export function SharedPorts({
  machine,
  ports,
  anchor,
}: Pick<DevicesPageProps, "ports" | "anchor"> & { readonly machine: string }): ReactNode {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const { reply, retry, opener, hasWebPortZone } = useSharedPorts(bridge);
  return (
    <section className="meridian-settings-page__block">
      <h3 className="meridian-settings-page__section-head">
        Shared ports on <bdi>{machine}</bdi>
      </h3>
      <p className="meridian-settings-page__aside">
        Ports other devices can open as if the server ran on them. Preview shows the page either
        way.
      </p>
      {reply === undefined ? (
        <LoadingNotice clock={clock} title="Loading…" />
      ) : reply.status === "refused" ? (
        <InlineRefusal
          code={reply.refusal.code}
          detail="Couldn't load shared ports"
          onTryAgain={retry}
          isQuiet
        />
      ) : (
        <>
          {reply.value.ports.map((entry) => (
            <SharedPort
              key={entry.port}
              entry={entry}
              open={opener(entry)}
              unsupported={!!bridge.web && !hasWebPortZone && reply.isCurrent()}
            />
          ))}
          <div {...anchor(ports.id)}>
            <Share label={ports.label} entries={reply.value.ports} />
          </div>
        </>
      )}
    </section>
  );
}

function SharedPort({
  entry,
  open,
  unsupported,
}: {
  readonly unsupported: boolean;
  readonly entry: PreviewSharedPort;
  readonly open: (() => Promise<void>) | undefined;
}): ReactNode {
  const { port, framework, listening } = entry;
  const bridge = usePlatformBridge();
  const edit = useRowEdit();
  const opening = useRowEdit();
  return (
    <div>
      <div className="meridian-settings-page__actions">
        <span>
          <WireFigure value={String(port)} />
          {framework !== null && (
            <>
              {" "}
              · <bdi>{framework}</bdi>
            </>
          )}{" "}
          · {listening ? "Listening" : "Waiting for something to listen"}
        </span>
        {open && bridge.desktop && entry.localPort !== undefined && (
          <span>
            <WireFigure value={`localhost:${entry.localPort}`} /> on this computer
            {entry.localPort !== port && (
              <>
                {" "}
                (<WireFigure value={String(port)} /> was in use)
              </>
            )}
          </span>
        )}
        {open ? (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={opening.pending || edit.pending}
            onClick={() =>
              opening.submit(async () => {
                try {
                  await open();
                  return { status: "served", value: undefined };
                } catch {
                  return {
                    status: "refused",
                    refusal: {
                      origin: "shared-port",
                      code: "open-external-failed",
                      detail: "Couldn’t open the shared port in the browser.",
                    },
                  };
                }
              })
            }
          >
            Open
          </button>
        ) : unsupported ? (
          <span>This relay cannot pass a port through. Open it from the desktop or phone app.</span>
        ) : null}
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={edit.pending}
          onClick={() =>
            edit.submit(() => callDaemon(bridge, "preview.portShare.remove", { port }))
          }
        >
          Stop sharing
        </button>
      </div>
      {opening.refusal && <InlineRefusal {...opening.refusal} attempt={opening.refusal} isQuiet />}
      {edit.refusal && (
        <InlineRefusal
          code={edit.refusal.code}
          detail={refusedActWords("stop sharing port", edit.refusal)}
          attempt={edit.refusal}
          isQuiet
        />
      )}
    </div>
  );
}

function Share({
  label,
  entries,
}: {
  readonly label: string;
  readonly entries: readonly PreviewSharedPort[];
}): ReactNode {
  const bridge = usePlatformBridge();
  const edit = useRowEdit();
  const input = useRef<HTMLInputElement>(null);
  const [draft, setDraft] = useState("");
  const [issue, setIssue] = useState<string>();
  const notice = useId();
  const detail =
    issue ??
    (edit.refusal?.code === PREVIEW_PORT_SHARE_ALREADY_EXISTS_CODE
      ? `Port ${Number(draft)} is already shared.`
      : undefined);
  return (
    <form
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        if (!input.current || edit.pending) return;
        const port = readPort(input.current);
        if (port === undefined) {
          setIssue("That is not a port number.");
          return;
        }
        if (entries.some((entry) => entry.port === port)) {
          setIssue(`Port ${port} is already shared.`);
          return;
        }
        setIssue(undefined);
        edit.submit(
          () => callDaemon(bridge, "preview.portShare.add", { port }),
          () => setDraft(""),
        );
      }}
    >
      <div className="meridian-settings-page__actions">
        <label className="meridian-form__field">
          <span className="meridian-form__label">{label}</span>
          <input
            {...PORT_FIELD}
            className="meridian-form__input"
            ref={input}
            disabled={edit.pending}
            aria-invalid={detail !== undefined}
            aria-describedby={detail !== undefined ? notice : undefined}
            value={draft}
            onChange={(event) => {
              edit.clear();
              setIssue(undefined);
              setDraft(event.currentTarget.value);
            }}
          />
        </label>
        <button type="submit" className="meridian-action-button" disabled={edit.pending}>
          Share
        </button>
      </div>
      {detail !== undefined ? (
        <AnnouncedLine
          element="p"
          id={notice}
          className="meridian-settings-page__state"
          words={detail}
          politeness="assertive"
        />
      ) : (
        edit.refusal && (
          <InlineRefusal
            code={edit.refusal.code}
            detail={refusedActWords("share port", edit.refusal)}
            attempt={edit.refusal}
            isQuiet
          />
        )
      )}
    </form>
  );
}
