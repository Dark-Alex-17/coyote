use fancy_regex::Regex;
use log::warn;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

static GLOB_CACHE: LazyLock<Mutex<HashMap<String, Arc<Regex>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether `name` matches `pattern` whole, where `*` is any run of
/// characters and `?` is one.
pub(crate) fn glob_matches(pattern: &str, name: &str) -> bool {
    let regex = {
        let mut cache = GLOB_CACHE
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache
            .entry(pattern.to_string())
            .or_insert_with(|| Arc::new(compile_glob(pattern)))
            .clone()
    };
    regex.is_match(name).unwrap_or(false)
}

fn compile_glob(pattern: &str) -> Regex {
    let translated = format!(
        "^{}$",
        fancy_regex::escape(pattern)
            .replace("\\*", ".*")
            .replace("\\?", ".")
    );
    Regex::new(&translated).unwrap_or_else(|error| {
        warn!("Invalid glob pattern '{pattern}': {error}. It will match nothing.");
        Regex::new("(?!)").expect("'(?!)' is a valid never-matching regex")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_semantics() {
        assert!(glob_matches("claude-*", "claude-opus-4-8"));
        assert!(!glob_matches("claude-*", "gpt-4"));
        assert!(glob_matches("claude-*", "claude-"));
        assert!(glob_matches("gpt-?", "gpt-4"));
        assert!(!glob_matches("gpt-?", "gpt-45"));
        assert!(!glob_matches("gpt-?", "gpt-"));
        assert!(glob_matches("o3", "o3"));
        assert!(!glob_matches("o3", "o3-mini"));
    }
}
