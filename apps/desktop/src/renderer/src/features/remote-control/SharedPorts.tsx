import { useId, useRef, useState, type ReactNode } from "react";
import {
  PREVIEW_PORT_SHARE_ALREADY_EXISTS_CODE,
  type PreviewSharedPort,
} from "@ai-sidekicks/contracts/preview/port";
import { PORT_SHARE_STREAM } from "#shared/daemon/streams.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { PORT_FIELD, readPort } from "#renderer/lib/port.js";
import type { DevicesPageProps } from "#renderer/registries/devices.js";
import { useLatestFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

const REQUEST = {};

/** Only the registered computer in view supplies ports. The list stands without a listener. */
export function SharedPorts({
  machine,
  ports,
  anchor,
}: Pick<DevicesPageProps, "ports" | "anchor"> & { readonly machine: string }): ReactNode {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const { reply, retry } = useLatestFrame(bridge, PORT_SHARE_STREAM, REQUEST);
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
            <SharedPort key={entry.port} entry={entry} />
          ))}
          <div {...anchor(ports.id)}>
            <Share label={ports.label} entries={reply.value.ports} />
          </div>
        </>
      )}
    </section>
  );
}

function SharedPort({ entry }: { readonly entry: PreviewSharedPort }): ReactNode {
  const { port, framework, listening } = entry;
  const bridge = usePlatformBridge();
  const edit = useRowEdit();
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
