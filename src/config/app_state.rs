use super::mcp_factory::{McpFactory, McpServerKey};
use super::rag_cache::RagCache;
use crate::config::AppConfig;
use crate::config::{jobs_enabled, mesh_tools_available};
use crate::function::Functions;
use crate::mcp::{McpRegistry, McpServersConfig};
use crate::mesh::MeshSlot;
use crate::utils::AbortSignal;
use crate::vault::{GlobalVault, Vault};

use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub vault: GlobalVault,
    pub mcp_factory: Arc<McpFactory>,
    pub rag_cache: Arc<RagCache>,
    pub mcp_config: Option<McpServersConfig>,
    pub mcp_log_path: Option<PathBuf>,
    pub mcp_registry: Option<Arc<McpRegistry>>,
    pub functions: Functions,
    pub mesh: Arc<MeshSlot>,
}

impl AppState {
    #[cfg(test)]
    pub fn test_default() -> Self {
        Self {
            config: Arc::new(AppConfig::default()),
            vault: Arc::new(Vault::default()),
            mcp_factory: Arc::new(McpFactory::default()),
            rag_cache: Arc::new(RagCache::default()),
            mcp_config: None,
            mcp_log_path: None,
            mcp_registry: None,
            functions: Functions::default(),
            mesh: Arc::new(MeshSlot::default()),
        }
    }

    /// `test_default` with its config built from `AppConfig::default()` after `tweak`.
    #[cfg(test)]
    pub fn test_with(tweak: impl FnOnce(&mut AppConfig)) -> Arc<Self> {
        let mut config = AppConfig::default();
        tweak(&mut config);
        Arc::new(Self {
            config: Arc::new(config),
            ..Self::test_default()
        })
    }

    pub async fn init(
        config: Arc<AppConfig>,
        log_path: Option<PathBuf>,
        start_mcp_servers: bool,
        lenient_vault: bool,
        inspection: bool,
        abort_signal: AbortSignal,
    ) -> Result<Self> {
        let vault = if lenient_vault {
            Arc::new(Vault::init_lenient(&config))
        } else {
            Arc::new(Vault::init(&config)?)
        };

        let mcp_registry = McpRegistry::init(
            log_path,
            start_mcp_servers,
            config.enabled_mcp_servers.clone(),
            abort_signal,
            &config,
            &vault,
        )
        .await?;

        let mcp_config = mcp_registry.mcp_config().cloned();
        let mcp_log_path = mcp_registry.log_path().cloned();

        let mcp_factory = Arc::new(McpFactory::default());
        if let Some(mcp_servers_config) = &mcp_config {
            for (id, handle) in mcp_registry.running_servers() {
                if let Some(spec) = mcp_servers_config.mcp_servers.get(id) {
                    let key = McpServerKey::from_spec(id, spec);
                    mcp_factory.insert_active(key, handle);
                }
            }
        }

        let mut functions = if inspection {
            Functions::default()
        } else {
            Functions::init(config.visible_tools.as_deref())?
        };
        if !mcp_registry.is_empty() && config.mcp_server_support {
            functions.append_mcp_meta_functions(mcp_registry.server_features());
        }

        if jobs_enabled(None, &config) {
            functions.append_job_functions();
        }
        let mesh = Arc::new(MeshSlot::default());
        mesh.command_prefix().store(config.command_prefix);
        // `mesh` was just created empty, so the predicate is false here and nothing is
        // appended. The guarded call is kept so every append site reads the same way.
        if mesh_tools_available(&config, &mesh) {
            functions.append_mesh_functions();
        }

        let mcp_registry = if mcp_registry.is_empty() {
            None
        } else {
            Some(Arc::new(mcp_registry))
        };

        Ok(Self {
            config,
            vault,
            mcp_factory,
            rag_cache: Arc::new(RagCache::default()),
            mcp_config,
            mcp_log_path,
            mcp_registry,
            functions,
            mesh,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CommandPrefix;
    use crate::testing::TestConfigDirGuard;
    use crate::utils::create_abort_signal;
    use serial_test::serial;

    #[tokio::test]
    #[serial]
    async fn a_slash_config_starts_with_a_slash_live_prefix() {
        let _guard = TestConfigDirGuard::new("app-state-live-prefix");
        let config = Arc::new(AppConfig {
            command_prefix: CommandPrefix::Slash,
            ..AppConfig::default()
        });
        let app = AppState::init(config, None, false, true, true, create_abort_signal())
            .await
            .unwrap();
        assert_eq!(app.mesh.command_prefix().load(), CommandPrefix::Slash);
    }
}
