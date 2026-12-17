//! Shared compilation policy for embedded resources and TOML overrides.

use message_format::compiler::{BuildError, CatalogBuilder, CompileOptions, ResourceInput};

pub(super) fn builder(input: ResourceInput) -> Result<CatalogBuilder, BuildError> {
    let mut builder = CatalogBuilder::with_options(CompileOptions {
        // Keep CLI output and corpus comparisons free of implicit controls.
        default_bidi_isolation: false,
        ..CompileOptions::default()
    });
    builder.add_resource_input(input)?;
    Ok(builder)
}
