import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { LoadingNotice } from "../LoadingNotice/LoadingNotice.js";
import type { Clock } from "#renderer/lib/clock.js";
import { TryAgainButton } from "../TryAgainButton/TryAgainButton.js";
import type {
  ProviderUsageReset,
  ProviderUsageAccount,
  ProviderUsageResetOutcome,
  ProviderUsageResetRequest,
  ProviderUsageResets,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { Popover } from "@base-ui/react/popover";
import { useRef, useState, type ReactNode } from "react";

import { isPlainEscape } from "#renderer/lib/editable-target.js";
import {
  formatClockTime,
  formatDate,
  formatZonedDateTime,
  quantity,
} from "#renderer/lib/wire/figures.js";
import { WireFigure } from "../WireFigure/WireFigure.js";
import { OverlayPopoverPopup } from "../OverlayPopups/OverlayPopoverPopup.js";
import "./UsageResets.css";

/** The account, read and actions shared by both ways to redeem a reset. */
export interface UsageResetControls {
  readonly account: ProviderUsageAccount;
  readonly clock: Clock;
  readonly locale: string;
  readonly open: boolean;
  readonly setOpen: (open: boolean) => void;
  readonly list: ProviderUsageResets | null | undefined;
  readonly refresh: () => void;
  readonly retry: (() => void) | undefined;
  readonly redeem: (
    request: ProviderUsageResetRequest,
  ) => Promise<ProviderUsageResetOutcome | null>;
}

/** One sign-in's list and confirmation, usable from either usage or a provider's limit message. */
export function UsageResets(
  props: UsageResetControls & {
    readonly label: string;
    readonly disabled: boolean;
    readonly className: string;
  },
): ReactNode {
  const [step, setStep] = useState<Step>({ kind: "list" });
  const sending = useRef(false);
  const { list, locale, open, setOpen } = props;

  async function send(request: ProviderUsageResetRequest): Promise<void> {
    if (sending.current) return;
    sending.current = true;
    setStep({ kind: "redeeming" });
    const answer = await props.redeem(request);
    sending.current = false;
    setStep(answer === null ? { kind: "retry", request } : { kind: "done", answer });
  }

  function content(): ReactNode {
    switch (step.kind) {
      case "list":
        return (
          <ResetList
            clock={props.clock}
            list={list}
            locale={locale}
            retry={props.retry}
            choose={(credit) => setStep({ kind: "confirm", credit, account: props.account })}
          />
        );
      case "confirm":
        return (
          <>
            <p>
              <Credit credit={step.credit} locale={locale} />
            </p>
            <button
              type="button"
              className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
              onClick={() =>
                void send({
                  account: step.account,
                  creditId: step.credit.creditId,
                  idempotencyKey: crypto.randomUUID(),
                })
              }
            >
              Yes, use reset
            </button>
            <button
              type="button"
              className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
              ref={focusButton}
              onClick={() => setStep({ kind: "list" })}
            >
              No, go back
            </button>
          </>
        );
      case "redeeming":
        return <AnnouncedLine element="p" words="Resetting your usage..." politeness="polite" />;
      case "retry":
        return (
          <>
            <AnnouncedLine
              element="p"
              words="Couldn't reset usage. Please try again."
              politeness="assertive"
              attempt={step}
            />
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={() => void send(step.request)}
            >
              Try again
            </button>
          </>
        );
      case "done":
        switch (step.answer.outcome) {
          case "nothingToReset":
            return (
              <AnnouncedLine
                element="p"
                words="Your usage does not need a reset right now."
                politeness="polite"
              />
            );
          case "noCredit":
            return (
              <>
                <AnnouncedLine
                  element="p"
                  words="That reset is no longer available. Refresh to see your current resets."
                  politeness="assertive"
                />
                <button
                  type="button"
                  className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
                  onClick={() => {
                    props.refresh();
                    setStep({ kind: "list" });
                  }}
                >
                  Refresh
                </button>
              </>
            );
          case "reset":
            return (
              <AnnouncedLine
                element="p"
                politeness="polite"
                words={
                  step.answer.availableCount === null
                    ? "Usage reset."
                    : `Usage reset. You have ${quantity(step.answer.availableCount, "usage limit reset")} left.`
                }
              />
            );
        }
    }
  }

  return (
    <Popover.Root
      modal
      open={open}
      onOpenChange={(next, details) => {
        if (sending.current) {
          details.cancel();
          return;
        }
        if (!next && details.reason === "escape-key" && step.kind === "confirm") {
          details.cancel();
          if (!details.event.repeat && isPlainEscape(details.event)) setStep({ kind: "list" });
          return;
        }
        if (next) setStep({ kind: "list" });
        setOpen(next);
      }}
    >
      <Popover.Trigger className={props.className} disabled={props.disabled && !open}>
        {props.label}
      </Popover.Trigger>
      <OverlayPopoverPopup side="top" sideOffset={4} className="meridian-usage-resets">
        <Popover.Title>
          {step.kind === "confirm" ? (
            <AnnouncedLine element="span" words="Use this reset?" politeness="polite" />
          ) : (
            "Usage limit resets"
          )}
        </Popover.Title>
        <div className="meridian-usage-resets__content">{content()}</div>
        {step.kind !== "confirm" && step.kind !== "redeeming" && (
          <Popover.Close className="meridian-action-button meridian-action-button--compact meridian-action-button--outline">
            {step.kind === "done" ? "Close" : "Cancel"}
          </Popover.Close>
        )}
      </OverlayPopoverPopup>
    </Popover.Root>
  );
}

type Step =
  | { readonly kind: "list" }
  | {
      readonly kind: "confirm";
      readonly account: ProviderUsageAccount;
      readonly credit: ProviderUsageReset;
    }
  | { readonly kind: "redeeming" }
  | { readonly kind: "retry"; readonly request: ProviderUsageResetRequest }
  | { readonly kind: "done"; readonly answer: ProviderUsageResetOutcome };

function ResetList({
  clock,
  list,
  locale,
  retry,
  choose,
}: Pick<UsageResetControls, "list" | "locale" | "retry" | "clock"> & {
  readonly choose: (credit: ProviderUsageReset) => void;
}): ReactNode {
  const summary =
    list === undefined
      ? undefined
      : list?.availableCount === 0
        ? "You don't have any usage limit resets available."
        : list?.credits?.length
          ? `${quantity(list.availableCount, "usage limit reset")} available.`
          : null;
  useAnnounceWhenChanged(summary, "polite", { isReadSettlement: true });
  if (summary === undefined)
    return <LoadingNotice clock={clock} title="Checking your available resets..." />;
  if (summary === null)
    return (
      <>
        <AnnouncedLine
          element="p"
          words="Couldn't load usage limit resets"
          politeness="assertive"
        />
        {retry && <TryAgainButton onPress={retry} />}
      </>
    );
  return (
    <>
      <p>{summary}</p>
      {list?.availableCount !== 0 &&
        list?.credits?.map((credit) => (
          <button
            type="button"
            key={credit.creditId}
            className="meridian-action-button meridian-action-button--regular meridian-action-button--raised meridian-usage-resets__credit"
            onClick={() => choose(credit)}
          >
            <Credit credit={credit} locale={locale} />
          </button>
        ))}
    </>
  );
}

function Credit({
  credit,
  locale,
}: {
  readonly credit: ProviderUsageReset;
  readonly locale: string;
}): ReactNode {
  const expires = credit.expiresAt;
  return (
    <>
      {credit.title === undefined ? (
        "Full reset"
      ) : (
        <bdi>
          <WireFigure value={credit.title} />
        </bdi>
      )}{" "}
      ·{" "}
      {expires === undefined ? (
        "Expiration unavailable"
      ) : expires === null ? (
        "Does not expire"
      ) : (
        <time dateTime={expires}>
          Expires{" "}
          <WireFigure
            value={`${formatClockTime(expires, locale, "minute")} on ${formatDate(expires, locale)}`}
            hoverLabel={formatZonedDateTime(expires, locale)}
          />
        </time>
      )}
    </>
  );
}

function focusButton(button: HTMLButtonElement | null): void {
  button?.focus();
}
