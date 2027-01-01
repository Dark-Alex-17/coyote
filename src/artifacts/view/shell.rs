//! The viewer page around an artifact: the only place its content security policies and
//! its sandboxed frame are spelled.

use super::Provenance;

/// A srcdoc frame inherits this policy on top of its own, so it allows the inline script
/// and style the frame needs even though the shell itself runs no script. The shell
/// therefore permits inline script too, and `escape_html` on every interpolated value is
/// its only guard against injection.
const SHELL_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; script-src 'unsafe-inline'; frame-src 'self'";

const INNER_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; font-src data:; media-src data:; connect-src 'none'; frame-src 'none'; form-action 'none'; base-uri 'none'; object-src 'none'; worker-src 'none'; manifest-src 'none'";

const IFRAME_OPEN: &str =
    r#"<iframe sandbox="allow-scripts" allow="" referrerpolicy="no-referrer""#;

const SHELL_STYLE: &str = "\
:root{color-scheme:light dark}\
body{margin:0;display:flex;flex-direction:column;height:100vh;font:15px/1.4 system-ui,sans-serif}\
header{padding:.75rem 1rem;border-bottom:1px solid #8884}\
h1{margin:0 0 .25rem;font-size:1.2rem}\
dl{display:flex;flex-wrap:wrap;gap:.25rem 1.5rem;margin:0 0 .5rem}\
dl div{display:flex;gap:.4rem}\
dt{font-weight:600}\
dd{margin:0;overflow-wrap:anywhere}\
.notice{margin:0;padding:.4rem .6rem;border-left:4px solid #d29922;background:#d2992222}\
main{flex:1;display:flex}\
iframe{flex:1;border:0;background:#fff}";

pub(super) struct Header<'a> {
    pub(super) title: &'a str,
    pub(super) kind: &'a str,
    pub(super) version: u32,
    pub(super) provenance: &'a Provenance,
    pub(super) manifest_sha256: &'a str,
}

/// What every inner document starts with. A browser honours a DOCTYPE only when it comes
/// first, so it precedes the policy.
pub(super) fn inner_document_prefix() -> String {
    format!(r#"<!DOCTYPE html><meta http-equiv="Content-Security-Policy" content="{INNER_CSP}">"#)
}

pub(super) fn wrap(inner: &str, header: &Header<'_>) -> String {
    let title = escape_html(header.title);
    let kind = escape_html(header.kind);
    let sender = escape_html(header.provenance.sender());
    let notice = escape_html(&header.provenance.notice());
    let sha256 = escape_html(header.manifest_sha256);
    let srcdoc = escape_html(inner);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="{SHELL_CSP}">
<meta name="referrer" content="no-referrer">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>{SHELL_STYLE}</style>
</head>
<body>
<header>
<h1>{title}</h1>
<dl>
<div><dt>Kind</dt><dd>{kind}</dd></div>
<div><dt>Version</dt><dd>{version}</dd></div>
<div><dt>From</dt><dd>{sender}</dd></div>
<div><dt>Manifest sha256</dt><dd><code>{sha256}</code></dd></div>
</dl>
<p class="notice" role="note">{notice}</p>
</header>
<main>
{IFRAME_OPEN} title="{title}" srcdoc="{srcdoc}"></iframe>
</main>
</body>
</html>
"#,
        version = header.version,
    )
}

pub(super) fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}
