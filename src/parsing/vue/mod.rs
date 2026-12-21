//! Vue single-file component support
//!
//! A `.vue` file is parsed in two layers:
//!
//! - The Vue grammar (`tree-sitter-vue-next`) gives the file's structure:
//!   `<template>`, `<script>` / `<script setup>` and `<style>` blocks, elements,
//!   directives and interpolations.
//! - Script blocks are parsed as TypeScript, which covers JavaScript too, and
//!   their ranges are shifted back to file coordinates.
//!
//! Each file defines a component symbol (`SymbolKind::Module`) named after the
//! file, so imports of `.vue` files resolve to it. The template's component
//! tags and the calls in its expressions are relationships of that symbol.
//!
//! ## Module Components
//!
//! - [`parser`]: block extraction, script delegation, template relationships
//! - [`behavior`]: TypeScript behavior plus Vue import extensions and rules
//! - [`definition`]: registry integration
//! - [`resolution`]: TypeScript scoping plus the component-usage rule
//! - [`audit`]: grammar node coverage

pub mod audit;
pub mod behavior;
pub(crate) mod channels;
pub mod definition;
pub mod parser;
pub mod resolution;

pub use behavior::VueBehavior;
pub use definition::VueLanguage;
pub use parser::VueParser;
pub use resolution::{VueInheritanceResolver, VueResolutionContext};

// Re-export for registry registration
pub(crate) use definition::register;
