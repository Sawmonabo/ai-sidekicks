import { useMemo, useRef } from "react";
import type { SkillListEntry, SkillProviderAvailability } from "@ai-sidekicks/contracts/skill";

import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { formatCount, quantity, UNREADABLE_FIGURE } from "#renderer/lib/wire/figures.js";
import { skillRoute } from "#renderer/routing/readers.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { catalogOrigin } from "#renderer/store/catalog-origin.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { SkillListReading } from "#renderer/store/skills/hooks/useSkillListState.js";
import { useDestinationKeys } from "#renderer/store/window/hooks/useDestinationKeys.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { SkillAvailability } from "../components/SkillAvailability.js";
import { SkillIcon } from "../components/SkillIcon.js";
import { compareNames, folderLabel } from "../folder.js";
import { MissingFolder } from "./MissingFolder.js";

/** All live folders, then the records that lost theirs. Search never changes availability. */
export function SkillLibrary(props: {
  readonly frameStore: WindowStore;
  readonly reading: SkillListReading;
  readonly query: string;
  readonly onSearch: (query: string) => void;
}): React.JSX.Element {
  const { reading, query, frameStore } = props;
  const { state } = reading;
  const clock = useClock();
  const scrollbar = useDrawOverlayScrollbar<HTMLDivElement>();
  const sections = useProviderSections();
  const search = useRef<HTMLInputElement>(null);
  const rows = useRef<HTMLUListElement>(null);
  const providers = useMemo(
    () => new Intl.ListFormat("en").format(sections.map((section) => section.name)),
    [sections],
  );
  const count = state.status === "served" ? state.skills.length : undefined;
  const matches = useMemo(() => {
    if (state.status !== "served") return [];
    const needle = query.toLowerCase();
    const contains = (text: string): boolean => text.toLowerCase().includes(needle);
    return state.skills
      .filter(
        (skill) =>
          !needle ||
          contains(skill.name) ||
          contains(skill.description ?? "") ||
          contains(catalogOrigin(skill, sections)) ||
          skill.files.some((file) => contains(file.path)),
      )
      .sort(
        (left, right) =>
          compareNames(left.name, right.name) || compareNames(left.folderPath, right.folderPath),
      );
  }, [state, query, sections]);
  const live = matches.filter((skill) => !skill.orphaned);
  const gone = matches.filter((skill) => skill.orphaned);
  useDestinationKeys(frameStore, (event) => {
    if (event.ctrlKey || event.metaKey || event.shiftKey) return;
    if (event.key === "/" && !isEditableTarget(event.target)) {
      event.preventDefault();
      search.current?.select();
      return;
    }
    if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
    const choices = rows.current?.querySelectorAll<HTMLButtonElement>("[data-open-skill]");
    if (choices === undefined || choices.length === 0) return;
    const index = [...choices].findIndex((choice) => choice === event.target);
    if (index === -1 && event.target !== search.current) return;
    event.preventDefault();
    const step = event.key === "ArrowDown" ? 1 : -1;
    const next =
      index === -1
        ? step === 1
          ? 0
          : choices.length - 1
        : Math.max(0, Math.min(index + step, choices.length - 1));
    choices[next]?.focus();
  });
  return (
    <>
      <header className="meridian-skills-header">
        <h1>Skills</h1>
        <span className="meridian-skills-count">
          {count === undefined ? UNREADABLE_FIGURE : formatCount(count)}
        </span>
        <label className="meridian-skills-search">
          <Glyph name="search" />
          <input
            type="search"
            aria-label="Search skills"
            placeholder="Search skills"
            value={query}
            ref={search}
            onChange={(event) => props.onSearch(event.currentTarget.value)}
          />
          <kbd>/</kbd>
        </label>
        <button
          className="meridian-clickable-word"
          type="button"
          onClick={() => frameStore.navigate({ kind: "sidekicks-plugins" })}
        >
          Browse plugins
        </button>
        <button
          className="meridian-action-button meridian-action-button--compact meridian-skills-primary"
          type="button"
          onClick={() => frameStore.navigate({ kind: "skills", folder: "new" })}
        >
          <Glyph name="plus" /> New skill
        </button>
      </header>
      <div ref={scrollbar} className="meridian-skills-scroll">
        {state.status === "reading" ? (
          <>
            <LoadingNotice clock={clock} title="Loading…" />
            <div aria-hidden="true" className="meridian-skills-skeleton">
              <i />
              <i />
              <i />
            </div>
          </>
        ) : state.status === "failed" ? (
          <CatalogFailure
            words={refusedActWords("load skills", state.refusal)}
            retry={state.retryStanding === "spent" ? reading.readAgain : undefined}
          />
        ) : count === 0 ? (
          <p>
            No skills yet — a skill is a folder of instructions and files {providers} read when a
            task calls for it.
          </p>
        ) : (
          <StandingContent>
            <p className="meridian-skills-caption">
              {quantity(state.skills.length, "folder")} · Sidekicks,{" "}
              {sections.map((section) => section.name).join(", ")} and plugins
            </p>
            <p className="meridian-skills-note">
              Choose which providers can use a skill. The whole folder travels with it, including
              scripts, templates and references.
            </p>
            {matches.length === 0 && <p>No skills match “{query}”.</p>}
            {live.length > 0 && (
              <ul className="meridian-skills-rows" ref={rows}>
                {live.map((skill) => (
                  <SkillRow
                    key={skill.skillId}
                    skill={skill}
                    origin={catalogOrigin(skill, sections)}
                    onOpen={() => frameStore.navigate(skillRoute(skill.skillId, undefined))}
                  />
                ))}
              </ul>
            )}
            {gone.length > 0 && (
              <>
                <h2>Folder gone</h2>
                <ul className="meridian-skills-rows">
                  {gone.map((skill) => (
                    <MissingFolder key={skill.skillId} skill={skill} />
                  ))}
                </ul>
              </>
            )}
          </StandingContent>
        )}
      </div>
    </>
  );
}

interface AvailabilityEdit {
  readonly availability: SkillListEntry["availability"];
  readonly isPending: boolean;
  readonly failure?: {
    readonly detail: string;
    readonly choice: SkillProviderAvailability;
  };
}

function SkillRow({
  skill,
  origin,
  onOpen,
}: {
  readonly skill: SkillListEntry;
  readonly origin: string;
  readonly onOpen: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const {
    value: { availability, isPending, failure },
    publish,
  } = useSubjectScopedState<AvailabilityEdit>(skill, undefined, () => ({
    availability: skill.availability,
    isPending: false,
  }));
  const canRetry =
    failure !== undefined &&
    skill.origin !== "plugin" &&
    availability.some(
      (choice) =>
        choice.provider === failure.choice.provider &&
        choice.available !== failure.choice.available,
    );
  async function toggle(choice: SkillProviderAvailability): Promise<void> {
    if (isPending || skill.origin === "plugin") return;
    publish({ availability, isPending: true });
    const reply = await callDaemon(bridge, "skill.availability.update", {
      skillId: skill.skillId,
      ...choice,
    });
    publish(
      reply.status === "refused"
        ? { availability, isPending: false, failure: { detail: reply.refusal.detail, choice } }
        : { availability: reply.value.availability, isPending: false },
    );
  }
  return (
    <li className="meridian-skills-row">
      <SkillIcon icon={skill.icon} />
      <div className="meridian-skills-stack">
        <button type="button" className="meridian-skills-open" data-open-skill="" onClick={onOpen}>
          <span className="meridian-skills-inline">
            <code>{skill.name}</code>
            <span className="meridian-skills-origin">{origin}</span>
          </span>
          {skill.description && <span>{skill.description}</span>}
          <span className="meridian-skills-note">
            <code>{folderLabel(skill)}</code> · {quantity(skill.files.length, "file")}
          </span>
        </button>
        <SkillAvailability
          skill={skill}
          name={skill.name}
          availability={availability}
          forms={skill.callForms}
          isPending={isPending}
          onToggle={(choice) => {
            void toggle(choice);
          }}
        />
        {failure && (
          <CatalogFailure
            words={failure.detail}
            retry={canRetry ? () => void toggle(failure.choice) : undefined}
          />
        )}
      </div>
      <Glyph name="chevron-right" />
    </li>
  );
}
