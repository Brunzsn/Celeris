//! Host-side loader and marshalling bridge for Levitas dynamic native
//! plugins (SPEC 10.8).
//!
//! This is the audited \`unsafe\` boundary: platform dynamic-library loading,
//! opaque value-handle boxes, and the C ABI function table live here.
//! Everything above it (executor module resolution, embedding API, CLI)
//! works through the safe [\`PluginModule\`] interface, and plugin authors use
//! the safe \`levitas-plugin\` SDK.
//!
//! Loaded libraries are kept resident for the process lifetime; the registry
//! deduplicates loads by canonical path, so function pointers and callbacks
//! owned by plugin code can never dangle while values still refer to them.

mod host;
mod module;
mod platform;

pub use module::{
    library_filename, PluginExport, PluginLoadError, PluginModule,
};
