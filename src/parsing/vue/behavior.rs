//! Vue language behavior
//!
//! Script blocks are TypeScript, so almost everything delegates to
//! [`TypeScriptBehavior`]: module paths, visibility, import resolution and
//! scoping. Vue adds two things:
//!
//! - Relative imports from a `.vue` file also try script extensions, so
//!   `import { format } from './format'` finds `format.ts`.
//! - Template component usages (`Uses` from a component) only resolve to other
//!   components, so `<Button>` from a UI library never binds to an unrelated
//!   `Button` class or function in the project.

use super::resolution::is_component_usage_compatible;
use crate::parsing::LanguageBehavior;
use crate::parsing::paths::strip_extension;
use crate::parsing::resolution::{InheritanceResolver, ResolutionScope};
use crate::parsing::typescript::TypeScriptBehavior;
use crate::types::FileId;
use crate::{RelationKind, SymbolKind, Visibility};
use std::path::{Path, PathBuf};
use tree_sitter::Language;

/// Extensions a relative import from a `.vue` file may omit
const SCRIPT_EXTENSIONS: &[&str] = &["ts", "tsx", "d.ts", "js", "jsx", "mjs", "cjs"];

#[derive(Clone)]
pub struct VueBehavior {
    script: TypeScriptBehavior,
}

impl VueBehavior {
    pub fn new() -> Self {
        Self {
            script: TypeScriptBehavior::new(),
        }
    }
}

impl Default for VueBehavior {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageBehavior for VueBehavior {
    fn language_id(&self) -> crate::parsing::registry::LanguageId {
        crate::parsing::registry::LanguageId::new("vue")
    }

    /// Script blocks are TypeScript, and auto-imported composables and
    /// utilities (Nuxt, `unplugin-auto-import`) are called without imports
    fn peer_languages(&self) -> &'static [&'static str] {
        &["typescript", "javascript"]
    }

    fn is_broadcast_call(&self, name: &str) -> bool {
        self.script.is_broadcast_call(name)
    }

    fn default_export_owner(&self) -> Option<&'static str> {
        self.script.default_export_owner()
    }

    fn configure_symbol(&self, symbol: &mut crate::Symbol, module_path: Option<&str>) {
        self.script.configure_symbol(symbol, module_path);
    }

    fn format_module_path(&self, base_path: &str, symbol_name: &str) -> String {
        self.script.format_module_path(base_path, symbol_name)
    }

    fn self_receiver_aliases(&self) -> &'static [&'static str] {
        self.script.self_receiver_aliases()
    }

    fn self_alias_receiver_is_explicit(&self) -> bool {
        self.script.self_alias_receiver_is_explicit()
    }

    fn extract_parameter_type(&self, signature: &str, var_name: &str) -> Option<String> {
        self.script.extract_parameter_type(signature, var_name)
    }

    fn get_language(&self) -> Language {
        tree_sitter_vue_next::LANGUAGE.into()
    }

    fn module_separator(&self) -> &'static str {
        self.script.module_separator()
    }

    /// The tsconfig-based module path when a tsconfig governs the file,
    /// otherwise the path relative to the project root (`src.components.UserCard`)
    fn module_path_from_file(
        &self,
        file_path: &Path,
        project_root: &Path,
        extensions: &[&str],
    ) -> Option<String> {
        if let Some(path) = self
            .script
            .module_path_from_file(file_path, project_root, extensions)
        {
            return Some(path);
        }

        let mut segments = crate::parsing::paths::relative_segments(file_path, project_root)?;
        let last = segments.pop()?;
        segments.push(strip_extension(&last, extensions).to_string());

        // index collapses to its directory (directory imports)
        while segments.len() > 1 && segments.last().is_some_and(|s| s == "index") {
            segments.pop();
        }
        Some(segments.join("."))
    }

    fn parse_visibility(&self, signature: &str) -> Visibility {
        self.script.parse_visibility(signature)
    }

    fn supports_traits(&self) -> bool {
        self.script.supports_traits()
    }

    fn supports_inherent_methods(&self) -> bool {
        self.script.supports_inherent_methods()
    }

    fn format_path_as_module(&self, components: &[&str]) -> Option<String> {
        self.script.format_path_as_module(components)
    }

    fn create_resolution_context(&self, file_id: FileId) -> Box<dyn ResolutionScope> {
        self.script.create_resolution_context(file_id)
    }

    fn create_inheritance_resolver(&self) -> Box<dyn InheritanceResolver> {
        self.script.create_inheritance_resolver()
    }

    fn inheritance_relation_name(&self) -> &'static str {
        self.script.inheritance_relation_name()
    }

    fn map_relationship(&self, language_specific: &str) -> RelationKind {
        self.script.map_relationship(language_specific)
    }

    fn register_file(&self, path: PathBuf, file_id: FileId, module_path: String) {
        self.script.register_file(path, file_id, module_path);
    }

    fn add_import(&self, import: crate::parsing::Import) {
        self.script.add_import(import);
    }

    fn get_imports_for_file(&self, file_id: FileId) -> Vec<crate::parsing::Import> {
        self.script.get_imports_for_file(file_id)
    }

    fn build_resolution_context_with_pipeline_cache(
        &self,
        file_id: FileId,
        imports: &[crate::parsing::Import],
        cache: &dyn crate::parsing::PipelineSymbolCache,
        extensions: &[&str],
    ) -> (Box<dyn ResolutionScope>, Vec<crate::parsing::Import>) {
        let mut all_extensions = extensions.to_vec();
        for extension in SCRIPT_EXTENSIONS {
            if !all_extensions.contains(extension) {
                all_extensions.push(extension);
            }
        }
        self.script.build_resolution_context_with_pipeline_cache(
            file_id,
            imports,
            cache,
            &all_extensions,
        )
    }

    fn is_resolvable_symbol(&self, symbol: &crate::Symbol) -> bool {
        self.script.is_resolvable_symbol(symbol)
    }

    fn get_module_path_for_file(&self, file_id: FileId) -> Option<String> {
        self.script.get_module_path_for_file(file_id)
    }

    fn get_file_path(&self, file_id: FileId) -> Option<PathBuf> {
        self.script.get_file_path(file_id)
    }

    fn import_matches_symbol(
        &self,
        import_path: &str,
        symbol_module_path: &str,
        importing_module: Option<&str>,
    ) -> bool {
        self.script
            .import_matches_symbol(import_path, symbol_module_path, importing_module)
    }

    fn is_compatible_relationship(
        &self,
        from_kind: SymbolKind,
        to_kind: SymbolKind,
        rel_kind: RelationKind,
        file_id: FileId,
    ) -> bool {
        if let Some(compatible) = is_component_usage_compatible(from_kind, to_kind, rel_kind) {
            return compatible;
        }
        self.script
            .is_compatible_relationship(from_kind, to_kind, rel_kind, file_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_usages_only_resolve_to_components() {
        let behavior = VueBehavior::new();
        let file_id = FileId::new(1).unwrap();
        let uses = RelationKind::Uses;

        assert!(behavior.is_compatible_relationship(
            SymbolKind::Module,
            SymbolKind::Module,
            uses,
            file_id
        ));
        assert!(!behavior.is_compatible_relationship(
            SymbolKind::Module,
            SymbolKind::Class,
            uses,
            file_id
        ));
        assert!(!behavior.is_compatible_relationship(
            SymbolKind::Module,
            SymbolKind::Function,
            uses,
            file_id
        ));
    }

    #[test]
    fn script_relationships_follow_typescript_rules() {
        let behavior = VueBehavior::new();
        let file_id = FileId::new(1).unwrap();

        // Component calls into its script
        assert!(behavior.is_compatible_relationship(
            SymbolKind::Module,
            SymbolKind::Function,
            RelationKind::Calls,
            file_id
        ));
        // Script functions use types as in TypeScript
        assert!(behavior.is_compatible_relationship(
            SymbolKind::Function,
            SymbolKind::Interface,
            RelationKind::Uses,
            file_id
        ));
    }

    #[test]
    fn module_path_falls_back_to_project_relative_path() {
        let behavior = VueBehavior::new();
        let path = behavior.module_path_from_file(
            Path::new("/project/src/components/UserCard.vue"),
            Path::new("/project"),
            &["vue"],
        );
        assert_eq!(path.as_deref(), Some("src.components.UserCard"));
    }
}
