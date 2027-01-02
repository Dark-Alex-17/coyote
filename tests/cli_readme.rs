//! The README's Getting Started section as a first-time reader meets it: the
//! vault setup runs `coyote vault list`, and a `### Management commands`
//! section follows it directly, before `### Authentication`, naming the
//! `vault`, `mcp` and `runs` commands with an example and a wiki link each and
//! listing the flat flags that are also available.

use std::fs;
use std::path::Path;

fn readme() -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md")).unwrap()
}

/// The text from `heading` up to the next `##`/`###` heading.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = text
        .find(&format!("\n{heading}\n"))
        .unwrap_or_else(|| panic!("README has no {heading:?} heading"))
        + 1;
    let body = &text[start + heading.len()..];
    let end = body
        .find("\n## ")
        .into_iter()
        .chain(body.find("\n### "))
        .min()
        .unwrap_or(body.len());
    &text[start..start + heading.len() + end]
}

#[test]
fn getting_started_sets_up_the_vault_with_vault_list() {
    let readme = readme();
    let getting_started = section(&readme, "## Getting Started");

    assert!(
        getting_started.contains("```sh\ncoyote vault list\n```"),
        "{getting_started}"
    );
    assert!(
        !getting_started.contains("coyote --list-secrets"),
        "{getting_started}"
    );
}

#[test]
fn management_commands_follow_the_vault_setup_before_authentication() {
    let readme = readme();
    let vault_block = readme
        .find("```sh\ncoyote vault list\n```\n")
        .expect("vault setup block");
    let after_block = &readme[vault_block + "```sh\ncoyote vault list\n```\n".len()..];
    assert!(
        after_block
            .trim_start()
            .starts_with("### Management commands\n"),
        "the heading must directly follow the vault setup block:\n{}",
        &after_block[..after_block.len().min(200)]
    );
    let management = readme.find("\n### Management commands\n").unwrap();
    let authentication = readme
        .find("\n### Authentication\n")
        .expect("Authentication heading");
    assert!(management < authentication);
    assert_eq!(readme.matches("\n### Management commands\n").count(), 1);
}

#[test]
fn management_commands_name_each_command_with_an_example_and_a_wiki_link() {
    let readme = readme();
    let management = section(&readme, "### Management commands");

    for (command, example, link) in [
        (
            "* `coyote vault`",
            "coyote vault ",
            "https://github.com/Dark-Alex-17/coyote/wiki/Vault",
        ),
        (
            "* `coyote mcp`",
            "coyote mcp ",
            "https://github.com/Dark-Alex-17/coyote/wiki/MCP-Servers",
        ),
        (
            "* `coyote runs`",
            "coyote runs submit ",
            "https://github.com/Dark-Alex-17/coyote/wiki/Runs",
        ),
    ] {
        let line_at = management
            .find(command)
            .unwrap_or_else(|| panic!("{command} missing:\n{management}"));
        let item = &management[line_at..];
        let item = &item[..item[1..].find("\n* ").map_or(item.len(), |at| at + 1)];
        assert!(item.contains(&format!("({link})")), "{item}");
        assert!(
            item.lines()
                .any(|line| line.trim_start().starts_with(example)),
            "{command} has no example:\n{item}"
        );
    }

    let runs_example = management
        .lines()
        .map(str::trim_start)
        .find(|line| line.starts_with("coyote runs submit "))
        .unwrap();
    assert!(
        runs_example.contains(" -- "),
        "the runs example uses the `--` form: {runs_example}"
    );
    assert_eq!(
        runs_example, "coyote runs submit --label x -- -a reviewer \"p\"",
        "the runs example is the one `coyote runs submit --help` shows"
    );
    assert!(
        management.contains("coyote mcp add fs -- npx <your-mcp-server>"),
        "the mcp example names a placeholder server:\n{management}"
    );

    for flag in ["`--add-secret`", "`--mcp-add`", "`--run`"] {
        assert!(management.contains(flag), "{flag} missing:\n{management}");
    }
    assert!(management.contains("are also available"), "{management}");
}
