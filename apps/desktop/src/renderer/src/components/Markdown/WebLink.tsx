import { createContext, useContext, useState } from "react";
import { parseAppLink } from "@ai-sidekicks/contracts/app-link/uri";
import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";

import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { navigationRoute } from "#renderer/routing/readers.js";
import { formatRoute } from "#renderer/routing/routes.js";
import { InlineRefusal } from "../Refusal/InlineRefusal.js";

import { renderWorkspaceFiles } from "./WorkspaceFile.js";
import "./WebLink.css";

type WebLinkOpener = (address: URL, inPreview?: boolean) => Promise<Refusal | undefined>;

/** The transcript supplies a session-bound opener. Other markdown stays inert. */
export const OpenWebLink: React.Context<WebLinkOpener | undefined> = createContext<
  WebLinkOpener | undefined
>(undefined);

/** Only checked app links navigate locally. The session opens web links. */
export function WebLink(props: {
  readonly address: string;
  readonly isOutput?: boolean;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const open = useContext(OpenWebLink);
  const [refusal, setRefusal] = useState<Refusal | undefined>(undefined);
  if (!open) return <span className="meridian-markdown__link--inert">{props.children}</span>;
  const target = parseAppLink(props.address);
  if (target) {
    return (
      <a
        className="meridian-web-link"
        href={formatRoute(navigationRoute(target))}
        title={props.address}
        onClick={(event) => event.stopPropagation()}
      >
        {props.children}
      </a>
    );
  }
  const address = URL.parse(props.address);
  if (!address || webAddressFault(address) !== null) {
    const blocked = address && address.protocol !== "mailto:";
    return (
      <span className="meridian-web-link--inert" title={props.address}>
        {props.children}
        {blocked ? " (blocked)" : null}
      </span>
    );
  }
  return (
    <>
      <button
        type="button"
        className="meridian-web-link"
        title={address.origin}
        data-address={props.address}
        onClick={(event) => {
          event.stopPropagation();
          const modifier =
            HOST_KEYBOARD_CONVENTION.applicationModifier === "Meta" ? event.metaKey : event.ctrlKey;
          void open(address, props.isOutput ? undefined : modifier).then(setRefusal);
        }}
      >
        {props.children}
      </button>
      {refusal ? <InlineRefusal {...refusal} /> : null}
    </>
  );
}

// A tool can print several URLs in one styled run. A loopback host can omit its scheme.
const PRINTED_ADDRESS =
  /(?<![\w./@-])(?:https?:\/\/[^\s<>"'`]+|(?:localhost|127\.0\.0\.1|\[::1\]):\d+\b(?:[/?#][^\s<>"'`]*)?)/giu;

/** Marks printed links without changing surrounding whitespace or punctuation. */
export function renderPrintedLinks(
  text: string,
  isOutput: boolean,
  checksFiles = false,
): React.ReactNode {
  const prose = (value: string): React.ReactNode =>
    checksFiles ? renderWorkspaceFiles(value) : value;
  if (!text.includes(":")) return prose(text);
  const parts: React.ReactNode[] = [];
  let offset = 0;
  for (const match of text.matchAll(PRINTED_ADDRESS)) {
    let end = match[0].length;
    while (end > 0 && ".,;:!?)]}".includes(match[0].charAt(end - 1))) end -= 1;
    const label = match[0].slice(0, end);
    const address = /^https?:/iu.test(label) ? label : `http://${label}`;
    parts.push(prose(text.slice(offset, match.index)));
    parts.push(
      <WebLink key={match.index} address={address} isOutput={isOutput}>
        {label}
      </WebLink>,
    );
    offset = match.index + label.length;
  }
  return offset === 0 ? prose(text) : [...parts, prose(text.slice(offset))];
}
