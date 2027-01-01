/// The user prompt an llm node sends, as the engine assembles it: a
/// non-blank `prompt_prefix` leads as its own part, ahead of `prompt`.
pub fn effective_prompt(node: &serde_yaml::Value) -> String {
    let prompt = node["prompt"].as_str().unwrap_or_default();
    match node["prompt_prefix"].as_str() {
        Some(prefix) if !prefix.trim().is_empty() => format!("{prefix}\n\n{prompt}"),
        _ => prompt.to_string(),
    }
}
