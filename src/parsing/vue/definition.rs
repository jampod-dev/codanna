//! Vue language definition and registration
//!
//! Registers single-file components (`.vue`). The Vue grammar parses the
//! file's blocks; script blocks are parsed as TypeScript.

use crate::parsing::{
    LanguageBehavior, LanguageDefinition, LanguageId, LanguageParser, LanguageRegistry,
};
use crate::{IndexError, IndexResult, Settings};
use std::sync::Arc;

use super::{VueBehavior, VueParser};

/// Vue language definition
pub struct VueLanguage;

impl LanguageDefinition for VueLanguage {
    fn id(&self) -> LanguageId {
        LanguageId::new("vue")
    }

    fn name(&self) -> &'static str {
        "Vue"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["vue"]
    }

    fn create_parser(&self, _settings: &Settings) -> IndexResult<Box<dyn LanguageParser>> {
        let parser = VueParser::new().map_err(IndexError::General)?;
        Ok(Box::new(parser))
    }

    fn create_behavior(&self) -> Box<dyn LanguageBehavior> {
        Box::new(VueBehavior::new())
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn is_enabled(&self, settings: &Settings) -> bool {
        settings
            .languages
            .get("vue")
            .map(|config| config.enabled)
            .unwrap_or(self.default_enabled())
    }
}

/// Register Vue with the registry
pub(crate) fn register(registry: &mut LanguageRegistry) {
    registry.register(Arc::new(VueLanguage));
}
