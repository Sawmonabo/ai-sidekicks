import { useSettingsPrerequisite } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useState } from "react";
import {
  MICROSOFT_MAIL_HOSTS,
  type AttentionEmailDigestDelivery,
} from "@ai-sidekicks/contracts/attention";
import {
  EMAIL_ADDRESS_MAX_LEN,
  EMAIL_DIGEST_PERIODS,
  MACHINE_SETTINGS_DEFAULTS,
  MAIL_SERVER_MAX_LEN,
  type EmailDigestPeriod,
  type EmailDigestSettings,
} from "@ai-sidekicks/contracts/machine/settings";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { NOTIFICATION_CONTROLS } from "../controls.js";
import { DeliverySecret } from "./DeliverySecret.js";
import { DeliveryTest } from "./DeliveryTest.js";
import { MailAccount } from "./MailAccount.js";

const PERIOD_LABELS: Readonly<Record<EmailDigestPeriod, string>> = {
  hour: "An hour",
  fourHours: "4 hours",
  day: "A day",
};

const DEFAULTS = MACHINE_SETTINGS_DEFAULTS.notifications.emailDigest;

/** The service supplies the server directory and the saved mailbox's credential state. */
export function EmailDigest(props: {
  readonly bridge: PlatformBridge;
  readonly settings: EmailDigestSettings;
  readonly delivery: AttentionEmailDigestDelivery;
  readonly disabled: boolean;
  readonly choose: (settings: EmailDigestSettings) => void;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { bridge, settings, delivery, disabled, choose, refresh } = props;
  const control = NOTIFICATION_CONTROLS.emailDigest;
  const [editing, setEditing] = useState<{ field: MailField; text: string }>();
  const fieldValue = (field: MailField): string =>
    editing?.field === field ? editing.text : String(settings[field] ?? "");
  const sendTo = fieldValue("sendTo").trim();
  const mailServer = fieldValue("mailServer").trim();
  const domain = sendTo
    .slice(sendTo.lastIndexOf("@") + 1)
    .replace(/[^a-zA-Z0-9.-]/g, "")
    .toLowerCase();
  const known = sendTo.includes("@") && delivery.knownMailDomains.includes(domain);
  const needsServer = sendTo.includes("@") && !known;
  const host = mailServer.toLowerCase().replace(/\.+$/, "");
  const microsoft = known
    ? delivery.microsoftMailDomains.includes(domain)
    : needsServer &&
      MICROSOFT_MAIL_HOSTS.some((suffix) => host === suffix || host.endsWith(`.${suffix}`));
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
  const configured =
    hasServer && (microsoft ? delivery.signIn === "signedIn" : delivery.passwordSaved);
  const reason =
    needsServer && !hasServer
      ? "Add the mail server first."
      : microsoft
        ? "Add the address and sign in first."
        : "Add the address and its password first.";
  const locked = disabled || editing !== undefined;
  // A credential is for one mailbox. Changing its destination never silently enables another.
  const save = (change: Partial<EmailDigestSettings>): void => {
    choose({
      ...settings,
      mailServer: needsServer ? mailServer || null : null,
      port: needsServer && !microsoft ? settings.port : null,
      userName: needsServer && !microsoft ? settings.userName : null,
      ...change,
    });
  };
  const turnOff = (): void => {
    if (settings.enabled) save({ enabled: false });
  };
  const field = (name: MailField): React.JSX.Element => (
    <label
      className="meridian-delivery-field"
      {...settingsControlAnchor(name === "sendTo" ? recipient : NOTIFICATION_CONTROLS[name])}
    >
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
        onChange={(event) => setEditing({ field: name, text: event.currentTarget.value })}
        onKeyDown={(event) => {
          if (event.key === "Enter" && !event.nativeEvent.isComposing) event.currentTarget.blur();
          if (event.key === "Escape") setEditing(undefined);
        }}
        onBlur={(event) => {
          if (editing?.field !== name) return;
          if (!event.currentTarget.reportValidity()) return;
          const value = editing.text.trim();
          setEditing(undefined);
          if (value === String(settings[name] ?? "")) return;
          const next = value === "" ? null : name === "port" ? Number(value) : value;
          save({ [name]: next, enabled: false });
        }}
      />
    </label>
  );
  const mailbox = JSON.stringify([
    settings.sendTo,
    settings.mailServer,
    settings.port,
    settings.userName,
  ]);
  return (
    <section className="meridian-settings-page__block" aria-label={control.label}>
      <PreferenceToggleRow
        control={control}
        descriptionLines={configured ? [control.hint] : [control.hint, reason]}
        checked={settings.enabled}
        checkedByDefault={DEFAULTS.enabled}
        isPending={locked || (!configured && !settings.enabled)}
        onCheckedChange={(enabled) => save({ enabled })}
      />
      {field("sendTo")}
      {needsServer && (
        <div className="meridian-delivery-fields">
          {field("mailServer")}
          {!microsoft && field("port")}
          {!microsoft && field("userName")}
        </div>
      )}
      {microsoft ? (
        <MailAccount
          key={mailbox}
          sendTo={sendTo}
          signIn={delivery.signIn}
          refresh={refresh}
          disabled={locked || !hasServer}
          onSignOut={turnOff}
        />
      ) : (
        <DeliverySecret
          key={mailbox}
          control={NOTIFICATION_CONTROLS.password}
          disabled={locked || !hasServer}
          saved={delivery.passwordSaved ? "Saved" : null}
          save={async (password) => {
            const reply = await callDaemon(bridge, "attention.mailPassword.update", { password });
            if (reply.status === "refused") return reply.refusal;
            refresh();
            return undefined;
          }}
          remove={async () => {
            const reply = await callDaemon(bridge, "attention.mailPassword.delete", {});
            if (reply.status === "refused") return reply.refusal;
            turnOff();
            refresh();
            return undefined;
          }}
        />
      )}
      <PreferenceChoiceRow
        control={NOTIFICATION_CONTROLS.after}
        options={EMAIL_DIGEST_PERIODS.map((value) => ({ value, label: PERIOD_LABELS[value] }))}
        defaultOption={{ value: DEFAULTS.after, label: PERIOD_LABELS[DEFAULTS.after] }}
        value={settings.after}
        isPending={locked}
        onChoose={(after) => {
          const period = EMAIL_DIGEST_PERIODS.find((value) => value === after);
          if (period !== undefined) save({ after: period });
        }}
      />
      <DeliveryTest
        key={`test:${mailbox}:${delivery.signIn}:${String(delivery.passwordSaved)}`}
        bridge={bridge}
        channel="emailDigest"
        lastOutcome={delivery.lastOutcome}
        microsoft={microsoft}
        disabled={locked || !configured}
        refresh={refresh}
      />
    </section>
  );
}

type MailField = Exclude<keyof EmailDigestSettings, "after" | "enabled">;
