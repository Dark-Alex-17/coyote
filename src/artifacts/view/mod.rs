//! Rendering an artifact into the sandboxed viewer.

mod bundle;
mod inner;
mod shell;

use super::hex_lower;
use super::manifest::VerifiedArtifact;
use super::store::{Store, create_private_file_with};
use crate::utils::HEADLESS;
use anyhow::{Context, Result, bail};
use log::debug;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

const NAME_BYTES: usize = 16;
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Who made the artifact being viewed. A peer's `who` is already `display_text`-cleaned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Provenance {
    Own,
    Peer { who: String },
}

impl Provenance {
    fn sender(&self) -> &str {
        match self {
            Provenance::Own => "you",
            Provenance::Peer { who } => who,
        }
    }

    fn notice(&self) -> String {
        match self {
            Provenance::Own => "This artifact was made by your AI session and runs its code in an isolated frame; it is unverified.".to_string(),
            Provenance::Peer { who } => format!(
                "This artifact was made by {who}'s AI session and runs their code in an isolated frame; it is unverified."
            ),
        }
    }
}

/// The complete viewer page for `artifact`.
pub(crate) fn render(artifact: &VerifiedArtifact, provenance: &Provenance) -> Result<String> {
    let manifest = artifact.manifest();
    let manifest_json =
        serde_json::to_vec(&manifest.to_raw()).expect("a manifest always serialises to JSON");
    let manifest_sha256 = hex_lower(&Sha256::digest(manifest_json));
    let header = shell::Header {
        title: manifest.title(),
        kind: artifact.kind().label(),
        version: manifest.version(),
        provenance,
        manifest_sha256: &manifest_sha256,
    };
    Ok(shell::wrap(&inner::document(artifact)?, &header))
}

/// A viewer page `prepare` wrote; only `prepare` builds one, so `launch` never opens
/// anything else.
#[derive(Debug)]
pub(crate) struct PreparedPage(PathBuf);

impl PreparedPage {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

/// Writes the viewer page to a fresh file in the store's view directory, first removing
/// pages left there for more than a day.
pub(crate) fn prepare(
    store: &Store,
    artifact: &VerifiedArtifact,
    provenance: &Provenance,
) -> Result<PreparedPage> {
    let page = render(artifact, provenance)?;
    let dir = store.view_dir()?;
    prune(&dir, SystemTime::now());
    let mut name = [0u8; NAME_BYTES];
    rand::rng().fill_bytes(&mut name);
    let path = dir.join(format!("{}.html", hex_lower(&name)));
    create_private_file_with(&path, |file| file.write_all(page.as_bytes()))?;
    Ok(PreparedPage(path))
}

/// Removes regular `*.html` files older than `MAX_AGE`; symlinks and anything else stay.
fn prune(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_page = entry.file_type().is_ok_and(|kind| kind.is_file())
            && path
                .extension()
                .is_some_and(|extension| extension == "html");
        let expired = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| now.duration_since(modified).unwrap_or_default() > MAX_AGE);
        if is_page
            && expired
            && let Err(err) = fs::remove_file(&path)
        {
            debug!("Failed to remove '{}': {err}", path.display());
        }
    }
}

/// Opens `page` in the default browser.
pub(crate) fn launch(page: &PreparedPage) -> Result<()> {
    if HEADLESS.load(Ordering::SeqCst) {
        bail!("Artifacts open in a browser only from an interactive session.");
    }
    open::that_detached(page.path())
        .with_context(|| format!("Failed to open '{}' in a browser", page.path().display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::Kind;
    use crate::artifacts::manifest::{
        CheckedManifest, MANIFEST_FORMAT, Origin, RawFile, RawManifest,
    };
    use crate::testing::{AtomicFlagGuard, ScratchDirGuard};
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serial_test::serial;

    const TIME: &str = "2025-01-02T03:04:05Z";
    const FORBIDDEN_SANDBOX_TOKENS: [&str; 6] = [
        "allow-same-origin",
        "allow-popups",
        "allow-forms",
        "allow-top-navigation",
        "allow-modals",
        "allow-downloads",
    ];

    fn artifact(
        kind: Kind,
        entry: &str,
        bytes: &[u8],
        title: &str,
        language: Option<&str>,
    ) -> VerifiedArtifact {
        with_files(kind, entry, &[(entry, bytes)], title, language)
    }

    /// An html bundle whose entry is the first of `files`.
    pub(super) fn bundle(files: &[(&str, &[u8])]) -> VerifiedArtifact {
        with_files(Kind::Html, files[0].0, files, "Site", None)
    }

    fn with_files(
        kind: Kind,
        entry: &str,
        files: &[(&str, &[u8])],
        title: &str,
        language: Option<&str>,
    ) -> VerifiedArtifact {
        let raw = RawManifest {
            format: MANIFEST_FORMAT,
            id: "0123456789abcdef".to_string(),
            version: 3,
            title: title.to_string(),
            kind: kind.as_str().to_string(),
            language: language.map(str::to_string),
            entry: entry.to_string(),
            files: files
                .iter()
                .map(|(name, bytes)| RawFile {
                    name: name.to_string(),
                    size: bytes.len() as u64,
                    sha256: hex_lower(&Sha256::digest(bytes)),
                })
                .collect(),
            created: TIME.to_string(),
            updated: TIME.to_string(),
        };
        let manifest = CheckedManifest::check(raw, &Origin::Local).unwrap();
        let bytes = files.iter().map(|(_, bytes)| bytes.to_vec()).collect();
        VerifiedArtifact::verify(manifest, bytes).unwrap()
    }

    fn markdown(text: &str) -> VerifiedArtifact {
        artifact(Kind::Markdown, "notes.md", text.as_bytes(), "Notes", None)
    }

    fn svg(text: &str) -> VerifiedArtifact {
        artifact(Kind::Svg, "chart.svg", text.as_bytes(), "Chart", None)
    }

    fn one_of_each() -> Vec<VerifiedArtifact> {
        Kind::ALL
            .into_iter()
            .map(|kind| match kind {
                Kind::Markdown => markdown("# Hello\n\nSome *text*.\n"),
                Kind::Code => artifact(
                    Kind::Code,
                    "main.rs",
                    b"fn main() {\n    println!(\"hi\");\n}\n",
                    "Main",
                    Some("rust"),
                ),
                Kind::Html => artifact(
                    Kind::Html,
                    "index.html",
                    b"<!DOCTYPE html><html><body><p id=x>hi</p><script>document.getElementById('x').textContent='js'</script></body></html>",
                    "Page",
                    None,
                ),
                Kind::Svg => svg(r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="4"/></svg>"#),
            })
            .collect()
    }

    fn unescape(text: &str) -> String {
        text.replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    }

    fn srcdoc(page: &str) -> String {
        let start = page.find("srcdoc=\"").unwrap() + "srcdoc=\"".len();
        let end = start + page[start..].find('"').unwrap();
        unescape(&page[start..end])
    }

    fn csp_directives(document: &str) -> Vec<(String, String)> {
        let prefix = r#"<meta http-equiv="Content-Security-Policy" content=""#;
        let start = document.find(prefix).unwrap() + prefix.len();
        let end = start + document[start..].find('"').unwrap();
        document[start..end]
            .split(';')
            .map(|directive| {
                let (name, value) = directive.trim().split_once(' ').unwrap();
                (name.to_string(), value.to_string())
            })
            .collect()
    }

    fn directive<'a>(directives: &'a [(String, String)], name: &str) -> &'a str {
        directives
            .iter()
            .find(|(found, _)| found == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("no {name} directive"))
    }

    #[test]
    fn every_kind_renders_one_frame_sandboxed_to_scripts_only() {
        for item in one_of_each() {
            let page = render(&item, &Provenance::Own).unwrap();
            assert_eq!(page.matches("<iframe").count(), 1, "{:?}", item.kind());
            assert_eq!(page.matches("sandbox=").count(), 1, "{:?}", item.kind());
            assert!(page.contains(r#"sandbox="allow-scripts""#), "{page}");
            assert!(page.contains(r#" allow="""#), "{page}");
            assert!(page.contains(r#"referrerpolicy="no-referrer""#), "{page}");
            for token in FORBIDDEN_SANDBOX_TOKENS {
                assert!(!page.contains(token), "{token} in {page}");
            }
        }
    }

    #[test]
    fn the_frame_document_starts_with_a_locked_down_policy() {
        for item in one_of_each() {
            let document = srcdoc(&render(&item, &Provenance::Own).unwrap());
            assert!(
                document.starts_with(
                    r#"<!DOCTYPE html><meta http-equiv="Content-Security-Policy" content=""#
                ),
                "{document}"
            );
            let directives = csp_directives(&document);
            for name in [
                "default-src",
                "connect-src",
                "frame-src",
                "form-action",
                "base-uri",
                "object-src",
                "worker-src",
                "manifest-src",
            ] {
                assert_eq!(directive(&directives, name), "'none'", "{name}");
            }
            for name in ["img-src", "font-src", "media-src"] {
                assert_eq!(directive(&directives, name), "data:", "{name}");
            }
        }
    }

    #[test]
    fn the_shell_has_its_own_policy_and_no_script() {
        for item in one_of_each() {
            let page = render(&item, &Provenance::Own).unwrap();
            assert!(
                page.contains(r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:; script-src 'unsafe-inline'; frame-src 'self'">"#),
                "{page}"
            );
            assert_eq!(directive(&csp_directives(&page), "default-src"), "'none'");
            assert!(!page.to_ascii_lowercase().contains("<script"), "{page}");
        }
    }

    #[test]
    fn svg_reaches_the_page_only_as_a_base64_image() {
        let fixtures = [
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
                "<script",
            ),
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"/>"#,
                "onload=",
            ),
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg"><foreignObject><p>x</p></foreignObject></svg>"#,
                "<foreignObject",
            ),
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="http://evil.test/a.svg#x"/></svg>"#,
                "<use",
            ),
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="http://evil.test/a.png"/></svg>"#,
                "<image",
            ),
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg"><a href="javascript:alert(1)"><text>x</text></a></svg>"#,
                "javascript:",
            ),
            (
                r#"<?xml-stylesheet href="http://evil.test/a.css"?><svg xmlns="http://www.w3.org/2000/svg"/>"#,
                "xml-stylesheet",
            ),
        ];
        for (markup, needle) in fixtures {
            let page = render(&svg(markup), &Provenance::Own).unwrap();
            let document = srcdoc(&page);
            let image = format!(
                r#"src="data:image/svg+xml;base64,{}""#,
                STANDARD.encode(markup)
            );
            assert!(document.contains(&image), "{document}");
            assert!(document.contains("<img "), "{document}");
            assert!(!document.contains(needle), "{needle} in {document}");
            assert!(!page.contains(needle), "{needle} in {page}");
            assert!(!document.contains("<svg"), "{document}");
        }
    }

    #[test]
    fn markdown_drops_raw_html_and_script_links() {
        let page = render(
            &markdown(
                "<script>alert(1)</script>\n\nHi <img src=x onerror=alert(1)> there\n\n[x](javascript:alert(1))\n",
            ),
            &Provenance::Own,
        )
        .unwrap();
        let document = srcdoc(&page).to_ascii_lowercase();
        for needle in ["<script", "onerror", "javascript:"] {
            assert!(!document.contains(needle), "{needle} in {document}");
        }
    }

    #[test]
    fn markdown_fences_are_highlighted_by_syntect() {
        let document = srcdoc(
            &render(
                &markdown("```rust\nfn main() { let x = 1; }\n```\n"),
                &Provenance::Own,
            )
            .unwrap(),
        );
        assert!(
            document.contains(r#"<pre style="background-color:#"#),
            "{document}"
        );
        assert!(document.contains(r#"<span style="color:#"#), "{document}");
    }

    #[test]
    fn markdown_renders_tables_task_lists_and_strikethrough() {
        let document = srcdoc(
            &render(
                &markdown(
                    "| a | b |\n|---|---|\n| 1 | 2 |\n\n- [x] done\n- [ ] open\n\n~~gone~~\n",
                ),
                &Provenance::Own,
            )
            .unwrap(),
        );
        assert!(document.contains("<table>"), "{document}");
        assert!(document.contains("<th>a</th>"), "{document}");
        assert!(document.contains("<td>2</td>"), "{document}");
        assert_eq!(document.matches(r#"<input type="checkbox""#).count(), 2);
        assert_eq!(document.matches(r#"disabled="""#).count(), 2, "{document}");
        assert_eq!(document.matches(r#"checked="""#).count(), 1, "{document}");
        assert!(document.contains("<del>gone</del>"), "{document}");
    }

    #[test]
    fn code_is_highlighted_by_its_language_or_extension_and_escaped() {
        let by_language = artifact(
            Kind::Code,
            "snippet",
            b"fn main() {}\n",
            "Snippet",
            Some("rust"),
        );
        let by_extension = artifact(Kind::Code, "tool.py", b"def f():\n    pass\n", "Tool", None);
        let plain = artifact(
            Kind::Code,
            "notes",
            b"</pre><script>x</script>",
            "Plain",
            None,
        );
        for item in [&by_language, &by_extension] {
            let document = srcdoc(&render(item, &Provenance::Own).unwrap());
            assert!(document.contains(r#"<span style="color:#"#), "{document}");
        }
        let document = srcdoc(&render(&plain, &Provenance::Own).unwrap());
        assert!(!document.contains("<script"), "{document}");
        assert!(
            document.contains("&lt;/pre&gt;&lt;script&gt;"),
            "{document}"
        );
    }

    #[test]
    fn an_html_artifact_is_its_entry_file_after_the_policy() {
        let cases = [
            ("<!DOCTYPE html><p>hi</p>", "<p>hi</p>"),
            ("<!doctype html>\n<p>hi</p>", "\n<p>hi</p>"),
            ("\u{feff} \n\t<!DocType html><p>hi</p>", "<p>hi</p>"),
            ("<p>hi</p><!DOCTYPE html>", "<p>hi</p><!DOCTYPE html>"),
            ("  <p>hi</p>", "  <p>hi</p>"),
        ];
        for (entry, body) in cases {
            let document = srcdoc(
                &render(
                    &artifact(Kind::Html, "index.html", entry.as_bytes(), "Page", None),
                    &Provenance::Own,
                )
                .unwrap(),
            );
            assert_eq!(
                document,
                format!("{}{body}", shell::inner_document_prefix()),
                "{entry:?}"
            );
        }
    }

    #[test]
    fn a_single_file_html_artifact_keeps_references_it_cannot_resolve() {
        let entry = "<html><head><link rel=\"stylesheet\" href=\"style.css\"><script src=\"app.js\"></script></head>\n<body><img src=\"logo.png\" alt=x><p style=\"background:url(logo.png)\">hi</p></body></html>";
        let document = srcdoc(
            &render(
                &artifact(Kind::Html, "index.html", entry.as_bytes(), "Page", None),
                &Provenance::Own,
            )
            .unwrap(),
        );
        assert_eq!(
            document,
            format!("{}{entry}", shell::inner_document_prefix())
        );
    }

    #[test]
    fn an_html_bundle_renders_as_one_inlined_document() {
        let item = bundle(&[
            (
                "index.html",
                b"<!DOCTYPE html><link rel=stylesheet href=style.css><script src=app.js></script>",
            ),
            ("style.css", b"p{color:red}"),
            ("app.js", b"console.log(1)"),
        ]);
        let document = srcdoc(&render(&item, &Provenance::Own).unwrap());
        assert_eq!(
            document,
            format!(
                "{}<style>p{{color:red}}</style><script>console.log(1)</script>",
                shell::inner_document_prefix()
            )
        );
    }

    #[test]
    fn the_title_is_escaped_in_the_header_and_the_page_title() {
        let item = artifact(
            Kind::Markdown,
            "notes.md",
            b"hi",
            r#"Fish <b>"fresh"</b>"#,
            None,
        );
        let page = render(&item, &Provenance::Own).unwrap();
        let escaped = "Fish &lt;b&gt;&quot;fresh&quot;&lt;/b&gt;";
        assert!(
            page.contains(&format!("<title>{escaped}</title>")),
            "{page}"
        );
        assert!(page.contains(&format!("<h1>{escaped}</h1>")), "{page}");
        assert!(!page.contains("<b>"), "{page}");
    }

    #[test]
    fn the_header_names_the_sender_and_the_manifest_hash() {
        let item = markdown("hi");
        let peer = render(
            &item,
            &Provenance::Peer {
                who: "alice".to_string(),
            },
        )
        .unwrap();
        assert!(
            peer.contains(&shell::escape_html(
                "This artifact was made by alice's AI session and runs their code in an isolated frame; it is unverified."
            )),
            "{peer}"
        );
        assert!(peer.contains("<dd>alice</dd>"), "{peer}");
        let own = render(&item, &Provenance::Own).unwrap();
        assert!(own.contains("made by your AI session"), "{own}");
        assert!(own.contains("<dd>you</dd>"), "{own}");
        let json = serde_json::to_vec(&item.manifest().to_raw()).unwrap();
        let sha256 = hex_lower(&Sha256::digest(json));
        assert!(own.contains(&format!("<code>{sha256}</code>")), "{own}");
        assert!(own.contains("<dd>Markdown</dd>"), "{own}");
        assert!(own.contains("<dd>3</dd>"), "{own}");
    }

    #[test]
    fn a_peer_name_is_escaped_in_the_header_and_the_notice() {
        let page = render(
            &markdown("hi"),
            &Provenance::Peer {
                who: r#"<i>"mallory"</i>"#.to_string(),
            },
        )
        .unwrap();
        let escaped = "&lt;i&gt;&quot;mallory&quot;&lt;/i&gt;";
        assert!(page.contains(&format!("<dd>{escaped}</dd>")), "{page}");
        assert!(
            page.contains(&format!("made by {escaped}&#39;s AI session")),
            "{page}"
        );
        assert!(!page.contains("<i>"), "{page}");
        assert!(!page.contains(r#""mallory""#), "{page}");
    }

    #[test]
    fn prepare_writes_a_private_page_under_the_view_dir() {
        let scratch = ScratchDirGuard::new("artifact-view");
        let store = Store::new(scratch.path.join("artifacts"));
        let item = markdown("hi");
        let page = prepare(&store, &item, &Provenance::Own).unwrap();
        let path = page.path();
        let dir = scratch.path.join("artifacts").join("view");
        assert_eq!(path.parent().unwrap(), dir);
        let name = path.file_name().unwrap().to_str().unwrap();
        let stem = name.strip_suffix(".html").unwrap();
        assert_eq!(stem.len(), NAME_BYTES * 2);
        assert!(stem.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            render(&item, &Provenance::Own).unwrap()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }
        let second = prepare(&store, &item, &Provenance::Own).unwrap();
        assert_ne!(path, second.path());
    }

    #[test]
    fn prepare_removes_only_pages_older_than_a_day() {
        let scratch = ScratchDirGuard::new("artifact-view-prune");
        let dir = scratch.path.join("artifacts").join("view");
        fs::create_dir_all(&dir).unwrap();
        let day_old = SystemTime::now() - MAX_AGE - Duration::from_secs(3600);
        let age = |path: &Path| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(day_old)
                .unwrap();
        };
        let stale = dir.join("stale.html");
        let fresh = dir.join("fresh.html");
        let other = dir.join("notes.txt");
        for path in [&stale, &fresh, &other] {
            fs::write(path, "x").unwrap();
        }
        age(&stale);
        age(&other);
        #[cfg(unix)]
        let outside = scratch.path.join("outside.html");
        #[cfg(unix)]
        {
            fs::write(&outside, "x").unwrap();
            age(&outside);
            std::os::unix::fs::symlink(&outside, dir.join("link.html")).unwrap();
        }

        let store = Store::new(scratch.path.join("artifacts"));
        let page = prepare(&store, &markdown("hi"), &Provenance::Own).unwrap();

        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(other.exists());
        assert!(page.path().exists());
        #[cfg(unix)]
        {
            assert!(outside.exists());
            assert!(fs::symlink_metadata(dir.join("link.html")).is_ok());
        }
    }

    #[cfg(unix)]
    #[test]
    fn prepare_refuses_a_symlinked_view_dir() {
        let scratch = ScratchDirGuard::new("artifact-view-symlink");
        let root = scratch.path.join("artifacts");
        let target = scratch.path.join("target");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, root.join("view")).unwrap();
        let store = Store::new(root);

        assert!(prepare(&store, &markdown("hi"), &Provenance::Own).is_err());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    }

    #[test]
    #[serial]
    fn launch_refuses_in_a_headless_run() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, true);
        let page = PreparedPage(PathBuf::from("/nonexistent/view.html"));
        let err = launch(&page).unwrap_err();
        assert!(err.to_string().contains("interactive session"), "{err:#}");
    }
}
