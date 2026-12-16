//! Each data document is a single item, even when the document itself is a list.

use sidekicks_std::yaml::parse_yaml_documents;

use super::{Rows, SOURCE_BYTES, StepFailure, failed};

/// Decodes the stream with the project's strict data reader.
pub(super) fn parse(source: &str, rows: &mut Rows) -> Result<(), StepFailure> {
    for document in parse_yaml_documents(source, SOURCE_BYTES).map_err(failed)? {
        rows.push(document).map_err(failed)?;
    }
    Ok(())
}
