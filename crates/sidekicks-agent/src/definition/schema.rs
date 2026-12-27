//! The saved agents' part of the daemon's schema: one row per definition, whichever origin its
//! file lives in, with the name uniqueness the database decides over a stored full-Unicode fold.

use sidekicks_store::database::schema::{SchemaPart, SchemaParts};

/// The saved agents' own part, which names no other part's table.
pub fn schema_parts() -> SchemaParts {
    SchemaParts::default().with_part(SchemaPart::new(
        "agent_definitions",
        AGENT_DEFINITIONS_SCHEMA_SQL,
    ))
}

// A definition is machine configuration, never rebuilt from the event log. `bindings` names a
// provider account by value: no foreign key, so removing an account neither discards nor rewrites
// a definition that pins it, and a run resolving the binding refuses instead.
const AGENT_DEFINITIONS_SCHEMA_SQL: &str = "
CREATE TABLE agent_definitions (
  id                     TEXT NOT NULL PRIMARY KEY,  -- daemon-minted opaque immutable definitionId; stable across a rename
  name                   TEXT NOT NULL  -- mutable human label; never an identity key
                         CHECK(length(name) > 0 AND length(name) <= 128 AND instr(name, char(0)) = 0),
  name_folded            TEXT NOT NULL,  -- full-Unicode case fold of `name`, computed by the store on every write;
                                         -- the uniqueness index arbitrates it, since SQLite has no Unicode-aware collation
  description            TEXT NOT NULL DEFAULT ''
                         CHECK(instr(description, char(0)) = 0),
  icon                   TEXT,  -- NULL = the generic agent glyph
  accent_hue             TEXT  -- NULL = no chosen hue; one step of the twelve-step hue wheel by its token name
                         CHECK(accent_hue IS NULL OR accent_hue IN ('hue00', 'hue01', 'hue02', 'hue03', 'hue04', 'hue05', 'hue06', 'hue07', 'hue08', 'hue09', 'hue10', 'hue11')),
  origin                 TEXT NOT NULL DEFAULT 'ours'  -- which place the definition's file lives in
                         CHECK(length(origin) > 0),
  plugin_name            TEXT NOT NULL DEFAULT '',  -- the installing plugin's name on a plugin's agent; '' on every other origin
  scope                  TEXT NOT NULL DEFAULT 'global'  -- global, or one project's own
                         CHECK(scope IN ('global', 'project')),
  scope_ref              TEXT NOT NULL DEFAULT '',  -- the project record's id at 'project'; '' at 'global'
  distro                 TEXT,
  source_path            TEXT NOT NULL,  -- the file the definition lives in; on an orphaned row, the last path the file was known at
  source_revision        TEXT,  -- identity and contents at the last successful file read
  orphaned               INTEGER NOT NULL DEFAULT 0  -- 1 while the file is renamed or deleted outside the app
                         CHECK(orphaned IN (0, 1)),
  load_errors            TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(load_errors) AND json_type(load_errors) = 'array'),
  native_options         TEXT CHECK(native_options IS NULL OR
                              (json_valid(native_options) AND json_type(native_options) = 'object')),
  hooks                  TEXT   -- JSON in the form an agent file's `hooks` key holds; NULL = none
                         CHECK(hooks IS NULL OR (json_valid(hooks) AND json_type(hooks) = 'object')),
  memory_scope           TEXT  -- where the agent's own memory lives; NULL = none
                         CHECK(memory_scope IS NULL OR memory_scope IN ('user', 'project', 'local')),
  bindings               TEXT NOT NULL  -- the provider axes as one JSON object: a default binding plus its overrides
                         CHECK(json_valid(bindings)
                               AND json_type(bindings) = 'object'
                               AND json_type(bindings, '$.default') = 'object'
                               AND json_type(bindings, '$.overrides') = 'array'),
  turn_cap               INTEGER  -- NULL = no cap
                         CHECK(turn_cap IS NULL OR turn_cap > 0),
  instructions           TEXT NOT NULL DEFAULT ''  -- the system-prompt text; never emitted into an event payload
                         CHECK(instr(instructions, char(0)) = 0),
  goal                   TEXT
                         CHECK(goal IS NULL OR (length(goal) > 0 AND instr(goal, char(0)) = 0)),
  tool_allowlist         TEXT  -- NULL = driver defaults, '[]' = no tools, populated = exactly those
                         CHECK(tool_allowlist IS NULL OR (json_valid(tool_allowlist) AND json_type(tool_allowlist) = 'array')),
  created_at             TEXT NOT NULL,
  updated_at             TEXT NOT NULL,
  CHECK((origin = 'plugin') = (plugin_name <> '')),
  CHECK((scope = 'global') = (scope_ref = ''))
) STRICT;

-- Unique within one origin (and plugin) and one scope (and project) over the stored fold, so the
-- guarantee is the full-Unicode one and a provider's own `reviewer` sits beside ours.
CREATE UNIQUE INDEX idx_agent_definitions_name_folded
  ON agent_definitions(origin, plugin_name, scope, scope_ref, coalesce(distro, ''), name_folded) WHERE orphaned = 0 AND load_errors = '[]';
";
