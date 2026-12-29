// HTML nodes stay literal. Only a session can open app, web and checked file links.
// Math and diagrams show their source until the block settles.

import "./MarkdownNodes.css";

import type {
  AlignType,
  Nodes,
  PhrasingContent,
  RootContent,
  Table,
  TableCell,
  TableRow,
} from "mdast";
import { Fragment } from "react";

import { isFileDestination } from "#renderer/lib/text/printed-address.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { scriptRuns } from "./parse/inline-script.js";
import { readDeferredFenceKind } from "./rules.js";
import type { BlockCopyRenderer } from "./block-copy-offer.js";
import {
  TABLE_LINE_KINDS,
  TABLE_SAMPLE_IDEOGRAPH,
  type HeldTableColumns,
  type MarkdownTableFrame,
  type MarkdownTableOffer,
  type MarkdownTableRowAttributes,
  type TableLineKind,
} from "./table-offer.js";
import { DiagramBlock } from "./diagram/DiagramBlock.js";
import { useHeldTableRows } from "./hooks/useHeldTableRows.js";
import type { CodeSpanReader } from "./highlight/code-span-reader.js";
import { CodeBlock } from "./highlight/CodeBlock.js";
import { FootnoteReference } from "./footnotes/FootnoteReference.js";
import { WorkspaceFile } from "./WorkspaceFile.js";
import { WebLink, renderPrintedLinks } from "./WebLink.js";
import { MathBlock } from "./MathBlock.js";

/** Everything the mapper needs that is not the node itself. */
export interface MarkdownRenderContext {
  /**
   * Whether the containing block has settled. Math and diagrams need the full source.
   * Code accepts complete lines before its final one settles.
   */
  readonly isSettled: boolean;
  /** Draw plain prose at an exact source offset when words are still arriving. */
  readonly renderArrival?: (text: string, start: number) => React.ReactNode;
  /** A thought keeps its inline typography without making addresses interactive. */
  readonly isReasoning?: boolean;
  /** Resolves only pictures stored by the session. */
  readonly picture?: React.ComponentType<{ readonly address: string; readonly alt: string }>;
  /** Prevents an address in a link's own label from becoming another link. */
  readonly isLinkLabel?: boolean;
  /** Exact tokens picked in the person's message, for inert inline labels. */
  readonly fileMentions?:
    | ReadonlyMap<string, { readonly path: string; readonly label: string }>
    | undefined;
  /** Link destinations from the message, including definitions in other blocks. */
  readonly linkAddresses?: ReadonlyMap<string, string>;
  /**
   * Which footnote identifiers this message defined. A set, not the registry, so the mapper
   * stays a pure function of the parse and never reads or writes state during render.
   */
  readonly definedFootnoteIdentifiers: ReadonlySet<string>;
  /** Where a code block's colors come from. */
  readonly codeSpanReader: CodeSpanReader;
  /**
   * Draws one of a code or diagram block's own copies, or `undefined` for a body whose blocks
   * offer none. Required, so a body that forgot it fails to compile rather than reading as a
   * choice.
   */
  readonly renderCopy: BlockCopyRenderer | undefined;
  /**
   * Draws a table from its offer, choosing which of its rows to draw, or `undefined` for a body
   * that draws every table whole. Required, like `renderCopy`.
   */
  readonly renderTable: ((offer: MarkdownTableOffer) => React.ReactNode) | undefined;
}

/** Render a document's top-level children. The entry point every card uses. */
export function MarkdownNodes(props: {
  readonly nodes: readonly RootContent[];
  readonly context: MarkdownRenderContext;
}): React.JSX.Element {
  return (
    <>
      {props.nodes.map((node, index) => (
        <Fragment key={nodeKey(node, index)}>{renderNode(node, props.context)}</Fragment>
      ))}
    </>
  );
}

/**
 * A node's key: its source start offset survives a re-parse of the same text and moves with
 * the node; the index is the fallback for a node without a position.
 */
function nodeKey(node: Nodes, index: number): string {
  const offset = node.position?.start.offset;
  return offset === undefined ? `index:${String(index)}` : `offset:${String(offset)}`;
}

function renderNode(
  node: RootContent | PhrasingContent,
  context: MarkdownRenderContext,
): React.ReactNode {
  switch (node.type) {
    case "text": {
      const scripts = node.data?.scripts;
      const from = node.position?.start.offset;
      const paint = context.renderArrival;
      // An escape or a decoded entity can change the length. Never guess its source offsets.
      const prose = scripts
        ? (text: string, start: number) =>
            renderChildren(scriptRuns(text, scripts, start), { ...context, isLinkLabel: true })
        : paint && from !== undefined && node.position?.end.offset === from + node.value.length
          ? (text: string, start: number) => paint(text, from + start)
          : undefined;
      return context.isLinkLabel || context.isReasoning
        ? prose
          ? prose(node.value, 0)
          : node.value
        : renderPrintedLinks(node.value, false, context.isSettled, prose);
    }
    case "inlineScript": {
      const Tag = node.tag;
      return <Tag data-markdown-script="">{node.value}</Tag>;
    }
    case "html":
      // Model HTML renders as literal text.
      return node.value;
    case "inlineCode": {
      const mention = context.fileMentions?.get(node.value);
      if (mention)
        return (
          <HoverLabel
            text={mention.path}
            textRole={mention.label === mention.path ? "visible-text" : "description"}
          >
            <code className="meridian-markdown__code">{mention.label}</code>
          </HoverLabel>
        );
      return (
        <code className="meridian-markdown__code">
          {context.isLinkLabel || context.isReasoning || !context.isSettled ? (
            node.value
          ) : (
            <WorkspaceFile path={node.value}>{node.value}</WorkspaceFile>
          )}
        </code>
      );
    }
    case "inlineMath":
      // A formula inside a sentence, set at the sentence's size once its block has settled.
      return context.isSettled ? (
        <MathBlock source={node.value} isDisplayMode={false} />
      ) : (
        <code className="meridian-markdown__code">{node.value}</code>
      );
    case "math":
      return renderFence(node.value, "math", context);
    case "break":
      return <br />;
    case "thematicBreak":
      return <hr className="meridian-markdown__rule" />;
    case "paragraph":
      return renderParagraph(node.children, context);
    case "heading":
      // A message's `#` is not a page title, so every level is one element carrying its depth;
      // `MarkdownNodes.css` gives the levels their weights.
      return (
        <p
          className="meridian-markdown__heading"
          data-depth={String(node.depth)}
          role="heading"
          aria-level={node.depth}
        >
          {renderChildren(node.children, context)}
        </p>
      );
    case "blockquote":
      return (
        <blockquote className="meridian-markdown__quote">
          {renderChildren(node.children, context)}
        </blockquote>
      );
    case "emphasis":
      return <em>{renderChildren(node.children, context)}</em>;
    case "strong":
      return <strong>{renderChildren(node.children, context)}</strong>;
    case "delete":
      return <del>{renderChildren(node.children, context)}</del>;
    case "list":
      return node.ordered === true ? (
        <ol className="meridian-markdown__list" start={node.start ?? undefined}>
          {renderChildren(node.children, context)}
        </ol>
      ) : (
        <ul className="meridian-markdown__list">{renderChildren(node.children, context)}</ul>
      );
    case "listItem":
      return (
        // A loose item says so, because its paragraphs are drawn alike either way and a copy of a
        // selection rebuilds the markdown from the drawing.
        <li
          className="meridian-markdown__list-item"
          data-spread={node.spread === true || undefined}
          value={node.data?.markerNumber}
        >
          {node.checked === null || node.checked === undefined ? null : (
            <span className="meridian-markdown__task">{node.checked ? "[x]" : "[ ]"}</span>
          )}
          {renderChildren(node.children, context)}
        </li>
      );
    case "code":
      if (context.isReasoning) return <code className="meridian-markdown__code">{node.value}</code>;
      return renderFence(node.value, node.lang ?? null, context);
    case "link":
    case "linkReference": {
      const address = node.type === "link" ? node.url : context.linkAddresses?.get(node.identifier);
      const label = renderChildren(node.children, { ...context, isLinkLabel: true });
      if (address === undefined || context.isReasoning || context.isLinkLabel) {
        return <span className="meridian-markdown__link--inert">{label}</span>;
      }
      const written = linkLabelTextOf(node);
      const hasLabel = written.trim().length > 0;
      const labelText = hasLabel ? written : address;
      const visible = hasLabel ? label : address;
      if (context.isSettled && isFileDestination(address)) {
        return (
          <WorkspaceFile path={address} isNamed={labelText !== address}>
            {visible}
          </WorkspaceFile>
        );
      }
      return (
        <WebLink address={address} labelText={labelText}>
          {visible}
        </WebLink>
      );
    }
    case "image":
    case "imageReference": {
      const address =
        node.type === "image" ? node.url : context.linkAddresses?.get(node.identifier);
      const Picture = context.picture;
      return Picture !== undefined &&
        address !== undefined &&
        !context.isReasoning &&
        !context.isLinkLabel ? (
        <Picture address={address} alt={node.alt ?? ""} />
      ) : (
        <span className="meridian-markdown__image-alt">{node.alt ?? ""}</span>
      );
    }
    case "table":
      return context.renderTable === undefined ? (
        <WholeTable table={node} context={context} />
      ) : (
        context.renderTable(tableOfferOf(node, context))
      );
    case "footnoteDefinition":
      // Drawn from the footnote registry, not inline, which would show the text twice.
      return null;
    case "footnoteReference":
      return (
        <FootnoteReference
          identifier={node.identifier}
          isInert={context.isLinkLabel === true || context.isReasoning === true}
          label={node.label ?? node.identifier}
          isDefined={context.definedFootnoteIdentifiers.has(node.identifier)}
        />
      );
    default:
      // An unknown type is likelier a container than a leaf; dropping it would delete words.
      return renderChildren(childrenOf(node), context);
  }
}

// Formatting a destination as code or emphasis still leaves it visible in the link.
function linkLabelTextOf(node: PhrasingContent): string {
  if ("children" in node) return node.children.map(linkLabelTextOf).join("");
  if ("value" in node) return node.value;
  return "alt" in node ? (node.alt ?? "") : "";
}

/** A term and its colon-led definitions share a paragraph in the parser's tree. */
function renderParagraph(
  children: readonly PhrasingContent[],
  context: MarkdownRenderContext,
): React.JSX.Element {
  const marker = /\r?\n:[ \t]+/u;
  if (!children.some((child) => child.type === "text" && marker.test(child.value))) {
    return <p className="meridian-markdown__paragraph">{renderChildren(children, context)}</p>;
  }
  const term: PhrasingContent[] = [];
  const meanings: PhrasingContent[][] = [];
  let line = term;
  for (const child of children) {
    if (child.type !== "text") {
      line.push(child);
      continue;
    }
    for (const [index, value] of child.value.split(marker).entries()) {
      if (index > 0) {
        line = [];
        meanings.push(line);
      }
      if (value !== "") line.push({ type: "text", value });
    }
  }
  return (
    <dl className="meridian-markdown__definitions">
      <dt>{renderChildren(term, context)}</dt>
      {meanings.map((meaning, index) => (
        <dd key={index}>{renderChildren(meaning, context)}</dd>
      ))}
    </dl>
  );
}

function renderChildren(
  children: readonly (RootContent | PhrasingContent)[],
  context: MarkdownRenderContext,
): React.ReactNode {
  if (children.length === 0) {
    return null;
  }
  return children.map((child, index) => (
    <Fragment key={nodeKey(child, index)}>{renderNode(child, context)}</Fragment>
  ));
}

/** A node's children, or an empty list for a leaf. The one structural read left. */
function childrenOf(node: Nodes): readonly (RootContent | PhrasingContent)[] {
  return "children" in node ? node.children : [];
}

/**
 * A table drawn whole once every row can be read: a table read in pieces holds every piece while
 * it is drawn, and draws once each is kept or parsed again.
 */
function WholeTable(props: {
  readonly table: Table;
  readonly context: MarkdownRenderContext;
}): React.JSX.Element | null {
  return useHeldTableRows(props.table) ? renderWholeTable(props.table, props.context) : null;
}

/**
 * A GFM table drawn whole: its head, then its body. The first row is the header row, as the
 * delimiter line under it declares. The table arm owns its whole subtree, so `tableRow` and
 * `tableCell` have no arm above: whether a cell is a header depends on its row, its alignment on
 * the table. No box of its own: the cells wrap to the column, so the table never scrolls sideways.
 */
function renderWholeTable(node: Table, context: MarkdownRenderContext): React.JSX.Element {
  const headerRow = node.children[0];
  const bodyRows = node.children.slice(1);
  return renderTableFrame({
    columns: undefined,
    isShrunkToRoom: false,
    rowCount: undefined,
    headRow:
      headerRow === undefined
        ? null
        : renderTableRow(headerRow, 0, node.align, "column-header", context, {}),
    bodyRows:
      bodyRows.length === 0
        ? null
        : bodyRows.map((bodyRow, index) =>
            renderTableRow(bodyRow, index, node.align, "data", context, {}),
          ),
  });
}

/**
 * A table's element around the rows a frame holds. Held columns lay the table out at their widths
 * alone, so the rows drawn never move a column; shrunk to its room, at their shares of it.
 */
function renderTableFrame(frame: MarkdownTableFrame): React.JSX.Element {
  const columns = frame.columns;
  return (
    <table
      ref={frame.tableRef}
      className="meridian-markdown__table"
      data-columns={columns === undefined ? undefined : "held"}
      style={columns === undefined ? undefined : { width: heldTableWidthOf(columns, frame) }}
      aria-rowcount={frame.rowCount}
    >
      {columns === undefined ? null : (
        <colgroup>
          {columns.widthsPx.map((widthPx, index) => (
            <col key={index} style={{ width: heldColumnWidthOf(widthPx, columns, frame) }} />
          ))}
        </colgroup>
      )}
      {frame.headRow === null ? null : <thead>{frame.headRow}</thead>}
      {frame.bodyRows === null ? null : <tbody ref={frame.bodyRef}>{frame.bodyRows}</tbody>}
    </table>
  );
}

/** The held table's width: as measured, or shrunk to its room, at most the room's. */
function heldTableWidthOf(columns: HeldTableColumns, frame: MarkdownTableFrame): string {
  const widthPx = String(columns.tableWidthPx);
  return frame.isShrunkToRoom ? `min(${widthPx}px, 100%)` : `${widthPx}px`;
}

/** A held column's width: as measured, or shrunk to its room, its share of the table. */
function heldColumnWidthOf(
  widthPx: number,
  columns: HeldTableColumns,
  frame: MarkdownTableFrame,
): string {
  return frame.isShrunkToRoom
    ? `${String((widthPx / columns.tableWidthPx) * 100)}%`
    : `${String(widthPx)}px`;
}

/**
 * The parts of one table, offered to a body that chooses which of its rows to draw. Each row is
 * read as it is drawn and none is kept, since a long table's rows are read from its pieces.
 */
function tableOfferOf(node: Table, context: MarkdownRenderContext): MarkdownTableOffer {
  return {
    table: node,
    bodyRowCount: Math.max(0, node.children.length - 1),
    drawWhole: () => <WholeTable table={node} context={context} />,
    drawFrame: renderTableFrame,
    drawTypeSampleRows: () => (
      <>
        {renderTableRow(TYPE_SAMPLE_ROW, 0, node.align, "data", context, {})}
        {TABLE_LINE_KINDS.map((kind, index) =>
          renderTableRow(LINE_SAMPLE_ROWS[kind], index + 1, node.align, "data", context, {}),
        )}
      </>
    ),
    drawHeadRow: (attributes) => {
      const headerRow = node.children[0];
      return headerRow === undefined
        ? null
        : renderTableRow(headerRow, 0, node.align, "column-header", context, attributes);
    },
    drawBodyRow: (index, attributes) => {
      const bodyRow = node.children[index + 1];
      return bodyRow === undefined
        ? null
        : renderTableRow(bodyRow, index, node.align, "data", context, attributes);
    },
    drawSpacerRow: (key, heightPx, attributes) => (
      <tr
        key={key}
        data-table-spacer=""
        aria-hidden="true"
        style={{ height: `${String(heightPx)}px` }}
        {...attributes}
      />
    ),
  };
}

/** One row whose one cell holds each inline kind whose font a table cell's text can take. */
const TYPE_SAMPLE_ROW: TableRow = {
  type: "tableRow",
  children: [
    {
      type: "tableCell",
      children: [
        { type: "text", value: "x" },
        { type: "strong", children: [{ type: "text", value: "x" }] },
        { type: "emphasis", children: [{ type: "text", value: "x" }] },
        { type: "inlineCode", value: "x" },
        { type: "footnoteReference", identifier: "x", label: "x" },
      ],
    },
  ],
};

/** For each kind of line, a row of one such line, whose height is the line's and its cell's box. */
const LINE_SAMPLE_ROWS: Readonly<Record<TableLineKind, TableRow>> = {
  plain: lineSampleRow([{ type: "text", value: "x" }]),
  code: lineSampleRow([
    { type: "text", value: "x" },
    { type: "inlineCode", value: "x" },
  ]),
  footnote: lineSampleRow([
    { type: "text", value: "x" },
    { type: "footnoteReference", identifier: "x", label: "x" },
  ]),
  ideograph: lineSampleRow([{ type: "text", value: `x${TABLE_SAMPLE_IDEOGRAPH}` }]),
};

function lineSampleRow(children: TableCell["children"]): TableRow {
  return { type: "tableRow", children: [{ type: "tableCell", children }] };
}

/** Which kind of cell a row's cells are. Decided by the row, never by the cell. */
type TableCellKind = "column-header" | "data";

/**
 * One row of a table, with each cell told which column it is in and `attributes` on the row. A
 * row with more cells than the delimiter line declared columns renders the extra ones unaligned.
 */
function renderTableRow(
  row: TableRow,
  rowIndex: number,
  alignments: readonly AlignType[] | null | undefined,
  cellKind: TableCellKind,
  context: MarkdownRenderContext,
  attributes: MarkdownTableRowAttributes,
): React.JSX.Element {
  return (
    <tr key={nodeKey(row, rowIndex)} {...attributes}>
      {row.children.map((cell, columnIndex) =>
        renderTableCell(cell, columnIndex, alignments?.[columnIndex] ?? null, cellKind, context),
      )}
    </tr>
  );
}

/**
 * One cell, as a header or as data, carrying the column's declared alignment as `data-align` so
 * `MarkdownNodes.css` owns how each looks. An undeclared alignment carries no attribute, since
 * spelling the default would assert a declaration the author never made.
 */
function renderTableCell(
  cell: TableRow["children"][number],
  columnIndex: number,
  alignment: AlignType,
  cellKind: TableCellKind,
  context: MarkdownRenderContext,
): React.JSX.Element {
  const key = nodeKey(cell, columnIndex);
  const alignmentAttribute = alignment === null ? {} : { "data-align": alignment };
  return cellKind === "column-header" ? (
    <th key={key} scope="col" {...alignmentAttribute}>
      {renderChildren(cell.children, context)}
    </th>
  ) : (
    <td key={key} {...alignmentAttribute}>
      {renderChildren(cell.children, context)}
    </td>
  );
}

/**
 * A fenced block: math, a diagram, or code, told apart by the info string, which
 * `rules.ts` reads so the deferral rule and this switch agree.
 *
 * A math fence renders as a formula once settled and as its source before. A mermaid fence is a
 * diagram block, which shows its source while the fence streams and draws the picture once it
 * has settled.
 */
function renderFence(
  source: string,
  language: string | null,
  context: MarkdownRenderContext,
): React.ReactNode {
  const deferredKind = readDeferredFenceKind(language);
  if (deferredKind === "diagram") {
    return (
      <DiagramBlock source={source} isSettled={context.isSettled} renderCopy={context.renderCopy} />
    );
  }
  if (deferredKind === "math" && context.isSettled) {
    return <MathBlock source={source} isDisplayMode />;
  }
  return (
    <CodeBlock
      source={source}
      infoString={language}
      isSettled={context.isSettled}
      codeSpanReader={context.codeSpanReader}
      renderCopy={context.renderCopy}
    />
  );
}
