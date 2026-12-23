// The browser's page in settings: the machine's three browser switches, each written to the
// settings file as it changes.
//
// Each switch's row stands with its label from the first frame and shows the switch only once the
// settings file has been read, so none shows a value the file does not hold; the rows read the
// page's one loading delay. A refused write leaves its switch where it was and draws the refusal in
// the strip under it, with `Try again` sending the same change again.

import "./BrowserPage.css";

import { Fragment } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import {
  MachineSettingSwitchRow,
  type MachineSettingSwitchRowProps,
  type MachineSettingsSwitchMember,
} from "../../components/MachineSettingSwitchRow.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import type { SettingsControl } from "../../types.js";
import { BROWSER_CONTROLS } from "./controls.js";

/** One switch: the member it writes, the control search finds, and the one line under it. */
interface BrowserSwitchRow {
  readonly member: MachineSettingsSwitchMember;
  readonly control: SettingsControl;
  readonly descriptionLine: string;
}

/** The page's switches, in the order it draws them. */
const BROWSER_SWITCH_ROWS: readonly BrowserSwitchRow[] = [
  {
    member: "rememberSiteData",
    control: BROWSER_CONTROLS.rememberSiteData,
    descriptionLine: "Keeps logins after restart · shared with sidekicks and workflows",
  },
  {
    member: "browserToolsForAgents",
    control: BROWSER_CONTROLS.browserToolsForAgents,
    descriptionLine: "Calls still follow the session's permission level",
  },
  {
    member: "sandboxBackgroundBrowser",
    control: BROWSER_CONTROLS.sandboxBackgroundBrowser,
    descriptionLine: "Applies when the background browser next starts",
  },
];

/** What the Browser page is handed. */
export interface BrowserPageProps {
  /** The machine settings the switches read and write. */
  readonly preferences: MachineSettingSwitchRowProps["preferences"];
  /** The window's clock, which the page's one loading delay runs on. */
  readonly clock: Clock;
  readonly sites: React.ReactNode;
  readonly installation: React.ReactNode;
}

/** The Browser settings page: the machine's switches, each standing from the first frame. */
export function BrowserPage(props: BrowserPageProps): React.JSX.Element {
  const { preferences, clock } = props;
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  return (
    <section className="meridian-settings-page" aria-label="Browser">
      {BROWSER_SWITCH_ROWS.map((row) => (
        <Fragment key={row.member}>
          <div className="meridian-settings-page__block">
            <MachineSettingSwitchRow
              preferences={preferences}
              member={row.member}
              control={row.control}
              descriptionLines={[row.descriptionLine]}
              isPastLoadingDelay={isPastLoadingDelay}
            />
          </div>
          {row.member === "rememberSiteData" ? props.sites : null}
        </Fragment>
      ))}
      {props.installation}
    </section>
  );
}
