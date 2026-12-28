import { useSettingsPrerequisite } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useState, type ReactNode } from "react";
import {
  MAIL_DOMAIN_FILTER_PATTERN,
  MICROSOFT_MAIL_HOST_PATTERN,
  type AttentionEmailDigestDelivery,
} from "@ai-sidekicks/contracts/attention";
import {
  EMAIL_ADDRESS_MAX_LEN,
  EMAIL_DIGEST_PERIODS,
  MACHINE_SETTINGS_DEFAULTS,
  MAIL_SERVER_MAX_LEN,
  type EmailDigestPeriod,
  type EmailDigestSettings,
  type MailboxChange,
} from "@ai-sidekicks/contracts/machine/settings";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { NOTIFICATION_CONTROLS, deliveryHint } from "../controls.js";
import { NotificationRow, type NotificationFile } from "./NotificationRow.js";
import { DeliverySecret } from "./DeliverySecret.js";
import { DeliveryTest } from "./DeliveryTest.js";
import { MailAccount } from "./MailAccount.js";

const PERIOD_LABELS: Readonly<Record<EmailDigestPeriod, string>> = {
  hour: "An hour",
  fourHours: "4 hours",
  day: "A day",
};

const DEFAULTS = MACHINE_SETTINGS_DEFAULTS.notifications.emailDigest;
const DOMAIN_FILTER = new RegExp(MAIL_DOMAIN_FILTER_PATTERN, "gu");
const MICROSOFT_HOST = new RegExp(MICROSOFT_MAIL_HOST_PATTERN, "u");

/** The service supplies the server directory and the saved mailbox's credential state. */
export function EmailDigest(props: {
  readonly bridge: PlatformBridge;
  readonly file: NotificationFile;
  readonly delivery: AttentionEmailDigestDelivery | undefined;
  readonly waiting: ReactNode;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { bridge, file, delivery, waiting, refresh } = props;
  const { preferences } = file;
  const settings = preferences.settings.notifications.emailDigest;
  const disabled = preferences.isPending("notifications");
  const control = NOTIFICATION_CONTROLS.emailDigest;
  const [editing, setEditing] = useState<{
    field: MailField;
    text: string;
    expected: EmailDigestSettings;
  }>();
  const fieldValue = (field: MailField): string =>
    editing?.field === field ? editing.text : String(settings[field] ?? "");
  const sendTo = fieldValue("sendTo").trim();
  const mailServer = fieldValue("mailServer").trim();
  const domain = sendTo.replace(DOMAIN_FILTER, "").toLowerCase();
  const known =
    delivery !== undefined && sendTo.includes("@") && delivery.knownMailDomains.includes(domain);
  const needsServer = delivery !== undefined && sendTo.includes("@") && !known;
  const microsoft = known
    ? delivery.microsoftMailDomains.includes(domain)
    : needsServer && MICROSOFT_HOST.test(mailServer);
  const {
    mailServer: serverControl,
    port,
    userName,
    password,
    microsoft: signIn,
  } = NOTIFICATION_CONTROLS;
  const recipient = useSettingsPrerequisite(NOTIFICATION_CONTROLS.sendTo, [
    ...(needsServer ? [] : [serverControl]),
    ...(needsServer && !microsoft ? [] : [port, userName]),
    microsoft ? password : signIn,
  ]);
  const hasServer = known || (needsServer && mailServer.length > 0);
  const credentials = delivery?.credentials.state === "read" ? delivery.credentials : undefined;
  const configured =
    waiting === undefined &&
    credentials !== undefined &&
    hasServer &&
    (microsoft ? credentials.signIn === "signedIn" : credentials.passwordSaved);
  const reason =
    needsServer && !hasServer
      ? "Add the mail server first"
      : microsoft
        ? "Add the address and sign in first"
        : "Add the address and its password first";
  const locked = disabled || editing !== undefined;
  const save = (change: MailboxChange, expected = settings): void => {
    preferences.choose("notifications", { field: "mailbox", change, expected });
  };
  const turnOff = (): void => {
    if (settings.enabled) save({ field: "emailDigest", value: false });
  };
  // Another window can change the transport before our refusal arrives. Surface it
  // at the recipient when the edited override no longer has a row.
  const refused = preferences.refusalFor("notifications")?.notificationField;
  const hidden =
    (refused === "mailServer" && !needsServer) ||
    ((refused === "userName" || refused === "port") && (!needsServer || microsoft));
  const field = (name: MailField): React.JSX.Element => {
    const fieldControl = name === "sendTo" ? recipient : NOTIFICATION_CONTROLS[name];
    return (
      <NotificationRow
        file={file}
        field={name === "sendTo" && hidden ? refused : name}
        control={fieldControl}
      >
        <label className="meridian-delivery-field" {...settingsControlAnchor(fieldControl)}>
          {NOTIFICATION_CONTROLS[name].label}
          <input
            className="meridian-form__input"
            type={name === "sendTo" ? "email" : name === "port" ? "number" : "text"}
            spellCheck={false}
            autoComplete="off"
            disabled={disabled}
            maxLength={name === "mailServer" ? MAIL_SERVER_MAX_LEN : EMAIL_ADDRESS_MAX_LEN}
            min={name === "port" ? 1 : undefined}
            max={name === "port" ? 65535 : undefined}
            placeholder={name === "userName" ? sendTo : name === "port" ? "587" : undefined}
            value={fieldValue(name)}
            onChange={(event) =>
              setEditing({
                field: name,
                text: event.currentTarget.value,
                expected: editing?.field === name ? editing.expected : settings,
              })
            }
            onKeyDown={(event) => {
              if (event.key === "Enter" && !event.nativeEvent.isComposing)
                event.currentTarget.blur();
              if (event.key === "Escape") setEditing(undefined);
            }}
            onBlur={(event) => {
              if (editing?.field !== name) return;
              if (!event.currentTarget.reportValidity()) return;
              const value = editing.text.trim();
              setEditing(undefined);
              if (value === String(editing.expected[name] ?? "")) return;
              const change: MailboxChange =
                name === "port"
                  ? { field: name, value: value === "" ? null : Number(value) }
                  : { field: name, value: value || null };
              save(change, editing.expected);
            }}
          />
        </label>
      </NotificationRow>
    );
  };
  return (
    <section className="meridian-settings-page__block" aria-label={control.label}>
      <NotificationRow file={file} field="emailDigest" control={control}>
        <PreferenceToggleRow
          control={control}
          descriptionLines={[
            configured || waiting !== undefined ? control.hint : deliveryHint(reason),
          ]}
          checked={settings.enabled}
          checkedByDefault={DEFAULTS.enabled}
          isPending={locked || (!configured && !settings.enabled)}
          onCheckedChange={(value) => save({ field: "emailDigest", value })}
        />
      </NotificationRow>
      {field("sendTo")}
      {needsServer && (
        <div className="meridian-delivery-fields">
          {field("mailServer")}
          {!microsoft && field("port")}
          {!microsoft && field("userName")}
        </div>
      )}
      <NotificationRow file={file} control={microsoft ? signIn : password} waiting={waiting}>
        {credentials &&
          (microsoft ? (
            <MailAccount
              bridge={bridge}
              sendTo={sendTo}
              signIn={credentials.signIn}
              refresh={refresh}
              disabled={locked || !hasServer}
              onSignOut={turnOff}
            />
          ) : (
            <DeliverySecret
              control={NOTIFICATION_CONTROLS.password}
              disabled={locked || !hasServer}
              saved={credentials.passwordSaved ? "Saved" : null}
              save={async (password) => {
                const reply = await callDaemon(bridge, "attention.mailPassword.update", {
                  expected: settings,
                  password,
                });
                if (reply.status === "refused") return reply.refusal;
                refresh();
                return undefined;
              }}
              remove={async () => {
                const reply = await callDaemon(bridge, "attention.mailPassword.delete", {
                  expected: settings,
                });
                if (reply.status === "refused") return reply.refusal;
                turnOff();
                refresh();
                return undefined;
              }}
            />
          ))}
      </NotificationRow>
      <NotificationRow file={file} field="after" control={NOTIFICATION_CONTROLS.after}>
        <PreferenceChoiceRow
          control={NOTIFICATION_CONTROLS.after}
          options={EMAIL_DIGEST_PERIODS.map((value) => ({ value, label: PERIOD_LABELS[value] }))}
          defaultOption={{ value: DEFAULTS.after, label: PERIOD_LABELS[DEFAULTS.after] }}
          value={settings.after}
          isPending={locked}
          onChoose={(after) => {
            const period = EMAIL_DIGEST_PERIODS.find((value) => value === after);
            if (period !== undefined)
              preferences.choose("notifications", { field: "after", value: period });
          }}
        />
      </NotificationRow>
      <NotificationRow
        file={file}
        control={NOTIFICATION_CONTROLS.testEmail}
        waiting={delivery ? undefined : waiting}
      >
        {delivery && (
          <DeliveryTest
            bridge={bridge}
            channel="emailDigest"
            lastOutcome={delivery.lastOutcome}
            microsoft={microsoft}
            disabled={locked || !configured}
            refresh={refresh}
          />
        )}
      </NotificationRow>
    </section>
  );
}

type MailField = Exclude<keyof EmailDigestSettings, "after" | "enabled">;
