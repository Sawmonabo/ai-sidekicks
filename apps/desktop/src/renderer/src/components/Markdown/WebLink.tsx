import { createContext, useContext, useMemo } from "react";
import { parseAppLink } from "@ai-sidekicks/contracts/app-link/uri";
import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import {
  PRINTED_ADDRESS,
  isLocalServer,
  printedLinkText,
  webDestination,
} from "#renderer/lib/text/printed-address.js";
import { navigationRoute } from "#renderer/routing/readers.js";
import { KeyboardConventionContext } from "../ChordHint/ChordHint.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { InlineRefusal } from "../Refusal/InlineRefusal.js";
import { RouteLink, type RouteNavigation } from "../RouteLink/RouteLink.js";

import { WorkspaceFile } from "./WorkspaceFile.js";
import { useWorkspaceOpen } from "./hooks/useWorkspaceOpen.js";
import "./WebLink.css";

interface LinkActions {
  readonly open: (address: URL, inPreview?: boolean) => Promise<Refusal | undefined>;
  readonly navigation: RouteNavigation;
  readonly machine?: string | undefined;
}

const LinkContext = createContext<LinkActions | undefined>(undefined);

/** The transcript supplies a session-bound opener. Other markdown stays inert. */
export function WebLinkProvider({
  open,
  navigation,
  machine,
  children,
}: React.PropsWithChildren<LinkActions>): React.JSX.Element {
  const actions = useMemo(() => ({ open, navigation, machine }), [open, navigation, machine]);
  return <LinkContext value={actions}>{children}</LinkContext>;
}

/** Only checked app links navigate locally. The session opens web links. */
export function WebLink(props: {
  readonly address: string;
  readonly labelText: string;
  readonly isOutput?: boolean;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const links = useContext(LinkContext);
  const convention = useContext(KeyboardConventionContext);
  const { run, refusal } = useWorkspaceOpen(links ?? LinkContext, props.address, "open link");
  if (!links) return <span className="meridian-markdown__link--inert">{props.children}</span>;
  const { labelText } = props;
  const showsAddress =
    labelText === props.address ||
    `http://${labelText}` === props.address ||
    `mailto:${labelText}` === props.address;
  const target = parseAppLink(props.address);
  if (target) {
    return (
      <HoverLabel text={showsAddress ? undefined : props.address} textRole="description">
        <RouteLink
          navigation={links.navigation}
          className="meridian-web-link"
          route={navigationRoute(target)}
        >
          {props.children}
        </RouteLink>
      </HoverLabel>
    );
  }
  const destination = webDestination(props.address);
  const address = URL.parse(destination);
  if (!address || webAddressFault(address) !== null) {
    const blocked = address && address.protocol !== "mailto:";
    return (
      <HoverLabel text={showsAddress ? undefined : props.address} textRole="description">
        <span className="meridian-web-link--inert">
          {props.children}
          {blocked ? " (blocked)" : null}
        </span>
      </HoverLabel>
    );
  }
  // A literal link can still mask its host behind user information or a Unicode spelling.
  const authority = destination.split(/[/?#]/u, 4)[2];
  const showsOrigin = labelText === address.origin || (showsAddress && authority === address.host);
  return (
    <>
      <HoverLabel text={showsOrigin ? undefined : address.origin} textRole="description">
        <button
          type="button"
          className="meridian-web-link"
          data-address={props.address}
          onClick={(event) => {
            event.stopPropagation();
            const modifier = convention && event.getModifierState(convention.applicationModifier);
            run(() => links.open(address, props.isOutput ? undefined : modifier));
          }}
        >
          {props.children}
        </button>
      </HoverLabel>
      {links.machine && isLocalServer(address) && (
        <span data-copy-excluded="">
          {" "}
          · Runs on <bdi>{links.machine}</bdi>
        </span>
      )}
      {refusal && (
        <span data-copy-excluded="">
          <InlineRefusal {...refusal} />
        </span>
      )}
    </>
  );
}

/** Marks printed links without changing surrounding whitespace or punctuation. */
export function renderPrintedLinks(
  text: string,
  isOutput: boolean,
  checksFiles = false,
  renderProse?: (value: string, start: number) => React.ReactNode,
): React.ReactNode {
  const prose = (value: string, start = 0): React.ReactNode =>
    checksFiles && value ? (
      <WorkspaceFile
        key={`prose:${start}`}
        prose={value}
        renderProse={renderProse && ((part, offset) => renderProse(part, start + offset))}
      />
    ) : renderProse ? (
      renderProse(value, start)
    ) : (
      value
    );
  if (!text.includes(":")) return prose(text);
  const parts: React.ReactNode[] = [];
  let offset = 0;
  for (const match of text.matchAll(PRINTED_ADDRESS)) {
    const label = printedLinkText(match[0]);
    parts.push(prose(text.slice(offset, match.index), offset));
    parts.push(
      <WebLink key={match.index} address={label} labelText={label} isOutput={isOutput}>
        {label}
      </WebLink>,
    );
    offset = match.index + label.length;
  }
  return offset === 0 ? prose(text) : [...parts, prose(text.slice(offset), offset)];
}
