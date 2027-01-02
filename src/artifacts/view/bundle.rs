//! Inlines the sibling files an html bundle's entry names, because the viewer's srcdoc
//! frame cannot load them. A reference resolves only to a file in the verified manifest;
//! any other reference is left as written, and the frame's policy blocks it.

use crate::artifacts::limits::BUNDLE_MAX;
use crate::artifacts::manifest::VerifiedArtifact;
use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use lol_html::html_content::{ContentType, Element};
use lol_html::{HandlerResult, RewriteStrSettings, element, rewrite_str};
use std::borrow::Cow;
use std::cell::Cell;

/// Most bytes inlining may insert into one document. A file may be named many times, so
/// without a cap a small bundle could expand without bound; this leaves room for every
/// file of the largest bundle inlined once, base64 included.
const MAX_INSERTED: usize = 2 * BUNDLE_MAX as usize;

/// What is left of `MAX_INSERTED`, shared by every handler of one rewrite.
struct Budget(Cell<usize>);

impl Budget {
    fn new() -> Self {
        Self(Cell::new(MAX_INSERTED))
    }

    /// Takes `bytes` from what is left, before they are built.
    fn charge(&self, bytes: usize) -> Result<()> {
        let left = self.0.get().checked_sub(bytes).ok_or_else(|| {
            anyhow!(
                "This artifact references its files too many times to display: inlining them would pass {} MiB.",
                MAX_INSERTED / (1024 * 1024)
            )
        })?;
        self.0.set(left);
        Ok(())
    }
}

/// `entry` with every script, stylesheet and media file it names from `files` inlined.
pub(super) fn inline(entry: &str, files: &VerifiedArtifact) -> Result<String> {
    let budget = Budget::new();
    let budget = &budget;
    let settings = RewriteStrSettings::new()
        // Strict mode refuses some non-conforming markup outright. Inlining only ever
        // inserts files of this same artifact, so a misjudged parse cannot reach past it.
        .with_strict(false)
        .with_enable_esi_tags(false)
        .append_element_content_handler(element!("script[src]", |el| {
            inline_script(el, files, budget)
        }))
        .append_element_content_handler(element!("link[href]", |el| {
            inline_link(el, files, budget)
        }))
        .append_element_content_handler(element!("img[src]", embedder("src", files, budget)))
        .append_element_content_handler(element!("audio[src]", embedder("src", files, budget)))
        .append_element_content_handler(element!("video[src]", embedder("src", files, budget)))
        .append_element_content_handler(element!(
            "video[poster]",
            embedder("poster", files, budget)
        ))
        .append_element_content_handler(element!("source[src]", embedder("src", files, budget)));
    rewrite_str(entry, settings).context("Failed to inline the files of the html artifact")
}

fn inline_script(el: &mut Element, files: &VerifiedArtifact, budget: &Budget) -> HandlerResult {
    let Some(src) = el.get_attribute("src") else {
        return Ok(());
    };
    if !files.kind().extension_rule().is_script(manifest_name(&src)) {
        return Ok(());
    }
    let Some(code) = text(&src, files, budget)? else {
        return Ok(());
    };
    el.remove_attribute("src");
    el.set_inner_content(&escape_closing_tag(&code, "script"), ContentType::Html);
    Ok(())
}

fn inline_link(el: &mut Element, files: &VerifiedArtifact, budget: &Budget) -> HandlerResult {
    let rel = el.get_attribute("rel").unwrap_or_default();
    let has_rel = |wanted: &str| {
        rel.split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case(wanted))
    };
    // An alternate stylesheet is off until the reader picks it, which a `<style>` cannot
    // express, so it is left as a link.
    if has_rel("stylesheet") && !has_rel("alternate") {
        let href = el.get_attribute("href").unwrap_or_default();
        if !files
            .kind()
            .extension_rule()
            .is_stylesheet(manifest_name(&href))
        {
            return Ok(());
        }
        if let Some(css) = text(&href, files, budget)? {
            let css = escape_closing_tag(&inline_urls(&css, files, budget)?, "style");
            // The raw value keeps its entities, so only a quote needs escaping here.
            let media = el
                .get_attribute("media")
                .map(|media| format!(" media=\"{}\"", media.replace('"', "&quot;")))
                .unwrap_or_default();
            el.replace(&format!("<style{media}>{css}</style>"), ContentType::Html);
        }
        Ok(())
    } else if has_rel("icon") {
        embed(el, "href", files, budget)
    } else {
        Ok(())
    }
}

fn embedder<'a>(
    attribute: &'static str,
    files: &'a VerifiedArtifact,
    budget: &'a Budget,
) -> impl FnMut(&mut Element) -> HandlerResult + 'a {
    move |el| embed(el, attribute, files, budget)
}

fn embed(
    el: &mut Element,
    attribute: &str,
    files: &VerifiedArtifact,
    budget: &Budget,
) -> HandlerResult {
    let Some(reference) = el.get_attribute(attribute) else {
        return Ok(());
    };
    if let Some(uri) = data_uri(&reference, files, budget)? {
        el.set_attribute(attribute, &uri)?;
    }
    Ok(())
}

/// The manifest name `reference` points at. Manifest names are flat and never hold `?`,
/// `#`, `/` or `\`, so a reference with a query, a fragment or a path never matches.
fn manifest_name(reference: &str) -> &str {
    reference.strip_prefix("./").unwrap_or(reference)
}

fn text<'a>(
    reference: &str,
    files: &'a VerifiedArtifact,
    budget: &Budget,
) -> Result<Option<Cow<'a, str>>> {
    let Some(bytes) = files.file(manifest_name(reference)) else {
        return Ok(None);
    };
    budget.charge(bytes.len())?;
    Ok(Some(String::from_utf8_lossy(bytes)))
}

fn data_uri(reference: &str, files: &VerifiedArtifact, budget: &Budget) -> Result<Option<String>> {
    let name = manifest_name(reference);
    let (Some(bytes), Some(mime)) = (
        files.file(name),
        files.kind().extension_rule().mime_of(name),
    ) else {
        return Ok(None);
    };
    let prefix = format!("data:{mime};base64,");
    budget.charge(prefix.len() + 4 * bytes.len().div_ceil(3))?;
    Ok(Some(prefix + &STANDARD.encode(bytes)))
}

/// `css` with each `url(...)` naming a file of `files`, quoted or not, made a data URI.
fn inline_urls(css: &str, files: &VerifiedArtifact, budget: &Budget) -> Result<String> {
    const OPEN: &str = "url(";
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = find_url_open(rest) {
        let after = &rest[start + OPEN.len()..];
        let inlined = match url_argument(after) {
            Some((reference, len)) => data_uri(reference, files, budget)?.map(|uri| (uri, len)),
            None => None,
        };
        match inlined {
            Some((uri, len)) => {
                out.push_str(&rest[..start]);
                out.push_str(OPEN);
                out.push_str(&uri);
                out.push(')');
                rest = &after[len..];
            }
            None => {
                out.push_str(&rest[..start + OPEN.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// Where the next `url(` starts that is not the tail of a longer name such as `myurl(`.
fn find_url_open(css: &str) -> Option<usize> {
    let bytes = css.as_bytes();
    let is_name_byte = |byte: u8| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'\\' | 0x80..=0xff)
    };
    (0..bytes.len().saturating_sub(3)).find(|&at| {
        bytes[at..at + 4].eq_ignore_ascii_case(b"url(") && (at == 0 || !is_name_byte(bytes[at - 1]))
    })
}

/// The reference inside `url(` and how many bytes of `after` it spans up to and including
/// the closing `)`, or `None` when the argument is not closed.
fn url_argument(after: &str) -> Option<(&str, usize)> {
    let is_space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c');
    let body = after.trim_start_matches(is_space);
    let leading = after.len() - body.len();
    let (reference, end) = match body.chars().next()? {
        quote @ ('"' | '\'') => {
            let close = body[1..].find(quote)? + 1;
            (&body[1..close], close + 1)
        }
        _ => {
            let close = body.find(')')?;
            (body[..close].trim_end_matches(is_space), close)
        }
    };
    let tail = body[end..].trim_start_matches(is_space);
    let trailing = body.len() - end - tail.len();
    tail.starts_with(')')
        .then_some((reference, leading + end + trailing + 1))
}

/// `text` with each `</tag`, in any ASCII case, written `<\/tag`, so inlined content
/// cannot end the element it is placed in.
fn escape_closing_tag(text: &str, tag: &str) -> String {
    let bytes = text.as_bytes();
    let closing_len = 2 + tag.len();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at + closing_len <= bytes.len() {
        if bytes[at..at + 2] == *b"</"
            && bytes[at + 2..at + closing_len].eq_ignore_ascii_case(tag.as_bytes())
        {
            out.push_str(&text[copied..=at]);
            out.push('\\');
            copied = at + 1;
            at += closing_len;
        } else {
            at += 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::super::tests::bundle;
    use super::super::{Provenance, prepare};
    use super::*;
    use crate::artifacts::store::Store;
    use crate::testing::ScratchDirGuard;
    use std::fs;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really";
    const MIB: usize = 1024 * 1024;

    fn png_uri() -> String {
        format!("data:image/png;base64,{}", STANDARD.encode(PNG))
    }

    /// An entry naming one 1 MiB image more times than the cap allows.
    fn over_budget() -> (String, VerifiedArtifact) {
        let entry = "<img src=logo.png>".repeat(MAX_INSERTED / MIB + 2);
        let item = bundle(&[
            ("index.html", entry.as_bytes()),
            ("logo.png", &vec![0; MIB]),
        ]);
        (entry, item)
    }

    fn site(entry: &str) -> VerifiedArtifact {
        bundle(&[
            ("index.html", entry.as_bytes()),
            ("app.js", b"console.log('app')"),
            (
                "style.css",
                b"body{background:url(logo.png)}\nh1{background:url( \"./logo.png\" )}",
            ),
            ("logo.png", PNG),
        ])
    }

    #[test]
    fn scripts_styles_and_images_become_one_document() {
        let entry = r#"<html><head><link rel="stylesheet" href="style.css"><script src="app.js"></script></head><body><img alt="logo" src="logo.png"></body></html>"#;
        let out = inline(entry, &site(entry)).unwrap();
        for gone in [
            r#"src="app.js""#,
            r#"href="style.css""#,
            "url(logo.png)",
            "./logo.png",
            r#"src="logo.png""#,
        ] {
            assert!(!out.contains(gone), "{gone} in {out}");
        }
        assert!(out.contains("<script>console.log('app')</script>"), "{out}");
        let uri = png_uri();
        assert!(out.contains(&format!(r#"src="{uri}""#)), "{out}");
        assert!(
            out.contains(&format!("body{{background:url({uri})}}")),
            "{out}"
        );
        assert!(
            out.contains(&format!("h1{{background:url({uri})}}")),
            "{out}"
        );
        assert!(out.contains("<style>body{"), "{out}");
    }

    #[test]
    fn a_reference_with_a_dot_slash_prefix_resolves() {
        let entry = r#"<script src="./app.js"></script>"#;
        assert_eq!(
            inline(entry, &site(entry)).unwrap(),
            "<script>console.log('app')</script>"
        );
    }

    #[test]
    fn an_inlined_stylesheet_keeps_its_media() {
        let entry = r#"<link rel="stylesheet" media='print and (x:"y")' href="style.css">"#;
        let out = inline(entry, &site(entry)).unwrap();
        assert!(
            out.starts_with(r#"<style media="print and (x:&quot;y&quot;)">body{"#),
            "{out}"
        );
    }

    #[test]
    fn an_alternate_stylesheet_is_left_as_a_link() {
        let entry = r#"<link rel="Alternate stylesheet" title="dark" href="style.css">"#;
        assert_eq!(inline(entry, &site(entry)).unwrap(), entry);
    }

    #[test]
    fn media_attributes_and_icons_become_data_uris() {
        let entry = r#"<video poster="logo.png" src="logo.png"><source src="logo.png"></video><audio src="logo.png"></audio><link rel="shortcut icon" href="logo.png"><link rel="preload" href="app.js">"#;
        let out = inline(entry, &site(entry)).unwrap();
        let uri = png_uri();
        assert_eq!(
            out,
            format!(
                r#"<video poster="{uri}" src="{uri}"><source src="{uri}"></video><audio src="{uri}"></audio><link rel="shortcut icon" href="{uri}"><link rel="preload" href="app.js">"#
            )
        );
    }

    #[test]
    fn references_outside_the_manifest_are_left_byte_for_byte() {
        for reference in [
            "https://evil.example/x.js",
            "../secret",
            "/etc/passwd",
            "missing.js",
            "app.js?v=1",
            "app.js#x",
        ] {
            let entry = format!(
                "<script src=\"{reference}\"></script><link rel=stylesheet href='{reference}'><img src={reference}><link rel=icon href=\"{reference}\">"
            );
            assert_eq!(inline(&entry, &site(&entry)).unwrap(), entry, "{reference}");
        }
    }

    #[test]
    fn only_script_and_stylesheet_files_are_inlined_as_such() {
        let entry = r#"<script src="logo.png"></script><link rel="stylesheet" href="app.js">"#;
        assert_eq!(inline(entry, &site(entry)).unwrap(), entry);
    }

    #[test]
    fn naming_one_file_past_the_cap_is_an_error() {
        let (entry, item) = over_budget();
        let err = inline(&entry, &item).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("too many times to display"), "{message}");
        assert!(
            message.contains(&format!("{} MiB", MAX_INSERTED / MIB)),
            "{message}"
        );
    }

    #[test]
    fn css_urls_across_many_stylesheets_count_toward_the_cap() {
        const URLS: usize = 16;
        let image = vec![0; 64 * 1024];
        let css = "a{b:url(logo.png)}".repeat(URLS);
        let per_link = URLS * 4 * image.len().div_ceil(3);
        let entry =
            r#"<link rel="stylesheet" href="style.css">"#.repeat(MAX_INSERTED / per_link + 2);
        let item = bundle(&[
            ("index.html", entry.as_bytes()),
            ("style.css", css.as_bytes()),
            ("logo.png", &image),
        ]);
        let err = inline(&entry, &item).unwrap_err();
        assert!(
            format!("{err:#}").contains("too many times to display"),
            "{err:#}"
        );
    }

    #[test]
    fn prepare_writes_no_page_past_the_cap() {
        let scratch = ScratchDirGuard::new("artifact-bundle-cap");
        let store = Store::new(scratch.path.join("artifacts"));
        let dir = store.view_dir().unwrap();
        let (_, item) = over_budget();
        assert!(prepare(&store, &item, &Provenance::Own).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_file_on_disk_is_never_read() {
        let scratch = ScratchDirGuard::new("artifact-bundle-disk");
        let marker = "MARKER-ON-DISK-7f3a";
        let planted = scratch.path.join("app.js");
        fs::write(&planted, marker).unwrap();
        let path = planted.display();
        let entry = format!(
            r#"<script src="{path}"></script><link rel="stylesheet" href="{path}"><img src="{path}">"#
        );
        let out = inline(&entry, &site(&entry)).unwrap();
        assert_eq!(out, entry);
        assert!(!out.contains(marker), "{out}");
    }

    #[test]
    fn inlined_text_cannot_close_its_element() {
        let entry = r#"<script src="app.js"></script><link rel="stylesheet" href="style.css">"#;
        let item = bundle(&[
            ("index.html", entry.as_bytes()),
            ("app.js", b"let s = '</SCRIPT><b>'; let t = '</script >';"),
            ("style.css", b"/* </Style><b> */ p{}"),
        ]);
        assert_eq!(
            inline(entry, &item).unwrap(),
            r"<script>let s = '<\/SCRIPT><b>'; let t = '<\/script >';</script><style>/* <\/Style><b> */ p{}</style>"
        );
    }

    #[test]
    fn only_css_urls_naming_a_manifest_file_are_inlined() {
        let item = site("<p></p>");
        let uri = png_uri();
        let cases = [
            ("a{b:url(logo.png)}", format!("a{{b:url({uri})}}")),
            ("a{b:URL('logo.png')}", format!("a{{b:url({uri})}}")),
            ("a{b:url(\n logo.png\t)}", format!("a{{b:url({uri})}}")),
            (
                "a{b:url(data:image/png;base64,AAAA)}",
                "a{b:url(data:image/png;base64,AAAA)}".to_string(),
            ),
            ("a{b:url(other.png)}", "a{b:url(other.png)}".to_string()),
            ("a{b:url(logo.png?x)}", "a{b:url(logo.png?x)}".to_string()),
            (
                "a{b:url('logo.png#x')}",
                "a{b:url('logo.png#x')}".to_string(),
            ),
            ("a{b:myurl(logo.png)}", "a{b:myurl(logo.png)}".to_string()),
            ("a{b:url(logo.png", "a{b:url(logo.png".to_string()),
            ("a{b:url('logo.png)}", "a{b:url('logo.png)}".to_string()),
        ];
        for (css, expected) in cases {
            assert_eq!(
                inline_urls(css, &item, &Budget::new()).unwrap(),
                expected,
                "{css:?}"
            );
        }
    }
}
