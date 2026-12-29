//! Turns a finished run into the `Answered` reply that closes its task: the files the
//! profile's outputs match go out as parts, inline or granted to the requesting
//! destination, and an answer too long for the content goes out whole as a summary file.

use super::replies::answered_reply;
use crate::config::mesh_config::{MeshFetch, WorkerConfig};
use crate::mesh::grants::GrantStore;
use crate::mesh::message::{OutboundPeer, PEER_CONTENT_MAX_CHARS, PartLimits};
use crate::mesh::wire_path::WirePath;
use crate::mesh::work::area::{Collected, WorkArea};
use crate::mesh::work::artifacts::{
    ArtifactIndex, Offered, Publication, PublishGate, content_tail,
};
use crate::mesh::work::task::TaskRecord;
use crate::mesh::{display_text, read_capped_nofollow, write_atomically};
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::{Result, bail};
use std::fs;
use std::io;
use std::time::{Duration, SystemTime};

const SUMMARY_NAME: &str = "summary.md";
const SECS_PER_DAY: u64 = 86_400;

/// A run that finished with an answer, and where its files are.
pub(crate) struct FinishedRun<'a> {
    pub task: &'a TaskRecord,
    pub area: &'a WorkArea,
    /// The profile's `outputs` globs.
    pub outputs: &'a [String],
    pub answer: &'a str,
    /// Cancelled by a caller that stopped waiting, so a publish that ends late
    /// grants and records nothing.
    pub gate: &'a PublishGate,
}

/// The `Answered` reply for `run`. Its content is the answer, cut to leave room for the
/// paths of granted files the reply has no part for or, when those do not all fit, the
/// path of the granted manifest file listing them, and for the count of outputs it
/// withheld. A cut answer also goes out whole as a summary file. Publishing the same
/// task again, as a resend after a crash does, rebuilds the same reply and grants
/// nothing new.
pub(crate) fn answered_with_artifacts(
    run: &FinishedRun<'_>,
    index: &ArtifactIndex,
    grants: &GrantStore,
    worker: &WorkerConfig,
    fetch: &MeshFetch,
    now: SystemTime,
) -> Result<OutboundPeer> {
    let task = run.task;
    let limits = PartLimits {
        inline_max_bytes: fetch.inline_max_bytes,
    };
    let answer = display_text(run.answer, usize::MAX).unwrap_or_default();
    let held = index.holds(&task.id)?;
    let collected = if held {
        Collected::default()
    } else {
        run.area
            .collect_outputs(run.outputs.iter().map(String::as_str), fetch.max_bytes)?
    };
    let publication = Publication {
        task: &task.id,
        destination: &task.destination,
        area: run.area,
        limits: &limits,
        retention: Duration::from_secs(worker.artifact_retention_days.saturating_mul(SECS_PER_DAY)),
        grant_uses: worker.artifact_grant_uses,
        listing_budget: PEER_CONTENT_MAX_CHARS,
        max_file_bytes: fetch.max_bytes,
        skipped: collected.skipped,
        now,
        gate: run.gate,
    };
    let offered = if held {
        // The rows hold everything but the bytes of a summary that went inline.
        held_summary(run, &limits).into_iter().collect()
    } else {
        let mut offered: Vec<Offered> = collected.artifacts.iter().map(Offered::file).collect();
        let plan = index.plan(&publication, &offered)?;
        let tail = content_tail(&plan.listed, plan.manifest.as_ref(), plan.withheld);
        if !fits_whole(&answer, &tail) {
            let summary = summary(run, &limits)?;
            offered.retain(|offer| offer.name != summary.name);
            offered.insert(0, summary);
        }
        offered
    };
    let published = index.publish(&publication, &offered, grants)?;
    let content = content(
        &answer,
        &content_tail(
            &published.listed,
            published.manifest.as_ref(),
            published.withheld,
        ),
    );
    Ok(answered_reply(
        &task.id,
        &task.thread,
        &content,
        published.parts,
        &limits,
    )?)
}

fn fits_whole(answer: &str, listing: &str) -> bool {
    let separator = usize::from(!answer.is_empty() && !listing.is_empty());
    answer.chars().count() + separator + listing.chars().count() <= PEER_CONTENT_MAX_CHARS
}

/// `answer` cut to fit a reply's content, for a reply that carries no files.
pub(crate) fn capped_answer(answer: &str) -> String {
    content(answer, "")
}

/// `answer`, cut to the room `listing` leaves, then `listing`.
fn content(answer: &str, listing: &str) -> String {
    if listing.is_empty() {
        return display_text(answer, PEER_CONTENT_MAX_CHARS).unwrap_or_default();
    }
    let room = PEER_CONTENT_MAX_CHARS.saturating_sub(listing.chars().count() + 1);
    match display_text(answer, room) {
        Some(answer) => format!("{answer} {listing}"),
        None => listing.to_string(),
    }
}

/// The whole answer as a file: held in memory when it fits inline, else written to the
/// session dir. A file already holding the answer, left by an earlier try that did not
/// get to record it, is used as it is.
fn summary(run: &FinishedRun<'_>, limits: &PartLimits) -> Result<Offered> {
    if let Some(held) = held_summary(run, limits) {
        return Ok(held);
    }
    let name = summary_name(run, |name| {
        is_free(run.area, name) || holds_answer(run, name)
    })?;
    if is_free(run.area, name.as_str()) {
        write_atomically(
            &run.area.session_dir().join(name.to_relative_path()),
            run.answer.as_bytes(),
        )?;
    }
    Ok(Offered {
        name,
        bytes: run.answer.len() as u64,
        held: None,
    })
}

fn held_summary(run: &FinishedRun<'_>, limits: &PartLimits) -> Option<Offered> {
    if run.answer.len() as u64 > limits.inline_max_bytes {
        return None;
    }
    let name = summary_name(run, |name| is_free(run.area, name)).ok()?;
    Some(Offered::held(name, run.answer.as_bytes().to_vec()))
}

/// `summary.md`, or `summary-<task id>.md` when `usable` turns down `summary.md`, so a
/// file the run wrote is neither overwritten nor sent under the same name twice.
fn summary_name(run: &FinishedRun<'_>, usable: impl Fn(&str) -> bool) -> Result<WirePath> {
    if usable(SUMMARY_NAME) {
        return Ok(WirePath::parse(SUMMARY_NAME)?);
    }
    let task = WorkerTaskId::parse(&run.task.id)?;
    let name = format!("summary-{}.md", task.as_str());
    if !usable(&name) {
        bail!("The work session already holds both files the answer's summary could go to");
    }
    Ok(WirePath::parse(&name)?)
}

fn is_free(area: &WorkArea, name: &str) -> bool {
    fs::symlink_metadata(area.session_dir().join(name))
        .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
}

fn holds_answer(run: &FinishedRun<'_>, name: &str) -> bool {
    read_capped_nofollow(&run.area.session_dir().join(name), run.answer.len() as u64)
        .is_ok_and(|bytes| bytes == run.answer.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::DEFAULT_INLINE_MAX_BYTES;
    use crate::mesh::message::{Disposition, PeerKind, RawPart};
    use crate::mesh::rfc3339_utc;
    use crate::mesh::test_support::work::{served_on_grant, work_root_share_set};
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use crate::mesh::trust::parse_hash;
    use crate::mesh::work::isolation::{IsolationKind, WorkSessionKey};
    use crate::mesh::work::task::terminal_reply_id;

    const NOW: u64 = 1_700_000_000;
    const TASK: &str = "t0001abc";
    const ANSWER: &str = "The build passes now.";

    struct Fixture {
        tmp: TempDir,
        task: TaskRecord,
        area: WorkArea,
        index: ArtifactIndex,
        grants: GrantStore,
        worker: WorkerConfig,
        fetch: MeshFetch,
        outputs: Vec<String>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
            let task = TaskRecord::admit(
                TASK.to_string(),
                identity.clone(),
                destination.clone(),
                "th0001abc".to_string(),
                "coding".to_string(),
                NOW - 60,
                None,
            );
            let identity = parse_hash(&identity).unwrap();
            let session = WorkSessionKey::new(
                &identity,
                &parse_hash(&destination).unwrap(),
                &task.thread,
                IsolationKind::Box,
            );
            let cache_dir = tmp.path.join("cache");
            let work_root = WorkerConfig::default().work_root_in(&cache_dir);
            let area = WorkArea::new(&work_root, &identity, &session);
            fs::create_dir_all(area.session_dir()).unwrap();
            Self {
                index: ArtifactIndex::new(&cache_dir, &work_root),
                grants: GrantStore::new(&cache_dir, "inst"),
                worker: WorkerConfig::default(),
                fetch: MeshFetch::default(),
                outputs: vec!["out/**".to_string()],
                tmp,
                task,
                area,
            }
        }

        fn write(&self, relative: &str, bytes: &[u8]) {
            let path = self.area.session_dir().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn reply(&self, answer: &str) -> OutboundPeer {
            let run = FinishedRun {
                task: &self.task,
                area: &self.area,
                outputs: &self.outputs,
                answer,
                gate: &PublishGate::default(),
            };
            answered_with_artifacts(
                &run,
                &self.index,
                &self.grants,
                &self.worker,
                &self.fetch,
                t_epoch(NOW),
            )
            .unwrap()
        }

        fn served(&self, destination: &str, path: &str) -> bool {
            self.served_at(destination, path, t_epoch(NOW + 60))
        }

        fn served_at(&self, destination: &str, path: &str, at: SystemTime) -> bool {
            let set =
                work_root_share_set(&self.tmp.path.join("config"), &self.tmp.path.join("cache"));
            served_on_grant(
                &set,
                &self.grants,
                &self.task.requester,
                destination,
                path,
                at,
            )
        }
    }

    /// Each file part as its name, whether it is inline, and its reference.
    fn files(reply: &OutboundPeer) -> Vec<(&str, bool, Option<&str>)> {
        reply
            .parts
            .iter()
            .map(|part| match part {
                RawPart::File {
                    name,
                    bytes,
                    reference,
                    ..
                } => (name.as_str(), bytes.is_some(), reference.as_deref()),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn inline_bytes<'a>(reply: &'a OutboundPeer, wanted: &str) -> &'a [u8] {
        reply
            .parts
            .iter()
            .find_map(|part| match part {
                RawPart::File {
                    name,
                    bytes: Some(bytes),
                    ..
                } if name == wanted => Some(bytes.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no inline part {wanted}"))
    }

    #[test]
    fn matched_outputs_go_out_inline_and_by_a_reference_only_the_requester_can_fetch() {
        let fx = Fixture::new("publish-round-trip");
        fx.write("out/report.txt", b"all green");
        fx.write(
            "out/build.log",
            &vec![b'l'; DEFAULT_INLINE_MAX_BYTES as usize + 1],
        );
        fx.write("notes.md", b"not an output");

        let reply = fx.reply(ANSWER);
        let granted = fx.grants.list().unwrap();
        let again = fx.reply(ANSWER);

        assert_eq!(reply.id, terminal_reply_id(TASK));
        assert_eq!(reply.kind, PeerKind::Reply);
        assert_eq!(reply.in_reply_to.as_deref(), Some(TASK));
        assert_eq!(reply.thread.as_deref(), Some(fx.task.thread.as_str()));
        assert_eq!(reply.disposition, Some(Disposition::Answered));
        assert_eq!(reply.content, ANSWER);
        let log = fx
            .area
            .share_path(&WirePath::parse("out/build.log").unwrap())
            .unwrap();
        assert_eq!(
            files(&reply),
            [
                ("out/build.log", false, Some(log.as_str())),
                ("out/report.txt", true, None),
            ]
        );
        assert_eq!(again, reply);
        assert_eq!(fx.grants.list().unwrap(), granted);
        assert!(!fx.served(&fake_hash(0x3c), log.as_str()));
        assert!(fx.served(&fx.task.destination, log.as_str()));
    }

    #[test]
    fn granted_files_lapse_after_the_configured_retention() {
        let mut fx = Fixture::new("publish-retention");
        fx.worker.artifact_retention_days = 3;
        fx.fetch.inline_max_bytes = 1;
        fx.write("out/report.txt", b"all green");
        let lapse = NOW + 3 * SECS_PER_DAY;

        let reply = fx.reply(ANSWER);

        let path = fx
            .area
            .share_path(&WirePath::parse("out/report.txt").unwrap())
            .unwrap();
        assert_eq!(
            files(&reply),
            [("out/report.txt", false, Some(path.as_str()))]
        );
        let granted = fx.grants.list().unwrap();
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].expires, rfc3339_utc(t_epoch(lapse)));
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(fx.index.path()).unwrap()).unwrap();
        assert_eq!(index["artifacts"][0]["expires_at"], lapse);
        assert!(fx.served_at(&fx.task.destination, path.as_str(), t_epoch(lapse - 1)));
        assert!(!fx.served_at(&fx.task.destination, path.as_str(), t_epoch(lapse)));
    }

    #[test]
    fn an_answer_over_the_content_cap_is_cut_and_goes_out_whole_as_summary_md() {
        let fx = Fixture::new("publish-summary-inline");
        let answer = "word ".repeat(1_000);

        let reply = fx.reply(&answer);

        assert_eq!(reply.content.chars().count(), PEER_CONTENT_MAX_CHARS - 1);
        assert!(answer.starts_with(&reply.content));
        assert_eq!(files(&reply), [(SUMMARY_NAME, true, None)]);
        assert_eq!(inline_bytes(&reply, SUMMARY_NAME), answer.as_bytes());
        assert!(!fx.area.session_dir().join(SUMMARY_NAME).exists());
        assert_eq!(fx.reply(&answer), reply);
    }

    #[test]
    fn an_answer_cut_at_the_content_cap_keeps_exactly_its_first_chars() {
        let fx = Fixture::new("publish-summary-cut-exact");
        let answer = "x".repeat(5_000);

        let reply = fx.reply(&answer);

        let head: String = answer.chars().take(PEER_CONTENT_MAX_CHARS).collect();
        assert_eq!(reply.content, head);
        assert_eq!(files(&reply), [(SUMMARY_NAME, true, None)]);
        assert_eq!(inline_bytes(&reply, SUMMARY_NAME), answer.as_bytes());
    }

    #[test]
    fn a_summary_over_the_inline_cap_is_written_to_the_session_and_granted() {
        let mut fx = Fixture::new("publish-summary-file");
        fx.fetch.inline_max_bytes = 4_096;
        let answer = "word ".repeat(2_000);

        let reply = fx.reply(&answer);
        let again = fx.reply(&answer);

        let summary = fx.area.session_dir().join(SUMMARY_NAME);
        assert_eq!(fs::read(&summary).unwrap(), answer.as_bytes());
        let path = fx
            .area
            .share_path(&WirePath::parse(SUMMARY_NAME).unwrap())
            .unwrap();
        assert_eq!(files(&reply), [(SUMMARY_NAME, false, Some(path.as_str()))]);
        assert_eq!(again, reply);
        assert_eq!(fs::read_dir(fx.area.session_dir()).unwrap().count(), 1);
        assert!(fx.served(&fx.task.destination, path.as_str()));
    }

    #[test]
    fn a_summary_written_by_an_earlier_try_is_reused_and_sent_once() {
        let mut fx = Fixture::new("publish-summary-retry");
        fx.fetch.inline_max_bytes = 4_096;
        fx.outputs = vec!["*.md".to_string()];
        let answer = "word ".repeat(2_000);
        fx.write(SUMMARY_NAME, answer.as_bytes());

        let reply = fx.reply(&answer);

        let path = fx
            .area
            .share_path(&WirePath::parse(SUMMARY_NAME).unwrap())
            .unwrap();
        assert_eq!(files(&reply), [(SUMMARY_NAME, false, Some(path.as_str()))]);
        assert_eq!(fs::read_dir(fx.area.session_dir()).unwrap().count(), 1);
        assert_eq!(fx.grants.list().unwrap().len(), 1);
    }

    #[test]
    fn a_summary_md_the_run_wrote_is_kept_and_the_answer_goes_under_the_task_id() {
        let mut fx = Fixture::new("publish-summary-taken");
        fx.outputs = vec!["*.md".to_string()];
        fx.write(SUMMARY_NAME, b"the run's own summary");
        let answer = "word ".repeat(1_000);

        let reply = fx.reply(&answer);

        let ours = format!("summary-{TASK}.md");
        assert_eq!(
            files(&reply),
            [(ours.as_str(), true, None), (SUMMARY_NAME, true, None)]
        );
        assert_eq!(inline_bytes(&reply, &ours), answer.as_bytes());
        assert_eq!(inline_bytes(&reply, SUMMARY_NAME), b"the run's own summary");
        assert_eq!(
            fs::read(fx.area.session_dir().join(SUMMARY_NAME)).unwrap(),
            b"the run's own summary"
        );
    }

    #[test]
    fn files_past_the_last_part_are_named_in_the_content() {
        let fx = Fixture::new("publish-listed");
        for n in 0..10 {
            fx.write(&format!("out/f{n}.txt"), b"x");
        }

        let reply = fx.reply(ANSWER);

        let listed: Vec<String> = ["out/f8.txt", "out/f9.txt"]
            .iter()
            .map(|name| {
                let path = fx.area.share_path(&WirePath::parse(name).unwrap()).unwrap();
                path.as_str().to_string()
            })
            .collect();
        assert_eq!(reply.parts.len(), 8);
        assert_eq!(
            reply.content,
            format!(
                "{ANSWER} More files are ready to fetch by path: {}, {}",
                listed[0], listed[1]
            )
        );
        assert!(fx.served(&fx.task.destination, &listed[1]));
        assert_eq!(fx.reply(ANSWER), reply);
    }

    #[test]
    fn outputs_past_the_content_listing_are_all_named_in_a_manifest_the_content_names() {
        let mut fx = Fixture::new("publish-manifest");
        fx.worker.artifact_grant_uses = 2;
        let names: Vec<String> = (0..80).map(|n| format!("out/f{n:03}.txt")).collect();
        for name in &names {
            fx.write(name, b"x");
        }

        let reply = fx.reply(ANSWER);

        let share = |name: &str| {
            let path = fx.area.share_path(&WirePath::parse(name).unwrap()).unwrap();
            path.as_str().to_string()
        };
        let manifest_name = format!("artifacts-{TASK}.txt");
        let manifest = format!("{}/{manifest_name}", fx.task.requester);
        let bytes = fs::read(fx.area.identity_root().join(&manifest_name)).unwrap();
        let lines = String::from_utf8(bytes.clone()).unwrap();
        let in_manifest: Vec<&str> = lines.lines().collect();
        let expected: Vec<String> = names[7..].iter().map(|name| share(name)).collect();
        assert_eq!(in_manifest, expected);
        assert_eq!(
            reply.content,
            format!(
                "{ANSWER} {} more files are listed by path in {manifest}.",
                in_manifest.len()
            )
        );
        let parts = files(&reply);
        assert_eq!(parts.len(), 8);
        assert_eq!(parts[7], (manifest_name.as_str(), true, None));
        assert_eq!(inline_bytes(&reply, &manifest_name), bytes);
        let granted = fx.grants.list().unwrap();
        assert_eq!(granted.len(), in_manifest.len() + 1);
        assert!(granted.iter().all(|grant| grant.paths[0].uses == 2));
        assert!(fx.served(&fx.task.destination, &manifest));
        assert!(fx.served(&fx.task.destination, in_manifest[0]));
        assert_eq!(fx.reply(ANSWER), reply);
    }

    #[test]
    fn a_long_answer_is_cut_so_the_manifest_path_and_count_fit() {
        let fx = Fixture::new("publish-manifest-cut");
        for n in 0..80 {
            fx.write(&format!("out/f{n:03}.txt"), b"x");
        }
        let answer = "word ".repeat(1_000);

        let reply = fx.reply(&answer);

        let manifest = format!("{}/artifacts-{TASK}.txt", fx.task.requester);
        let sentence = format!(" 74 more files are listed by path in {manifest}.");
        assert!(reply.content.ends_with(&sentence), "{}", reply.content);
        assert!(reply.content.chars().count() <= PEER_CONTENT_MAX_CHARS);
        let head = reply.content.strip_suffix(&sentence).unwrap();
        assert!(!head.is_empty() && answer.starts_with(head));
        assert_eq!(files(&reply)[0], (SUMMARY_NAME, true, None));
        assert_eq!(inline_bytes(&reply, SUMMARY_NAME), answer.as_bytes());
        assert_eq!(fx.reply(&answer), reply);
    }

    #[test]
    fn a_denied_output_is_withheld_and_the_content_says_how_many() {
        let mut fx = Fixture::new("publish-withheld");
        fx.write("out/report.txt", b"all green");
        fx.write("out/server.key", b"secret");
        fx.outputs = vec!["out/report.txt".to_string(), "out/server.key".to_string()];

        let reply = fx.reply(ANSWER);

        assert_eq!(reply.content, format!("{ANSWER} 1 output was withheld."));
        assert_eq!(files(&reply), [("out/report.txt", true, None)]);
        assert!(fx.grants.list().unwrap().is_empty());
        assert_eq!(fx.reply(ANSWER), reply);
    }

    #[test]
    fn a_run_whose_only_output_is_denied_still_says_it_was_withheld() {
        let mut fx = Fixture::new("publish-only-withheld");
        fx.write("out/.env", b"TOKEN=secret");
        fx.outputs = vec!["out/.env".to_string()];

        let reply = fx.reply(ANSWER);

        assert_eq!(reply.content, format!("{ANSWER} 1 output was withheld."));
        assert!(files(&reply).is_empty());
        assert!(fx.grants.list().unwrap().is_empty());
        assert_eq!(fx.reply(ANSWER), reply);
    }

    #[test]
    fn an_output_over_the_serving_limit_is_withheld_and_the_content_says_so() {
        let mut fx = Fixture::new("publish-over-limit");
        fx.fetch.max_bytes = 16;
        fx.write("out/report.txt", b"all green");
        fx.write("out/big.bin", &[b'x'; 17]);

        let reply = fx.reply(ANSWER);

        assert_eq!(reply.content, format!("{ANSWER} 1 output was withheld."));
        assert_eq!(files(&reply), [("out/report.txt", true, None)]);
        assert_eq!(fx.reply(ANSWER), reply);
    }

    #[test]
    fn an_artifact_grant_allows_exactly_the_configured_fetches() {
        let mut fx = Fixture::new("publish-grant-uses");
        fx.worker.artifact_grant_uses = 5;
        fx.fetch.inline_max_bytes = 1;
        fx.write("out/report.txt", b"all green");

        fx.reply(ANSWER);

        let path = fx
            .area
            .share_path(&WirePath::parse("out/report.txt").unwrap())
            .unwrap();
        for fetch in 1..=5 {
            assert!(
                fx.served(&fx.task.destination, path.as_str()),
                "fetch {fetch}"
            );
        }
        assert!(!fx.served(&fx.task.destination, path.as_str()));
    }
}
