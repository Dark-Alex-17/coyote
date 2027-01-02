//! The document inside the viewer's sandboxed frame, rendered by kind.

use super::bundle;
use super::shell::{escape_html, inner_document_prefix};
use crate::artifacts::Kind;
use crate::artifacts::manifest::VerifiedArtifact;
use crate::render::MarkdownRender;
use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use comrak::adapters::{SyntaxHighlightMeta, SyntaxHighlighterAdapter};
use comrak::options::Plugins;
use comrak::{Options, markdown_to_html_with_plugins};
use log::debug;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use syntect::easy::HighlightLines;
use syntect::highlighting::Theme;
use syntect::html::{
    IncludeBackground, append_highlighted_html_for_styled_line, start_highlighted_html_snippet,
};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

const PAGE_STYLE: &str = "\
body{margin:0 auto;max-width:52rem;padding:1rem 1.5rem;font:16px/1.5 system-ui,sans-serif;color:#1f2328;background:#fff}\
pre{padding:.75rem 1rem;overflow:auto;border-radius:6px;font:14px/1.45 ui-monospace,monospace}\
code{font-family:ui-monospace,monospace}\
table{border-collapse:collapse}\
th,td{border:1px solid #d0d7de;padding:.25rem .6rem}\
img{max-width:100%}";

const SVG_STYLE: &str = "body{margin:0;padding:1rem;background:#fff}img{max-width:100%}";

const STYLE_PROPERTIES: [&str; 5] = [
    "color",
    "background-color",
    "font-weight",
    "font-style",
    "text-decoration",
];

pub(super) fn document(artifact: &VerifiedArtifact) -> Result<String> {
    let manifest = artifact.manifest();
    let entry = artifact.file(manifest.entry()).with_context(|| {
        format!(
            "The artifact lists no file named its entry '{}'. Delete it and try again.",
            manifest.entry()
        )
    })?;
    let body = match artifact.kind() {
        Kind::Markdown => page(&markdown(&String::from_utf8_lossy(entry))),
        Kind::Code => {
            let extension = Path::new(manifest.entry())
                .extension()
                .and_then(|extension| extension.to_str());
            let hints = [manifest.language(), extension];
            page(&code(&String::from_utf8_lossy(entry), &hints))
        }
        Kind::Svg => svg(entry, manifest.title()),
        Kind::Html => bundle::inline(without_doctype(&String::from_utf8_lossy(entry)), artifact)?,
    };
    Ok(format!("{}{body}", inner_document_prefix()))
}

/// `html` without one leading DOCTYPE (after an optional BOM and ASCII whitespace), so
/// the prefix's DOCTYPE is the only one; unchanged when it has none.
fn without_doctype(html: &str) -> &str {
    const OPEN: &str = "<!doctype";
    let rest = html
        .strip_prefix('\u{feff}')
        .unwrap_or(html)
        .trim_start_matches(|c: char| c.is_ascii_whitespace());
    let starts_with_doctype = rest
        .get(..OPEN.len())
        .is_some_and(|open| open.eq_ignore_ascii_case(OPEN));
    match rest.find('>') {
        Some(end) if starts_with_doctype => &rest[end + 1..],
        _ => html,
    }
}

fn page(body: &str) -> String {
    format!("<style>{PAGE_STYLE}</style>\n{body}")
}

fn svg(bytes: &[u8], title: &str) -> String {
    format!(
        r#"<style>{SVG_STYLE}</style><img alt="{}" src="data:image/svg+xml;base64,{}">"#,
        escape_html(title),
        STANDARD.encode(bytes)
    )
}

fn code(text: &str, hints: &[Option<&str>]) -> String {
    match Highlighter::load() {
        Some(highlighter) => {
            let syntax = highlighter.syntax(hints);
            format!(
                "{}{}</pre>",
                highlighter.pre_tag(),
                highlighter.spans(text, syntax)
            )
        }
        None => format!("<pre><code>{}</code></pre>", escape_html(text)),
    }
}

fn markdown(text: &str) -> String {
    let mut options = Options::default();
    options.extension.table = true;
    options.extension.tasklist = true;
    options.extension.strikethrough = true;
    options.extension.autolink = true;
    options.render.r#unsafe = false;
    let highlighter = Highlighter::load();
    let mut plugins = Plugins::default();
    plugins.render.codefence_syntax_highlighter = highlighter
        .as_ref()
        .map(|highlighter| highlighter as &dyn SyntaxHighlighterAdapter);
    sanitize(&markdown_to_html_with_plugins(text, &options, &plugins))
}

/// Comrak already drops raw HTML; this is the second line of defence, and it keeps the
/// inline colours syntect writes on fenced code.
fn sanitize(html: &str) -> String {
    ammonia::Builder::default()
        .url_schemes(HashSet::from(["http", "https", "mailto"]))
        .add_tags(&["input"])
        .add_tag_attribute_values("input", "type", &["checkbox"])
        .add_tag_attributes("input", &["checked"])
        .set_tag_attribute_value("input", "disabled", "")
        .add_tag_attributes("span", &["style"])
        .add_tag_attributes("pre", &["style"])
        .filter_style_properties(HashSet::from(STYLE_PROPERTIES))
        .clean(html)
        .to_string()
}

static THEME: LazyLock<Option<Theme>> = LazyLock::new(|| {
    crate::config::dark_theme()
        .inspect_err(|err| debug!("Artifact viewer renders code without colour: {err:#}"))
        .ok()
});

struct Highlighter {
    syntaxes: Arc<SyntaxSet>,
    theme: &'static Theme,
}

impl Highlighter {
    fn load() -> Option<Self> {
        let syntaxes = MarkdownRender::syntax_set()
            .inspect_err(|err| debug!("Artifact viewer renders code without colour: {err:#}"))
            .ok()?;
        let theme = THEME.as_ref()?;
        Some(Self { syntaxes, theme })
    }

    /// The first hint naming a known syntax, else plain text.
    fn syntax(&self, hints: &[Option<&str>]) -> &SyntaxReference {
        hints
            .iter()
            .flatten()
            .filter(|hint| !hint.is_empty())
            .find_map(|hint| MarkdownRender::syntax_in(&self.syntaxes, hint))
            .unwrap_or_else(|| self.syntaxes.find_syntax_plain_text())
    }

    fn pre_tag(&self) -> String {
        start_highlighted_html_snippet(self.theme).0
    }

    fn spans(&self, text: &str, syntax: &SyntaxReference) -> String {
        let (_, background) = start_highlighted_html_snippet(self.theme);
        let mut lines = HighlightLines::new(syntax, self.theme);
        let mut html = String::new();
        for line in LinesWithEndings::from(text) {
            let styled = lines
                .highlight_line(line, &self.syntaxes)
                .and_then(|regions| {
                    append_highlighted_html_for_styled_line(
                        &regions,
                        IncludeBackground::IfDifferent(background),
                        &mut html,
                    )
                });
            if let Err(err) = styled {
                debug!("Artifact viewer shows code without colour: {err}");
                return escape_html(text);
            }
        }
        html
    }
}

impl SyntaxHighlighterAdapter for Highlighter {
    fn write_highlighted(
        &self,
        output: &mut dyn fmt::Write,
        highlight: &SyntaxHighlightMeta<'_>,
    ) -> fmt::Result {
        let syntax = self.syntax(&[Some(highlight.lang)]);
        output.write_str(&self.spans(highlight.code, syntax))
    }

    fn write_pre_tag(
        &self,
        output: &mut dyn fmt::Write,
        _highlight: &SyntaxHighlightMeta<'_>,
        _attributes: BTreeMap<&str, Cow<'_, str>>,
    ) -> fmt::Result {
        output.write_str(&self.pre_tag())
    }

    fn write_code_tag(
        &self,
        output: &mut dyn fmt::Write,
        _highlight: &SyntaxHighlightMeta<'_>,
        _attributes: BTreeMap<&str, Cow<'_, str>>,
    ) -> fmt::Result {
        output.write_str("<code>")
    }
}
