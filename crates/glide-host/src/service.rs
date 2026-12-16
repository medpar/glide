//! The Mac and Linux sharing service: the host, its control socket and its
//! log files, run in the user's session by launchd or systemd.

use crate::control::{self, Extra};
use crate::engine::Backend;
use crate::server::Host;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a platform keeps the service's files.
pub struct Paths {
    pub config: PathBuf,
    pub socket: PathBuf,
    pub logs: PathBuf,
}

/// Runs the host until the process ends.
pub fn run(paths: &Paths, backend: Arc<dyn Backend>, extra: Arc<dyn Extra>) -> Result<()> {
    init_logging(&paths.logs);
    glide_core::install_crypto_provider();
    // The settings hold the password's secret: only the user may read them.
    if let Some(dir) = paths.config.parent() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let store = crate::config::ConfigStore::open(&paths.config).with_context(|| format!("opening {}", paths.config.display()))?;
    tracing::info!("Glide host {} starting", glide_core::VERSION);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let host = Host::new(store, backend);
        control::serve(host.clone(), paths.socket.clone(), extra)?;
        host.run().await;
        Ok(())
    })
}

/// Daily log files, the last five kept, as on Windows.
fn init_logging(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,quinn=warn".into());
    match tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("host")
        .filename_suffix("log")
        .max_log_files(5)
        .build(dir)
    {
        Ok(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            std::mem::forget(guard);
            let _ = tracing_subscriber::fmt().with_writer(writer).with_ansi(false).with_env_filter(filter).try_init();
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    }
}
