use serde::Deserialize;
use ulo::{Module, ModuleDef, ModuleIdentity};
use ulo_config::{Config, ConfigModule};

@@settings@@

/// What every feature may inject without importing it: the settings, and whatever is imported and
/// re-exported below. It holds the `Config` because modules that read their own section, as a
/// database module does, take it at registration, before anything is built.
pub struct Infra {
    config: Config,
}

impl Infra {
    pub fn new(config: &Config) -> Self {
        Infra {
            config: config.clone(),
        }
    }
}

impl Module for Infra {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.global();
@@register@@
    }
}
