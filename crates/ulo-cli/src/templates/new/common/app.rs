use ulo::{Module, ModuleDef, ModuleIdentity};
use ulo_config::Config;

use crate::infra::Infra;

/// The root module: `Infra`, what the application serves as a whole, then one import per feature.
pub struct AppModule {
    config: Config,
}

impl AppModule {
    pub fn new(config: Config) -> Self {
        AppModule { config }
    }
}

impl Module for AppModule {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
@@register@@
    }
}

#[cfg(test)]
mod tests {
    use ulo::TestApp;
    use ulo_config::{Config, File};
    use ulo_runtime_tokio::Tokio;

    use super::AppModule;

    /// Wires every feature with the values `config/app.toml` holds. Nothing is connected to.
    #[tokio::test]
    async fn the_application_wires() {
        let config = Config::builder()
            .source(File::toml("config/app.toml"))
            .load();

        TestApp::of(AppModule::new(config))
            .runtime(Tokio::current())
            .wire()
            .expect("the application wires");
    }
}
