use super::CheckpointImport;
use crate::engine::{
    GuestOptions, Runtime,
    snapshot::{PreparedImage, portable},
};
use anyhow::{Context, Result};

pub(super) fn prepare_import(
    runtime: Runtime,
    mut options: GuestOptions,
    import: CheckpointImport,
) -> Result<(PreparedImage, tempfile::TempDir)> {
    let container = options.root.parent().context("missing VM directory")?;
    let template = tempfile::tempdir_in(container)?;
    options.root = template.path().join("root");
    let prepared =
        portable::prepare_import(runtime, options, &import.path, import.digest, template);
    super::allocator::purge_import_buffers();
    prepared
}

pub(super) fn report_export((digest, warning): portable::Exported) -> [u8; 32] {
    use std::io::Write;

    if let Some(warning) = warning {
        let _ = writeln!(std::io::stderr(), "checkpoint: {warning:#}");
    }
    digest
}
