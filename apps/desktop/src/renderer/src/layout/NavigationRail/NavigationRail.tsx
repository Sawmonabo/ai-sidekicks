// The rail keeps notifications and Settings at the foot, below the destinations and a spacer.
// Only reachable destinations are handed to it. Sessions and the bell each toggle a list instead of
// navigating. The rail carries no color except the accent on the current destination and on a
// button while its list is open, and two marks: the attention pip and the Settings dot. Each
// control has one string, its hover label and its spoken name at once.

import { GLYPH_SIZE_NAVIGATION, type GlyphName } from "#renderer/styles/glyphs.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import type { RailDestination } from "#renderer/routing/readers.js";
import { useAttentionSettlementAnnouncement } from "#renderer/store/attention/hooks/useAttentionSettlementAnnouncement.js";
import { useRailNames } from "./hooks/useRailNames.js";

import "./NavigationRail.css";

/** What one destination shows. Availability is decided elsewhere. */
export interface RailEntryTemplate {
  readonly label: string;
  readonly glyph: GlyphName;
}

/** One rail destination with what it shows. */
export interface RailEntry extends RailEntryTemplate {
  readonly destination: RailDestination;
}

/** A rail button that opens and shuts a list in the sessions track. */
export interface RailListControl {
  /** Whether the button's list is open. */
  readonly isExpanded: boolean;
  /** The id of the element the list mounts in. */
  readonly controlsId: string;
  /** Focus returns here when the list closes. */
  readonly buttonRef?: React.Ref<HTMLButtonElement>;
  readonly onToggle: () => void;
}

/** The attention control: what waits on a person, and the notifications list it opens and shuts. */
export interface RailAttentionControl extends RailListControl {
  /** Only the active, uncovered window speaks a change to the bell's count. */
  readonly announceChanges: boolean;
  /**
   * The sessions and workflow runs waiting on a person now, as the daemon counts them; absent or
   * with none waiting, no pip is drawn and the name carries no figure.
   */
  readonly count?: number;
}

/** The entries to render, which one is current, and the acts of the rail's two controls. */
export interface NavigationRailProps {
  /** The destinations above the spacer, in rail order. */
  readonly entries: readonly RailEntry[];
  /** The Settings destination, at the rail's foot below the controls. */
  readonly settingsEntry: RailEntry;
  readonly current: RailDestination | undefined;
  readonly onSelect: (destination: RailDestination) => void;
  /**
   * The chord, printed for the host, that a destination's string ends in; a destination with none
   * has no suffix.
   */
  readonly chords: Readonly<Partial<Record<RailDestination, string>>>;
  /** The Sessions button's act: the sessions list it shows and hides. */
  readonly sessionsList: RailListControl;
  readonly attention: RailAttentionControl;
  /** Whether an update is staged and waiting for the restart, which marks Settings with a dot. */
  readonly isUpdateStaged: boolean;
}

/** The app's icon rail: the handed entries, the current one marked, and the two controls. */
export function NavigationRail(props: NavigationRailProps): React.JSX.Element {
  const { attention, settingsEntry } = props;
  useAttentionSettlementAnnouncement(attention.count, attention.announceChanges);
  const names = useRailNames(props);
  return (
    <nav className="meridian-rail" aria-label="Console sections">
      <ul className="meridian-rail__list">
        {names.namedEntries.map(({ entry, name }) => (
          <li key={entry.destination} className="meridian-rail__item">
            <RailDestinationButton
              entry={entry}
              name={name}
              isCurrent={entry.destination === props.current}
              onSelect={props.onSelect}
              listControl={entry.destination === "sessions" ? props.sessionsList : undefined}
            />
          </li>
        ))}
        <li className="meridian-rail__spacer" aria-hidden="true" />
        <li className="meridian-rail__item">
          <HoverLabel text={names.attentionName} textRole="name" side="right">
            <button
              type="button"
              className="meridian-rail__button"
              ref={attention.buttonRef}
              aria-expanded={attention.isExpanded}
              aria-controls={attention.controlsId}
              onClick={attention.onToggle}
            >
              <Glyph size={GLYPH_SIZE_NAVIGATION} name="bell" />
              {names.pipFigure === undefined ? null : (
                <span className="meridian-rail__pip" aria-hidden="true">
                  <DerivedFigure text={names.pipFigure} />
                </span>
              )}
            </button>
          </HoverLabel>
        </li>
        <li className="meridian-rail__item">
          <RailDestinationButton
            entry={settingsEntry}
            name={names.settingsName}
            isCurrent={settingsEntry.destination === props.current}
            onSelect={props.onSelect}
          >
            {props.isUpdateStaged ? (
              <span className="meridian-rail__dot" aria-hidden="true" />
            ) : null}
          </RailDestinationButton>
        </li>
      </ul>
    </nav>
  );
}

/**
 * What each rail destination shows. A total `Record` over the destination union, so a new
 * destination fails to typecheck until it has an entry. Rail order is not here: it comes from the
 * `RAIL_DESTINATIONS` tuple where the entries are built (`destinations.ts`).
 */
export const RAIL_ENTRY_TEMPLATES: Readonly<Record<RailDestination, RailEntryTemplate>> = {
  sessions: { label: "Sessions", glyph: "sessions" },
  // The robot the composer's agents badge draws: the one picture of an agent everywhere.
  sidekicks: { label: "Sidekicks", glyph: "agent" },
  skills: { label: "Skills", glyph: "skills" },
  // Reuses the `workflow` glyph: one picture per concept keeps the glyphs one set.
  workflows: { label: "Workflows", glyph: "workflow" },
  settings: { label: "Settings", glyph: "settings" },
};

interface RailDestinationButtonProps {
  readonly entry: RailEntry;
  /** The button's one string: its hover label and its spoken name. */
  readonly name: string;
  readonly isCurrent: boolean;
  readonly onSelect: (destination: RailDestination) => void;
  /** The list the button opens and shuts in place of navigating, for a destination that has one. */
  readonly listControl?: RailListControl | undefined;
  /** A mark drawn over the glyph, hidden from assistive technology. */
  readonly children?: React.ReactNode;
}

function RailDestinationButton(props: RailDestinationButtonProps): React.JSX.Element {
  const { entry, listControl } = props;
  return (
    <HoverLabel text={props.name} textRole="name" side="right">
      <button
        type="button"
        className={
          props.isCurrent
            ? "meridian-rail__button meridian-rail__button--current"
            : "meridian-rail__button"
        }
        aria-current={props.isCurrent ? "page" : undefined}
        ref={listControl?.buttonRef}
        aria-expanded={listControl?.isExpanded}
        aria-controls={listControl?.controlsId}
        onClick={() => {
          if (listControl === undefined) {
            props.onSelect(entry.destination);
          } else {
            listControl.onToggle();
          }
        }}
      >
        <Glyph size={GLYPH_SIZE_NAVIGATION} name={entry.glyph} />
        {props.children}
      </button>
    </HoverLabel>
  );
}
