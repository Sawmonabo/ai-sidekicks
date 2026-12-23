import type { ReactNode, Ref } from "react";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { formatCount, UNREADABLE_FIGURE } from "#renderer/lib/wire/figures.js";
import { GLYPH_DEFAULT_SIZE, GLYPH_SIZE_CHROME, type GlyphName } from "#renderer/styles/glyphs.js";
import { ChordHint } from "../ChordHint/ChordHint.js";
import { Glyph } from "../Glyph/Glyph.js";
import "./CatalogList.css";

/** Only an empty, successfully read catalog moves creation out of the toolbar. */
export function CatalogList(props: {
  readonly title: string;
  readonly count: number | undefined;
  readonly searchRef: Ref<HTMLInputElement>;
  readonly searchLabel: string;
  readonly query: string;
  readonly onSearch: (query: string) => void;
  readonly onBrowse: () => void;
  readonly onNew: () => void;
  readonly newLabel: string;
  readonly emptyIcon: GlyphName;
  readonly emptyTitle: string;
  readonly emptyDetail: string;
  readonly busy?: boolean;
  readonly actions?: ReactNode;
  readonly notices?: ReactNode;
  readonly children: ReactNode;
}): React.JSX.Element {
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const create = (
    <button
      type="button"
      className="meridian-action-button meridian-action-button--compact meridian-accent-fill meridian-catalog-create"
      disabled={props.busy}
      onClick={props.onNew}
    >
      <Glyph name="plus" size={GLYPH_SIZE_CHROME} />
      {props.newLabel}
    </button>
  );
  return (
    <>
      <header className="meridian-catalog-header">
        <div className="meridian-catalog-title">
          <h1>{props.title}</h1>
          <span>{props.count === undefined ? UNREADABLE_FIGURE : formatCount(props.count)}</span>
        </div>
        <label className="meridian-catalog-search">
          <Glyph name="search" size={GLYPH_SIZE_CHROME} />
          <input
            type="search"
            ref={props.searchRef}
            aria-label={props.searchLabel}
            aria-keyshortcuts="/"
            placeholder={props.searchLabel}
            value={props.query}
            onChange={(event) => props.onSearch(event.currentTarget.value)}
          />
          <ChordHint chord="Slash" />
        </label>
        <div className="meridian-catalog-actions">
          {props.actions}
          <button
            type="button"
            className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
            disabled={props.busy}
            onClick={props.onBrowse}
          >
            <Glyph name="plug" size={GLYPH_SIZE_CHROME} />
            Browse plugins
          </button>
          {props.count !== 0 && create}
        </div>
      </header>
      <div className="meridian-catalog-scroll" ref={scroll}>
        <div className="meridian-catalog-content">
          {props.notices}
          {props.count === 0 ? (
            <div className="meridian-catalog-empty">
              <Glyph name={props.emptyIcon} size={GLYPH_DEFAULT_SIZE * 2} />
              <h2>{props.emptyTitle}</h2>
              <p>{props.emptyDetail}</p>
              {create}
            </div>
          ) : (
            props.children
          )}
        </div>
      </div>
    </>
  );
}
