import type { ReactNode } from "react";
import { QRCodeSVG } from "qrcode.react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatElapsedClock } from "#renderer/lib/wire/figures.js";
import type { DevicesPageProps } from "#renderer/registries/devices.js";
import { useDeviceLink } from "./hooks/useDeviceLink.js";

/** Only the explicit linking screen receives the secret. Both representations are local. */
export function DeviceLink({
  source,
  clock,
  Address,
  link,
  anchor,
  changed,
}: Pick<DevicesPageProps, "source" | "clock" | "Address" | "link" | "anchor"> & {
  readonly changed: () => void;
}): ReactNode {
  const { state, remaining, start, stop, confirm } = useDeviceLink({ source, clock }, changed);
  return (
    <div {...anchor(link.id)}>
      {state.kind === "active" ? (
        state.step.type === "scan" ? (
          <>
            <p className="meridian-settings-page__aside">
              Scan this code with the new device, or open this link on it.
            </p>
            <QRCodeSVG
              role="img"
              aria-label="QR code to link a device"
              value={state.step.url}
              marginSize={4}
            />
            <div className="meridian-settings-page__actions">
              <Address
                clock={clock}
                address={state.step.url}
                label="Link for the new device"
                copyLabel="Copy link"
              />
            </div>
            <div className="meridian-settings-page__actions">
              {remaining !== undefined && (
                <span>
                  Expires in{" "}
                  <DerivedFigure text={formatElapsedClock(remaining, undefined, "live")} />
                </span>
              )}
              <button className="meridian-action-button" type="button" onClick={stop}>
                Cancel
              </button>
            </div>
          </>
        ) : (
          <Comparison
            digits={state.step.digits}
            name={state.step.name}
            platform={state.step.platform}
            agree={() => void confirm()}
            decline={stop}
          />
        )
      ) : (
        <button
          type="button"
          className="meridian-action-button"
          disabled={state.kind !== "idle"}
          onClick={() => void start()}
        >
          {state.kind === "idle"
            ? link.label
            : state.kind === "starting"
              ? "Making a link…"
              : "Linking…"}
        </button>
      )}
      {state.kind === "idle" && state.declined && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words="Nothing was linked. Make a new link to try again."
          politeness="polite"
        />
      )}
      {state.kind === "idle" && state.refusal !== undefined && (
        <InlineRefusal
          code={state.refusal.code}
          detail={
            state.refusal.code === "device.link.expired"
              ? "This link has expired. Make a new one on a device you have already linked."
              : refusedActWords("link device", state.refusal)
          }
          isQuiet
          attempt={state.refusal}
        />
      )}
    </div>
  );
}

function Comparison({
  digits,
  name,
  platform,
  agree,
  decline,
}: {
  readonly digits: string;
  readonly name: string;
  readonly platform: string;
  readonly agree: () => void;
  readonly decline: () => void;
}): ReactNode {
  const confirm = useInlineConfirm(decline, "last-button");
  return (
    <div {...confirm} role="group" aria-label="Compare numbers">
      <p>
        <bdi>{name}</bdi> · <bdi>{platform}</bdi>
      </p>
      <AnnouncedLine
        element="p"
        className="meridian-settings-page__aside"
        words="Check that both screens show the same number."
        politeness="polite"
      />
      <p>
        <WireFigure value={`${digits.slice(0, 2)} ${digits.slice(2, 4)} ${digits.slice(4)}`} />
      </p>
      <div className="meridian-settings-page__actions">
        <button type="button" className="meridian-action-button" onClick={agree}>
          It matches
        </button>
        <button type="button" className="meridian-action-button" onClick={decline}>
          It doesn't match
        </button>
      </div>
    </div>
  );
}
