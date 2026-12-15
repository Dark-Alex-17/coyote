//! Turning an invocation into a run: the stored arguments, environment and
//! input, and the request that queues it.

use crate::config::Config;
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::utils::glob_matches;
use std::collections::BTreeMap;

/// The submitter's environment as a run keeps it. Only `stored` holds
/// values; it goes to the engine and nowhere else.
#[derive(Default)]
pub(crate) struct CapturedEnv {
    pub(crate) stored: BTreeMap<String, String>,
    /// Names dropped by `runs.env.exclude`, sorted.
    pub(crate) excluded_names: Vec<String>,
}

/// The current process environment minus the names matching a
/// `runs.env.exclude` glob. Inside a sandbox everything is kept. The engine
/// holds env as strings, so a variable that is not UTF-8 is left out.
#[cfg_attr(not(test), expect(dead_code))] // removed once run submission uses it
pub(crate) fn capture_env(config: &Config) -> CapturedEnv {
    let vars = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    filter_env(
        vars,
        &config.runs.env.exclude,
        std::env::var_os(SANDBOX_ENV_FLAG).is_some(),
    )
}

fn filter_env(
    vars: impl IntoIterator<Item = (String, String)>,
    exclude: &[String],
    sandboxed: bool,
) -> CapturedEnv {
    let mut captured = CapturedEnv::default();
    for (name, value) in vars {
        if !sandboxed && exclude.iter().any(|pattern| glob_matches(pattern, &name)) {
            captured.excluded_names.push(name);
        } else {
            captured.stored.insert(name, value);
        }
    }
    captured.excluded_names.sort();
    captured
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RunsEnvConfig;
    use crate::testing::EnvVarGuard;

    const SECRET_NAME: &str = "ANTHROPIC_API_KEY";

    fn vars(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| (name.to_string(), "test-value".to_string()))
            .collect()
    }

    fn stored_names(captured: &CapturedEnv) -> Vec<&str> {
        captured.stored.keys().map(String::as_str).collect()
    }

    #[test]
    fn the_default_patterns_drop_secret_shaped_names_and_keep_the_rest() {
        let exclude = RunsEnvConfig::default().exclude;

        let captured = filter_env(
            vars(&[
                "PATH",
                "GH_TOKEN",
                "SERVICE_SECRET",
                "SIGNING_KEY",
                "DB_PASSWORD_FILE",
                "CLOUD_CREDENTIALS",
                "HOME",
            ]),
            &exclude,
            false,
        );

        assert_eq!(stored_names(&captured), ["HOME", "PATH"]);
        assert_eq!(
            captured.excluded_names,
            [
                "CLOUD_CREDENTIALS",
                "DB_PASSWORD_FILE",
                "GH_TOKEN",
                "SERVICE_SECRET",
                "SIGNING_KEY",
            ]
        );
    }

    #[test]
    fn a_sandbox_keeps_every_variable() {
        let exclude = RunsEnvConfig::default().exclude;

        let captured = filter_env(vars(&["GH_TOKEN", "PATH"]), &exclude, true);

        assert_eq!(stored_names(&captured), ["GH_TOKEN", "PATH"]);
        assert!(captured.excluded_names.is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn capture_env_drops_an_api_key_by_name_unless_sandboxed_or_unexcluded() {
        let _key = EnvVarGuard::set(SECRET_NAME, "test-value");
        let _kept = EnvVarGuard::set("COYOTE_TEST_CAPTURED", "test-value");
        let defaults = Config::default();
        let keep_all = Config::load_from_str("runs:\n  env:\n    exclude: []\n").unwrap();

        let outside = {
            let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
            (capture_env(&defaults), capture_env(&keep_all))
        };
        let sandboxed = {
            let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
            capture_env(&defaults)
        };

        let (excluded, unexcluded) = outside;
        assert!(!excluded.stored.contains_key(SECRET_NAME));
        assert!(excluded.excluded_names.contains(&SECRET_NAME.to_string()));
        assert_eq!(excluded.stored["COYOTE_TEST_CAPTURED"], "test-value");
        assert_eq!(unexcluded.stored[SECRET_NAME], "test-value");
        assert!(unexcluded.excluded_names.is_empty());
        assert_eq!(sandboxed.stored[SECRET_NAME], "test-value");
        assert!(!sandboxed.excluded_names.contains(&SECRET_NAME.to_string()));
    }
}
