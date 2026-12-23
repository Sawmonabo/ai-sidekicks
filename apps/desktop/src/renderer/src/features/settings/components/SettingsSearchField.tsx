import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";

import "./SettingsSearchField.css";

/** Props for {@link SettingsSearchField}. */
export interface SettingsSearchFieldProps {
  readonly label: string;
  readonly query: string;
  readonly onQueryChange: (query: string) => void;
  /** A search that opens hits keeps focus here while the arrows move the active option. */
  readonly results?: {
    readonly onKeyDown: (keyEvent: React.KeyboardEvent) => void;
    readonly hitsId: string | undefined;
    readonly highlightedHitId: string | undefined;
  };
}

/** A search field that filters a page's rows or opens results across all pages. */
export function SettingsSearchField(props: SettingsSearchFieldProps): React.JSX.Element {
  const { label, results } = props;
  return (
    <label className="meridian-settings__search">
      <Glyph name="search" size={GLYPH_SIZE_CHROME} />
      <input
        type="search"
        spellCheck={false}
        autoComplete="off"
        role={results && "combobox"}
        className="meridian-settings__search-input"
        value={props.query}
        placeholder={label}
        aria-label={label}
        aria-autocomplete={results && "list"}
        aria-controls={results?.hitsId}
        aria-expanded={results && results.hitsId !== undefined}
        aria-activedescendant={results?.highlightedHitId}
        onChange={(changeEvent) => {
          props.onQueryChange(changeEvent.target.value);
        }}
        onKeyDown={results?.onKeyDown}
      />
    </label>
  );
}
