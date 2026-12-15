//! The pueue boundary: the only code that names `pueue` or `pueue_lib`, and
//! none of their types leaves it.

pub(crate) mod daemon;

use super::paths::RunsPaths;
use anyhow::{Context, Result, anyhow, bail};
use pueue_lib::network::socket::ConnectionSettings;
use pueue_lib::secret::read_shared_secret;
use pueue_lib::{Client, Request, Response, Settings};
use std::time::Duration;

/// A listener that accepts and then stays silent must not hang the caller.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection to the runs daemon.
pub(crate) struct Engine {
    client: Client,
}

impl Engine {
    /// Connects to the daemon serving `paths` with the settings it saved.
    /// Never starts a daemon.
    pub(crate) async fn connect(paths: &RunsPaths) -> Result<Self> {
        #[cfg(unix)]
        paths.check_socket_path()?;
        let settings = read_settings(paths)?;
        let secret = read_shared_secret(&settings.shared.shared_secret_path())
            .context("Failed to read the runs daemon's secret")?;
        let connection = ConnectionSettings::try_from(settings.shared)
            .context("Failed to resolve the runs daemon's address")?;
        let client = tokio::time::timeout(CONNECT_TIMEOUT, Client::new(connection, &secret, false))
            .await
            .context("Timed out connecting to the runs daemon")?
            .map_err(|error| anyhow!("Failed to connect to the runs daemon: {error:#}"))?;
        Ok(Self { client })
    }

    /// The number of runs the daemon holds.
    pub(crate) async fn status(&mut self) -> Result<usize> {
        self.client
            .send_request(Request::Status)
            .await
            .context("Failed to ask the runs daemon for its status")?;
        let response = self
            .client
            .receive_response()
            .await
            .context("Failed to read the runs daemon's status")?;
        match response {
            Response::Status(state) => Ok(state.tasks.len()),
            Response::Failure(message) => {
                bail!("The runs daemon refused a status request: {message}")
            }
            other => bail!("The runs daemon answered a status request with {other:?}"),
        }
    }
}

fn read_settings(paths: &RunsPaths) -> Result<Settings> {
    let file = paths.settings_file();
    let (settings, _) = Settings::read(&Some(file.clone()))
        .with_context(|| format!("Failed to read the runs settings '{}'", file.display()))?;
    Ok(settings)
}
