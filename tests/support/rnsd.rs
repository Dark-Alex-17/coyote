//! A real rnsd for the tests that need nodes to hear each other.

use std::env;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::pty::fresh_dir;

/// Set in a CI lane that installs rnsd, so a missing rnsd fails its tests instead of
/// skipping them.
const REQUIRE_RNSD_ENV: &str = "COYOTE_TEST_REQUIRE_RNSD";

/// A real rnsd with one loopback TCP server interface on a free port and no shared
/// instance, under its own config dir, so the nodes joined to it hear each other's
/// announces and nothing else on the host is touched. Killed and removed on drop.
pub struct RnsdRelay {
    pub port: u16,
    dir: PathBuf,
    child: Child,
}

impl RnsdRelay {
    /// `None` when no `rnsd` is on the PATH, unless `COYOTE_TEST_REQUIRE_RNSD` is set,
    /// which makes that a panic.
    pub fn start(label: &str) -> Option<Self> {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = fresh_dir("coyote-rnsd", label);
        fs::write(
            dir.join("config"),
            format!(
                "[reticulum]\n  enable_transport = True\n  share_instance = No\n  panic_on_interface_error = No\n\n\
                 [logging]\n  loglevel = 4\n\n\
                 [interfaces]\n  [[Probe Server]]\n    type = TCPServerInterface\n    enabled = yes\n    listen_ip = 127.0.0.1\n    listen_port = {port}\n"
            ),
        )
        .unwrap();
        let spawned = Command::new("rnsd")
            .arg("--config")
            .arg(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let child = match spawned {
            Ok(child) => child,
            Err(err) => {
                let _ = fs::remove_dir_all(&dir);
                assert!(
                    env::var_os(REQUIRE_RNSD_ENV).is_none(),
                    "{REQUIRE_RNSD_ENV} is set but rnsd did not start: {err}"
                );
                return None;
            }
        };
        let relay = Self { port, dir, child };
        let deadline = Instant::now() + Duration::from_secs(30);
        while std::net::TcpStream::connect(("127.0.0.1", relay.port)).is_err() {
            assert!(Instant::now() < deadline, "rnsd never listened on {port}");
            thread::sleep(Duration::from_millis(100));
        }
        Some(relay)
    }
}

impl Drop for RnsdRelay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}
