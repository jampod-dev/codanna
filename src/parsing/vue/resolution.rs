//! Vue symbol resolution
//!
//! Script blocks follow TypeScript's scoping (block scope, hoisting, imports,
//! type space), so a Vue file resolves with TypeScript's resolution context
//! and inheritance resolver. The only Vue-specific rule is which symbols a
//! template usage may resolve to.

use crate::{RelationKind, SymbolKind};

pub use crate::parsing::typescript::{
    TypeScriptInheritanceResolver as VueInheritanceResolver,
    TypeScriptResolutionContext as VueResolutionContext,
};

/// Whether a template component usage may hold between these kinds.
///
/// The component symbol is the only `Module` a `.vue` file defines, so a
/// `Uses` from a `Module` is a template usage and must name another component.
/// Returns `None` for every other relationship, which follows TypeScript's rules.
pub(crate) fn is_component_usage_compatible(
    from_kind: SymbolKind,
    to_kind: SymbolKind,
    rel_kind: RelationKind,
) -> Option<bool> {
    if from_kind != SymbolKind::Module || rel_kind != RelationKind::Uses {
        return None;
    }
    Some(to_kind == SymbolKind::Module)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_component_usages_are_constrained() {
        let uses = RelationKind::Uses;
        assert_eq!(
            is_component_usage_compatible(SymbolKind::Module, SymbolKind::Module, uses),
            Some(true)
        );
        assert_eq!(
            is_component_usage_compatible(SymbolKind::Module, SymbolKind::Variable, uses),
            Some(false)
        );
        assert_eq!(
            is_component_usage_compatible(SymbolKind::Function, SymbolKind::Class, uses),
            None
        );
        assert_eq!(
            is_component_usage_compatible(
                SymbolKind::Module,
                SymbolKind::Function,
                RelationKind::Calls
            ),
            None
        );
    }
}
