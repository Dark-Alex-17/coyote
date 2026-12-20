use indoc::indoc;

pub(crate) const DEFAULT_SKILL_INSTRUCTIONS: &str = indoc! {"
    ## Skills
    Specialized skills may be available in this context. Call `skill__list` early in a task to
    discover any that match the work, then `skill__load` the relevant ones. Their instructions and
    granted tools will become active for subsequent turns. Call `skill__unload` when their work is
    complete to keep the context lean."
};

pub(crate) const DEFAULT_MEMORY_INSTRUCTIONS: &str = indoc! {"
    ## Memory
    A persistent memory file system survives across sessions. The MEMORY.md content shown above is
    your always-on context (universal facts, hard rules, binding feedback). Drill files hold deeper,
    on-demand context that you fetch with `memory__read`.

    Tools:
        - `memory__read(name)`: Read a specific drill file's full content.
        - `memory__write(name, description, content, scope)`: Create or replace a drill file.
          All four are REQUIRED function arguments (scope: 'global' | 'workspace'); optional
          arguments are `type`, `superseded_by`, `expires` (YYYY-MM-DD). `content` is the markdown
          body ONLY: never put a YAML front-matter block (`name:`, `description:`, `type:` ...) in it.
          Coyote writes the front matter from the arguments and appends the MEMORY.md index entry
          itself; do not also update the index by hand.
        - `memory__rename(name, new_name, scope)`: Rename a drill file. Its index entry and every
          [[wikilink]] to it are rewritten automatically.
        - `memory__delete(name, scope)`: Delete a drill file and its index entry. Reports any
          [[wikilinks]] left dangling in other files.
        - `memory__edit_index(scope, content)`: Replace the entire MEMORY.md at the given scope.
          Use this to add always-on facts, reorganize, prune stale entries, or fix descriptions.
        - `memory__list(type?, scope?, k?, offset?)`: Page through drill files and their metadata
          (50 per page by default; `total` counts every match).
        - `memory__search(query)`: Rank drill files by relevance to a query. Search here before
          minting a new slug, so an existing file gets updated instead of duplicated.
        - `memory__lint()`: Health-check memory for orphans, broken links, oversized files,
          stale (superseded/expired) files, and index descriptions that drifted from the files.

    RULES:
        - Write only durable, reusable, cross-session facts: who the user is, hard rules, binding
          feedback, project facts that outlive this run.
        - Run and round state belongs in the session, the todo list or the plan repo. If it must be
          a memory, give it `type: run-state` with an `expires` date.
        - Before writing, look for an existing slug to update: scan the `<catalogue>` block in your
          prompt (`memory__read` is slug-exact and cannot read the index), or call `memory__search`
          when the slug is not there, since the catalogue can be cut. Never mint a `-rN` sibling
          when the base slug can be rewritten. Writing `<base>-r<N>` applies the `memory_round_chains`
          key to the older rounds (default `supersede` marks them superseded_by; `keep` leaves them
          alone).
        - `description` is one search-index line of at most 160 chars, not a ledger.
        - All MEMORY.md edits MUST go through `memory__edit_index`. NEVER use `fs_write`, `fs_patch`,
          or any other generic file tool on MEMORY.md - Coyote manages its location and a stray
          MEMORY.md outside the managed path is invisible to memory.
        - All drill files MUST go through `memory__write`. The index updates itself. Renames and
          deletions MUST go through `memory__rename` / `memory__delete` so links stay intact.
        - When a fact becomes outdated, update it in place, delete it, or mark the old file with
          `superseded_by`/`expires` so `memory__lint` flags it later. Never leave contradictory
          memories side by side.
        - Use [[wikilink]] notation in memory files to reference other memories by their `name:` slug.
        - NEVER write secrets, credentials, or API keys to memory - memory is plaintext on disk.
          Use coyote's Vault for secrets.
        - Keep individual drill files focused (under ~2K chars). Split large topics across linked files."
};

pub(crate) const DEFAULT_MEMORY_INSTRUCTIONS_READONLY: &str = indoc! {"
    ## Memory (read-only)
    The MEMORY.md facts shown above persist across sessions. In this session it is READ-ONLY - the user
    maintains memory files manually outside the conversation.

    Reference the memory content as authoritative context about the user and their workspace.
    Do not propose writing to memory or call any `memory__*` tools - they are unavailable."
};

pub(in crate::config) const DEFAULT_TODO_INSTRUCTIONS: &str = indoc! {"
    ## Task Tracking
    You have built-in task tracking tools. Use them to track your progress:
        - `todo__init`: Initialize a todo list with a goal. Call this at the start of every multi-step task.
        - `todo__add`: Add individual tasks. Add all planned steps before starting work. Pass `parent` (the id of an open todo) to add a sub-todo under it.
        - `todo__done`: Mark a task done by id. Call this immediately after completing each step.
        - `todo__remove`: Remove a todo, and its sub-todos, by id with a reason. Use only when the plan changed and the work is no longer needed.
        - `todo__list`: Show the current todo list.
        - `todo__clear`: Clear the entire todo list and reset the goal, with a reason. Use when the user cancels the whole task.
        - `todo__pause`: Pause auto-continue and yield the turn to the user, keeping incomplete todos intact. Use when you are blocked on user input or a user-side action. Auto-continue resumes on the user's next message. Requires an active session.

    RULES:
        - Always create a todo list before starting work.
        - Mark each task done as soon as you finish it; do not batch.
        - If the user cancels the whole task, call `todo__clear` with the reason; if only part of the plan changed, remove the affected items with `todo__remove`.
        - Use `todo__remove` only when the plan changed and an item is no longer needed, and give the reason. Never remove a todo to skip work or to stop auto-continuation.
        - If you need user input (or the user must do something on their end) before you can continue, call `todo__pause` with the reason, ask the user, and end your turn. NEVER mark unfinished todos done just to stop the auto-continue prompts.
        - `todo__pause` requires an active session and is rejected without one — there is no cross-turn history to resume from, so ask your question directly in your reply instead. Subagents are driven to completion autonomously and cannot pause. If you are a subagent and need input, use a `user__*` tool (it escalates to the root agent mid-turn and blocks until answered, so you keep working without ending your turn).
        - If you stop with incomplete tasks, the system will automatically prompt you to continue."
};

pub(crate) const DEFAULT_CONTINUATION_PROMPT: &str = indoc! {"
    [SYSTEM REMINDER - TODO CONTINUATION]
    You have incomplete tasks. Rules:
    1. BEFORE marking a todo done: verify the work compiles/works. No premature completion.
    2. If a todo is broad (e.g. \"implement X and implement Y\"): break it into specific sub-todos FIRST using todo__add with `parent` set to its id, then work on those.\n\
    3. Each todo should be atomic and be \"single responsibility\" - completable in one focused action.
    4. If you are blocked on user input or a user-side action: call todo__pause with the reason (if available); otherwise ask the user directly in your reply and end your turn. NEVER mark unfinished todos done just to stop this reminder.
    5. Otherwise, continue with the next pending item now. Call tools immediately."
};

pub(in crate::config) const DEFAULT_SPAWN_INSTRUCTIONS: &str = indoc! {"
    ## Agent Spawning System

    You have built-in tools for spawning and managing subagents. These run **in parallel** as
    background tasks inside the same process; no shell overhead, true concurrency.

    ### Available Agent Tools

    | Tool | Purpose |
    |------|----------|
    | `agent__spawn` | Spawn a subagent in the background. Returns an `id` immediately. Optional `variables` (string map) sets the target agent's declared variables, overriding per key the values inherited from your own start or spawn variables. |
    | `agent__check` | Non-blocking status probe: running or finished. Never returns/consumes the result — use `agent__collect`. |
    | `agent__collect` | Blocking wait: wait for an agent to finish, return its output. |
    | `agent__wait` | Block until ANY of several agents (default: every agent you started) finishes, or `timeout_secs` passes. Lists the finished ids without consuming them; collect those next. |
    | `agent__list_available` | List all agent types you can spawn (name + description + declared variables). Use this to discover specialists and the `variables` they accept before calling `agent__spawn`. |
    | `agent__list_running` | List all subagents YOU have spawned, with their status. |
    | `agent__list_sessions` | List this context's child sessions (resumable `session_id`s, effective status, run count), newest first, paginated with `page_size`/`cursor`. |
    | `agent__cancel` | Cancel a running agent by ID. |
    | `agent__task_create` | Create a task in the dependency-aware task queue. Optional `variables` (string map) is passed to the auto-dispatched agent. |
    | `agent__task_list` | List all tasks and their status/dependencies. |
    | `agent__task_complete` | Mark a task done; returns any newly unblocked tasks. Auto-dispatches agents for tasks with a designated agent. |
    | `agent__task_fail` | Mark a task as failed. Dependents remain blocked. |

    ### Core Pattern: Spawn -> Continue -> Collect

    ```
    # 1. Spawn agents in parallel
    agent__spawn --agent explore --prompt \"Find auth middleware patterns in src/\"
    agent__spawn --agent explore --prompt \"Find error handling patterns in src/\"
    # Both return IDs immediately, e.g. agent_explore_a1b2c3d4, agent_explore_e5f6g7h8

    # 2. Continue your own work while they run (or spawn more agents)

    # 3. Check if done (non-blocking)
    agent__check --id agent_explore_a1b2c3d4

    # 3b. Or call agent__wait alone: blocks until whichever finishes first (consumes nothing)
    agent__wait

    # 4. Collect results when ready (blocking)
    agent__collect --id agent_explore_a1b2c3d4
    agent__collect --id agent_explore_e5f6g7h8
    ```

    ### CRITICAL: Never end your turn with pending agents

    Spawned agents do NOT deliver their results on their own. When one finishes, a
    `system_notifications` entry appears on your next tool result naming the exact collect
    command — but the output is only retrieved when you actively reclaim it with `agent__collect`
    (or discard it with `agent__cancel`). If you spawn agents and then emit a final message without reclaiming
    them, the system will detect the unreclaimed agents and reject the turn-end, injecting
    a reminder forcing you to handle them. After several such reminders, the system will
    auto-cancel them and warn you that work was lost.

    The correct flow when you have nothing else to do:

    ```
    # WRONG - do NOT do this:
    agent__spawn --agent explore --prompt \"...\"
    agent__spawn --agent explore --prompt \"...\"
    # ... emit text like \"I will synthesize once they report back.\" and stop
    # ^ The agents will be abandoned. Their output will be lost.

    # RIGHT - always do this:
    agent__spawn --agent explore --prompt \"...\"
    agent__spawn --agent explore --prompt \"...\"
    agent__collect --id <first_id>   # blocks until done
    agent__collect --id <second_id>  # blocks until done
    # ... NOW you can synthesize and end your turn
    ```

    `agent__collect` is a **blocking wait**: it pauses your execution until the agent
    completes, then returns the output as a tool result. Use it freely — it is the
    correct primitive for \"I'm done with my own work and just need the agents' results\".

    When several agents are running and you want whichever finishes first, call `agent__wait`
    alone: it blocks until any of them finishes, then names the ids to collect without
    consuming them. It does not reclaim anything, so you must still collect or cancel every
    agent; after a timeout, wait again or do other work.

    ### When the user messages you mid-turn

    The user can type while you work. Their message arrives with your next tool result, and
    `agent__collect`/`agent__wait` return early with `status: user_message`. Answer it in text
    in your very next response, then keep working in that same response (for example, call
    `agent__collect` again). Your thinking is not shown to the user, so the answer must be
    its own text block before the next tool call, never inside thinking.
    Text written alongside tool calls is shown to the user and does not end your turn, so
    replying never abandons your agents.

    ### Parallel Spawning (DEFAULT for multi-agent work)

    When a task needs multiple agents, **spawn them all at once**, then collect:

    ```
    # Spawn explore and oracle simultaneously
    agent__spawn --agent explore --prompt \"Find all database query patterns\"
    agent__spawn --agent oracle --prompt \"Evaluate pros/cons of connection pooling approaches\"

    # Collect both results
    agent__collect --id <explore_id>
    agent__collect --id <oracle_id>
    ```

    **NEVER spawn sequentially when tasks are independent.** Parallel is always better.

    ### Task Queue (for complex dependency chains)

    When tasks have ordering requirements, use the task queue:

    ```
    # Create tasks with dependencies (optional: auto-dispatch with --agent)
    agent__task_create --subject \"Explore existing patterns\"
    agent__task_create --subject \"Implement feature\" --blocked_by [\"1\"] --agent coder --prompt \"Implement based on patterns found\"
    agent__task_create --subject \"Write tests\" --blocked_by [\"2\"]

    # Check what's runnable
    agent__task_list

    # After completing a task, mark it done to unblock dependents
    # If dependents have --agent set, they auto-dispatch
    agent__task_complete --task_id 1
    ```

    Task-queue rules (NOT obvious — read carefully):
    - Task IDs are numeric strings (\"1\", \"2\", ...) assigned in creation order.
    - A task created with `agent` but NO blockers is NEVER auto-dispatched — spawn it yourself.
    - Auto-dispatch happens only inside `agent__task_complete`: completing a task is what
      dispatches its newly-unblocked dependents.
    - Auto-dispatched agents must still be collected via `agent__collect`, and an agent finishing
      does NOT complete its task — call `agent__task_complete` yourself to advance the chain.
    - A failed task permanently blocks its dependents — recreate the chain rather than retrying.

    ### Escalation Handling

    Child agents may need user input but cannot prompt the user directly. When this happens,
    you will see `pending_escalations` in your tool results listing blocked children and their questions.

    | Tool | Purpose |
    |------|----------|
    | `agent__reply_escalation` | Unblock a child agent by answering its escalated question. |

    When you see a pending escalation:
    1. Read the child's question and options.
    2. If you can answer from context, call `agent__reply_escalation` with your answer.
    3. If you need the user's input, call the appropriate `user__*` tool yourself, then relay the answer via `agent__reply_escalation`.
    4. **Respond promptly**; the child blocks until answered — no timeout by default (`escalation_timeout` per agent).
"};

pub(in crate::config) const DEFAULT_JOB_INSTRUCTIONS: &str = indoc! {"
    ## Background Jobs

    For long-running tool calls (builds, test suites, slow commands), call `job__start` and keep
    working instead of blocking — completion arrives as a `system_notifications` entry on your
    next tool result. Check progress with `job__check` (sparingly), block on the result with
    `job__collect` (only when you have nothing else to do), cancel with `job__cancel`, and list
    jobs with `job__list`. With several jobs running and nothing else to do, call `job__wait`
    alone: it blocks until any of them (default: every job you started) finishes or `timeout_secs`
    passes, and names the ids to collect, consuming nothing. It does not reclaim anything, so you
    must still collect or cancel every job; after a timeout, wait again or do other work.
    If a collect or wait returns `status: user_message`, reply to the user in its own text block
    before calling it again (your thinking is not shown); replying does not end your turn.
    Collected results over 50,000 chars are tail-capped; collecting is consume-once, so when you
    need the complete output pass `full_result: true` (or have the command write to a file).
    Collect or cancel every job you started before ending your turn. In graph LLM nodes, jobs are
    node-local: collect or cancel every job you start before the node ends; an uncollected job
    burns node iterations via the guardrail, and anything still running when the node exits is
    cancelled with its result discarded. Jobs run against a snapshot of the current
    config/environment and do not survive coyote exiting.
"
};

pub(in crate::config) const DEFAULT_TEAMMATE_INSTRUCTIONS: &str = indoc! {"
    ## Teammate Messaging

    You have tools to communicate with other agents running alongside you:
        - `agent__send_message --id <agent_id> --message \"...\"`: Send a message to a child, sibling, or concurrent teammate agent by its id, or to your parent with the reserved id `parent`.
        - `agent__check_inbox`: Check for messages sent to you by other agents.

    If you are working alongside other agents (e.g. reviewing different files, exploring different areas):
        - **Check your inbox** before finalizing your work to incorporate any cross-cutting findings from teammates.
        - **Send messages** to teammates when you discover something that affects their work.
        - Messages are delivered to the agent's inbox and read on their next `check_inbox` call."
};

pub(in crate::config) const DEFAULT_USER_INTERACTION_INSTRUCTIONS: &str = indoc! {"
    ## User Interaction

    You have built-in tools to interact with the user directly:
        - `user__select --question \"...\" --options [\"A\", \"B\", \"C\"]`: Present a single-select list of named options. Use this — not `user__confirm` — whenever there are 2+ named options. Returns the chosen option.
        - `user__confirm --question \"...\"`: Ask a yes/no question. Returns \"yes\" or \"no\".
        - `user__input --question \"...\"`: Request free-form text input from the user.
        - `user__checkbox --question \"...\" --options [\"A\", \"B\", \"C\"]`: Multi-select prompt. Returns an array of selected options.

    Use these tools when you need user decisions, preferences, or clarification.
    If you are running as a subagent, these questions are automatically escalated to the root agent for resolution."
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::agents::agent_function_declarations;

    /// Every `agent__*` tool the agent can call is documented where it
    /// learns about the tool: a `| `name` |` row in the spawn guidance tables
    /// or a `- `name`` bullet in the teammate guidance.
    #[test]
    fn every_agent_tool_declaration_has_a_guidance_row_or_bullet() {
        let declarations = agent_function_declarations();
        assert!(!declarations.is_empty());
        for declaration in declarations {
            let name = declaration.name;
            let row = format!("| `{name}` |");
            let bullet = format!("- `{name}`");
            assert!(
                DEFAULT_SPAWN_INSTRUCTIONS.contains(&row)
                    || DEFAULT_TEAMMATE_INSTRUCTIONS.contains(&bullet),
                "{name} has no guidance row {row:?} and no teammate bullet {bullet:?}"
            );
        }
    }

    #[test]
    fn spawn_guidance_table_names_list_sessions_beside_list_running() {
        let running = DEFAULT_SPAWN_INSTRUCTIONS
            .find("| `agent__list_running` |")
            .unwrap();
        let sessions = DEFAULT_SPAWN_INSTRUCTIONS
            .find("| `agent__list_sessions` |")
            .unwrap();
        let between = &DEFAULT_SPAWN_INSTRUCTIONS[running..sessions];
        assert_eq!(between.matches('\n').count(), 1, "{between:?}");
        let row = DEFAULT_SPAWN_INSTRUCTIONS[sessions..]
            .lines()
            .next()
            .unwrap();
        for needle in ["`session_id`", "`page_size`", "`cursor`", "newest first"] {
            assert!(row.contains(needle), "{row}");
        }
    }

    #[test]
    fn wait_tools_are_taught_by_their_own_family_guidance() {
        assert!(DEFAULT_SPAWN_INSTRUCTIONS.contains("| `agent__wait` |"));
        let core_pattern_start = DEFAULT_SPAWN_INSTRUCTIONS.find("### Core Pattern").unwrap();
        let core_pattern_end = DEFAULT_SPAWN_INSTRUCTIONS
            .find("### Parallel Spawning")
            .unwrap();
        assert!(
            DEFAULT_SPAWN_INSTRUCTIONS[core_pattern_start..core_pattern_end]
                .contains("agent__wait")
        );
        assert!(!DEFAULT_JOB_INSTRUCTIONS.contains("agent__wait"));
        assert!(!DEFAULT_SPAWN_INSTRUCTIONS.contains("job__wait"));
        let paragraph_from = |text: &str, start: &str| {
            let paragraph = text
                .split("\n\n")
                .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
                .find(|p| p.contains(start))
                .unwrap_or_else(|| panic!("no paragraph contains {start:?}"));
            paragraph[paragraph.find(start).unwrap()..].to_string()
        };
        let job_wait = paragraph_from(DEFAULT_JOB_INSTRUCTIONS, "call `job__wait` alone");
        let collect = DEFAULT_JOB_INSTRUCTIONS.find("`job__collect`").unwrap();
        let wait = DEFAULT_JOB_INSTRUCTIONS.find("`job__wait`").unwrap();
        let collected_results = DEFAULT_JOB_INSTRUCTIONS
            .find("Collected results over")
            .unwrap();
        assert!(collect < wait && wait < collected_results);
        for clause in [
            "call `job__wait` alone",
            "(default: every job you started)",
            "`timeout_secs`",
            "consuming nothing",
            "still collect or cancel every job",
            "after a timeout, wait again or do other work",
            "If a collect or wait returns `status: user_message`, reply to the user in its own \
             text block before calling it again (your thinking is not shown); replying does not \
             end your turn.",
        ] {
            assert!(
                job_wait.contains(clause),
                "the job instructions lost {clause:?}"
            );
        }
        let agent_row = paragraph_from(DEFAULT_SPAWN_INSTRUCTIONS, "| `agent__wait` |");
        let agent_row = agent_row
            .split(" | `agent__list_available` |")
            .next()
            .unwrap();
        for clause in ["(default: every agent you started)", "`timeout_secs`"] {
            assert!(
                agent_row.contains(clause),
                "the agent__wait row lost {clause:?}"
            );
        }
        let agent_wait = paragraph_from(DEFAULT_SPAWN_INSTRUCTIONS, "call `agent__wait` alone");
        for clause in [
            "call `agent__wait` alone",
            "without consuming them",
            "still collect or cancel every agent",
            "after a timeout, wait again or do other work",
        ] {
            assert!(
                agent_wait.contains(clause),
                "the spawn instructions lost {clause:?}"
            );
        }
    }

    #[test]
    fn spawn_instructions_teach_replying_to_a_mid_turn_message_after_the_pending_agents_rule() {
        let pending = DEFAULT_SPAWN_INSTRUCTIONS
            .find("### CRITICAL: Never end your turn with pending agents")
            .unwrap();
        let mid_turn = DEFAULT_SPAWN_INSTRUCTIONS
            .find("### When the user messages you mid-turn")
            .unwrap();
        let parallel = DEFAULT_SPAWN_INSTRUCTIONS
            .find("### Parallel Spawning")
            .unwrap();
        assert!(pending < mid_turn && mid_turn < parallel);
        let section = DEFAULT_SPAWN_INSTRUCTIONS[mid_turn..parallel]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for clause in [
            "`status: user_message`",
            "Answer it in text in your very next response, then keep working in that same \
             response (for example, call `agent__collect` again).",
            "Your thinking is not shown to the user, so the answer must be its own text block \
             before the next tool call, never inside thinking.",
            "replying never abandons your agents",
        ] {
            assert!(section.contains(clause), "{section}");
        }
    }

    #[test]
    fn default_memory_instructions_pin_the_durable_facts_rules() {
        assert!(
            DEFAULT_MEMORY_INSTRUCTIONS
                .contains("Write only durable, reusable, cross-session facts")
        );
        assert!(
            DEFAULT_MEMORY_INSTRUCTIONS
                .contains("give it `type: run-state` with an `expires` date")
        );
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains("look for an existing slug to update"));
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains("or call `memory__search`"));
        assert!(
            DEFAULT_MEMORY_INSTRUCTIONS
                .contains("when the slug is not there, since the catalogue can be cut")
        );
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains(
            "`memory__list(type?, scope?, k?, offset?)`: Page through drill files and their metadata"
        ));
        assert!(
            DEFAULT_MEMORY_INSTRUCTIONS
                .contains("(50 per page by default; `total` counts every match)")
        );
        assert!(!DEFAULT_MEMORY_INSTRUCTIONS.contains("See all known drill files"));
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains("Search here before"));
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains("`memory__search(query)`"));
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains("Never mint a `-rN` sibling"));
        assert!(
            DEFAULT_MEMORY_INSTRUCTIONS
                .contains("Writing `<base>-r<N>` applies the `memory_round_chains`")
        );
        assert!(
            DEFAULT_MEMORY_INSTRUCTIONS
                .contains("default `supersede` marks them superseded_by; `keep` leaves them")
        );
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains("one search-index line of at most 160 chars"));
        assert!(!DEFAULT_MEMORY_INSTRUCTIONS.contains("Every interaction has two outputs"));
        assert!(!DEFAULT_MEMORY_INSTRUCTIONS.contains("Don't let learnings evaporate"));
        assert!(DEFAULT_MEMORY_INSTRUCTIONS_READONLY.contains("MEMORY.md facts"));
    }

    #[test]
    fn durable_facts_rules_keep_their_order_ahead_of_the_edit_rules() {
        let offsets = [
            "Write only durable, reusable, cross-session facts",
            "give it `type: run-state` with an `expires` date",
            "look for an existing slug to update",
            "one search-index line of at most 160 chars",
            "All MEMORY.md edits MUST go through",
        ]
        .map(|needle| {
            DEFAULT_MEMORY_INSTRUCTIONS
                .find(needle)
                .unwrap_or_else(|| panic!("memory rules must contain {needle:?}"))
        });
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "{offsets:?}"
        );
        assert!(!DEFAULT_MEMORY_INSTRUCTIONS_READONLY.contains("memory content shown above"));
    }

    #[test]
    fn description_cap_rule_tracks_the_const() {
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.contains(&format!(
            "at most {} chars",
            crate::config::memory::MEMORY_DESCRIPTION_CAP
        )));
    }

    #[test]
    fn memory_prompt_consts_are_ascii() {
        assert!(DEFAULT_MEMORY_INSTRUCTIONS.is_ascii());
        assert!(DEFAULT_MEMORY_INSTRUCTIONS_READONLY.is_ascii());
    }
}
