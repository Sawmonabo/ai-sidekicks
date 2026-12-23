//! A provider's own files never carry the switches, icon or attachment record.

use sidekicks_contracts::agent::definition::AgentDefinitionOrigin;
use sidekicks_contracts::skill::{
    SkillAvailability, SkillAvailabilityUpdateRequest, SkillAvailabilityUpdateResponse,
    SkillEntryResponse, SkillId, SkillListEntry, SkillPathRefusedReason, SkillRecordDiscardRequest,
    SkillRecordDiscardResponse, SkillRecordReattachRequest, SkillWriteRefusedReason,
};
use sidekicks_ipc::registry::HandlerError;

use super::record::{RECORDS, Record, read_records};
use super::refusal::{internal, missing, path_refused, write_refused};
use super::{Refresh, SkillLibrary};
use crate::wsl;

impl SkillLibrary {
    /// Apply only the choices made in this editor, before checking a new name or packing it.
    pub(super) fn apply_switches(
        &self,
        record: &mut Record,
        changes: Option<&SkillAvailability>,
    ) -> Result<(), HandlerError> {
        if let Some(changes) = changes {
            for choice in changes.as_slice() {
                self.providers.descriptor(&choice.provider)?;
                record
                    .switches
                    .insert(choice.provider.clone(), choice.available);
            }
        }
        Ok(())
    }

    /// Mutations can name only a listed, writable record.
    pub(super) async fn editable(
        &self,
        id: SkillId,
    ) -> Result<(SkillListEntry, Record), HandlerError> {
        let entry = self.entry(id)?;
        if entry.origin == AgentDefinitionOrigin::Plugin {
            return Err(write_refused(SkillWriteRefusedReason::PluginReadOnly));
        }
        let record = read_records(&self.reads, entry.place.as_ref())
            .await?
            .remove(Self::folder(&entry))
            .filter(|record| record.id == id)
            .ok_or_else(missing)?;
        Ok((entry, record))
    }

    /// Changes just one switch, even the last one that is on.
    pub async fn set_availability(
        &self,
        request: SkillAvailabilityUpdateRequest,
    ) -> Result<SkillAvailabilityUpdateResponse, HandlerError> {
        let mut roots = self.roots.lock().await;
        self.providers.descriptor(&request.provider)?;
        let (_, mut record) = self.editable(request.skill_id).await?;
        if record.orphaned {
            return Err(missing());
        }
        record.switches.insert(request.provider, request.available);
        record.last_update = None;
        self.writer
            .write(vec![record.save()])
            .await
            .map_err(internal)?;
        let availability = record.availability(&self.descriptors);
        self.reload(
            &mut roots,
            record.place.as_ref(),
            Refresh::Files(vec![record.folder]),
        )
        .await?;
        Ok(SkillAvailabilityUpdateResponse { availability })
    }

    /// Moves an orphan's choices to a currently listed folder of the same origin.
    pub async fn reattach(
        &self,
        request: SkillRecordReattachRequest,
    ) -> Result<SkillEntryResponse, HandlerError> {
        let mut roots = self.roots.lock().await;
        let place = self.entry(request.skill_id)?.place;
        let path = wsl::picked(request.folder_path.as_str(), place.as_ref()).ok_or_else(|| {
            path_refused(
                request.folder_path.as_str(),
                SkillPathRefusedReason::NotListed,
            )
        })?;
        self.reload(
            &mut roots,
            place.as_ref(),
            Refresh::Files(vec![path.to_owned()]),
        )
        .await?;
        let (_, mut record) = self.editable(request.skill_id).await?;
        if !record.orphaned {
            return Err(write_refused(SkillWriteRefusedReason::NotOrphaned));
        }
        let listed = self.list();
        let target = listed
            .skills
            .iter()
            .find(|row| {
                !row.orphaned
                    && row.place == place
                    && Self::folder(row) == path
                    && row.origin_provider == record.provider
                    && row.origin != AgentDefinitionOrigin::Plugin
            })
            .ok_or_else(|| {
                path_refused(
                    request.folder_path.as_str(),
                    SkillPathRefusedReason::NotListed,
                )
            })?;
        let (_, replaced) = self.editable(target.skill_id).await?;
        record.folder = path.to_owned();
        record.project = target.project_id;
        record.orphaned = false;
        self.writer
            .write(vec![
                replaced.discard(),
                RECORDS.reattach(record.id.text().as_str(), &path),
                record.save(),
            ])
            .await
            .map_err(internal)?;
        self.reload(
            &mut roots,
            record.place.as_ref(),
            Refresh::Files(vec![record.folder]),
        )
        .await?;
        Ok(SkillEntryResponse {
            skill: self.entry(record.id)?,
        })
    }

    /// Discards choices only after confirming that the folder has not returned.
    pub async fn discard(
        &self,
        request: SkillRecordDiscardRequest,
    ) -> Result<SkillRecordDiscardResponse, HandlerError> {
        let mut roots = self.roots.lock().await;
        let (_, record) = self.editable(request.skill_id).await?;
        if !record.orphaned
            || wsl::execute(
                &self.spawner,
                record.place.as_ref(),
                vec![],
                wsl::Exists(wsl::child(
                    record.place.as_ref(),
                    &record.folder,
                    super::folder::ENTRY,
                )),
            )
            .await?
        {
            return Err(write_refused(SkillWriteRefusedReason::NotOrphaned));
        }
        self.writer
            .write(vec![record.discard()])
            .await
            .map_err(internal)?;
        self.reload(
            &mut roots,
            record.place.as_ref(),
            Refresh::Files(vec![record.folder]),
        )
        .await?;
        Ok(SkillRecordDiscardResponse {
            discarded: sidekicks_contracts::wire::True::default(),
        })
    }
}
