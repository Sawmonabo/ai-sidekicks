import { useCallback, useContext, useMemo, useRef, useSyncExternalStore } from "react";

import { FootnoteNavigation } from "#renderer/components/Markdown/footnotes/FootnoteReference.js";
import type { MarkdownRenderContext } from "#renderer/components/Markdown/MarkdownNodes.js";
import { TranscriptBodyViewportContext } from "#renderer/components/TranscriptBodyViewport/context.js";
import { RowToggleContext } from "../../RowToggleProvider.js";
import { DefinitionBody } from "./DefinitionBody.js";
import type { FootnoteRegistry } from "./registry.js";

/** The body and its notes share one numbering, even while only a window of blocks is mounted. */
export function Footnotes(props: {
  readonly sourceId: string;
  readonly registry: FootnoteRegistry;
  readonly context: MarkdownRenderContext;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { registry, sourceId, context } = props;
  const toggle = useContext(RowToggleContext);
  const viewport = useContext(TranscriptBodyViewportContext);
  const list = useRef<HTMLOListElement>(null);
  const definitions = useSyncExternalStore(
    useCallback(
      (notify: () => void) => registry.subscribeToSource(sourceId, notify),
      [registry, sourceId],
    ),
    () => registry.definitionsFor(sourceId),
  );
  const navigation = useMemo(
    () => ({
      numbers: new Map(
        [...context.definedFootnoteIdentifiers].map((id, index) => [id, index + 1] as const),
      ),
      reveal: (number: number) => {
        const item = list.current?.querySelectorAll<HTMLLIElement>(":scope > li")[number - 1];
        if (item === undefined) return;
        item.focus({ preventScroll: true });
        const scroller = item.closest(".meridian-transcript-viewport__scroll-container");
        if (scroller === null || viewport === undefined) return;
        toggle?.holdRowInPlace(sourceId);
        viewport.scrollController.requestGlide(
          "row-reveal",
          (geometry) =>
            geometry.scrollTop +
            item.getBoundingClientRect().top -
            scroller.getBoundingClientRect().top,
        );
      },
    }),
    [context.definedFootnoteIdentifiers, viewport, toggle, sourceId],
  );
  // A definition is outside the virtualized body. Its tables have no block index.
  const noteContext = useMemo(() => ({ ...context, renderTable: undefined }), [context]);
  return (
    <FootnoteNavigation value={navigation}>
      {props.children}
      {navigation.numbers.size === 0 ? null : (
        <ol ref={list} className="meridian-markdown__notes" aria-label="Footnotes">
          {[...navigation.numbers.keys()].map((identifier) => (
            <li key={identifier} tabIndex={-1}>
              <DefinitionBody
                bodyNodes={definitions.get(identifier)?.bodyNodes}
                context={noteContext}
              />
            </li>
          ))}
        </ol>
      )}
    </FootnoteNavigation>
  );
}
