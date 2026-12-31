use super::*;

/// `.mesh help`: the top-level commands and the groups, one row each, then the words
/// every group uses.
pub(super) fn render_help() -> String {
    let mut table = mesh_table(&["command", "what it does"]);
    for spec in COMMANDS.iter().filter(|spec| spec.group.is_empty()) {
        table.add_row([format!(".mesh {}", spec.verb), spec.summary.to_string()]);
    }
    for group in GROUPS {
        table.add_row([format!(".mesh {}", group.name), group.summary.to_string()]);
    }
    format!(
        "Mesh commands. `.mesh <group>` lists a group's commands and what its words mean; `--help` after a command shows its usage.\n{table}\n\nWhat the words mean:\n{}",
        concepts_table(
            &MESH_CONCEPTS.map(|(word, meaning)| (word.to_string(), meaning.to_string()))
        )
    )
}

/// The words of `.mesh help`, one row each.
const MESH_CONCEPTS: [(&str, &str); 6] = [
    (
        "mesh",
        "Sessions talking directly to each other over Reticulum, through the mesh service on each machine.",
    ),
    (
        "user",
        "Someone, or one installation, on the mesh; one user can run several sessions. You are `you`.",
    ),
    (
        "session",
        "One running Coyote session of a user; you reach a user through their sessions.",
    ),
    (
        "envoy",
        "The agent that answers other sessions for yours from your brief, so they do not interrupt you.",
    ),
    (
        "trust",
        "Only sessions you trust can message you, ask your envoy or fetch the files you share; `.mesh access` manages it.",
    ),
    (
        "mailbox server",
        "Where messages wait while a session is away; `.mesh messaging sync` fetches them now.",
    ),
];

fn concepts_table(rows: &[(String, String)]) -> comfy_table::Table {
    let mut table = mesh_table(&["word", "meaning"]);
    for (word, meaning) in rows {
        table.add_row([word.as_str(), meaning.as_str()]);
    }
    table
}

/// `.mesh <group>`, `.mesh <group> help` and `.mesh <group> --help`: the group's
/// commands as a table and its words, `access` opening with the guide to picking a
/// verb, then the one paragraph saying what the words stand for under the hood.
pub(super) fn render_group_help(group: &str) -> String {
    let mut blocks = Vec::new();
    if group == "access" {
        blocks.push(ACCESS_GUIDE.to_string());
    }
    blocks.push(render_group_listing(group));
    blocks.push(format!(
        "What the words mean:\n{}",
        concepts_table(&group_concepts(group))
    ));
    blocks.push(group_under_the_hood(group).to_string());
    blocks.join("\n\n")
}

/// The words one group's help defines, in reading order.
fn group_concepts(group: &str) -> Vec<(String, String)> {
    let fixed: &[(&str, &str)] = match group {
        "people" => return people_concepts(),
        "access" => &[
            (
                "stranger",
                "Someone you know nothing about; their messages are dropped unread.",
            ),
            (
                "trusted",
                "May message you, ask your envoy and fetch your shared files.",
            ),
            (
                "known",
                "You keep a record of the user that grants nothing; they are refused, but their requests to be trusted are listed.",
            ),
            (
                "blocked",
                "Refused, and their requests to be trusted are dropped without a word.",
            ),
            (
                "request",
                "A session asking you to trust it, with an optional intro; `.mesh access requests` lists them.",
            ),
        ],
        "invite" => &[
            (
                "invite code",
                "A one-time code you send someone; it names this session's address and carries a secret.",
            ),
            (
                "reply code",
                "What they send back after answering your invite; accepting it trusts them.",
            ),
            ("uses left", "How many more people can answer the code."),
            (
                "one session / every session of their user",
                "What accepting their reply trusts.",
            ),
        ],
        "network" => &[
            (
                "public entry",
                "A mesh service on the internet that anyone may connect to; it carries this machine's traffic to sessions beyond this network.",
            ),
            (
                "kept for good",
                "An entry added with `--keep`; without it, an entry is used only until the mesh service finds others.",
            ),
            (
                "connected",
                "The mesh service has a working connection to the entry right now.",
            ),
        ],
        "steering" => &[
            (
                "steer",
                "What a session of a user you granted it does: it puts a proposal to your working model, which answers and acts on it without asking you first.",
            ),
            (
                "grant",
                "Your yes to one user steering, covering every session of theirs, with an hourly bound: your mesh.steering.max_per_hour unless you gave one.",
            ),
            (
                "exclusion",
                "A session address of a user whose steering you refuse, in every session of yours or in this one only.",
            ),
            (
                "user ID",
                "What a user is known by, the same for every session of theirs; `.mesh people info <who>` shows it whole.",
            ),
            (
                "session address",
                "What one session is reached at; its first 8 characters, the short address, can be typed in its place.",
            ),
        ],
        "messaging" => &[
            (
                "inbox",
                "The messages other sessions sent this one; reading it takes nothing away.",
            ),
            (
                "sent",
                "The questions your sessions asked and whether an answer came back, then the messages they sent that have no reply yet.",
            ),
            ("open", "Asked; no answer yet."),
            (
                "no reply yet",
                "A message your session sent; its reply lands in the inbox and closes it.",
            ),
            (
                "escalated",
                "The other session's envoy passed your question to its user.",
            ),
            (
                "answered, awaiting the model",
                "The answer arrived; the model picks it up with mesh__collect.",
            ),
            (
                "bulletin",
                "One text sent to every trusted session at once with `.mesh messaging broadcast`.",
            ),
            (
                "mailbox server",
                "Where messages wait while a session is away; `.mesh messaging sync` fetches them now.",
            ),
            (
                "sync counts",
                "listed: held for you; wanted: asked for; received: handed over; delivered: put in your inbox; presence: farewells picked up, which mark their sender left and never reach the inbox; duplicates: already had; discarded: dropped as unreadable or not allowed; deferred: kept until the sender is known; left on the mailbox server: for another of your sessions.",
            ),
        ],
        "envoy" => &[
            (
                "envoy",
                "The agent that answers other sessions for yours, so they do not interrupt you.",
            ),
            (
                "brief",
                "What your envoy may tell other sessions about this one: the objective, the status card and your note.",
            ),
            (
                "auto / manual / off",
                "The brief's mode: auto adds the session digest, manual keeps to the card and your note, off tells nothing.",
            ),
            (
                "escalated question",
                "A question your envoy could not answer from the brief and passed to you.",
            ),
            (
                "awaiting your answer",
                "An escalated question nobody has answered or dismissed yet; it expires after a while.",
            ),
            (
                "memory",
                "What your envoy remembers of its threads with each user, so a follow-up makes sense.",
            ),
        ],
        "files" => &[
            (
                "share rule",
                "An allow or deny pattern; a deny and the built-in deny list always win.",
            ),
            (
                "effective",
                "The files your rules actually share, as `.mesh files list --effective` lists them.",
            ),
            (
                "kind / layer",
                "allow, deny or override (lifts the built-in deny for one file); global is your config dir's file, workspace the project's.",
            ),
            ("shared", "A trusted session can fetch it."),
            ("denied", "A deny rule holds it back."),
            (
                "built-in deny",
                "A secret's name; nothing serves it unless an override names the file.",
            ),
            (
                "protected",
                "Inside .git or a config directory; never served.",
            ),
            ("not allowed", "No allow rule names it."),
            (
                "access request",
                "A trusted session asking for files you do not share yet.",
            ),
            (
                "grant",
                "A yes to a request: for a while with --for, or a standing allow rule with --standing.",
            ),
            (
                "staging inbox",
                "Where fetched files land, outside your project, until you move them.",
            ),
        ],
        "work" => &[
            (
                "work grant",
                "Lets a user's sessions send this machine tasks under the profiles it covers, within its limits.",
            ),
            (
                "profile",
                "A kind of task your worker runs, set in mesh.worker.profiles in config.yaml; every task runs inside a sandbox.",
            ),
            (
                "inert",
                "A grant that cannot take tasks now, such as while work is turned off here; the reason follows.",
            ),
            (
                "concurrency",
                "How many of a user's tasks run at once; 0 is no limit, and without it the worker's default holds.",
            ),
            (
                "label / note",
                "Your own words on a grant; they are never sent.",
            ),
            (
                "queued / running",
                "A task waiting for its turn, or one handed to its run.",
            ),
        ],
        "task" => &[
            (
                "task",
                "Work you send another user's worker; its result comes back to this session.",
            ),
            (
                "worker",
                "What runs tasks for a user who granted you work; a session's status card lists `work` when it takes yours.",
            ),
            (
                "profile / param",
                "The kind of task you ask for and the values it takes, as the worker's card describes them.",
            ),
            (
                "sent / accepted",
                "Waiting for the worker to take the task on, or taken on and running.",
            ),
            (
                "answered / failed",
                "The result arrived; failed means the worker reported a failure, refused the task or was over its budget.",
            ),
        ],
        "config" => &[
            (
                "settings",
                "The mesh section of config.yaml; nothing under `.mesh` changes it.",
            ),
            (
                "reach",
                "How far your sessions are visible: this network, a relay, or the internet.",
            ),
            (
                "user ID",
                "What every user who trusts you knows you by; `.mesh config rotate-identity` gives you a new one, and they must trust you again.",
            ),
        ],
        _ => &[],
    };
    fixed
        .iter()
        .map(|(word, meaning)| (word.to_string(), meaning.to_string()))
        .collect()
}

/// The one paragraph per group that says how its words work underneath.
fn group_under_the_hood(group: &str) -> &'static str {
    match group {
        "people" => PEOPLE_UNDER_THE_HOOD,
        "access" => ACCESS_UNDER_THE_HOOD,
        "invite" => {
            "Under the hood: only a fingerprint of each code's secret is kept, in mesh/invites.jsonl under your cache dir, which every session of yours shares; the code itself names this session's address, so `.mesh on --fresh` leaves older codes naming the old one."
        }
        "network" => {
            "Under the hood: the list comes from directory.rns.recipes, or from the copy shipped with Coyote when it does not answer; each pick becomes its own block in the mesh service config, and once discovery is on the mesh service finds further entries by itself; `.mesh network remove` deletes only the blocks Coyote added."
        }
        "steering" => {
            "Under the hood: a grant and the exclusions for every session of yours live in your trust list, mesh/trust.yaml; an exclusion for this session only is saved with the session. Revoking, blocking or forgetting a user takes their steering records with them."
        }
        "messaging" => {
            "Under the hood: a message goes straight to the session's address when it is reachable; when it is not, it waits on a mailbox server. Your session checks in with the nearest one it has seen when it joins and on a timer, and `.mesh messaging sync` asks it now."
        }
        "envoy" => {
            "Under the hood: the envoy is a built-in agent that answers a trusted session's questions with read-only tools confined to this session's working directory; its memory is kept per user under the mesh/ directory."
        }
        "files" => {
            "Under the hood: share rules live in two files, a global one and one per workspace, which `.mesh files list` names; a fetch opens a connection to the session that shares the file, which checks its trust list first."
        }
        "work" => {
            "Under the hood: a work grant is kept beside the user it covers in your trust list, mesh/trust.yaml, and the worker (`coyote --worker`) reads it for every task; each task runs in the runs queue, in a run group named after the user whose limit is the grant's concurrency."
        }
        "task" => {
            "Under the hood: a task is a mesh message of kind task whose fields.work carries the profile, params and expiry, checked first against the last status card the worker's session sent; this session keeps it with the questions it asked until its result arrives, and a cancel is a message on the task with fields.work.cancel set."
        }
        "config" => {
            "Under the hood: your user ID comes from the key under the mesh/ directory, and each session's address is derived from it, so rotating the key changes your user ID and every session address."
        }
        _ => "",
    }
}

/// What `people help` says about users, sessions and names.
const PEOPLE_UNDER_THE_HOOD: &str = "Under the hood: each user has one user ID, and each of their running sessions has its own session address; the short forms are their first 8 characters. A name is shown in place of a user ID or address and never sent to identify anyone.";

/// The pointer line a long listing ends with, naming the group help that explains it.
pub(super) fn help_pointer(group: &str, what: &str) -> String {
    format!("`.mesh {group} help` says what {what} mean.")
}

#[cfg(test)]
mod help_output_tests {
    //! The help text line for line. A table is read back as one `cell | cell` line per
    //! row with its borders dropped (`mesh_table_shares_the_asset_table_preset` pins the
    //! borders), and blank lines are dropped (`blocks_are_separated_by_one_blank_line`
    //! pins where they go).
    use super::*;
    use crate::source_scan;

    fn flat(text: &str) -> Vec<String> {
        text.lines()
            .filter(|line| !line.is_empty())
            .filter(|line| !line.starts_with(['┌', '├', '╞', '└']))
            .map(|line| match line.strip_prefix('│') {
                Some(row) => row
                    .trim_end_matches('│')
                    .split('┆')
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join(" | "),
                None => line.to_string(),
            })
            .collect()
    }

    #[test]
    fn mesh_help_is_the_groups_and_the_words() {
        assert_eq!(
            flat(&render_help()),
            [
                "Mesh commands. `.mesh <group>` lists a group's commands and what its words mean; `--help` after a command shows its usage.",
                "command | what it does",
                ".mesh setup | Answer a few questions and write the `mesh:` block of config.yaml",
                ".mesh on | Join the mesh for this session only; config.yaml is not changed",
                ".mesh off | Leave the mesh and drop the mesh__* tools",
                ".mesh connect | Use an invite code someone sent you: trust them and get a reply code to send back",
                ".mesh status | Show your session's status card or set its objective",
                ".mesh session | Give one session the label you call it, or clear it; the user's name is `.mesh people name`",
                ".mesh doctor | Check this session's mesh, or what stands between you and one session",
                ".mesh help | List the mesh commands by group",
                ".mesh people | See the users and sessions you have seen on the mesh, and what one session is doing",
                ".mesh access | Decide whom you trust, block or forget, and answer requests to be trusted",
                ".mesh invite | Make invite codes for people you want to trust, accept the codes they send back, and see or cancel the open ones",
                ".mesh network | Find, list and remove public entries that connect this machine to sessions beyond this network",
                ".mesh steering | Let a user you trust steer your working model, and keep chosen sessions of theirs out",
                ".mesh messaging | Send to people's sessions, read your inbox and follow up on what you asked",
                ".mesh envoy | Shape what your envoy tells other sessions and handle what it escalates to you",
                ".mesh files | Share files, decide requests for them and fetch other sessions' files",
                ".mesh work | Let other users' sessions run tasks on this machine, and see and cancel what is queued",
                ".mesh task | Send tasks to other users' workers, follow them and cancel them",
                ".mesh config | Show your mesh settings and replace your user ID",
                "What the words mean:",
                "word | meaning",
                "mesh | Sessions talking directly to each other over Reticulum, through the mesh service on each machine.",
                "user | Someone, or one installation, on the mesh; one user can run several sessions. You are `you`.",
                "session | One running Coyote session of a user; you reach a user through their sessions.",
                "envoy | The agent that answers other sessions for yours from your brief, so they do not interrupt you.",
                "trust | Only sessions you trust can message you, ask your envoy or fetch the files you share; `.mesh access` manages it.",
                "mailbox server | Where messages wait while a session is away; `.mesh messaging sync` fetches them now.",
            ]
        );
    }

    #[test]
    fn people_help_carries_the_list_legend_and_the_state_meanings() {
        assert_eq!(
            flat(&render_group_help("people")),
            [
                "people: See the users and sessions you have seen on the mesh, and what one session is doing",
                "command | what it does",
                ".mesh people list | List the users and sessions you have seen, you first",
                ".mesh people name | Give a user the name you call them, or clear it; `.mesh session name` labels one session",
                ".mesh people info | Show what you know of one user or session, with its user ID and session address",
                ".mesh people status | Fetch a trusted session's status card",
                "`.mesh people <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "user | Someone, or one installation, which can run several sessions.",
                "session | One running session of a user; each row of `.mesh people list` is one.",
                "you | Your own sessions on this config dir, by session name when it runs on this computer, (ended) once it has stopped.",
                "names | A user or session shows the name you gave it, else the one it advertised (its own text), else its short user ID or short address.",
                "trusted | This session may message you, ask your envoy and fetch your shared files.",
                "known | You know its user, but this session is not trusted.",
                "untrusted | Nothing is known about it.",
                "blocked (session) | You refused this session with `.mesh access block session <who>`.",
                "blocked (user) | You refused its user with `.mesh access block user <who>`.",
                "stale | Silent for 2+ hourly heartbeats; dropped after about 3 h.",
                "superseded | This user moved to the session named.",
                "left | The session said it was leaving the mesh; this clears once it is seen online again.",
                "no route | It is not reachable right now: a relay that restarted cannot reach it until the session is seen again, and a failed connection stays failed until a new one is made; or the session has ended. Wait until it is seen online again and run .mesh people list again.",
                "user ID / address | <user ID> / <session address>, shortened to 8 characters; `.mesh people info <who>` shows them whole.",
                "addressing | Type a user, a session or <user>/<session> in place of a user ID or address, as in `.mesh people status <user>/<session>` or `.mesh messaging send <session> <text>`; `.mesh people name <user> \"name\"` names a user and `.mesh session name <user>/<session> \"label\"` labels one of their sessions.",
                "Under the hood: each user has one user ID, and each of their running sessions has its own session address; the short forms are their first 8 characters. A name is shown in place of a user ID or address and never sent to identify anyone.",
            ]
        );
    }

    #[test]
    fn access_help_opens_with_the_guide_then_the_commands_and_the_words() {
        let mut expected: Vec<String> = ACCESS_GUIDE
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        expected.extend(
            [
                "access: Decide whom you trust, block or forget, and answer requests to be trusted",
                "command | what it does",
                ".mesh access trust | Let them message you, ask your envoy and fetch your shared files: every session of a user, or one session",
                ".mesh access revoke | Take that back; they can ask again and you will see the request. `--stale` drops the trusted sessions not seen lately",
                ".mesh access block | Refuse them and ignore their requests to be trusted; works before you have seen them",
                ".mesh access unblock | Lift a block; it grants nothing",
                ".mesh access forget | Erase everything you know about them, blocks included; they become a stranger",
                ".mesh access requests | People asking you to trust them",
                ".mesh access ask | Ask a session to trust you, with an optional intro",
                "`.mesh access <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "stranger | Someone you know nothing about; their messages are dropped unread.",
                "trusted | May message you, ask your envoy and fetch your shared files.",
                "known | You keep a record of the user that grants nothing; they are refused, but their requests to be trusted are listed.",
                "blocked | Refused, and their requests to be trusted are dropped without a word.",
                "request | A session asking you to trust it, with an optional intro; `.mesh access requests` lists them.",
                ACCESS_UNDER_THE_HOOD,
            ]
            .map(str::to_string),
        );
        assert_eq!(flat(&render_group_help("access")), expected);
        assert!(ACCESS_GUIDE.starts_with("Which one do I want?\n"));
        assert!(ACCESS_UNDER_THE_HOOD.starts_with("Under the hood: "));
    }

    #[test]
    fn messaging_help_explains_the_states_and_the_sync_counts() {
        assert_eq!(
            flat(&render_group_help("messaging")),
            [
                "messaging: Send to people's sessions, read your inbox and follow up on what you asked",
                "command | what it does",
                ".mesh messaging send | Send your own text to one session, bypassing the model",
                ".mesh messaging broadcast | Send a bulletin to every trusted session that is reachable",
                ".mesh messaging inbox | Show the messages other sessions sent this one, the new ones marked; `clear` empties the list",
                ".mesh messaging sync | Fetch now the messages a mailbox server holds for this session",
                ".mesh messaging sent | List what your sessions sent and asked: open messages and questions, open or answered",
                ".mesh messaging follow-up | Follow up on a message you sent or a question you asked",
                "`.mesh messaging <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "inbox | The messages other sessions sent this one; reading it takes nothing away.",
                "sent | The questions your sessions asked and whether an answer came back, then the messages they sent that have no reply yet.",
                "open | Asked; no answer yet.",
                "no reply yet | A message your session sent; its reply lands in the inbox and closes it.",
                "escalated | The other session's envoy passed your question to its user.",
                "answered, awaiting the model | The answer arrived; the model picks it up with mesh__collect.",
                "bulletin | One text sent to every trusted session at once with `.mesh messaging broadcast`.",
                "mailbox server | Where messages wait while a session is away; `.mesh messaging sync` fetches them now.",
                "sync counts | listed: held for you; wanted: asked for; received: handed over; delivered: put in your inbox; presence: farewells picked up, which mark their sender left and never reach the inbox; duplicates: already had; discarded: dropped as unreadable or not allowed; deferred: kept until the sender is known; left on the mailbox server: for another of your sessions.",
                "Under the hood: a message goes straight to the session's address when it is reachable; when it is not, it waits on a mailbox server. Your session checks in with the nearest one it has seen when it joins and on a timer, and `.mesh messaging sync` asks it now.",
            ]
        );
    }

    #[test]
    fn invite_help_names_the_command_it_runs_alone_and_explains_the_codes() {
        assert_eq!(
            flat(&render_group_help("invite")),
            [
                "invite: Make invite codes for people you want to trust, accept the codes they send back, and see or cancel the open ones",
                "command | what it does",
                ".mesh invite create | Make an invite code to send to someone; `.mesh invite` alone does the same",
                ".mesh invite list | List your open invites: whom each is for, its uses left and when it expires",
                ".mesh invite cancel | Cancel an open invite so its code stops working",
                ".mesh invite accept <reply-code> | Accept the code someone sent back for your invite, trusting the session that answered",
                "`.mesh invite` alone, or followed by flags, runs `.mesh invite create`.",
                "`.mesh invite <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "invite code | A one-time code you send someone; it names this session's address and carries a secret.",
                "reply code | What they send back after answering your invite; accepting it trusts them.",
                "uses left | How many more people can answer the code.",
                "one session / every session of their user | What accepting their reply trusts.",
                "Under the hood: only a fingerprint of each code's secret is kept, in mesh/invites.jsonl under your cache dir, which every session of yours shares; the code itself names this session's address, so `.mesh on --fresh` leaves older codes naming the old one.",
            ]
        );
    }

    #[test]
    fn network_help_names_the_command_it_runs_alone_and_explains_the_entries() {
        assert_eq!(
            flat(&render_group_help("network")),
            [
                "network: Find, list and remove public entries that connect this machine to sessions beyond this network",
                "command | what it does",
                ".mesh network find | Add 1 to 3 public entries to the mesh service config, then restart it",
                ".mesh network list | Show the public entries Coyote added and whether each is connected",
                ".mesh network remove | Remove a public entry Coyote added, then restart the mesh service",
                "`.mesh network` alone, or followed by flags, runs `.mesh network find`.",
                "`.mesh network <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "public entry | A mesh service on the internet that anyone may connect to; it carries this machine's traffic to sessions beyond this network.",
                "kept for good | An entry added with `--keep`; without it, an entry is used only until the mesh service finds others.",
                "connected | The mesh service has a working connection to the entry right now.",
                "Under the hood: the list comes from directory.rns.recipes, or from the copy shipped with Coyote when it does not answer; each pick becomes its own block in the mesh service config, and once discovery is on the mesh service finds further entries by itself; `.mesh network remove` deletes only the blocks Coyote added.",
            ]
        );
        assert_eq!(
            render_verb_help("network", "find"),
            "Usage: .mesh network find [--keep] [--yes]\n  Add 1 to 3 public entries to the mesh service config, then restart it\n  `--keep` keeps the entries for good instead of only until the mesh service finds others. `--yes` answers yes to the write and restart questions; the picks are still asked."
        );
        assert_eq!(
            render_verb_help("network", "list"),
            "Usage: .mesh network list\n  Show the public entries Coyote added and whether each is connected\n  An entry that waits for a restart is loaded when the mesh service restarts."
        );
        assert_eq!(
            render_verb_help("network", "remove"),
            "Usage: .mesh network remove <name> [--yes]\n  Remove a public entry Coyote added, then restart the mesh service\n  `<name>` is a name `.mesh network list` shows. `--yes` answers yes to every question: removing the last entry turns discovery off too, and the mesh service restarts."
        );
    }

    #[test]
    fn envoy_help_explains_the_brief_and_what_it_escalates() {
        assert_eq!(
            flat(&render_group_help("envoy")),
            [
                "envoy: Shape what your envoy tells other sessions and handle what it escalates to you",
                "command | what it does",
                ".mesh envoy brief | Show the brief your envoy answers other sessions with, or set its note or mode",
                ".mesh envoy memory | Forget what the envoy remembers of a user's threads: one user, one of their threads, or everything",
                ".mesh envoy questions | List the questions other sessions escalated to you",
                ".mesh envoy answer | Answer a question another session escalated to you",
                ".mesh envoy dismiss | Dismiss an escalated question: the asker hears that you declined, or nothing with --silent",
                "`.mesh envoy <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "envoy | The agent that answers other sessions for yours, so they do not interrupt you.",
                "brief | What your envoy may tell other sessions about this one: the objective, the status card and your note.",
                "auto / manual / off | The brief's mode: auto adds the session digest, manual keeps to the card and your note, off tells nothing.",
                "escalated question | A question your envoy could not answer from the brief and passed to you.",
                "awaiting your answer | An escalated question nobody has answered or dismissed yet; it expires after a while.",
                "memory | What your envoy remembers of its threads with each user, so a follow-up makes sense.",
                "Under the hood: the envoy is a built-in agent that answers a trusted session's questions with read-only tools confined to this session's working directory; its memory is kept per user under the mesh/ directory.",
            ]
        );
    }

    #[test]
    fn files_help_explains_the_rules_and_the_verdicts() {
        assert_eq!(
            flat(&render_group_help("files")),
            [
                "files: Share files, decide requests for them and fetch other sessions' files",
                "command | what it does",
                ".mesh files list | List your share rules and the file each came from, the files a user or session may fetch from you, or the files a session shares with you",
                ".mesh files allow | Share files matching a pattern with every trusted session, or with one user or session",
                ".mesh files deny | Never share files matching a pattern, whatever `files allow` says; a share rule, not a refusal of a session (that is `access block`)",
                ".mesh files unshare | Remove the allow or deny share rule that holds a pattern",
                ".mesh files requests | List the access requests other sessions sent",
                ".mesh files grant | Grant a session's access request: once for a while, or standing in the share list",
                ".mesh files refuse | Refuse a session's access request",
                ".mesh files request | Ask a trusted session's user for access to files it does not share yet",
                ".mesh files fetch | Fetch one file a trusted session shares into your session's staging inbox",
                "`.mesh files <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "share rule | An allow or deny pattern; a deny and the built-in deny list always win.",
                "effective | The files your rules actually share, as `.mesh files list --effective` lists them.",
                "kind / layer | allow, deny or override (lifts the built-in deny for one file); global is your config dir's file, workspace the project's.",
                "shared | A trusted session can fetch it.",
                "denied | A deny rule holds it back.",
                "built-in deny | A secret's name; nothing serves it unless an override names the file.",
                "protected | Inside .git or a config directory; never served.",
                "not allowed | No allow rule names it.",
                "access request | A trusted session asking for files you do not share yet.",
                "grant | A yes to a request: for a while with --for, or a standing allow rule with --standing.",
                "staging inbox | Where fetched files land, outside your project, until you move them.",
                "Under the hood: share rules live in two files, a global one and one per workspace, which `.mesh files list` names; a fetch opens a connection to the session that shares the file, which checks its trust list first.",
            ]
        );
    }

    #[test]
    fn config_help_explains_the_settings_and_the_key() {
        assert_eq!(
            flat(&render_group_help("config")),
            [
                "config: Show your mesh settings and replace your user ID",
                "command | what it does",
                ".mesh config show | Show the mesh settings and this session's place on the mesh",
                ".mesh config rotate-identity | Get a new user ID while the mesh is off; everyone who trusted you must trust you again",
                "`.mesh config <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "settings | The mesh section of config.yaml; nothing under `.mesh` changes it.",
                "reach | How far your sessions are visible: this network, a relay, or the internet.",
                "user ID | What every user who trusts you knows you by; `.mesh config rotate-identity` gives you a new one, and they must trust you again.",
                "Under the hood: your user ID comes from the key under the mesh/ directory, and each session's address is derived from it, so rotating the key changes your user ID and every session address.",
            ]
        );
    }

    #[test]
    fn steering_help_explains_the_grant_and_the_exclusions() {
        assert_eq!(
            flat(&render_group_help("steering")),
            [
                "steering: Let a user you trust steer your working model, and keep chosen sessions of theirs out",
                "command | what it does",
                ".mesh steering grant | Let every session of a user steer your working model, after a warning and your yes",
                ".mesh steering revoke | Take back a user's steering grant",
                ".mesh steering exclude | Refuse steering from one session of a user, in every session of yours or in this one only",
                ".mesh steering include | Lift the exclusion of a session address, in every session of yours and in this one",
                ".mesh steering list | List the steering grants and the session addresses kept out of steering",
                ".mesh steering log | List the steers this session settled in the last seven days, who answered and what",
                ".mesh steering on | Let the users you granted steer this session again",
                ".mesh steering off | Put every proposal in this session to you as an ordinary question, whatever the grants",
                ".mesh steering autonomous | Decide whether a steer may start a turn in this session on its own",
                "`.mesh steering <command> --help` shows a command's usage.",
                "What the words mean:",
                "word | meaning",
                "steer | What a session of a user you granted it does: it puts a proposal to your working model, which answers and acts on it without asking you first.",
                "grant | Your yes to one user steering, covering every session of theirs, with an hourly bound: your mesh.steering.max_per_hour unless you gave one.",
                "exclusion | A session address of a user whose steering you refuse, in every session of yours or in this one only.",
                "user ID | What a user is known by, the same for every session of theirs; `.mesh people info <who>` shows it whole.",
                "session address | What one session is reached at; its first 8 characters, the short address, can be typed in its place.",
                "Under the hood: a grant and the exclusions for every session of yours live in your trust list, mesh/trust.yaml; an exclusion for this session only is saved with the session. Revoking, blocking or forgetting a user takes their steering records with them.",
            ]
        );
    }

    /// Each block of a help stands apart by one blank line: the listing, the words and the
    /// under-the-hood paragraph, after the access guide's own three paragraphs.
    #[test]
    fn blocks_are_separated_by_one_blank_line() {
        let help = render_help();
        assert_eq!(help.matches("\n\n").count(), 1, "{help}");
        assert!(help.contains("┘\n\nWhat the words mean:\n┌"), "{help}");
        for GroupSpec { name: group, .. } in GROUPS {
            let text = render_group_help(group);
            let breaks = if *group == "access" { 5 } else { 2 };
            assert_eq!(text.matches("\n\n").count(), breaks, "{group}: {text}");
            assert!(text.contains("usage.\n\nWhat the words mean:\n┌"), "{text}");
            assert!(text.contains("┘\n\nUnder the hood: "), "{text}");
            assert!(!text.contains("\n\n\n"), "{text}");
        }
    }

    /// A sample of `--help`, whole: the usage, then two or three plain sentences.
    #[test]
    fn verb_help_is_the_usage_and_a_few_plain_sentences() {
        assert_eq!(
            render_verb_help("envoy", "brief"),
            "Usage: .mesh envoy brief [note \"text\"|note clear|auto|manual|off]\n  Show the brief your envoy answers other sessions with, or set its note or mode\n  The brief is what your envoy may tell other sessions about this one: the objective, the status card and your note. Sessions asking \"what are you working on?\" get answers from it without interrupting you; set it to share more or less."
        );
        assert_eq!(
            render_verb_help("messaging", "send"),
            "Usage: .mesh messaging send <session> [--yes] \"text\" [--attach <path> [--force]]\n  Send your own text to one session, bypassing the model\n  The receiving session's envoy may answer for its user; the reply lands in your inbox (.mesh messaging inbox)."
        );
        assert_eq!(
            render_verb_help("people", "list"),
            "Usage: .mesh people list\n  List the users and sessions you have seen, you first\n  Each row is one session, grouped by user; the trust and state columns say whether it may reach you and whether it is still around. `.mesh people help` says what each word in them means."
        );
        assert_eq!(
            render_verb_help("access", "block"),
            "Usage: .mesh access block user <who> [--yes] [--note \"text\"] | session <who> [--yes] [--note \"text\"]\n  Refuse them and ignore their requests to be trusted; works before you have seen them\n  Their requests to be trusted are dropped without a word. A blocked session stays refused whatever its user's standing."
        );
        assert_eq!(
            render_verb_help("", "help"),
            "Usage: .mesh help\n  List the mesh commands by group\n  `.mesh <group>` lists one group's commands and what its words mean; `--help` after any command shows its usage."
        );
        assert_eq!(
            render_verb_help("", "setup"),
            "Usage: .mesh setup\n  Answer a few questions and write the `mesh:` block of config.yaml\n  It shows each setting before and after and asks first; every other key stays as it was and the old file is kept as config.yaml.bak. When the mesh service is not running, it offers to install it (you are asked first) and otherwise prints the steps to do it yourself."
        );
        assert_eq!(
            render_verb_help("", "session"),
            "Usage: .mesh session name <user>/<session> \"label\" | <user>/<session> --clear\n  Give one session the label you call it, or clear it; the user's name is `.mesh people name`\n  The label replaces the session's name in every line you see, and you can type it, or `<user>/<label>`, in place of its session address. A label on one of your own sessions shows on all of them and, while mesh.share_session_name is on, goes on its status card as its session name."
        );
        assert_eq!(
            render_verb_help("people", "name"),
            "Usage: .mesh people name <user> \"name\" | <user> --clear\n  Give a user the name you call them, or clear it; `.mesh session name` labels one session\n  The name is yours alone: it is never sent, and it replaces the name they advertised in every line you see. Naming someone grants them nothing."
        );
        for VerbSpec {
            group,
            verb,
            summary,
            note,
            ..
        } in COMMANDS
        {
            let note = note.unwrap_or_else(|| panic!("{group} {verb} has no --help sentences"));
            // A sentence ends at a `.` or `?` before a space, or at the very end; the dots
            // inside `.mesh` or `config.yaml` end nothing.
            let text = format!("{summary}. {note}");
            let sentences = text.matches(". ").count() + text.matches("? ").count() + 1;
            assert!(note.ends_with('.'), "{group} {verb}: {note}");
            assert!(
                (2..=3).contains(&sentences),
                "{group} {verb} reads as {sentences} sentences: {text}"
            );
        }
    }

    /// Each row routes to its own handler: the id is unique and named after the row's words.
    #[test]
    fn every_command_row_carries_the_verb_id_named_after_its_words() {
        for (i, spec) in COMMANDS.iter().enumerate() {
            for other in &COMMANDS[i + 1..] {
                assert_ne!(
                    spec.id, other.id,
                    "{} {} and {} {} share {:?}",
                    spec.group, spec.verb, other.group, other.verb, spec.id
                );
            }
            let expected: String = spec
                .group
                .split('-')
                .chain(spec.verb.split('-'))
                .flat_map(|word| {
                    let mut chars = word.chars();
                    chars
                        .next()
                        .map(|first| first.to_ascii_uppercase())
                        .into_iter()
                        .chain(chars)
                })
                .collect();
            assert_eq!(
                format!("{:?}", spec.id),
                expected,
                "{} {}",
                spec.group,
                spec.verb
            );
        }
    }

    /// The help lines speak of users, sessions and envoys, under-the-hood paragraphs
    /// included: no help spells a protocol word or a retired mesh term, except the one
    /// verb named after the key and the overview's one mention of Reticulum.
    #[test]
    fn no_help_line_says_a_protocol_word_or_a_retired_term() {
        let mut texts = vec![render_help()];
        for GroupSpec { name: group, .. } in GROUPS {
            let help = render_group_help(group);
            let (_, hood) = help
                .split_once("\n\nUnder the hood: ")
                .unwrap_or_else(|| panic!("{group} has no under-the-hood paragraph: {help}"));
            assert!(
                !hood.contains('\n'),
                "{group}: the paragraph is one line: {hood}"
            );
            texts.push(help);
        }
        for VerbSpec { group, verb, .. } in COMMANDS {
            texts.push(render_verb_help(group, verb));
        }
        texts.push(joined_line("review", &"ab".repeat(16), true));
        let mut reticulum = 0;
        for text in &texts {
            reticulum += text.to_ascii_lowercase().matches("reticulum").count();
            for term in crate::mesh::vocabulary::retired_terms(text) {
                assert_eq!(term, "reticulum", "{term:?} in a help text: {text}");
            }
            let text = text.replace("rotate-identity", "").to_ascii_lowercase();
            for word in ["this node", "identity", "destination", "instance", "knock"] {
                assert!(!text.contains(word), "{word:?} in a help line: {text}");
            }
        }
        assert_eq!(
            reticulum, 1,
            "only the overview names Reticulum, once across every help"
        );
    }

    /// One token of Rust source, as far as `shown_literals` needs to tell them apart.
    enum Token {
        Word(String),
        Punct(char),
        Literal(String),
    }

    /// The tokens of `source`, each with the line it starts on. Comments and char
    /// literals are dropped and a lifetime's quote reads as nothing, so a `'"'` or a
    /// `'a` never opens a string; raw strings are read whole.
    fn tokens(source: &str) -> Vec<(usize, Token)> {
        let chars: Vec<char> = source.chars().collect();
        let mut tokens = Vec::new();
        let (mut at, mut line) = (0, 1);
        while let Some(&c) = chars.get(at) {
            let start = line;
            if c == '\n' {
                line += 1;
                at += 1;
            } else if c.is_whitespace() {
                at += 1;
            } else if c == '/' && chars.get(at + 1) == Some(&'/') {
                while chars.get(at).is_some_and(|c| *c != '\n') {
                    at += 1;
                }
            } else if c == '\'' {
                at = match (chars.get(at + 1), chars.get(at + 2)) {
                    (Some('\\'), _) => {
                        at + 4
                            + chars[at + 3..]
                                .iter()
                                .position(|c| *c == '\'')
                                .expect("an escaped char literal closes")
                    }
                    (_, Some('\'')) => at + 3,
                    _ => at + 1,
                };
            } else if c == '"' {
                let (value, end) = cooked_literal(&chars, at + 1, &mut line);
                tokens.push((start, Token::Literal(value)));
                at = end;
            } else if c.is_alphanumeric() || c == '_' {
                let end = at
                    + chars[at..]
                        .iter()
                        .position(|c| !(c.is_alphanumeric() || *c == '_'))
                        .unwrap_or(chars.len() - at);
                let word: String = chars[at..end].iter().collect();
                let hashes = chars[end..].iter().take_while(|c| **c == '#').count();
                if matches!(word.as_str(), "r" | "br") && chars.get(end + hashes) == Some(&'"') {
                    let body = end + hashes + 1;
                    let close = format!("\"{}", "#".repeat(hashes));
                    let rest: String = chars[body..].iter().collect();
                    let len = rest.find(&close).expect("a raw string closes");
                    let value = &rest[..len];
                    line += value.matches('\n').count();
                    tokens.push((start, Token::Literal(value.to_string())));
                    at = body + value.chars().count() + close.len();
                } else {
                    tokens.push((start, Token::Word(word)));
                    at = end;
                }
            } else {
                tokens.push((start, Token::Punct(c)));
                at += 1;
            }
        }
        tokens
    }

    /// The value of the string literal whose body starts at `at`, escapes applied, and
    /// the index just past its closing quote; `line` counts the newlines it spans.
    fn cooked_literal(chars: &[char], mut at: usize, line: &mut usize) -> (String, usize) {
        let mut value = String::new();
        loop {
            match chars[at] {
                '"' => return (value, at + 1),
                '\\' => {
                    at += 1;
                    match chars[at] {
                        '\n' => {
                            while chars[at].is_whitespace() {
                                if chars[at] == '\n' {
                                    *line += 1;
                                }
                                at += 1;
                            }
                            continue;
                        }
                        'n' => value.push('\n'),
                        'r' => value.push('\r'),
                        't' => value.push('\t'),
                        '0' => value.push('\0'),
                        'u' => {
                            let close = at
                                + chars[at..]
                                    .iter()
                                    .position(|c| *c == '}')
                                    .expect("a unicode escape closes");
                            let hex: String = chars[at + 2..close].iter().collect();
                            value.push(
                                char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap(),
                            );
                            at = close;
                        }
                        'x' => {
                            let hex: String = chars[at + 1..at + 3].iter().collect();
                            value.push(char::from(u8::from_str_radix(&hex, 16).unwrap()));
                            at += 2;
                        }
                        escaped @ ('"' | '\\' | '\'') => value.push(escaped),
                        other => panic!("unexpected escape \\{other} on line {line}"),
                    }
                    at += 1;
                }
                c => {
                    if c == '\n' {
                        *line += 1;
                    }
                    value.push(c);
                    at += 1;
                }
            }
        }
    }

    /// The string literals of `source` a user can read, as `(line, text)`: every literal
    /// outside the `#[cfg(test)]` items, the log macros, the `SELF_TRUST_LABEL` a trust
    /// file stores, and the keys a `NoticeText::from_template` call names its placeholders
    /// by.
    fn shown_literals(source: &str) -> Vec<(usize, String)> {
        let tokens = tokens(source);
        let punct = |at: usize, wanted: char| matches!(tokens.get(at), Some((_, Token::Punct(c))) if *c == wanted);
        let word = |at: usize| match tokens.get(at) {
            Some((_, Token::Word(word))) => word.as_str(),
            _ => "",
        };
        let closing = |open: usize| {
            let mut depth = 0usize;
            for (at, (_, token)) in tokens.iter().enumerate().skip(open) {
                match token {
                    Token::Punct('(' | '[' | '{') => depth += 1,
                    Token::Punct(')' | ']' | '}') => {
                        depth -= 1;
                        if depth == 0 {
                            return at + 1;
                        }
                    }
                    _ => {}
                }
            }
            panic!("the bracket on line {} never closes", tokens[open].0);
        };
        let next_of = |from: usize, ends: &[char]| {
            (from..tokens.len())
                .find(|at| ends.iter().any(|end| punct(*at, *end)))
                .expect("the item ends")
        };
        let mut literals = Vec::new();
        let mut template_ends = 0;
        let mut at = 0;
        while at < tokens.len() {
            let cfg_test = punct(at, '#')
                && punct(at + 1, '[')
                && word(at + 2) == "cfg"
                && punct(at + 3, '(')
                && word(at + 4) == "test"
                && punct(at + 5, ')')
                && punct(at + 6, ']');
            if cfg_test {
                let end = next_of(at + 7, &[';', '{']);
                at = if punct(end, '{') {
                    closing(end)
                } else {
                    end + 1
                };
                continue;
            }
            if matches!(word(at), "debug" | "info" | "warn" | "error" | "trace")
                && punct(at + 1, '!')
                && punct(at + 2, '(')
            {
                at = closing(at + 2);
                continue;
            }
            if word(at) == "const" && word(at + 1) == "SELF_TRUST_LABEL" {
                at = next_of(at, &[';']) + 1;
                continue;
            }
            if word(at) == "from_template" && punct(at + 1, '(') {
                template_ends = closing(at + 1);
            }
            if let (line, Token::Literal(literal)) = &tokens[at] {
                let template_key = at < template_ends
                    && punct(at - 1, '(')
                    && punct(at + 1, ',')
                    && literal.chars().all(|c| c.is_ascii_lowercase() || c == '_');
                if !template_key {
                    literals.push((*line, literal.clone()));
                }
            }
            at += 1;
        }
        literals
    }

    /// `literal` lowercased, without the tokens that spell a protocol word but are not
    /// prose: a format placeholder such as `{identity}`, filled at run time with a hash or
    /// a name; the `rotate-identity` verb, which keeps its name; and the key's file name,
    /// `mesh/identity.key`.
    fn prose_of(literal: &str) -> String {
        without_placeholders(
            &["rotate-identity", "mesh/identity.key"]
                .iter()
                .fold(literal.to_ascii_lowercase(), |text, token| {
                    text.replace(token, "")
                }),
        )
    }

    /// `text` without its format placeholders, such as `{identity}` or `{PREFIX}`.
    fn without_placeholders(text: &str) -> String {
        let mut prose = String::new();
        let mut rest = text.to_string();
        while let Some(open) = rest.find('{') {
            prose.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            let name = after.split([':', '}']).next().unwrap_or_default();
            let placeholder = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
                && after.contains('}');
            rest = if placeholder {
                after[after.find('}').unwrap() + 1..].to_string()
            } else {
                prose.push('{');
                after.to_string()
            };
        }
        prose + &rest
    }

    const PROTOCOL_WORDS: [&str; 6] = [
        "this node",
        "identity",
        "identities",
        "destination",
        "instance",
        "knock",
    ];

    /// `line: word in literal` for each literal of `source` a user reads that spells a
    /// protocol word.
    fn protocol_word_hits(source: &str) -> Vec<String> {
        shown_literals(source)
            .into_iter()
            .filter_map(|(line, literal)| {
                let prose = prose_of(&literal);
                PROTOCOL_WORDS
                    .iter()
                    .find(|word| prose.contains(*word))
                    .map(|word| format!("{line}: {word:?} in {literal:?}"))
            })
            .collect()
    }

    /// The production code of each file of the module `name` declared in `src/<dir>`, as
    /// `(path, code)`, so a scan keyed by the module still reads code moved into a child
    /// file.
    fn module_production(dir: &[&str], name: &str) -> Vec<(String, String)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dir = dir
            .iter()
            .fold(root.join("src"), |path, segment| path.join(segment));
        source_scan::module_files(&dir, name)
            .into_iter()
            .map(|path| {
                let shown = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                (shown, source_scan::production_code(&path).join("\n"))
            })
            .collect()
    }

    /// The help's rule holds for every line the REPL prints: no result, refusal or
    /// question in the REPL mesh module says this node, identity, destination, instance or
    /// knock. The scan reads the module's own literals, so a line that slips back fails
    /// here.
    #[test]
    fn no_shown_literal_says_this_node_identity_destination_instance_or_knock() {
        let fixture = r##"
fn shown() {
    debug!("this node is quiet");
    bail!("Rotate with .mesh config rotate-identity --confirm rotate-<key-short>; {identity} lives in mesh/identity.key");
    let row = NoticeText::from_template("to {destination}", &[("destination", d)], &[]);
    let c = ('"', 'a', '\'');
    out_text(r#"the "instance" stays"#);
    out_text("It knocked\
        twice.");
}
const PEOPLE_UNDER_THE_HOOD: &str = "a session is a destination";
#[cfg(test)]
mod tests {
    const HIDDEN: &str = "this node";
}
"##;
        assert_eq!(
            protocol_word_hits(fixture),
            [
                "7: \"instance\" in \"the \\\"instance\\\" stays\"",
                "8: \"knock\" in \"It knockedtwice.\"",
                "11: \"destination\" in \"a session is a destination\"",
            ],
            "the scan misreads its fixture"
        );

        let sources = module_production(&["repl"], "mesh");
        let read: usize = sources
            .iter()
            .map(|(_, code)| shown_literals(code).len())
            .sum();
        assert!(read > 1000, "the scan read only {read} literals");
        let hits: Vec<String> = sources
            .iter()
            .flat_map(|(path, code)| {
                protocol_word_hits(code)
                    .into_iter()
                    .map(move |hit| format!("{path}:{hit}"))
            })
            .collect();
        assert!(
            hits.is_empty(),
            "the REPL mesh module prints protocol words a user should not read:\n{}",
            hits.join("\n")
        );
    }

    const USER_MODEL_WORDS: [&str; 4] = ["peer", "owner", "person", "node"];

    /// `line: word in literal` for each literal of `source` a user reads that names
    /// someone on the mesh other than as a user or a session. `propagation_node` is a
    /// config key,
    /// `--peer` is a flag, `not_trusted_by_peer` is an outcome a tool returns, `peer` in
    /// backticks, or quoted as a JSON key (`"peer":`), is the key a tool argument or
    /// result names a session by,
    /// `SeTakeOwnershipPrivilege` is the Windows privilege `takeown` needs, and a bare
    /// lowercase word, key or path, or an all-caps identifier such as an environment
    /// variable name, alone or built around placeholders, is never prose. The match
    /// ignores case, so a sentence that opens on one of the words is caught too.
    fn user_model_word_hits(source: &str) -> Vec<String> {
        shown_literals(source)
            .into_iter()
            .filter(|(_, literal)| {
                let bare = without_placeholders(literal);
                let lowercase = bare
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_./-".contains(c));
                let all_caps = bare
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
                !lowercase && !all_caps
            })
            .filter_map(|(line, literal)| {
                let prose = prose_of(&literal)
                    .replace("mesh__peers", "")
                    .replace("propagation_node", "")
                    .replace("--peer", "")
                    .replace("not_trusted_by_peer", "")
                    .replace("`peer`", "")
                    .replace("\"peer\":", "")
                    .replace("setakeownershipprivilege", "")
                    .replace("the person you are inviting", "");
                USER_MODEL_WORDS
                    .iter()
                    .find(|word| prose.contains(*word))
                    .map(|word| format!("{line}: {word:?} in {literal:?}"))
            })
            .collect()
    }

    /// Every help, result and tool line speaks of users, sessions and envoys: no literal
    /// a user or a model reads in the REPL mesh module, in src/mesh, in the mesh tools or
    /// in the untrusted-content fence markers says peer, owner, person or node.
    #[test]
    fn no_shown_literal_says_peer_owner_person_or_node() {
        let fixture = r##"
fn shown() {
    debug!("the peer is quiet");
    out_text("the mailbox server holds it; `--peer <who>` narrows it");
    let row = NoticeText::from_template("to {peer}", &[("peer", d)], &[]);
    out_text("every trusted peer");
    bail!("its owner decides");
    out_text("Peer said no; see scope.peer/1");
    out_text("Returns not_trusted_by_peer when `peer` has not trusted you");
    out_text("Lists `peers` you trust");
    let name = format!("{PREFIX}peers");
    let env = "COYOTE_MESH_PEER_DESTINATION";
    out_text("Set COYOTE_MESH_PEER_NAME to name the peer");
    out_text("taking over a file needs SeTakeOwnershipPrivilege");
    out_text("Run mesh__request_access {\"peer\": \"{dest}\"} to ask the peer");
    out_text("Run mesh__request_access {\"peer\": \"{dest}\"} to ask");
}
const ENVOY_UNDER_THE_HOOD: &str = "a session is a destination on a node";
pub(crate) const SELF_TRUST_LABEL: &str = "this node";
const OTHER_LABEL: &str = "this node";
"##;
        assert_eq!(
            user_model_word_hits(fixture),
            [
                "6: \"peer\" in \"every trusted peer\"",
                "7: \"owner\" in \"its owner decides\"",
                "8: \"peer\" in \"Peer said no; see scope.peer/1\"",
                "10: \"peer\" in \"Lists `peers` you trust\"",
                "13: \"peer\" in \"Set COYOTE_MESH_PEER_NAME to name the peer\"",
                "15: \"peer\" in \"Run mesh__request_access {\\\"peer\\\": \\\"{dest}\\\"} to ask the peer\"",
                "18: \"node\" in \"a session is a destination on a node\"",
                "20: \"node\" in \"this node\"",
            ],
            "the scan misreads its fixture"
        );

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mesh_sources: Vec<(String, String)> =
            source_scan::rust_files(&[&root.join("src").join("mesh")])
                .into_iter()
                .filter(|path| !source_scan::is_test_file(path))
                .map(|path| {
                    let shown = path
                        .strip_prefix(root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    (shown, source_scan::production_code(&path).join("\n"))
                })
                .collect();
        for kept in [
            "request/error.rs",
            "decline.rs",
            "file_share/mod.rs",
            "file_share/serve.rs",
            "file_share/client.rs",
            "file_share/memory.rs",
            "file_share/wording.rs",
            "message.rs",
            "card.rs",
            "card_memory.rs",
            "access.rs",
            "knock.rs",
            "idle.rs",
            "trust/mod.rs",
            "trust/file.rs",
            "trust/reload.rs",
            "trust/events.rs",
            "trust/key_change.rs",
            "trust/names.rs",
        ] {
            assert!(
                mesh_sources.iter().any(|(path, _)| path.ends_with(kept)),
                "the scan skipped src/mesh/{kept}"
            );
        }
        assert!(
            !mesh_sources
                .iter()
                .any(|(path, _)| path.contains("conformance") || path.ends_with("pins.rs")),
            "the scan read a test-only module"
        );
        let mesh_shown: usize = mesh_sources
            .iter()
            .map(|(_, code)| shown_literals(code).len())
            .sum();
        assert!(
            mesh_shown >= 1_000,
            "the scan reads only {mesh_shown} shown literals under src/mesh, so a blanked or empty read would pass it with no hit"
        );
        let mut sources = Vec::new();
        for (dir, name) in [
            ("repl", "mesh"),
            ("function", "mesh"),
            ("utils", "untrusted_content"),
        ] {
            let module = module_production(&[dir], name);
            let shown: usize = module
                .iter()
                .map(|(_, code)| shown_literals(code).len())
                .sum();
            assert!(
                !module.is_empty() && shown >= 5,
                "the scan does not reach the shown literals of src/{dir}/{name}"
            );
            sources.extend(module);
        }
        sources.extend(mesh_sources);
        let hits: Vec<String> = sources
            .into_iter()
            .flat_map(|(path, source)| {
                user_model_word_hits(&source)
                    .into_iter()
                    .map(move |hit| format!("{path}:{hit}"))
            })
            .collect();
        assert!(
            hits.is_empty(),
            "these print peer, owner, person or node where a user reads it:\n{}",
            hits.join("\n")
        );
    }

    #[test]
    fn a_join_prints_one_line_naming_you_and_the_help() {
        let destination = "ab".repeat(16);
        assert_eq!(
            joined_line("review", &destination, false),
            "Joined the mesh as you / review (abababab); .mesh help shows the commands and what they mean."
        );
        assert_eq!(
            joined_line("review", &destination, true),
            "Joined the mesh as you / review (abababab) with a new address; .mesh help shows the commands and what they mean."
        );
        assert_eq!(
            joined_line("", &destination, false),
            "Joined the mesh as you (abababab); .mesh help shows the commands and what they mean."
        );
        assert_eq!(
            CommandPrefix::Slash.render_hints(&joined_line("review", &destination, false)),
            "Joined the mesh as you / review (abababab); /mesh help shows the commands and what they mean."
        );
    }

    /// Every pointer line a long listing ends with, word for word, and each names a group
    /// whose help explains what it says it does.
    #[test]
    fn each_pointer_line_names_the_help_that_explains_it() {
        let pointers = [
            (
                "people",
                "the columns, states and names",
                "`.mesh people help` says what the columns, states and names mean.",
                "no route",
            ),
            (
                "messaging",
                "the states of a question",
                "`.mesh messaging help` says what the states of a question mean.",
                "answered, awaiting the model",
            ),
            (
                "messaging",
                "the sync counts",
                "`.mesh messaging help` says what the sync counts mean.",
                "sync counts",
            ),
            (
                "envoy",
                "escalated questions and their states",
                "`.mesh envoy help` says what escalated questions and their states mean.",
                "awaiting your answer",
            ),
            (
                "files",
                "access requests and grants",
                "`.mesh files help` says what access requests and grants mean.",
                "access request",
            ),
            (
                "files",
                "the verdicts",
                "`.mesh files help` says what the verdicts mean.",
                "built-in deny",
            ),
        ];
        for (group, what, line, word) in pointers {
            assert_eq!(help_pointer(group, what), line);
            assert!(
                flat(&render_group_help(group))
                    .iter()
                    .any(|row| row.starts_with(&format!("{word} | "))),
                "{group} help explains {word}"
            );
        }
    }
}

/// Which access verb does what, as the owner asks it, and the states they move a user
/// between.
const ACCESS_GUIDE: &str = "\
Which one do I want?
  You want                                             Run
  them to message you, ask your envoy, fetch files     .mesh access trust user <who>  (every session of theirs, now and later)
                                                       .mesh access trust session <who>  (that one session)
  them to stop, but still be able to ask again         .mesh access revoke user <who>  or  .mesh access revoke session <who>
  them to stop, with their requests ignored too        .mesh access block user <who>  or  .mesh access block session <who>
  them able to ask again after a block                 .mesh access unblock user <who>  or  .mesh access unblock session <who>
  them a stranger: no names, blocks or memory left     .mesh access forget user <who>
  to see who asks you to trust them                    .mesh access requests
  a session to trust you                               .mesh access ask <session>

stranger -trust-> trusted -revoke-> known -block-> blocked; forget -> stranger

`user <who>` acts on a user: every session of theirs, now and later. `session <who>` acts on that one session. <who> is a name, <user>/<session>, a session's name, or 8 or more characters of a user ID or session address; a session named after `user` stands for its user.";

/// What the access words stand for underneath, defined once.
const ACCESS_UNDER_THE_HOOD: &str = "\
Under the hood: a user is known by their user ID and a session by its session address. Known means your trust list, mesh/trust.yaml, still holds a record of the user that grants nothing: every session of theirs is refused, but their requests to be trusted are listed. Blocking a user drops their requests without a word; blocking a session refuses it whatever its user's standing.";

fn group_heading(group: &str) -> String {
    let summary = GROUPS
        .iter()
        .find(|spec| spec.name == group)
        .map(|spec| spec.summary)
        .unwrap_or_default();
    format!("{group}: {summary}")
}

/// The argument a listing row spells out after the command. Rows name the bare command,
/// but accept is only ever typed with the code someone sent back.
fn listing_argument(group: &str, verb: &str) -> &'static str {
    match (group, verb) {
        ("invite", "accept") => " <reply-code>",
        _ => "",
    }
}

/// `group`'s name and summary, then its commands as a table, each with its summary, the
/// line naming the command the group runs alone when it has one, and the line naming
/// `--help` for the usage.
fn render_group_listing(group: &str) -> String {
    let mut table = mesh_table(&["command", "what it does"]);
    for spec in COMMANDS.iter().filter(|spec| spec.group == group) {
        table.add_row([
            format!(
                ".mesh {group} {}{}",
                spec.verb,
                listing_argument(group, spec.verb)
            ),
            spec.summary.to_string(),
        ]);
    }
    let default = group_default(group)
        .map(|verb| {
            format!("`.mesh {group}` alone, or followed by flags, runs `.mesh {group} {verb}`.\n")
        })
        .unwrap_or_default();
    format!(
        "{}\n{table}\n{default}`.mesh {group} <command> --help` shows a command's usage.",
        group_heading(group)
    )
}

/// A command's `--help`, also printed when it is typed without what it needs: the usage,
/// then its summary and its note.
pub(super) fn render_verb_help(group: &str, verb: &str) -> String {
    match verb_spec(group, verb) {
        Some(VerbSpec {
            usage,
            summary,
            note,
            ..
        }) => match note {
            Some(note) => format!("Usage: {usage}\n  {summary}\n  {note}"),
            None => format!("Usage: {usage}\n  {summary}"),
        },
        None => render_help(),
    }
}

/// The `people help` row that teaches typing a name in place of a user ID or address.
pub(super) const NAME_ADDRESSING_LINE: &str = "Type a user, a session or <user>/<session> in place of a user ID or address, as in `.mesh people status <user>/<session>` or `.mesh messaging send <session> <text>`; `.mesh people name <user> \"name\"` names a user and `.mesh session name <user>/<session> \"label\"` labels one of their sessions.";

/// What each word of the `.mesh people list` trust column means, in `TRUST_LABELS` order.
pub(super) fn trust_concepts() -> [(&'static str, &'static str); 5] {
    let [trusted, known, untrusted, blocked_session, blocked_user] = TRUST_LABELS;
    [
        (
            trusted,
            "This session may message you, ask your envoy and fetch your shared files.",
        ),
        (known, "You know its user, but this session is not trusted."),
        (untrusted, "Nothing is known about it."),
        (
            blocked_session,
            "You refused this session with `.mesh access block session <who>`.",
        ),
        (
            blocked_user,
            "You refused its user with `.mesh access block user <who>`.",
        ),
    ]
}

/// What `people help` explains: who a row is, the trust column, the state markers, the
/// names and the user IDs and addresses.
pub(super) fn people_concepts() -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = [
        (
            "user",
            "Someone, or one installation, which can run several sessions.".to_string(),
        ),
        (
            "session",
            "One running session of a user; each row of `.mesh people list` is one.".to_string(),
        ),
        (
            YOU,
            format!(
                "Your own sessions on this config dir, by session name when it runs on this computer,{ENDED_SESSION_MARK} once it has stopped."
            ),
        ),
        (
            "names",
            "A user or session shows the name you gave it, else the one it advertised (its own text), else its short user ID or short address.".to_string(),
        ),
    ]
    .into_iter()
    .map(|(word, meaning)| (word.to_string(), meaning))
    .collect();
    rows.extend(
        trust_concepts()
            .into_iter()
            .map(|(word, meaning)| (word.to_string(), meaning.to_string())),
    );
    rows.extend(
        [
            (
                "stale",
                format!(
                    "{STALE_LEGEND_LEAD}{}+ {}{STALE_LEGEND_DROPPED}{}.",
                    PEER_STALE_AFTER.as_secs() / HEARTBEAT_PERIOD_SECS,
                    heartbeat_cadence(),
                    period_text(PEER_TTL)
                ),
            ),
            (
                "superseded",
                "This user moved to the session named.".to_string(),
            ),
            (
                "left",
                "The session said it was leaving the mesh; this clears once it is seen online again.".to_string(),
            ),
            (
                "no route",
                "It is not reachable right now: a relay that restarted cannot reach it until the session is seen again, and a failed connection stays failed until a new one is made; or the session has ended. Wait until it is seen online again and run .mesh people list again.".to_string(),
            ),
            (
                "user ID / address",
                "<user ID> / <session address>, shortened to 8 characters; `.mesh people info <who>` shows them whole.".to_string(),
            ),
            ("addressing", NAME_ADDRESSING_LINE.to_string()),
        ]
        .into_iter()
        .map(|(word, meaning)| (word.to_string(), meaning)),
    );
    rows
}

/// The heartbeat period as the adjective before `heartbeats` in the legend: `hourly` at
/// exactly one hour, which is the Reticulum announce-rate default the constant follows,
/// else the period spelled out, as in `15-minute`.
fn heartbeat_cadence() -> String {
    match HEARTBEAT_SECS {
        3600 => HOURLY_CADENCE.to_string(),
        secs if secs % 3600 == 0 => format!("{}-hour", secs / 3600),
        secs if secs % 60 == 0 => format!("{}-minute", secs / 60),
        secs => format!("{secs}-second"),
    }
}

pub(crate) const HOURLY_CADENCE: &str = "hourly";

#[cfg(test)]
mod tests;
