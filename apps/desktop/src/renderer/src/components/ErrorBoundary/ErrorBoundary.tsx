// One boundary per region so a render throw in one pane does not blank the window. A class,
// because `getDerivedStateFromError` and `componentDidCatch` have no hook form.

import "./ErrorBoundary.css";

import { Component, type ErrorInfo, Fragment, type ReactNode } from "react";

import { LoadingNotice } from "../LoadingNotice/LoadingNotice.js";
import { RenderFailureCard } from "./RenderFailureCard.js";
import type { Clock } from "#renderer/lib/clock.js";
import { RereadableRefusalError } from "#renderer/lib/refusal/contract.js";
import { reportTripwire } from "#renderer/lib/tripwires/registry.js";
import {
  readGuardedProperty,
  UNREPRESENTABLE_VALUE_TEXT,
  wireRejectionToError,
} from "#renderer/lib/wire/errors.js";

/** What a boundary wraps, what to call it when it fails, and the chrome its failure line wears. */
export interface ErrorBoundaryProps {
  /** The lower-case name a person uses for this part of the window. */
  readonly regionName: string;
  /** Show a single item's failure in place or let its list replace the item's rows with one. */
  readonly itemFailure?: "inline" | (() => void) | undefined;
  readonly children: ReactNode;
  /**
   * Draws the region's own chrome around the line that stands in for it, so a pane that failed
   * keeps its header and its close; absent, the line stands alone.
   */
  readonly frame?: (line: ReactNode) => ReactNode;
  /** The window's clock, from `useClock()`, which delays a read asked again's loading line. */
  readonly clock: Clock;
  /**
   * What the region draws, for a region that moves between subjects while mounted: a failure line
   * is dropped when it changes, so it never outlives the subject that threw, and a region drawing
   * well is not remounted by the change.
   */
  readonly subjectKey?: string | object;
}

/**
 * Retries a failed render or read once before showing a failure in place. An explicit retry
 * starts a fresh attempt, including its own automatic redraw.
 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  /** Stops waiting on the read asked again, while one is out. */
  #stopReadingAgain: (() => void) | undefined;

  public constructor(props: ErrorBoundaryProps) {
    super(props);
    this.state = {
      error: undefined,
      attempt: 0,
      hasRetried: false,
      isReadingAgain: false,
      subjectKey: props.subjectKey,
    };
  }

  public static getDerivedStateFromError(error: unknown): Partial<ErrorBoundaryState> {
    const failure = wireRejectionToError(error);
    return failure instanceof RereadableRefusalError
      ? { error: failure, hasRetried: false }
      : { error: failure };
  }

  public static getDerivedStateFromProps(
    props: ErrorBoundaryProps,
    state: ErrorBoundaryState,
  ): Partial<ErrorBoundaryState> | null {
    if (props.subjectKey === state.subjectKey) {
      return null;
    }
    // A new subject draws afresh: the failure line, and any read asked again, were the last one's.
    return {
      subjectKey: props.subjectKey,
      error: undefined,
      attempt: state.error === undefined ? state.attempt : state.attempt + 1,
      hasRetried: false,
      isReadingAgain: false,
    };
  }

  public override componentDidUpdate(previousProps: ErrorBoundaryProps): void {
    if (previousProps.subjectKey !== this.props.subjectKey) {
      this.#stopReadingAgain?.();
      this.#stopReadingAgain = undefined;
    }
  }

  public override componentDidCatch(error: unknown, errorInfo: ErrorInfo): void {
    const failure = this.state.error ?? wireRejectionToError(error);
    const message = readGuardedProperty(failure, "message");
    const detail = typeof message === "string" ? message : UNREPRESENTABLE_VALUE_TEXT;
    // Its own tripwire kind: a render throw mutated no store, so it must not count as a
    // store write outside `apply`.
    reportTripwire(
      "region-render-failure",
      `ErrorBoundary(${this.props.regionName})`,
      `${detail}${describeComponentStack(errorInfo)}`,
    );
    if (!this.state.hasRetried) {
      this.#retry(failure, true);
    } else if (typeof this.props.itemFailure === "function") {
      this.props.itemFailure();
    }
  }

  public override componentWillUnmount(): void {
    this.#stopReadingAgain?.();
    this.#stopReadingAgain = undefined;
  }

  public override render(): ReactNode {
    const { error, attempt } = this.state;
    if (error === undefined) {
      return <Fragment key={attempt}>{this.props.children}</Fragment>;
    }
    if (this.state.hasRetried && typeof this.props.itemFailure === "function") {
      return null;
    }
    if (!this.state.hasRetried && !this.state.isReadingAgain) {
      // Keep the region's frame and its focus through the automatic redraw.
      return this.props.frame?.(null) ?? null;
    }
    const line = this.state.isReadingAgain ? (
      <LoadingNotice clock={this.props.clock} title={READING_AGAIN_WORDS} />
    ) : (
      <RenderFailureCard
        regionName={this.props.regionName}
        isFramed={this.props.frame !== undefined}
        onRetry={this.props.itemFailure === "inline" ? undefined : () => this.#retry(error, false)}
      />
    );
    return this.props.frame === undefined ? line : this.props.frame(line);
  }

  #retry(error: Error, automatic: boolean): void {
    this.#stopReadingAgain?.();
    this.#stopReadingAgain = undefined;
    const redraw = (hasRetried: boolean): void => {
      this.setState((previous) => ({
        error: undefined,
        attempt: previous.attempt + 1,
        hasRetried,
        isReadingAgain: false,
      }));
    };
    if (!(error instanceof RereadableRefusalError)) {
      redraw(automatic);
      return;
    }
    // A shared read owns its retry budget. Stay subscribed while spent as
    // another window's press or the transport's return can still settle it.
    let answered = false;
    const stop = error.readAgain((standing) => {
      if (standing !== undefined) {
        this.setState({
          isReadingAgain: standing === "retrying",
          hasRetried: standing === "spent",
        });
        if (standing === "spent" && typeof this.props.itemFailure === "function")
          this.props.itemFailure();
        return;
      }
      answered = true;
      this.#stopReadingAgain?.();
      this.#stopReadingAgain = undefined;
      redraw(false);
    }, automatic);
    if (answered) stop();
    else this.#stopReadingAgain = stop;
  }
}

/** The loading line a read asked again draws once it runs past the delay. */
const READING_AGAIN_WORDS = "Loading…";

interface ErrorBoundaryState {
  readonly error: Error | undefined;
  /** Bumped by `retry`, remounting the subtree so a transient failure can clear. */
  readonly attempt: number;
  /** Kept while a suspended redraw is still loading its body. */
  readonly hasRetried: boolean;
  /** Whether a failed read was asked again and has not answered yet. */
  readonly isReadingAgain: boolean;
  /** The subject the state was derived for, from `subjectKey`. */
  readonly subjectKey: ErrorBoundaryProps["subjectKey"];
}

/** The innermost component from React's stack, or nothing; the report is read in a list. */
function describeComponentStack(errorInfo: ErrorInfo): string {
  const componentStack = errorInfo.componentStack;
  if (componentStack === null || componentStack === undefined) {
    return "";
  }
  const innermost = componentStack.trim().split("\n")[0];
  return innermost === undefined ? "" : ` — in ${innermost.trim()}`;
}
