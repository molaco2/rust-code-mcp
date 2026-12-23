//! Shared test fixtures for the `search` and `tantivy_directory` tests.

use rmc_workspace_fs::ArtifactFs;
use tantivy::Index;

use crate::tantivy_directory::open_or_create_index_with_faults;

pub(crate) fn open_or_create_index(
    root: ArtifactFs,
    schema: tantivy::schema::Schema,
) -> tantivy::Result<Index> {
    open_or_create_index_with_faults(root, schema).map(|(index, _)| index)
}
