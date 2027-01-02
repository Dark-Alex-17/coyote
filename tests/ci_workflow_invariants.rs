//! Structural checks on `.github/workflows/ci.yaml` and `release.yaml`, read as YAML
//! rather than as text: which jobs gate a merge, the order and conditions of the steps
//! that set up and tear down privileged state, the libtest flags CI passes, where the
//! relay smoke installs to, the commands the scripts job and the image smokes run, the
//! image smoke that gates the Docker Hub push, the sbx sign-in and dev kit the boxed
//! worker tests need, and in the `all` job the checkout depth the hygiene diff needs and
//! the bash the relay scenario table runs under on macOS.
//! Comments and step names are free to change: steps are found by what they run and set,
//! and each command check reads only the one step that must carry it. The one display
//! name checked is the `Mesh Interop` job's, which the interop record cites.

mod support;

use std::collections::BTreeSet;

use serde_yaml::{Mapping, Value};

use support::relay_cases::{CASES, Ps1Flags};

/// Jobs that run on every PR but sit outside branch protection.
const INFORMATIONAL_JOBS: [&str; 3] = ["mesh-interop", "image-smoke", "worker-e2e"];

const INTEROP_SETUP: &str = "scripts/mesh-interop/setup.sh";
const NETNS_SETUP: &str = "scripts/mesh-netns/setup.sh";
const NETNS_TEARDOWN: &str = "scripts/mesh-netns/teardown.sh";

const IMAGE_SMOKE: &str = "scripts/image-smoke.sh";

/// Variables pipx and uv read for where a tool install lands.
const INSTALL_DIRS: [&str; 4] = [
    "PIPX_HOME",
    "PIPX_BIN_DIR",
    "UV_TOOL_DIR",
    "UV_TOOL_BIN_DIR",
];

/// The parsed workflow, or `None` in a tree without `.github`: Cargo.toml excludes it
/// from the published crate, whose tests must not panic over a file it never had.
fn workflow(file: &str) -> Option<Value> {
    if !support::repo::root().join(".github").is_dir() {
        eprintln!("skipping: .github is not part of this source tree");
        return None;
    }
    let text = support::repo::read(&format!(".github/workflows/{file}"));
    Some(serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{file} parses as YAML: {e}")))
}

/// The skip in `workflow` is for the packaged crate, which ships without `.github`. In a
/// git checkout both workflows must be present, or every check here would pass vacuously.
#[test]
fn a_checkout_has_the_workflows_these_checks_read() {
    let root = support::repo::root();
    if !root.join(".git").exists() {
        eprintln!("skipping: not a git checkout");
        return;
    }
    for file in ["ci.yaml", "release.yaml"] {
        let path = root.join(".github").join("workflows").join(file);
        assert!(
            path.is_file(),
            "{} is missing from a git checkout; the workflow checks would skip instead of run",
            path.display()
        );
    }
}

fn jobs<'a>(workflow: &'a Value, file: &str) -> &'a Mapping {
    workflow["jobs"]
        .as_mapping()
        .unwrap_or_else(|| panic!("{file} has a `jobs` map"))
}

fn job<'a>(workflow: &'a Value, file: &str, name: &str) -> &'a Value {
    let job = &workflow["jobs"][name];
    assert!(!job.is_null(), "{file} has no `{name}` job");
    job
}

fn steps(job: &Value) -> &[Value] {
    job["steps"].as_sequence().map_or(&[], Vec::as_slice)
}

fn run(step: &Value) -> &str {
    step["run"].as_str().unwrap_or("")
}

fn step_name(step: &Value) -> &str {
    step["name"].as_str().unwrap_or("?")
}

/// A string field of a step that a check depends on; a missing one fails here rather
/// than letting the check pass against an empty string.
fn field<'a>(step: &'a Value, key: &str) -> &'a str {
    step[key]
        .as_str()
        .unwrap_or_else(|| panic!("the step {:?} has no `{key}`", step_name(step)))
}

fn assert_runs(step: &Value, needle: &str, why: &str) {
    assert!(
        field(step, "run").contains(needle),
        "the step {:?} must run {needle:?}: {why}",
        step_name(step)
    );
}

fn is_powershell(step: &Value) -> bool {
    matches!(step["shell"].as_str(), Some("pwsh" | "powershell"))
}

fn only_position(steps: &[Value], what: &str, matches: impl Fn(&Value) -> bool) -> usize {
    let found: Vec<usize> = (0..steps.len()).filter(|&i| matches(&steps[i])).collect();
    match found[..] {
        [one] => one,
        _ => panic!("expected exactly one step {what}, found {}", found.len()),
    }
}

fn only_step<'a>(steps: &'a [Value], what: &str, matches: impl Fn(&Value) -> bool) -> &'a Value {
    &steps[only_position(steps, what, matches)]
}

/// The Unix relay smoke: the step that points PIPX_HOME somewhere and drives mesh-relay.sh.
fn unix_smoke(steps: &[Value]) -> usize {
    only_position(
        steps,
        "setting PIPX_HOME and running mesh-relay.sh",
        |step| !step["env"]["PIPX_HOME"].is_null() && run(step).contains("mesh-relay.sh"),
    )
}

/// The Windows relay smoke: the PowerShell step that points PIPX_HOME somewhere and
/// drives mesh-relay.ps1.
fn windows_smoke(steps: &[Value]) -> usize {
    only_position(
        steps,
        "setting PIPX_HOME and running mesh-relay.ps1 under PowerShell",
        |step| {
            !step["env"]["PIPX_HOME"].is_null()
                && is_powershell(step)
                && run(step).contains("mesh-relay.ps1")
        },
    )
}

fn needs(job: &Value) -> Vec<&str> {
    match &job["needs"] {
        Value::String(one) => vec![one.as_str()],
        Value::Sequence(many) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn position(steps: &[Value], what: &str, matches: impl Fn(&Value) -> bool) -> usize {
    steps
        .iter()
        .position(matches)
        .unwrap_or_else(|| panic!("no step {what}"))
}

/// A `docker build` command line from a step's `run`.
struct DockerBuild<'a> {
    tag: &'a str,
    context: &'a str,
    build_args: Vec<&'a str>,
}

fn docker_builds(steps: &[Value]) -> Vec<DockerBuild<'_>> {
    steps
        .iter()
        .flat_map(|step| run(step).lines())
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            if !words.starts_with(&["docker", "build"]) {
                return None;
            }
            let after = |flag: &str| -> Vec<&str> {
                words
                    .windows(2)
                    .filter(|pair| pair[0] == flag)
                    .map(|pair| pair[1])
                    .collect()
            };
            let tag = *after("-t").first()?;
            Some(DockerBuild {
                tag,
                context: words.last()?,
                build_args: after("--build-arg"),
            })
        })
        .collect()
}

/// The image an `image-smoke.sh` command line runs.
fn smoked_image(step: &Value) -> &str {
    let line = run(step)
        .lines()
        .find(|line| line.contains(IMAGE_SMOKE))
        .unwrap_or_else(|| panic!("the step {:?} does not run {IMAGE_SMOKE}", step_name(step)));
    let words: Vec<&str> = line.split_whitespace().collect();
    words
        .windows(2)
        .find(|pair| pair[0] == IMAGE_SMOKE)
        .map(|pair| pair[1])
        .unwrap_or_else(|| panic!("nothing follows {IMAGE_SMOKE} in: {line}"))
}

/// Being outside `needs` is all that makes a job informational. It must not also be
/// `continue-on-error`, on the job or on any step, or a red suite would vanish into a
/// green run and a green README badge.
#[test]
fn informational_jobs_are_not_continue_on_error() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    for name in INFORMATIONAL_JOBS {
        let job = job(&ci, "ci.yaml", name);
        assert!(
            job["continue-on-error"].is_null(),
            "the `{name}` job must not be continue-on-error: a red run has to show as a red job"
        );
        for step in steps(job) {
            assert!(
                step["continue-on-error"].is_null(),
                "the `{name}` step {:?} must not be continue-on-error: a red step has to fail the job",
                step_name(step)
            );
        }
    }
}

/// An informational job is a prerequisite of nothing, the `All` gate included, so a red
/// run never blocks a merge.
#[test]
fn informational_jobs_are_in_no_jobs_needs() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    assert!(
        !ci["jobs"]["all"].is_null(),
        "ci.yaml has no `all` job, the gate the informational jobs must stay out of"
    );
    for (name, other) in jobs(&ci, "ci.yaml") {
        let name = name.as_str().unwrap_or("?");
        for informational in INFORMATIONAL_JOBS {
            assert!(
                !needs(other).contains(&informational),
                "the `{name}` job lists `{informational}` in its needs, which puts an informational job in front of a gate"
            );
        }
    }
}

/// An informational job waits for nothing: a `needs` would serialise it behind a gate
/// and skip it whenever that gate fails. It runs on the Linux runner (the interop
/// namespaces and the image build both need it) and carries its own timeout, so a hung
/// run does not hold a runner for the six-hour default.
#[test]
fn informational_jobs_wait_for_nothing_and_run_under_a_timeout() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    for name in INFORMATIONAL_JOBS {
        let job = job(&ci, "ci.yaml", name);
        assert!(
            needs(job).is_empty(),
            "the `{name}` job is informational and runs beside the other jobs, not after them"
        );
        assert_eq!(
            job["runs-on"].as_str(),
            Some("ubuntu-latest"),
            "the `{name}` job runs on the Linux runner"
        );
        assert!(
            job["timeout-minutes"].as_u64().is_some_and(|m| m > 0),
            "the `{name}` job must set a positive timeout-minutes: {:?}",
            job["timeout-minutes"]
        );
    }
}

/// The image smoke is the only ci.yaml job that uses GITHUB_TOKEN, and only to read the
/// latest release, so widening its scope must show up here.
#[test]
fn the_image_smoke_token_only_reads_contents() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let permissions = job(&ci, "ci.yaml", "image-smoke")["permissions"]
        .as_mapping()
        .expect("the image-smoke job declares a `permissions` map");
    let expected: Mapping = serde_yaml::from_str("contents: read").expect("literal parses");
    assert_eq!(
        permissions, &expected,
        "the image-smoke token must be exactly `contents: read`"
    );
}

/// The sbx jobs hold the Docker secrets, so a job without its own `permissions` must not
/// fall back to the repository's default token scope.
#[test]
fn every_ci_token_defaults_to_reading_contents() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let permissions = ci["permissions"]
        .as_mapping()
        .expect("ci.yaml declares a top-level `permissions` map");
    let expected: Mapping = serde_yaml::from_str("contents: read").expect("literal parses");
    assert_eq!(
        permissions, &expected,
        "ci.yaml's top-level token must be exactly `contents: read`"
    );
}

/// `scripts/mesh-interop/README.md` defers the Linux rows of its verification record to
/// the CI job by this name.
#[test]
fn the_interop_job_keeps_the_name_the_interop_record_defers_to() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    assert_eq!(
        job(&ci, "ci.yaml", "mesh-interop")["name"].as_str(),
        Some("Mesh Interop"),
        "the interop record names the `Mesh Interop` CI job; renaming it leaves the record pointing at nothing"
    );
}

/// The network namespaces are created as root and outlive the job's processes, so every
/// step that removes them runs as root and runs whatever the steps before it did.
#[test]
fn netns_teardown_runs_under_sudo_whatever_the_outcome() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let mut found = 0;
    for (name, job) in jobs(&ci, "ci.yaml") {
        let name = name.as_str().unwrap_or("?");
        for step in steps(job)
            .iter()
            .filter(|step| run(step).contains(NETNS_TEARDOWN))
        {
            found += 1;
            assert_eq!(
                step["if"].as_str().map(str::trim),
                Some("always()"),
                "the `{name}` step {:?} must remove the namespaces even when an earlier step failed",
                step_name(step)
            );
            assert!(
                run(step).trim_start().starts_with("sudo "),
                "the `{name}` step {:?} removes the namespaces, which needs root: {:?}",
                step_name(step),
                run(step)
            );
        }
    }
    assert!(found > 0, "no ci.yaml step runs {NETNS_TEARDOWN}");
}

/// A job that creates the namespaces also removes them; the teardown checks above only
/// see jobs that already have a teardown step.
#[test]
fn every_job_that_creates_namespaces_removes_them() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let mut found = 0;
    for (name, job) in jobs(&ci, "ci.yaml") {
        let name = name.as_str().unwrap_or("?");
        let steps = steps(job);
        if !steps.iter().any(|step| run(step).contains(NETNS_SETUP)) {
            continue;
        }
        found += 1;
        assert!(
            steps.iter().any(|step| run(step).contains(NETNS_TEARDOWN)),
            "the `{name}` job runs {NETNS_SETUP} but never {NETNS_TEARDOWN}"
        );
    }
    assert!(found > 0, "no ci.yaml job runs {NETNS_SETUP}");
}

/// The interop job on Linux: the clock starts, the reference is prepared, the namespaces
/// are created as root, the conformance suite runs with the interop tests switched on and
/// un-ignored, the namespaces are removed, and the wall-clock lands in the step summary
/// whatever the suite did.
#[test]
fn the_interop_job_runs_the_suite_between_setup_and_teardown() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let job = job(&ci, "ci.yaml", "mesh-interop");
    assert_eq!(
        job["runs-on"].as_str(),
        Some("ubuntu-latest"),
        "the Python reference harness and the network namespaces are Linux-only"
    );

    let steps = steps(job);
    let setup = position(steps, &format!("runs {INTEROP_SETUP}"), |step| {
        run(step).contains(INTEROP_SETUP)
    });
    let namespaces = position(steps, &format!("runs {NETNS_SETUP}"), |step| {
        run(step).contains(NETNS_SETUP)
    });
    let test = position(steps, "runs the conformance suite", |step| {
        run(step).contains("cargo test") && run(step).contains("mesh::conformance")
    });
    let teardown = position(steps, "removes the namespaces", |step| {
        run(step).contains(NETNS_TEARDOWN)
    });
    assert!(
        run(&steps[namespaces]).trim_start().starts_with("sudo "),
        "creating the namespaces needs root: {:?}",
        run(&steps[namespaces])
    );
    assert!(
        setup < namespaces && namespaces < test && test < teardown,
        "the reference is prepared, then the namespaces created, then the suite run, then the namespaces removed"
    );

    let command = run(&steps[test]);
    let words: Vec<&str> = command.split_whitespace().collect();
    for word in [
        "COYOTE_MESH_INTEROP=1",
        "mesh::conformance",
        "--include-ignored",
    ] {
        assert!(
            words.contains(&word),
            "the suite step must pass {word}, or the interop tests stay off or ignored: {command}"
        );
    }
    assert!(
        !words.contains(&"--ignored"),
        "`--ignored` would skip every test the other jobs run, and libtest rejects it beside --include-ignored: {command}"
    );

    let summary = position(steps, "writes the wall-clock to the step summary", |step| {
        run(step).contains("GITHUB_STEP_SUMMARY") && run(step).contains("end=")
    });
    assert!(summary > test, "the wall-clock is recorded after the suite");
    assert_eq!(
        steps[summary]["if"].as_str().map(str::trim),
        Some("always()"),
        "the wall-clock step runs even when the suite fails"
    );
    assert!(
        run(&steps[summary]).contains("date +%s"),
        "the summary step reads the clock"
    );
    assert!(
        steps[..setup]
            .iter()
            .any(|step| run(step).contains("date +%s") && run(step).contains("GITHUB_ENV")),
        "the clock starts before the reference is prepared, so the recorded wall-clock covers it too"
    );
}

/// The worker suite skips without rnsd, so its job installs rnsd at the version the
/// Dockerfile pins before the suite runs, and runs the suite with
/// `COYOTE_TEST_REQUIRE_RNSD` set so a missing rnsd fails it rather than skipping it.
#[test]
fn the_worker_e2e_job_runs_the_suite_on_the_pinned_rnsd_it_installs() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let pin = support::repo::read("Dockerfile")
        .lines()
        .find_map(|line| line.strip_prefix("ARG RNS_VERSION="))
        .map(str::to_string)
        .expect("the Dockerfile pins ARG RNS_VERSION");
    let steps = steps(job(&ci, "ci.yaml", "worker-e2e"));
    let install = position(steps, "installs rns", |step| {
        run(step).contains("pip install rns")
    });
    assert_runs(
        &steps[install],
        &format!("pip install rns=={pin}"),
        "the worker suite runs on the rnsd the Dockerfile ships",
    );
    let suite = only_position(steps, "running the worker suite", |step| {
        run(step).contains("cargo test") && run(step).contains("--test worker_task_e2e")
    });
    assert!(install < suite, "rnsd is installed before the suite runs");
    assert_eq!(
        steps[suite]["env"]["COYOTE_TEST_REQUIRE_RNSD"].as_str(),
        Some("1"),
        "without COYOTE_TEST_REQUIRE_RNSD the suite skips silently when rnsd is missing"
    );
}

/// Whether `step` runs only when the job has the Docker secrets sbx signs in with.
fn needs_sbx_secrets(step: &Value) -> bool {
    step["if"]
        .as_str()
        .is_some_and(|condition| condition.contains("env.SBX_SECRETS == 'true'"))
}

/// A job that signs in to sbx learns from its own env whether it has the Docker secrets,
/// signs in only when it does, and otherwise says in the step summary why the boxed
/// tests did not run. Returns the job's steps.
fn sbx_job<'a>(ci: &'a Value, name: &str) -> &'a [Value] {
    let job = job(ci, "ci.yaml", name);
    let secrets = job["env"]["SBX_SECRETS"].as_str().unwrap_or("");
    for secret in ["secrets.DOCKER_USERNAME", "secrets.DOCKER_PASSWORD"] {
        assert!(
            secrets.contains(secret),
            "the `{name}` job's SBX_SECRETS must read {secret}: {secrets:?}"
        );
    }
    let steps = steps(job);
    let login = only_step(steps, "signing in to sbx", |step| {
        run(step).contains("sbx login")
    });
    assert!(
        needs_sbx_secrets(login),
        "the `{name}` job signs in to sbx only with the secrets"
    );
    let skipped = only_step(steps, "saying why without the secrets", |step| {
        step["if"]
            .as_str()
            .is_some_and(|condition| condition.contains("env.SBX_SECRETS != 'true'"))
    });
    assert_runs(
        skipped,
        "GITHUB_STEP_SUMMARY",
        "a run without the secrets says in its summary why the boxed tests did not run",
    );
    assert_runs(
        skipped,
        "::notice::",
        "a run without the secrets says on the run page why the boxed tests did not run",
    );
    let install = only_step(steps, "installing sbx", |step| {
        run(step).contains("docker-sbx")
    });
    assert!(
        needs_sbx_secrets(install),
        "the `{name}` job installs sbx only with the secrets"
    );
    for (needle, why) in [
        (
            "apt-get install -y 'docker-sbx=0.57.*'",
            "sbx is pinned to the version the boxed tests were proven on",
        ),
        (
            "gpg --show-keys --with-colons",
            "the downloaded apt key is checked before apt trusts it",
        ),
        (
            "9DC858229FC7DD38854AE2D88D81803C0EBFCD88",
            "the apt key must be Docker's published release key",
        ),
        (
            "signed-by=/etc/apt/keyrings/docker.gpg] https://download.docker.com/linux/ubuntu",
            "apt trusts only the checked key, and only for Docker's repo",
        ),
    ] {
        assert_runs(install, needle, why);
    }
    assert!(
        !run(install).contains("get.docker.com"),
        "the `{name}` job sets up Docker's apt repo itself rather than running a fetched script"
    );
    steps
}

/// The kit step builds the dev kit from a debug build of the tree the tests start, so the
/// box and the host speak the same run protocol, with its assets embedded, since the box
/// lacks the checkout a plain debug build reads them from, and builds its image once
/// through a throwaway box, so a test's box does not wait out a cold image build.
fn kit_step(steps: &[Value], name: &str) -> usize {
    let kit = only_position(steps, "building the dev kit", |step| {
        run(step).contains("sbx-dev-kit/kit/coyote")
    });
    assert!(
        needs_sbx_secrets(&steps[kit]),
        "the `{name}` job builds the dev kit only with the secrets"
    );
    assert_runs(
        &steps[kit],
        "cargo build --locked --bin coyote --features rust-embed/debug-embed",
        "the box binary embeds its assets instead of reading the host's checkout",
    );
    assert_runs(
        &steps[kit],
        "objcopy --strip-debug target/debug/coyote",
        "the box runs the debug binary the tests start",
    );
    assert_runs(
        &steps[kit],
        "timeout 1500 sbx create --name coyote-kit-warm \"$kit\"",
        "the kit image is built before the tests create their boxes",
    );
    assert_runs(
        &steps[kit],
        "sbx rm -f coyote-kit-warm",
        "the warming box is removed once the image is built",
    );
    kit
}

/// The worker suite starts every worker on a boxed profile and the worker-run suite
/// launches its runs in a box, so with the secrets the job builds the kit and runs each
/// suite with `COYOTE_TEST_REQUIRE_SBX` set and the kit named; without them it runs
/// nothing.
#[test]
fn the_worker_e2e_job_runs_the_suite_on_a_signed_in_sbx() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = sbx_job(&ci, "worker-e2e");
    let kit = kit_step(steps, "worker-e2e");
    for test in ["worker_task_e2e", "worker_run_binary"] {
        let suite = only_position(steps, &format!("running {test}"), |step| {
            run(step).contains("cargo test") && run(step).contains(&format!("--test {test}"))
        });
        assert!(kit < suite, "the dev kit is built before {test} runs");
        assert!(
            needs_sbx_secrets(&steps[suite]),
            "without the secrets {test} would only skip, so it does not run"
        );
        let env = &steps[suite]["env"];
        assert_eq!(
            env["COYOTE_TEST_REQUIRE_SBX"].as_str(),
            Some("1"),
            "without COYOTE_TEST_REQUIRE_SBX {test} skips silently when sbx is missing"
        );
        assert!(
            env["COYOTE_SANDBOX_KIT"]
                .as_str()
                .is_some_and(|kit| kit.ends_with("target/sbx-dev-kit/kit/coyote")),
            "{test} is pointed at the dev kit the job built: {:?}",
            env["COYOTE_SANDBOX_KIT"]
        );
    }
}

/// The interop suite runs with or without the secrets; only with them does the kit step
/// hand the suite the kit and `COYOTE_TEST_REQUIRE_SBX`, so a fork's run skips the boxed
/// worker round trip instead of failing it.
#[test]
fn the_interop_job_requires_sbx_only_with_the_secrets() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = sbx_job(&ci, "mesh-interop");
    let kit = kit_step(steps, "mesh-interop");
    for line in [
        "COYOTE_SANDBOX_KIT=$kit\" >> \"$GITHUB_ENV\"",
        "COYOTE_TEST_REQUIRE_SBX=1\" >> \"$GITHUB_ENV\"",
    ] {
        assert_runs(
            &steps[kit],
            line,
            "the suite gets the kit and the requirement only from a run that built the kit",
        );
    }
    let suite = only_position(steps, "running the conformance suite", |step| {
        run(step).contains("cargo test") && run(step).contains("mesh::conformance")
    });
    assert!(kit < suite, "the dev kit is built before the suite runs");
    assert!(
        steps[suite]["if"].is_null(),
        "the conformance suite runs without the secrets too"
    );
    assert!(
        steps[suite]["env"]["COYOTE_TEST_REQUIRE_SBX"].is_null(),
        "a requirement on the suite step would fail a run that has no sbx"
    );
}

/// `gh workflow run CI --ref <branch>` needs the manual trigger.
#[test]
fn ci_can_be_started_by_hand() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    assert!(
        ci["on"]
            .as_mapping()
            .is_some_and(|on| on.contains_key("workflow_dispatch")),
        "ci.yaml has no workflow_dispatch trigger: {:?}",
        ci["on"]
    );
}

/// `--include-ignored` is a libtest flag: before `--` cargo reads it as its own and fails.
/// libtest also rejects it together with `--ignored`.
#[test]
fn include_ignored_follows_the_double_dash() {
    let mut found = 0;
    for file in ["ci.yaml", "release.yaml"] {
        let Some(workflow) = workflow(file) else {
            return;
        };
        for (name, job) in jobs(&workflow, file) {
            let name = name.as_str().unwrap_or("?");
            for line in steps(job).iter().flat_map(|step| run(step).lines()) {
                let words: Vec<&str> = line.split_whitespace().collect();
                let Some(flag) = words.iter().position(|w| *w == "--include-ignored") else {
                    continue;
                };
                found += 1;
                assert!(
                    words[..flag].contains(&"--"),
                    "{file} `{name}`: --include-ignored must follow `--`: {line}"
                );
                assert!(
                    !words.contains(&"--ignored"),
                    "{file} `{name}`: libtest rejects --ignored together with --include-ignored: {line}"
                );
            }
        }
    }
    assert!(found > 0, "no workflow step passes --include-ignored");
}

/// The GHA cache is repository-scoped and the image is several gigabytes: a layer cache
/// of it would evict the rust-cache entries the `All` matrix depends on. ci.yaml builds
/// with a plain `docker build`, so its `run` is checked as well as any `with`.
#[test]
fn image_builds_export_no_layer_cache() {
    for (file, name) in [
        ("ci.yaml", "image-smoke"),
        ("release.yaml", "publish-sandbox-image"),
    ] {
        let Some(workflow) = workflow(file) else {
            return;
        };
        for step in steps(job(&workflow, file, name)) {
            assert!(
                step["with"]["cache-to"].is_null() && !run(step).contains("cache-to"),
                "{file} `{name}` step {:?} exports a layer cache",
                step_name(step)
            );
        }
    }
}

/// The CI image smoke runs the image the job just built, not whatever an earlier run
/// left under another tag.
#[test]
fn the_ci_image_smoke_runs_the_image_it_built() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "image-smoke"));
    let smoke = position(steps, &format!("runs {IMAGE_SMOKE}"), |step| {
        run(step).contains(IMAGE_SMOKE)
    });
    let image = smoked_image(&steps[smoke]);
    let builds = docker_builds(&steps[..smoke]);
    assert!(
        builds.iter().any(|b| b.tag == image && b.context == "."),
        "the smoke runs {image}, which no earlier `docker build ... -t {image} .` produces"
    );
}

/// The Dockerfile downloads the coyote release named by COYOTE_VERSION, and the latest
/// release is the only one a PR build can download. So the CI smoke resolves that
/// release with the job's token before the build, and the build passes it in.
#[test]
fn the_ci_image_smoke_builds_the_latest_release() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "image-smoke"));
    let resolve = only_position(steps, "running `gh release view`", |step| {
        run(step).contains("gh release view")
    });
    let step = &steps[resolve];
    assert_runs(
        step,
        "gh release view --json tagName -q .tagName | sed 's/^v//'",
        "the Dockerfile prefixes the `v` itself, so the build-arg is the bare version",
    );
    assert!(
        field(step, "run")
            .lines()
            .any(|line| line.contains("coyote_version=") && line.contains("$GITHUB_ENV")),
        "the step {:?} must export coyote_version through GITHUB_ENV for the build step",
        step_name(step)
    );
    assert_eq!(
        step["env"]["GH_TOKEN"].as_str(),
        Some("${{ github.token }}"),
        "`gh` reads the release with the job's read-only token"
    );

    let build = position(steps, "running `docker build ... .`", |step| {
        docker_builds(std::slice::from_ref(step))
            .iter()
            .any(|b| b.context == ".")
    });
    assert!(
        resolve < build,
        "the release is resolved before the image build that needs it"
    );
    assert!(
        docker_builds(std::slice::from_ref(&steps[build]))
            .iter()
            .any(|b| b.context == "."
                && b.build_args.contains(&"COYOTE_VERSION=\"$coyote_version\"")),
        "the image build {:?} must pass --build-arg COYOTE_VERSION=\"$coyote_version\"",
        step_name(&steps[build])
    );
}

/// The release smokes a host-arch build of the image before the multi-platform push, so a
/// broken rnsd layer or entrypoint never reaches Docker Hub. The smoked build is loaded,
/// never pushed, takes the release version as the push does, is the image the smoke
/// runs, and a failed smoke fails the job. The push step then really pushes, to the
/// `latest` tag and the release's own tag.
#[test]
fn the_release_smokes_the_image_before_the_push() {
    let Some(release) = workflow("release.yaml") else {
        return;
    };
    let job = job(&release, "release.yaml", "publish-sandbox-image");
    assert!(
        job["continue-on-error"].is_null(),
        "a failed smoke must fail the release, not be noted and pushed anyway"
    );
    let steps = steps(job);
    for step in steps {
        assert!(
            step["continue-on-error"].is_null(),
            "the step {:?} must not be continue-on-error: the push would run past a failed smoke",
            step_name(step)
        );
    }

    let smoke = position(steps, &format!("runs {IMAGE_SMOKE}"), |step| {
        run(step).contains(IMAGE_SMOKE)
    });
    let push = position(steps, "pushes for linux/arm64", |step| {
        step["with"]["platforms"]
            .as_str()
            .is_some_and(|platforms| platforms.contains("linux/arm64"))
    });
    assert!(
        smoke < push,
        "the smoke must precede the multi-platform push: a smoke after the push guards nothing"
    );

    let builds: Vec<&Value> = steps[..smoke]
        .iter()
        .filter(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|uses| uses.starts_with("docker/build-push-action"))
        })
        .collect();
    assert!(
        !builds.is_empty(),
        "the image is built with docker/build-push-action before the smoke"
    );
    for build in builds.iter().copied().chain([&steps[push]]) {
        assert!(
            build["with"]["build-args"]
                .as_str()
                .is_some_and(|args| args.contains("COYOTE_VERSION=${{ env.version }}")),
            "the build {:?} must pass build-args COYOTE_VERSION=${{{{ env.version }}}}, or it \
             bakes in a coyote other than the one this release publishes: {:?}",
            step_name(build),
            build["with"]["build-args"]
        );
    }
    for build in &builds {
        let with = &build["with"];
        assert_eq!(
            with["push"],
            Value::Bool(false),
            "the smoke build {:?} must not push: only the smoked image may reach Docker Hub",
            step_name(build)
        );
        assert_eq!(
            with["load"],
            Value::Bool(true),
            "the smoke build {:?} must be loaded into the daemon, or the smoke runs a stale image",
            step_name(build)
        );
        assert_eq!(
            with["platforms"].as_str(),
            Some("linux/amd64"),
            "the smoke build {:?} is host-arch only, so the smoke never executes under QEMU",
            step_name(build)
        );
        assert_eq!(
            with["build-args"],
            steps[push]["with"]["build-args"],
            "the smoke build {:?} and the push take the same build-args, so the smoked image is the pushed image",
            step_name(build)
        );
    }

    let image = smoked_image(&steps[smoke]);
    assert!(
        builds
            .iter()
            .any(|build| build["with"]["tags"].as_str() == Some(image)),
        "the smoke runs {image}, which is not the tag of the smoke build"
    );

    let with = &steps[push]["with"];
    assert!(
        match &with["push"] {
            Value::Bool(push) => *push,
            Value::String(expr) => expr.contains("env.ACT != 'true'"),
            _ => false,
        },
        "the push step must push, outside local `act` runs only: {:?}",
        with["push"]
    );
    let tags: BTreeSet<&str> = with["tags"]
        .as_str()
        .unwrap_or("")
        .split([',', '\n'])
        .map(str::trim)
        .collect();
    for tag in [
        "darkalex17/coyote:latest",
        "darkalex17/coyote:v${{ env.version }}",
    ] {
        assert!(
            tags.contains(tag),
            "the push step must publish {tag}: {tags:?}"
        );
    }
}

/// The dependency gate's error tells a contributor where the dependency policy lives, and
/// that anchor has to resolve to a heading in CONTRIBUTING.md.
#[test]
fn the_merge_gate_error_links_a_contributing_heading_that_exists() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let gate = steps(job(&ci, "ci.yaml", "merge-gates"))
        .iter()
        .find(|step| run(step).contains("cargo metadata") && run(step).contains("git+"))
        .expect("a merge-gates step checks `cargo metadata` for git+ sources");
    assert!(
        run(gate)
            .lines()
            .any(|line| line.contains("::error::")
                && line.contains("CONTRIBUTING.md#dependency-policy")),
        "the dependency gate {:?} must print an ::error:: pointing at CONTRIBUTING.md#dependency-policy",
        step_name(gate)
    );
    let contributing = support::repo::read("CONTRIBUTING.md");
    assert!(
        contributing
            .lines()
            .any(|line| line.trim_end() == "## Dependency policy"),
        "CONTRIBUTING.md must keep the `## Dependency policy` heading the merge gate's error links to"
    );
}

fn all_matrix_runs_on(ci: &Value, runner: &str) -> bool {
    job(ci, "ci.yaml", "all")["strategy"]["matrix"]["os"]
        .as_sequence()
        .expect("the all job has a `strategy.matrix.os` list")
        .iter()
        .any(|entry| entry.as_str() == Some(runner))
}

fn all_test_step(steps: &[Value]) -> usize {
    only_position(
        steps,
        "running the main `cargo nextest run --all`",
        |step| run(step).trim() == "cargo nextest run --all --profile ci -E 'not group(pty)'",
    )
}

/// The relay scenario table in the main test step carries the relay scenarios the Scripts
/// job does not run inline, so on the macOS leg it runs under /bin/bash 3.2, the bash the
/// README one-liner lands in on a Mac. An empty value elsewhere means the PATH bash.
#[test]
fn the_macos_test_leg_runs_the_relay_table_under_bin_bash() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    assert!(
        all_matrix_runs_on(&ci, "macos-latest"),
        "the all matrix lacks macos-latest, the leg that runs the relay table under /bin/bash"
    );
    let steps = steps(job(&ci, "ci.yaml", "all"));
    let test = &steps[all_test_step(steps)];
    assert_eq!(
        test["env"]["COYOTE_TEST_BASH"].as_str(),
        Some("${{ matrix.os == 'macos-latest' && '/bin/bash' || '' }}"),
        "the step {:?} must run the relay scenario table under the macOS /bin/bash 3.2; \
         the Scripts job no longer carries those scenarios inline",
        step_name(test)
    );
}

/// src/hygiene_pins.rs diffs origin/main...HEAD, which needs the full history and the
/// origin/main ref, so the ubuntu leg checks out at depth 0. The `'0'` is quoted because a
/// bare 0 is falsy in a GitHub expression, which would turn `&& 0 || '1'` into a depth of 1.
/// Those checks skip rather than fail without origin/main, so a step between the checkout
/// and the tests fails the leg when the ref is missing.
#[test]
fn the_linux_all_leg_fetches_the_history_the_hygiene_diff_needs() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    assert!(
        all_matrix_runs_on(&ci, "ubuntu-latest"),
        "the all matrix lacks ubuntu-latest, the leg that fetches the full history"
    );
    let steps = steps(job(&ci, "ci.yaml", "all"));
    let checkout = only_position(steps, "using actions/checkout", |step| {
        step["uses"]
            .as_str()
            .is_some_and(|uses| uses.starts_with("actions/checkout@"))
    });
    let depth = steps[checkout]["with"]["fetch-depth"]
        .as_str()
        .expect("the `all` checkout sets `with.fetch-depth` as an expression string");
    assert_eq!(
        depth, "${{ matrix.os == 'ubuntu-latest' && '0' || '1' }}",
        "the ubuntu leg must fetch the full history for src/hygiene_pins.rs's origin/main...HEAD diff; \
         a bare 0 is falsy in a GitHub expression, so `&& 0 ||` always yields the fallback"
    );
    let probe = only_position(steps, "running `git merge-base origin/main HEAD`", |step| {
        run(step).contains("git merge-base origin/main HEAD")
    });
    assert_eq!(
        field(&steps[probe], "if").trim(),
        "matrix.os == 'ubuntu-latest'",
        "the origin/main probe {:?} runs on the leg that fetches the full history",
        step_name(&steps[probe])
    );
    assert_runs(
        &steps[probe],
        "::error::",
        "a missing origin/main must say why the leg failed",
    );
    let test = all_test_step(steps);
    assert!(
        checkout < probe && probe < test,
        "the origin/main probe runs after the checkout and before the main test step, or a \
         missing ref lets the hygiene checks skip silently"
    );
}

/// The relay smoke runs on every runner family the relay supports.
#[test]
fn the_scripts_job_runs_on_every_runner_family() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let os = job(&ci, "ci.yaml", "scripts")["strategy"]["matrix"]["os"]
        .as_sequence()
        .expect("the scripts job has a `strategy.matrix.os` list");
    for runner in ["ubuntu-latest", "macos-latest", "windows-latest"] {
        assert!(
            os.iter().any(|entry| entry.as_str() == Some(runner)),
            "the scripts matrix lacks {runner}: {os:?}"
        );
    }
}

/// The ubuntu image exports PIPX_HOME=/opt/pipx image-wide, so a relay install that is
/// not pointed elsewhere leaks into the runner image. Each install directory is set on
/// exactly the Unix and the Windows smoke step, under the per-run mesh home, and so is
/// the home directory each smoke installs into. The smokes are the steps that set
/// PIPX_HOME and drive mesh-relay.sh, or mesh-relay.ps1 under PowerShell.
#[test]
fn the_relay_smokes_install_under_a_per_run_home() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let job = job(&ci, "ci.yaml", "scripts");
    let steps = steps(job);
    let unix = unix_smoke(steps);
    let windows = windows_smoke(steps);
    let smokes = BTreeSet::from([unix, windows]);
    let under_mesh_home = |value: &Value| {
        value
            .as_str()
            .is_some_and(|v| v.contains("${{ runner.temp }}") && v.contains("mesh-home"))
    };
    for var in INSTALL_DIRS {
        assert!(
            job["env"][var].is_null(),
            "{var} belongs on the smoke steps, not the whole scripts job"
        );
        let setting: BTreeSet<usize> = (0..steps.len())
            .filter(|&i| !steps[i]["env"][var].is_null())
            .collect();
        assert_eq!(
            setting,
            smokes,
            "{var} must be set on exactly the two relay smoke steps, {:?} and {:?}",
            step_name(&steps[unix]),
            step_name(&steps[windows])
        );
        for i in setting {
            let value = &steps[i]["env"][var];
            assert!(
                under_mesh_home(value),
                "{var} on {:?} must sit under ${{{{ runner.temp }}}}/mesh-home: {value:?}",
                step_name(&steps[i])
            );
        }
    }
    for (i, var) in [(unix, "HOME"), (windows, "USERPROFILE")] {
        let value = &steps[i]["env"][var];
        assert!(
            under_mesh_home(value),
            "{var} on {:?} must sit under ${{{{ runner.temp }}}}/mesh-home: {value:?}",
            step_name(&steps[i])
        );
    }
}

/// The relay runs under both PowerShell 7 and Windows PowerShell 5.1, so the scripts job
/// has a step under each.
#[test]
fn the_scripts_job_runs_both_powershells() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    for shell in ["pwsh", "powershell"] {
        assert!(
            steps
                .iter()
                .any(|step| step["shell"].as_str() == Some(shell)),
            "no scripts step runs under `shell: {shell}`"
        );
    }
}

/// shellcheck reads every shell script the repo ships, at the strictest severity
/// (`-S style`): the top-level scripts and the ones a directory deeper. It runs on the
/// Linux leg, the one runner image that carries it.
#[test]
fn shellcheck_covers_every_shell_script_on_linux() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let step = only_step(steps, "running shellcheck", |step| {
        run(step).contains("shellcheck")
    });
    assert_eq!(
        field(step, "if").trim(),
        "runner.os == 'Linux'",
        "the step {:?} runs on the Linux leg",
        step_name(step)
    );
    let checks: Vec<Vec<&str>> = field(step, "run")
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|words| words.first() == Some(&"shellcheck") && !words.contains(&"--version"))
        .collect();
    assert!(
        !checks.is_empty(),
        "the step {:?} never runs shellcheck on a file",
        step_name(step)
    );
    for words in &checks {
        assert!(
            words.windows(2).any(|pair| pair == ["-S", "style"]),
            "shellcheck must run at `-S style` so style findings fail the lane: {}",
            words.join(" ")
        );
    }
    for target in ["scripts/*.sh", "scripts/*/*.sh"] {
        assert!(
            checks.iter().any(|words| words.contains(&target)),
            "shellcheck must cover {target}"
        );
    }
}

/// PSScriptAnalyzer reads every tracked .ps1, wherever it sits, rather than a fixed
/// directory; an empty list is an error rather than a vacuous pass; warnings count; and
/// any finding fails the step instead of scrolling past in the log.
#[test]
fn psscriptanalyzer_analyses_every_tracked_ps1_and_fails_on_findings() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let step = only_step(steps, "running Invoke-ScriptAnalyzer", |step| {
        run(step).contains("Invoke-ScriptAnalyzer")
    });
    assert_eq!(
        field(step, "shell"),
        "pwsh",
        "the analyser is a pwsh module"
    );
    for (needle, why) in [
        (
            "$files = @(git ls-files '*.ps1')",
            "the files are enumerated from the index",
        ),
        (
            "if (-not $files) { throw",
            "an empty file list must fail rather than analyse nothing",
        ),
        (
            "$files | ForEach-Object { Invoke-ScriptAnalyzer -Path $_ -Severity Warning,Error }",
            "every enumerated .ps1 is analysed at Warning,Error",
        ),
    ] {
        assert_runs(step, needle, why);
    }
    assert!(
        !field(step, "run").contains("-Path scripts"),
        "the analyser must not be narrowed back to a fixed directory"
    );
    assert!(
        field(step, "run")
            .lines()
            .any(|line| line.trim() == "if ($r) { exit 1 }"),
        "a PSScriptAnalyzer finding must fail the step {:?}",
        step_name(step)
    );
}

/// PSScriptAnalyzer is pinned to an exact version and that version is both installed and
/// imported, so a newer module already on the runner image cannot win and change the rules.
/// One step owns the pin, so two can never drift apart, and moving it is a reviewed bump.
#[test]
fn psscriptanalyzer_is_pinned_and_imported_at_the_pin() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let step = only_step(steps, "setting PSSA_VERSION", |step| {
        !step["env"]["PSSA_VERSION"].is_null()
    });
    let pinned = &step["env"]["PSSA_VERSION"];
    let version = pinned.as_str().unwrap_or_else(|| {
        panic!(
            "PSSA_VERSION must be an exact version string such as 1.25.0 (a bare 1.26 parses \
             as a YAML float, not the version written): {pinned:?}"
        )
    });
    assert!(
        version.split('.').count() >= 2
            && version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())),
        "PSSA_VERSION must be an exact version, not a range or wildcard: {version:?}"
    );
    assert_eq!(
        version, "1.25.0",
        "PSScriptAnalyzer stays at 1.25.0 so a new rule is a reviewed bump, not a red PR; \
         moving the pin means updating this test in the same change"
    );
    for cmdlet in ["Install-Module", "Import-Module"] {
        assert!(
            run(step).lines().any(|line| {
                let words: Vec<&str> = line.split_whitespace().collect();
                words.starts_with(&[cmdlet, "PSScriptAnalyzer"])
                    && words
                        .windows(2)
                        .any(|pair| pair == ["-RequiredVersion", "$env:PSSA_VERSION"])
            }),
            "the {:?} step must run `{cmdlet} PSScriptAnalyzer -RequiredVersion $env:PSSA_VERSION`",
            step_name(step)
        );
    }
}

/// macOS ships bash 3.2 as /bin/bash, the bash the README one-liners land in on a Mac, so
/// the macOS leg runs both the relay and the installer's --help probe under it rather
/// than a newer bash from the image's PATH.
#[test]
fn macos_runs_the_relay_and_the_installer_under_bin_bash() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    assert_runs(
        &steps[unix_smoke(steps)],
        "if [ \"$RUNNER_OS\" = macOS ]; then relay=(/bin/bash scripts/mesh-relay.sh); fi",
        "the macOS relay smoke runs under /bin/bash 3.2",
    );
    let probe = only_step(steps, "probing install_coyote.sh --help", |step| {
        run(step).contains("scripts/install_coyote.sh --help")
    });
    assert_eq!(
        field(probe, "if").trim(),
        "runner.os != 'Windows'",
        "the installer probe {:?} runs on the macOS leg",
        step_name(probe)
    );
    for needle in [
        "if [ \"$RUNNER_OS\" = macOS ]; then bash=/bin/bash; fi",
        "\"$bash\" scripts/install_coyote.sh --help",
    ] {
        assert_runs(
            probe,
            needle,
            "the macOS installer probe runs under /bin/bash 3.2",
        );
    }
}

/// The 5.1 step drives mesh-relay.ps1 itself under Windows PowerShell, not just a module
/// load, and keeps a native command's stderr from becoming a terminating error so the
/// exit code it checks is the relay's.
#[test]
fn windows_powershell_5_1_drives_the_relay() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let step = only_step(steps, "under `shell: powershell`", |step| {
        step["shell"].as_str() == Some("powershell")
    });
    assert_runs(
        step,
        "powershell -NoProfile -ExecutionPolicy Bypass -File scripts/mesh-relay.ps1 -NoService -DryRun -AllowRoot",
        "the 5.1 step runs the relay script under Windows PowerShell",
    );
    assert!(
        field(step, "run")
            .lines()
            .any(|line| line.trim() == "$ErrorActionPreference = 'Continue'"),
        "the 5.1 step {:?} must set $ErrorActionPreference = 'Continue'; $LASTEXITCODE is the oracle",
        step_name(step)
    );
}

/// On Windows the bash relay refuses Git Bash with exit 2; the README sends Windows users
/// to the PowerShell relay instead.
#[test]
fn git_bash_is_refused_with_exit_2() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let step = only_step(steps, "running mesh-relay.sh under `shell: bash`", |step| {
        step["shell"].as_str() == Some("bash") && run(step).contains("scripts/mesh-relay.sh")
    });
    assert_eq!(
        field(step, "if").trim(),
        "runner.os == 'Windows'",
        "the Git Bash refusal {:?} runs on the Windows leg",
        step_name(step)
    );
    assert_runs(
        step,
        "bash scripts/mesh-relay.sh --no-service --dry-run || rc=$?; [ \"$rc\" -eq 2 ]",
        "the bash relay must refuse Git Bash with exit 2",
    );
}

/// The pwsh dry run plans a Scheduled Task and must not register one.
#[test]
fn the_pwsh_dry_run_registers_no_scheduled_task() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    assert_runs(
        &steps[windows_smoke(steps)],
        "Get-ScheduledTask -TaskName 'Coyote rnsd' -ErrorAction SilentlyContinue)) { throw",
        "the dry run must be proven to register no Scheduled Task",
    );
}

/// A non-default rns version passed to the relay lands in the dry-run plan, on both shells.
#[test]
fn a_non_default_version_lands_in_both_dry_run_plans() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let why = "a non-default version must land in the dry-run plan";
    let unix = &steps[unix_smoke(steps)];
    assert_runs(unix, "--version 1.5.1 --no-service --dry-run", why);
    assert_runs(unix, "grep -q 'rns==1.5.1'", why);
    let windows = &steps[windows_smoke(steps)];
    assert_runs(windows, "'-Version', '1.5.1', '-NoService', '-DryRun'", why);
    assert_runs(windows, "'rns==1\\.5\\.1'", why);
}

/// The venv fallback is proven on a PATH without uv or pipx and with neither config
/// variable set, under a throwaway Roaming profile that the smoke step has not already
/// installed into (there a working rnsd.cmd would win as the `present` rung).
#[test]
fn the_venv_fallback_runs_without_uv_pipx_or_config_variables() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let step = only_step(
        steps,
        "setting APPDATA and running mesh-relay.ps1 under PowerShell",
        |step| {
            !step["env"]["APPDATA"].is_null()
                && is_powershell(step)
                && run(step).contains("mesh-relay.ps1")
        },
    );
    let appdata = step["env"]["APPDATA"]
        .as_str()
        .expect("APPDATA is a path string");
    assert!(
        appdata == "${{ runner.temp }}\\mesh-venv-home\\AppData\\Roaming",
        "APPDATA must be a throwaway Roaming profile under ${{{{ runner.temp }}}}\\mesh-venv-home: {appdata:?}"
    );
    for (needle, why) in [
        (
            "Remove-Item Env:COYOTE_CONFIG_DIR, Env:XDG_CONFIG_HOME",
            "the venv plan must be made with both config variables unset so APPDATA is the one left",
        ),
        (
            "Join-Path $_ 'uv.exe')) -and -not (Test-Path (Join-Path $_ 'pipx.exe'))",
            "every PATH entry holding uv or pipx must be stripped so the venv rung is reached",
        ),
        (
            "Install: py -3 -m venv",
            "the plan must pick `py -3`, the rung before `python`",
        ),
        (
            "\\\\AppData\\\\Roaming\\\\coyote\\\\mesh\\\\rns-venv",
            "the plan must place the venv under %APPDATA%\\coyote\\mesh\\rns-venv",
        ),
    ] {
        assert_runs(step, needle, why);
    }
}

/// The Unix and the Windows smoke check the same results of a real run: the installed
/// rnsd runs, a re-run leaves its own config alone and prints no stanzas, the relay flag
/// writes one stanza and the same relay again changes nothing, an existing config that
/// cannot serve Coyote is left byte-identical with the stanzas printed, and root is
/// refused. The relay scenario table checks the dry run in row `dry-run`; foreign configs
/// in `relay-foreign-linux` and `relay-foreign-darwin` and stale public-node configs in
/// the `stale-config-*` rows, on bash only, so the Windows smoke checks those inline.
/// Each check is looked for in the smoke step that must make it.
#[test]
fn both_relay_smokes_check_the_same_results() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let unix = &steps[unix_smoke(steps)];
    let windows = &steps[windows_smoke(steps)];
    for (what, unix_needle, windows_needle) in [
        (
            "dry run",
            "--no-service --dry-run",
            "'-NoService', '-DryRun'",
        ),
        (
            "install + rnsd --version",
            "\"$BIN_DIR/rnsd\" --version",
            "'rnsd.cmd') --version",
        ),
        (
            "re-run hash unchanged",
            "shasum -a 256",
            "Get-FileHash -Algorithm SHA256",
        ),
        (
            "re-run reports the existing config",
            "grep -qF '(already there); not touched'",
            ".Contains('(already there); not touched')",
        ),
        (
            "re-run on the script's own config prints no stanzas",
            "grep -qF 'Make sure it carries these settings'",
            ".Contains('Make sure it carries these settings')",
        ),
        (
            "one stanza from the relay flag",
            "grep -c '^  \\[\\[Team Relay\\]\\]$'",
            "does not hold one [[Team Relay]] stanza",
        ),
        (
            "the same relay again leaves the config",
            "[ \"$(shasum -a 256 \"$cfg\")\" = \"$relayed\" ]",
            "the same -Relay again changed the config",
        ),
        (
            "pre-existing config byte-identical",
            "cmp \"$RUNNER_TEMP/expected-config\"",
            "an existing config was modified",
        ),
        (
            "stanzas printed",
            "grep -q '\\[\\[Team Relay\\]\\]'",
            "stanzas lack [[Team Relay]]",
        ),
        (
            "root refusal",
            "sudo -E env HOME=\"$HOME\"",
            "Administrator is refused without -AllowRoot",
        ),
    ] {
        assert_runs(unix, unix_needle, what);
        assert_runs(windows, windows_needle, what);
    }
}

/// Checks only the Windows smoke makes. The foreign and stale-config rows are
/// `NotSupported` for the ps1. No mapped row checks the Error line, `-Bogus` (the binder
/// rejects it before the script runs) or the Administrator refusal, which is pinned with
/// the shared checks above. The relative -BinDir check also proves nothing is created
/// under the cwd, which the `bin-dir-relative` row does not (its entries cover HOME
/// only). The public-nodes Note check runs a two-node stale config to exit 2, while the
/// mapped `public-dials` rows cover a config that serves Coyote and exits 0.
#[test]
fn the_windows_smoke_keeps_the_checks_its_rows_do_not_make() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let steps = steps(job(&ci, "ci.yaml", "scripts"));
    let windows = &steps[windows_smoke(steps)];
    for (needle, why) in [
        (
            "BIN_DIR is not rooted at the cwd",
            "a relative -BinDir resolves against the cwd",
        ),
        (
            "throw 'the [[Team Relay]] stanza lacks target_host = relay.example'",
            "-Relay writes the stanza for the relay it was given",
        ),
        (
            "throw 'stanzas lack target_host = relay.example'",
            "the refusal prints the stanza for the relay it was given",
        ),
        (
            "has no [[Coyote Sessions]] stanza on 127.0.0.1:4242 and enable_transport is off",
            "the exit 2 is explained",
        ),
        (
            "throw 'the public-nodes Note is missing'",
            "a config that dials public nodes says so",
        ),
        (
            "Next: add the [[Team Relay]] stanza above to",
            "a foreign config is told where the stanza goes",
        ),
        (
            "throw 'a foreign config was modified'",
            "a foreign config is left byte-identical",
        ),
        ("Invoke-Relay 1 @('-Bogus')", "an unknown switch exits 1"),
    ] {
        assert_runs(windows, needle, why);
    }
}

/// What the relay scenario table must do for a row the Scripts job does not run inline
/// under PowerShell.
enum Ps1Expectation {
    /// The Windows smoke dropped the scenario because the ps1 executor runs the row.
    Mapped,
    /// The Windows smoke keeps the scenario inline because the ps1 executor skips the row.
    NotSupported,
    /// The scenario is Unix-only or was never in the Windows smoke.
    Unchecked,
}

/// The Scripts job does not run these relay scenarios inline; the relay scenario table
/// does, so each row must exist and keep the PowerShell coverage the Windows smoke relies on.
#[test]
fn the_scenarios_the_scripts_job_delegated_have_table_rows() {
    for (name, ps1) in [
        ("dry-run", Ps1Expectation::Mapped),
        ("systemd", Ps1Expectation::Unchecked),
        ("stale-config-linux", Ps1Expectation::NotSupported),
        ("stale-config-darwin", Ps1Expectation::NotSupported),
        ("relay-foreign-linux", Ps1Expectation::NotSupported),
        ("relay-foreign-darwin", Ps1Expectation::NotSupported),
        ("xdg-config", Ps1Expectation::Mapped),
        ("usage-bogus", Ps1Expectation::Unchecked),
        ("usage-relay-nonsense", Ps1Expectation::Mapped),
        ("usage-help", Ps1Expectation::Mapped),
    ] {
        let row = CASES
            .iter()
            .find(|case| case.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "the relay scenario table has no `{name}` row; the Scripts job no longer runs \
                 it inline, so renaming or dropping the row drops its CI coverage"
                )
            });
        match ps1 {
            Ps1Expectation::Mapped => assert!(
                matches!(row.flags_ps1, Ps1Flags::Mapped(_)),
                "the `{name}` row must stay mapped for PowerShell; the Windows smoke dropped \
                 the scenario because the ps1 executor runs it"
            ),
            Ps1Expectation::NotSupported => assert!(
                matches!(row.flags_ps1, Ps1Flags::NotSupported { .. }),
                "the `{name}` row is expected NotSupported for PowerShell, which is why the \
                 Windows smoke runs the scenario inline; mapping it means revisiting that step"
            ),
            Ps1Expectation::Unchecked => {}
        }
    }
}

/// GitHub's pwsh wrapper ends a step with `exit $LASTEXITCODE`, and a Windows relay
/// step's last relay call may be an expected refusal, so each ends with `exit 0`.
#[test]
fn the_windows_relay_steps_end_with_exit_0() {
    let Some(ci) = workflow("ci.yaml") else {
        return;
    };
    let relay_steps: Vec<&Value> = steps(job(&ci, "ci.yaml", "scripts"))
        .iter()
        .filter(|step| is_powershell(step) && run(step).contains("mesh-relay.ps1"))
        .collect();
    assert!(
        relay_steps.len() >= 3,
        "the smoke, the roaming-profile venv plan and the Windows PowerShell 5.1 run are \
         PowerShell steps that run mesh-relay.ps1; found {}",
        relay_steps.len()
    );
    for step in relay_steps {
        let last = run(step)
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty() && !line.starts_with('#'));
        assert_eq!(
            last,
            Some("exit 0"),
            "the {:?} step must end with `exit 0` so a relay's last exit code cannot fail it",
            step_name(step)
        );
    }
}
