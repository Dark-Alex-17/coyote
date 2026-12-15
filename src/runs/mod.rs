//! The background queue of Coyote invocations. A separate daemon process
//! (`coyote --runs-daemon`) schedules them; `engine` is the only code that
//! talks to it.

mod actions;
pub(crate) mod cli;
mod completion;
pub(crate) mod engine;
pub(crate) mod exec;
mod format;
mod log;
mod model;
pub(crate) mod paths;
mod records;
mod submit;
mod watcher;

#[cfg(test)]
mod tests {
    #[test]
    fn a_reqwest_client_builds_after_the_provider_install() {
        // Another test may have installed it already; either way one is set.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        reqwest::Client::builder()
            .build()
            .expect("a reqwest client builds with both rustls providers linked");
        // The runs engine's TLS client reads the process default and, with
        // both providers linked, cannot pick one itself.
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}
