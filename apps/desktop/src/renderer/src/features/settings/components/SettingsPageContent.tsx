// One settings page: its heading, its note, its body, and the landing an arrival asks for.
//
// A search hit moves focus to the heading, so the reader is on the page the hit opened; a hit or
// a link naming a control then lands on it, which moves focus on to the control and glides it
// into view through the scroll chokepoint. What the page draws as it opens stands: its lines are
// read by browsing, and only a line that appears or changes after is said.

import { useRef } from "react";

import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import type { SettingsPageRegistry } from "../pages/registry.js";
import type { SettingsPageContext } from "../types.js";
import { type SettingsPageId } from "#renderer/routing/settings-page-ids.js";
import { SETTINGS_PAGE_LABELS } from "../pages/labels.js";
import { useSettingsControlLanding } from "../hooks/useSettingsControlLanding.js";

/** Props for {@link SettingsPageContent}. */
export interface SettingsPageContentProps {
  readonly pageId: SettingsPageId;
  readonly context: SettingsPageContext;
  readonly pages: SettingsPageRegistry;
  /** Only a search result moves focus to the heading before landing. */
  readonly isSearchHit: boolean;
  /** Whether the page draws its body; until the service answers, its heading and note alone. */
  readonly isBodyDrawn: boolean;
}

/** The open page under its heading and note, including the landing on a named control. */
export function SettingsPageContent(props: SettingsPageContentProps): React.JSX.Element {
  const { pageId, context, isSearchHit } = props;
  const headingRef = useRef<HTMLHeadingElement>(null);
  const bodyRef = useRef<HTMLDivElement>(null);

  const descriptor = props.pages.descriptorFor(pageId);
  const label = SETTINGS_PAGE_LABELS[pageId];
  const machine = context.remoteMachineName;

  useSettingsControlLanding(bodyRef, isSearchHit ? headingRef : undefined);

  return (
    <article className="meridian-settings__page" data-page={pageId} aria-label={label}>
      <header className="meridian-settings__page-head">
        <h2 className="meridian-settings__page-heading" ref={headingRef} tabIndex={-1}>
          {label}
        </h2>
        {descriptor === undefined ? null : (
          <p className="meridian-settings__page-note">
            {machine === undefined ? descriptor.note : remoteNote(pageId, descriptor.note, machine)}
          </p>
        )}
      </header>
      <div ref={bodyRef}>
        {props.isBodyDrawn ? (
          <StandingContent>{descriptor?.render(context)}</StandingContent>
        ) : null}
      </div>
    </article>
  );
}

/** The account's directory follows a person across machines and devices. */
function remoteNote(page: SettingsPageId, note: string, machine: string): string {
  switch (page) {
    case "devices":
      return note;
    case "general":
      return `What this install is and how it updates itself, kept on this device, and what a new session starts from, kept on ${machine}.`;
    case "notifications":
    case "appearance":
    case "keyboard":
      return `${note} Kept on this device.`;
    case "providers":
    case "mcp-servers":
    case "projects":
    case "browser":
    case "runtime":
      return `${note} Kept on ${machine}.`;
  }
}
