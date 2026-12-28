import { useSettingsPrerequisite } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { DeleteConfirm } from "#renderer/features/settings/components/DeleteConfirm.js";
import { useRef, useState, type ReactNode } from "react";
import { MACHINE_SETTINGS_DEFAULTS } from "@ai-sidekicks/contracts/machine/settings";
import type { AttentionWebAddressDelivery } from "@ai-sidekicks/contracts/attention";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { copyShortText } from "#renderer/services/platform/clipboard/late-copy.js";
import { WEB_MOMENTS, NOTIFICATION_CONTROLS, deliveryHint } from "../controls.js";
import { refusalWords } from "../outcome.js";
import { NotificationRow, type NotificationFile } from "./NotificationRow.js";
import { DeliverySecret } from "./DeliverySecret.js";
import { DeliveryTest } from "./DeliveryTest.js";

/** The address is only ever shown as a host. The secret is disclosed once, by the creating call. */
export function WebAddress(props: {
  readonly bridge: PlatformBridge;
  readonly file: NotificationFile;
  readonly delivery: AttentionWebAddressDelivery | undefined;
  readonly waiting: ReactNode;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { bridge, file, delivery, refresh, waiting } = props;
  const { preferences } = file;
  const settings = preferences.settings.notifications.webAddress;
  const disabled = preferences.isPending("notifications");
  const chooseEnabled = (value: boolean): void =>
    preferences.choose("notifications", { field: "webAddress", value });
  const control = NOTIFICATION_CONTROLS.webAddress;
  const saved = delivery?.address.state === "saved" ? delivery.address : undefined;
  const address = useSettingsPrerequisite(
    NOTIFICATION_CONTROLS.address,
    saved ? [] : [NOTIFICATION_CONTROLS.signingSecret],
  );
  const [secret, setSecret] = useState<string>();
  const [rotating, setRotating] = useState(false);
  const [notice, setNotice] = useState<{ words: string; failed: boolean }>();
  const [revision, setRevision] = useState(0);
  const reset = (signingSecret?: string): void => {
    setSecret(signingSecret);
    setRevision((value) => value + 1);
    setNotice(undefined);
    refresh();
  };
  async function rotate(): Promise<void> {
    setRotating(true);
    setNotice(undefined);
    const reply = await callDaemon(bridge, "attention.webAddress.secret.rotate", {});
    setRotating(false);
    if (reply.status === "served") reset(reply.value.signingSecret);
    else setNotice({ words: refusalWords(reply.refusal), failed: true });
  }
  async function copy(text: string): Promise<void> {
    try {
      await copyShortText(bridge, { text });
      setNotice({ words: "Copied", failed: false });
    } catch {
      setNotice({ words: "Couldn’t copy the secret", failed: true });
    }
  }
  return (
    <section className="meridian-settings-page__block" aria-label={control.label}>
      <NotificationRow file={file} control={control} field="webAddress">
        <PreferenceToggleRow
          control={control}
          descriptionLines={[
            delivery?.address.state === "empty"
              ? deliveryHint("Save an address first")
              : control.hint,
          ]}
          checked={settings.enabled}
          checkedByDefault={MACHINE_SETTINGS_DEFAULTS.notifications.webAddress.enabled}
          isPending={disabled || (!saved && !settings.enabled)}
          onCheckedChange={chooseEnabled}
        />
      </NotificationRow>
      <NotificationRow file={file} control={address} waiting={waiting}>
        {delivery && (
          <DeliverySecret
            control={address}
            disabled={disabled || rotating}
            saved={saved === undefined ? null : `${saved.host}/…`}
            save={async (address) => {
              const reply = await callDaemon(bridge, "attention.webAddress.update", { address });
              if (reply.status === "refused") return reply.refusal;
              reset(reply.value.signingSecret ?? undefined);
              return undefined;
            }}
            remove={async () => {
              const reply = await callDaemon(bridge, "attention.webAddress.delete", {});
              if (reply.status === "refused") return reply.refusal;
              if (settings.enabled) chooseEnabled(false);
              reset();
              return undefined;
            }}
          />
        )}
      </NotificationRow>
      <div role="group" aria-label="Send" className="meridian-delivery-fields">
        <span>Send</span>
        {WEB_MOMENTS.map((moment) => (
          <NotificationRow
            key={moment.kind}
            file={file}
            control={moment}
            field="webKind"
            kind={moment.kind}
          >
            <span {...settingsControlAnchor(moment)}>
              <Switch
                label={moment.label}
                checked={settings.kinds[moment.kind]}
                disabled={disabled}
                onCheckedChange={(value) =>
                  preferences.choose("notifications", {
                    field: "webKind",
                    kind: moment.kind,
                    value,
                  })
                }
              />
            </span>
          </NotificationRow>
        ))}
      </div>
      {saved && (
        <>
          <div className="meridian-delivery-fields">
            <span>{NOTIFICATION_CONTROLS.signingSecret.heading}</span>
            {secret !== undefined && (
              <>
                <code className="meridian-delivery-secret">{secret}</code>
                <button
                  className="meridian-settings-page__action meridian-action-button"
                  type="button"
                  disabled={rotating}
                  onClick={() => void copy(secret)}
                >
                  Copy secret
                </button>
              </>
            )}
            <Rotation
              key={JSON.stringify([saved.host, revision])}
              disabled={disabled || rotating}
              rotate={() => void rotate()}
            />
            {notice && (
              <AnnouncedLine
                element="span"
                words={notice.words}
                attempt={notice}
                politeness={notice.failed ? "assertive" : "polite"}
              />
            )}
          </div>
          {secret !== undefined && (
            <p className="meridian-settings-page__aside">
              Shown once · Standard Webhooks signatures let the receiver verify each message came
              from this {bridge.app.hostWords.device}
            </p>
          )}
        </>
      )}
      <NotificationRow
        file={file}
        control={NOTIFICATION_CONTROLS.testMessage}
        waiting={delivery ? undefined : waiting}
      >
        {delivery && (
          <DeliveryTest
            key={revision}
            bridge={bridge}
            channel="webAddress"
            lastOutcome={delivery.lastOutcome}
            disabled={disabled || rotating || !saved}
            refresh={refresh}
          />
        )}
      </NotificationRow>
    </section>
  );
}

// Leave the opener in place while the separate confirmation takes focus. A double click
// at the original position can only press the opener again.
function Rotation({
  disabled,
  rotate,
}: {
  readonly disabled: boolean;
  readonly rotate: () => void;
}): React.JSX.Element {
  const opener = useRef<HTMLButtonElement>(null);
  const [confirming, setConfirming] = useState(false);
  const control = NOTIFICATION_CONTROLS.signingSecret;
  const close = (): void => {
    setConfirming(false);
    opener.current?.focus();
  };
  return (
    <>
      <button
        {...settingsControlAnchor(control)}
        ref={opener}
        className="meridian-settings-page__action meridian-action-button"
        type="button"
        disabled={disabled}
        onKeyDown={(event) => {
          if (event.repeat && (event.key === "Enter" || event.key === " ")) event.preventDefault();
        }}
        onClick={() => setConfirming((open) => !open)}
      >
        {control.label}
      </button>
      {confirming && (
        <DeleteConfirm
          words="Make a new secret? · Receiver will reject messages until it has the new secret"
          verb={control.label}
          onCancel={close}
          onConfirm={() => {
            close();
            if (!disabled) rotate();
          }}
        />
      )}
    </>
  );
}
