//! Restore account metadata into the candidate. The destination's registry and removal
//! marks decide which profiles still belong to this machine. A mirror never admits an account.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::Path;

use rusqlite::types::{ToSqlOutput, Value};
use rusqlite::{Connection, params_from_iter};
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_provider::account::credential_home::marks::{is_minted_id, read_minted_homes};
use sidekicks_provider::account::credential_home::{HomePresence, home_path};
use sidekicks_provider::account::homes::{backup_account_homes, query_account_homes};
use sidekicks_provider::account::registry::{HomePlacements, credential_generation};
use sidekicks_recovery::database_file::restore::{LiveDatabase, RestoreAccount};
use sidekicks_store::database::damage::is_database_damage_error;

use crate::provider_table::descriptor_of;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// The selected generation decides which mirrored conversations can be put back.
/// Only the destination can attest to a distribution's existing directories.
pub(super) struct GuestAccount {
    pub(super) provider: String,
    pub(super) source: HomePlacements,
    pub(super) local: HomePlacements,
    pub(super) removed: bool,
}

/// Merge even when the selected database predates the first account on this machine.
pub(super) fn prepare(
    store: &Connection,
    data: &Path,
    live: &LiveDatabase,
) -> Result<(Vec<RestoreAccount>, HashMap<String, GuestAccount>)> {
    let incoming = query_account_homes(store)?;
    let (rows, damaged) = match live.reader().map(query_account_homes).transpose() {
        Ok(rows) => (
            rows.unwrap_or_default(),
            matches!(live, LiveDatabase::Damaged),
        ),
        Err(error) if is_database_damage_error(&error) => (Vec::new(), true),
        Err(error) => return Err(error.into()),
    };
    let registered: HashSet<_> = rows.iter().map(|row| row.account_id.clone()).collect();
    let owners = backup_account_homes(data, rows)?;
    let mut local: HashMap<_, _> = owners
        .iter()
        .map(|row| (row.account_id.as_str(), row))
        .collect();
    let selected: HashSet<_> = incoming.iter().map(|row| row.account_id.as_str()).collect();

    for mark in read_minted_homes(data)? {
        let id = mark.account_id.as_str();
        if let Some(row) = local.get(id) {
            if !registered.contains(id)
                || row.provider != mark.provider.as_str()
                || row.credential_home() != mark.home
            {
                return Err("the unfinished sign-in conflicts with its registration".into());
            }
        } else if selected.contains(id) {
            return Err("the backup names an unfinished sign-in".into());
        }
    }

    // Vacate old defaults and name folds in the private transaction first. Two
    // admitted accounts can have switched default or exchanged labels since backup.
    for row in &owners {
        store.execute(
            "UPDATE provider_accounts SET is_default = 0
              WHERE provider = ?1 AND is_default = 1",
            [&row.provider],
        )?;
        store.execute(
            "UPDATE provider_accounts SET display_label_folded = char(0) || account_id
              WHERE account_id = ?1 AND display_label IS NOT NULL",
            [&row.account_id],
        )?;
    }

    let mut accounts = Vec::new();
    let mut guests = HashMap::new();
    let omitted = owners
        .iter()
        .filter(|row| !selected.contains(row.account_id.as_str()));
    for row in incoming.iter().chain(omitted) {
        let id = ProviderAccountId::new(row.account_id.clone())
            .filter(is_minted_id)
            .ok_or("a restored account has no valid id")?;
        let current = local.remove(id.as_str());
        let owner = current.unwrap_or(row);
        let path = home_path(data, &id);
        if row.provider != owner.provider
            || row.home.as_os_str() != path.as_os_str()
            || owner.home.as_os_str() != path.as_os_str()
        {
            return Err("the restored account conflicts with its local owner".into());
        }
        let admitted = registered.contains(id.as_str());
        let removed = owner.has_removal_begun;
        if removed && !admitted {
            store.execute(
                "DELETE FROM provider_accounts WHERE account_id = ?1",
                [id.as_str()],
            )?;
            // A removal in the backup alone cannot authorize a local sign-out.
            if current.is_none() {
                continue;
            }
        } else if let Some(reader) = live.reader()
            && admitted
        {
            merge_registration(store, reader, id.as_str(), selected.contains(id.as_str()))?;
        }

        let descriptor = descriptor_of(&owner.provider);
        let presence = owner.credential_home().presence(data, &id, descriptor)?;
        if presence != HomePresence::Missing && current.is_none() && !damaged {
            return Err("an unregistered folder occupies the restored account's location".into());
        }
        if removed && presence == HomePresence::Missing {
            continue;
        }
        let keep = admitted && presence == HomePresence::Complete;
        if !removed || admitted {
            refresh(store, &id, keep, admitted)?;
            if keep
                && !removed
                && let Some(reader) = live.reader()
            {
                restore_window_attempts(store, reader, id.as_str())?;
            }
        }
        let Some(descriptor) = descriptor else {
            // A provider without a local driver has no known conversation layout.
            continue;
        };
        let mirrored = selected.contains(id.as_str()) || removed;
        let account = RestoreAccount::prepare(
            store,
            data,
            descriptor,
            owner,
            mirrored,
            !removed || admitted,
        )?;
        accounts.push(account);
        if mirrored {
            guests.insert(
                row.account_id.clone(),
                GuestAccount {
                    provider: row.provider.clone(),
                    source: row.distribution_homes.clone(),
                    // Even an exact native identity says nothing about any guest.
                    local: current.map_or_else(HomePlacements::default, |row| {
                        row.distribution_homes.clone()
                    }),
                    removed,
                },
            );
        }
    }
    // If the earlier default was explicitly removed, choose the first remaining
    // account in the same order as ordinary removal. Never reactivate a removed row.
    store.execute(
        "UPDATE provider_accounts SET is_default = 1
         WHERE account_id IN (
            SELECT (SELECT a.account_id FROM provider_accounts a
                    WHERE a.provider = p.provider AND a.removal_intent = 0
                    ORDER BY a.created_at, a.account_id LIMIT 1)
            FROM provider_accounts p GROUP BY p.provider HAVING max(p.is_default) = 0
         )",
        [],
    )?;
    Ok((accounts, guests))
}

// Only these registration columns cross from the live read-only connection.
// No backup identifier becomes SQL and no writer can reach the live database.
const COLUMNS: &str = "provider, display_label, display_label_folded, credential_home_path,
    credential_home_identity, distribution_homes, token_replacement_pending, billing_mode,
    is_default, health_state, health_observed_at, known_health_state, observed_auth_mode,
    last_refresh_observed_at, logged_in_at, sign_in_needed_at_estimate, observed_account_email,
    observed_account_plan, observed_account_org_id, observed_account_org_name,
    removal_intent, read_hold_rung, read_held_until, limits_read_at,
    reset_credits_available,
    created_at, updated_at";

fn merge_registration(
    store: &Connection,
    reader: &Connection,
    id: &str,
    existed: bool,
) -> Result<()> {
    let mut values = reader.query_row(
        &format!(
            "SELECT {COLUMNS}, credential_generation FROM provider_accounts WHERE account_id = ?1"
        ),
        [id],
        |row| {
            (0..row.as_ref().column_count())
                .map(|index| row.get::<_, Value>(index))
                .collect::<rusqlite::Result<Vec<_>>>()
        },
    )?;
    let placeholders = vec!["?"; values.len() - 1].join(", ");
    values.push(Value::Text(id.to_owned()));
    let sql = if existed {
        format!(
            "UPDATE provider_accounts SET ({COLUMNS}) = ({placeholders}),
             credential_generation = max(credential_generation, ?)
             WHERE account_id = ?"
        )
    } else {
        format!(
            "INSERT INTO provider_accounts ({COLUMNS}, credential_generation, account_id)
             VALUES ({placeholders}, ?, ?)"
        )
    };
    if store.execute(&sql, params_from_iter(values))? != 1 {
        return Err("the local account registration could not be merged".into());
    }
    Ok(())
}

// Refresh retires every backup marker. Carry only the exact live credential's
// attempts to its new generation, including when the account was added after backup.
fn restore_window_attempts(store: &Connection, reader: &Connection, id: &str) -> Result<()> {
    let (pending, checked) = reader.query_row(
        "SELECT token_check_pending_at, token_check_read_at FROM provider_accounts
         WHERE account_id = ?1 AND removal_intent = 0",
        [id],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        },
    )?;
    store.execute(
        "UPDATE provider_accounts SET token_check_pending_at = ?2, token_check_read_at = ?3
         WHERE account_id = ?1",
        (id, pending, checked),
    )?;
    let mut query = reader.prepare(
        "SELECT limit_id, window_key, last_sent
         FROM provider_account_window_attempts JOIN provider_accounts
         USING (account_id, credential_generation)
         WHERE account_id = ?1 AND removal_intent = 0",
    )?;
    let mut write = store.prepare(
        "INSERT INTO provider_account_window_attempts
             (account_id, credential_generation, limit_id, window_key, last_sent)
         SELECT account_id, credential_generation, ?2, ?3, ?4 FROM provider_accounts
         WHERE account_id = ?1",
    )?;
    let mut rows = query.query([id])?;
    while let Some(row) = rows.next()? {
        // A numeric window and a text label with the same digits are distinct keys.
        write.execute((
            id,
            ToSqlOutput::Borrowed(row.get_ref(0)?),
            ToSqlOutput::Borrowed(row.get_ref(1)?),
            ToSqlOutput::Borrowed(row.get_ref(2)?),
        ))?;
    }
    Ok(())
}

// Only a merged local row can authorize its keychain item, guest homes and observer hold.
// A backup-only account keeps its pasted credential kind for re-supply under the same id.
fn refresh(store: &Connection, id: &ProviderAccountId, keep: bool, admitted: bool) -> Result<()> {
    let generation = store.query_row(
        "UPDATE provider_accounts SET credential_generation = credential_generation + 1,
            distribution_homes = CASE WHEN ?2 THEN distribution_homes ELSE '[]' END,
            token_replacement_pending = CASE WHEN ?2 THEN token_replacement_pending
                                             ELSE display_label IS NOT NULL END,
            limits_read_at = NULL, reset_credits_available = NULL,
            read_hold_rung = CASE WHEN ?2 THEN read_hold_rung ELSE 0 END,
            read_held_until = CASE WHEN ?2 THEN read_held_until END
         WHERE account_id = ?1 RETURNING credential_generation",
        (id.as_str(), admitted),
        |row| credential_generation(0, row.get(0)?),
    )?;
    if !keep {
        // Keep the kind of a pasted credential so its owner can supply a new one.
        store.execute(
            "UPDATE provider_accounts SET health_state = NULL, health_observed_at = NULL,
                known_health_state = NULL, last_refresh_observed_at = NULL, logged_in_at = NULL,
                sign_in_needed_at_estimate = NULL, observed_account_email = NULL,
                observed_account_plan = NULL, observed_account_org_id = NULL,
                observed_account_org_name = NULL,
                observed_auth_mode = CASE WHEN display_label IS NOT NULL
                   AND observed_auth_mode IN (?2, ?3) THEN observed_auth_mode END
             WHERE account_id = ?1 AND credential_generation = ?4",
            (
                id.as_str(),
                <&str>::from(ProviderAuthMode::OauthToken),
                <&str>::from(ProviderAuthMode::ApiKey),
                i64::from(generation),
            ),
        )?;
    }
    Ok(())
}
