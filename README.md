# Coyote: The batteries-included runtime for LLMs

![Test](https://github.com/Dark-Alex-17/coyote/actions/workflows/ci.yaml/badge.svg)
[![crates.io link](https://img.shields.io/crates/v/coyote-ai.svg)](https://crates.io/crates/coyote-ai)
![Release](https://img.shields.io/github/v/release/Dark-Alex-17/coyote?color=%23c694ff)
![Crate.io downloads](https://img.shields.io/crates/d/coyote-ai?label=Crate%20downloads)
[![GitHub Downloads](https://img.shields.io/github/downloads/Dark-Alex-17/coyote/total.svg?label=GitHub%20downloads)](https://github.com/Dark-Alex-17/coyote/releases)
![Docker pulls](https://img.shields.io/docker/pulls/darkalex17/coyote?label=Docker%20downloads)
[![License: AGPL v3](https://img.shields.io/badge/License-AGPL_v3-blue.svg)](https://github.com/Dark-Alex-17/coyote/blob/main/LICENSE)

Coyote is an **all-in-one, batteries-included LLM runtime** for building, running, and interacting with AI from your terminal.
It brings together a Shell Assistant, CLI & REPL modes, RAG, tools, agents, MCP, skills, sandboxes, multi-agent workflows, and
more in a single runtime.

Coyote comes ready to use with built-in agents, roles, macros, and tools, so you can get started without assembling an AI
stack from scratch. When you want to extend it, entire bundles of agents, roles, macros, tools, MCP servers, and other
configurations can be installed directly from any Git repository.

See [Bundles](https://github.com/Dark-Alex-17/coyote/wiki/Bundles) to learn how to create, install, and share Coyote bundles.


![Coyote's TUI](https://raw.githubusercontent.com/wiki/Dark-Alex-17/coyote/images/tui/hero.gif)

Everything in the TUI also works in the REPL (`coyote --repl`, or `ui: repl` in the config), for anyone who prefers the
original AIChat look or a line-based prompt, so it comes down to personal preference.

<details>
<summary>Prefer the REPL? Here it is running an agent.</summary>

![Agent example](https://raw.githubusercontent.com/wiki/Dark-Alex-17/coyote/images/agents/sql.gif)

</details>

Coming from [AIChat](https://github.com/sigoden/aichat)? Follow the [migration guide](https://github.com/Dark-Alex-17/coyote/wiki/AIChat-Migration) to get started.

---

## What Coyote Is (and Isn't)
Coyote isn't another coding agent. Tools like Claude Code, Codex, OpenCode, and Antigravity are applications: one agent
loop tuned for one job. Coyote is the layer underneath: a general-purpose LLM tool for power users and anyone building
on top of LLMs. Models, roles, tools, MCP servers, RAG, memory, macros, hooks, agents, a job queue, and a mesh that
connects sessions across machines are all building blocks you can combine, script, and share as bundles, with any
provider, hosted or local.

Coyote does ship a full software engineering suite (Architect, Sisyphus, and a set of reviewers), but it's ordinary
configuration on those same building blocks: agents you can read, change, or replace with your own.

## Use Cases
* [Coding](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#coding-with-the-built-in-agents): The Architect plans a
  feature, Sisyphus agents build it, and reviewers check every change before a draft pull request opens.
* [Off-grid to on-grid](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#off-grid-to-on-grid-hand-work-to-another-machine):
  Run a local model in the field and hand the heavy work to a worker with a frontier model, over LoRa, packet radio,
  your local network, or the internet.
* [Teamwork across machines](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#working-with-teammates): Sessions see
  what each other is doing, ask questions, pass messages, and share files, with no central server. Built on the open
  [SCOPE protocol](https://github.com/Dark-Alex-17/scope-protocol).
* [Private networks](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#a-private-network-for-your-agents): Keep your
  agents on a network you control.
* [A job queue](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#a-job-queue-for-your-agents): Queue runs in groups,
  each with its own limit on how many run at once, and make runs wait for each other or start at a set time.
* [On-call agents](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#on-call-agents): A worker takes tasks from the
  people you trust and works through them in a sandbox.
* [Scripting and CI](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#coyote-in-pipelines-and-ci): Pipe text in and
  get JSON out, or turn plain English into shell commands.
* [Editors and other programs](https://github.com/Dark-Alex-17/coyote/wiki/Recipes#driving-coyote-from-another-program):
  Drive Coyote over ACP.

See [Recipes](https://github.com/Dark-Alex-17/coyote/wiki/Recipes) for these and many more.

---

## Quick Links
* [AIChat Migration Guide](https://github.com/Dark-Alex-17/coyote/wiki/AIChat-Migration): Coming from AIChat? Follow the migration guide to get started.
* [Recipes](https://github.com/Dark-Alex-17/coyote/wiki/Recipes): Short, working examples of what you can do with Coyote beyond a coding agent.
* [Installation](#install): Install Coyote
* [Getting Started](#getting-started): Get started with Coyote by doing first-run setup steps.
* [Bundles](https://github.com/Dark-Alex-17/coyote/wiki/Bundles): Install bundles of agents, roles, skills, macros, tools, and MCP servers from any git repo, and share your own. Bundles are Coyote's equivalent of plugins in other CLI agents.
* [REPL](https://github.com/Dark-Alex-17/coyote/wiki/REPL): Interactive Read-Eval-Print Loop for conversational interactions with LLMs and Coyote.
  * [Custom REPL Prompt](https://github.com/Dark-Alex-17/coyote/wiki/REPL-Prompt): Customize the REPL prompt to provide useful contextual information.
* [Vault](https://github.com/Dark-Alex-17/coyote/wiki/Vault): Securely store and manage sensitive information such as API keys and credentials.
* [Sandboxes](https://github.com/Dark-Alex-17/coyote/wiki/Sandboxes): Launch Coyote inside an isolated [Docker Sandbox](https://docs.docker.com/ai/sandboxes/) with one command. Host config and vault credentials are projected in automatically; everything else is delegated to the `sbx` CLI.
* [Shell Integrations](https://github.com/Dark-Alex-17/coyote/wiki/Shell-Integrations): Seamlessly integrate Coyote with your shell environment for enhanced command-line assistance.
* [Function Calling](https://github.com/Dark-Alex-17/coyote/wiki/Tools): Leverage function calling capabilities to extend Coyote's functionality with custom tools
    * [Creating Custom Tools](https://github.com/Dark-Alex-17/coyote/wiki/Custom-Tools): You can create your own custom tools to enhance Coyote's capabilities.
        * [Create Custom Python Tools](https://github.com/Dark-Alex-17/coyote/wiki/Custom-Tools#custom-python-based-tools)
        * [Create Custom TypeScript Tools](https://github.com/Dark-Alex-17/coyote/wiki/Custom-Tools#custom-typescript-based-tools)
        * [Create Custom Bash Tools](https://github.com/Dark-Alex-17/coyote/wiki/Custom-Bash-Tools)
            * [Bash Prompt Utilities](https://github.com/Dark-Alex-17/coyote/wiki/Bash-Prompt-Helpers)
* [First-Class MCP Server Support](https://github.com/Dark-Alex-17/coyote/wiki/MCP-Servers): Easily connect and interact with MCP servers for advanced functionality. Coyote supports all three MCP capabilities: tools, resources, and prompts.
    * Models interact with each server through a compact set of capability-gated meta-tools: `mcp_search`/`mcp_describe` for discovery across tools, resources, and prompts, `mcp_invoke` for tool calls, `mcp_read` for paged and regex-filterable resource reads, and `mcp_prompt` for server-defined prompts. Binary content is spilled to disk instead of inlined, and oversized tool results are bounded before they reach the model.
    * Invoke server prompts yourself with `.prompt <server> <name> [key=value ...]` in the REPL, with live staged tab-completion (servers, then prompt names, then `key=` arguments), and discover them with `.list prompts`.
* [Macros](https://github.com/Dark-Alex-17/coyote/wiki/Macros): Automate repetitive tasks and workflows with Coyote "scripts" (macros). Macros are Coyote's custom commands: invoke any macro directly by name (e.g. `.review main`), with tab-completion, right alongside the built-in REPL commands.
    * Give a macro a `description` (shown in `.list macros` and completions) and set `isolated: false` to run its steps on the live session, exactly as if you typed them. Note that non-isolated steps are recorded in the session, and mutating steps (`.role`, `.model`, ...) persist after the macro ends, by design. Steps are fail-fast: an error aborts the remaining steps, but completed steps' effects remain. A non-isolated macro step cannot invoke another macro, and a `.exit` step never exits the REPL.
    * Commit project-specific macros to `.coyote/macros/` in your repo. They shadow same-named global macros (opt out with `--no-workspace-macros`).
    * Pass variables positionally or by name: leading `name=value` args set declared variables directly (letting earlier variables keep their defaults), and remaining args fill the rest in order. Tab completion after a macro name lists each variable with its description and default.
    * Scope which macros are invocable with `enabled_macros` in the global config, a role, an agent, or a session (most specific wins; an empty list disables all macros), and toggle at runtime with `.macro enable|disable <name>`.
* [RAG](https://github.com/Dark-Alex-17/coyote/wiki/RAG): Retrieval-Augmented Generation for enhanced information retrieval and generation.
* [Sessions](https://github.com/Dark-Alex-17/coyote/wiki/Sessions): Manage and persist conversational contexts and settings across multiple interactions.
* [Memory](https://github.com/Dark-Alex-17/coyote/wiki/Memory): Persistent file-based memory that survives across sessions. Bootstrap with `coyote --init-memory [global|workspace]`.
* [Workspace Instructions](https://github.com/Dark-Alex-17/coyote/wiki/Workspace-Instructions): Human-curated project instructions (`COYOTE.md`) injected into every prompt, with `AGENTS.md`/`CLAUDE.md`/`GEMINI.md` fallbacks for cross-tool compatibility. Scaffold with `coyote --init-instructions`.
* [Roles](https://github.com/Dark-Alex-17/coyote/wiki/Roles): Customize model behavior for specific tasks or domains.
* [Skills](https://github.com/Dark-Alex-17/coyote/wiki/Skills): Modular knowledge or capability packs the LLM can load and unload mid-conversation. Multiple skills compose; instructions stack, tools and MCPs union.
* [Agents](https://github.com/Dark-Alex-17/coyote/wiki/Agents): Leverage AI agents to perform complex tasks and workflows, including sub-agent spawning, teammate messaging, and user interaction tools.
    * [Graph Agents](https://github.com/Dark-Alex-17/coyote/wiki/Graph-Agents): Define an agent as a declarative, YAML-driven workflow. A directed graph of typed nodes (LLM calls, scripts, approvals, user input, RAG retrieval, sub-agent spawns).
* [Background Jobs](https://github.com/Dark-Alex-17/coyote/wiki/Background-Jobs): Run long tool calls (builds, test suites, slow MCP calls) in the background with the `job__*` tools while the model keeps working, and completion arrives as a push notification.
* [Hooks](https://github.com/Dark-Alex-17/coyote/wiki/Hooks): Run your own fire-and-forget commands when lifecycle events fire. Turns, tools, LLM requests, agents, sub-agent escalations, mesh peers, and more (65 events). Perfect for desktop notifications, activity logging, and downstream automation; hooks never block Coyote or change its behavior.
* [Todo System](https://github.com/Dark-Alex-17/coyote/wiki/TODO-System): Built-in task tracking for improved LLM reliability with smaller models.
* [Environment Variables](https://github.com/Dark-Alex-17/coyote/wiki/Environment-Variables): Override and customize your Coyote configuration at runtime with environment variables.
* [Client Configurations](https://github.com/Dark-Alex-17/coyote/wiki/Clients): Configuration instructions for various LLM providers.
    * [Authentication (API Key & OAuth)](https://github.com/Dark-Alex-17/coyote/wiki/Clients#authentication): Authenticate with API keys or OAuth for subscription-based access.
    * [Patching API Requests](https://github.com/Dark-Alex-17/coyote/wiki/Patches): Learn how to patch API requests for advanced customization.
* [Dynamic Model Catalog](https://github.com/Dark-Alex-17/coyote/wiki/Model-Catalog): Coyote's model catalog (context windows, pricing, capabilities) is generated from live API data, refreshed automatically in the background, and mirrorable for air-gapped setups. New models show up without waiting for a release.
* [Custom Themes](https://github.com/Dark-Alex-17/coyote/wiki/Themes): Change the look and feel of Coyote to your preferences with custom themes.
* [History](#history): A history of how Coyote came to be.

## Prerequisites
Coyote requires the following tools to be installed on your system:
* [jq](https://github.com/jqlang/jq)
    * `brew install jq`
* [usql](https://github.com/xo/usql) (For the `sql` agent)
    * `brew install xo/xo/usql`
* [docker](https://docs.docker.com/engine/install/)
* [uv](https://docs.astral.sh/uv/getting-started/installation/)
    * `curl -LsSf https://astral.sh/uv/install.sh | sh`
* [iwe](https://github.com/iwe-org/iwe) (`iwec`, for the built-in `iwe` MCP server that navigates large markdown knowledgebases)
    * **Homebrew:** `brew tap iwe-org/iwe && brew trust --formula iwe-org/iwe/iwe && brew install iwe`
    * **Cargo:** `cargo install iwec`
* [ast-grep](https://ast-grep.github.io/) (for the built-in `ast_grep` structural code search tool, used by the `explore` agent)
    * **Homebrew:** `brew install ast-grep`
    * **Cargo:** `cargo install ast-grep --locked`
    * **npm:** `npm i -g @ast-grep/cli`
    * Optional: if `ast-grep` is not installed, the `ast_grep` tool reports it and agents fall back to `fs_grep`
* [duckdb](https://duckdb.org/) (for fast, local RAGs)
    * `curl https://install.duckdb.org | bash`
* Coyote mesh (`.mesh`) needs a local Reticulum daemon, `rnsd`, the program that is the mesh service. The Docker image
  runs it for you from v0.10.4; `cargo install` and Homebrew install only the Coyote binary, so set the mesh service up
  separately with one command:
  `curl -fsSL https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/mesh-relay.sh | bash` or
  `powershell -NoProfile -ExecutionPolicy Bypass -Command "iwr -useb https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/mesh-relay.ps1 | iex"`,
  or pass `--with-mesh` / `-WithMesh` to the installer, or let `.mesh setup` install it for you.
  See [Mesh Deployment](https://github.com/Dark-Alex-17/coyote/wiki/Mesh-Deployment).

These tools are used to provide various functionalities within Coyote, such as document processing, JSON manipulation,
etc., and they are used within agents and tools.

## Install

### Cargo
If you have Cargo installed, then you can install `coyote` from Crates.io:

```shell
cargo install coyote-ai # Binary name is `coyote`

# If you encounter issues installing, try installing with '--locked'
cargo install --locked coyote-ai
```

### Homebrew (Mac/Linux)
To install Coyote from Homebrew, install the `coyote` tap. Then you'll be able to install `coyote`:

```shell
brew tap Dark-Alex-17/coyote
brew install coyote

# If you need to be more specific, use:
brew install Dark-Alex-17/coyote/coyote
```

To upgrade `coyote` using Homebrew:

```shell
brew upgrade coyote
```

### Docker
Coyote is available as a Docker image on Docker Hub (`darkalex17/coyote`) for Linux amd64 and arm64.
Useful for CI, ephemeral environments, or anywhere you prefer not to install it natively.

```bash
docker pull darkalex17/coyote
docker run --rm -it darkalex17/coyote
```

To persist your configuration across container runs, mount your existing config directory:

```bash
docker run --rm -it \
  -v ~/.config/coyote:/home/agent/.config/coyote \
  darkalex17/coyote
```

If you use the local vault provider and want your vault credentials available in the container, also mount the password file:

```bash
docker run --rm -it \
  -v ~/.config/coyote:/home/agent/.config/coyote \
  -v ~/.coyote_password:/home/agent/.coyote_password:ro \
  darkalex17/coyote
```

Arguments are passed to `coyote`. If the first argument is `sh`, `bash`, or an absolute path, that command runs instead,
e.g. to get a shell inside the image:

```bash
docker run --rm -it darkalex17/coyote bash
```

From v0.10.4 the image also starts the mesh service (`rnsd`, listening on the container's loopback only unless you
opt into `COYOTE_MESH_LAN=1`) beside the main command, so the shipped mesh default works inside the container;
`-e COYOTE_MESH_RNSD=0` leaves it off and `-e COYOTE_MESH_RELAY=host:port` points it at your relay. Details are on the
[Mesh Containers](https://github.com/Dark-Alex-17/coyote/wiki/Mesh-Containers) page.

### Scripts
#### Linux/MacOS (`bash`)
You can use the following command to run a bash script that downloads and installs the latest version of `coyote` for your
OS (Linux/MacOS) and architecture (x86_64/arm64):

```shell
curl -fsSL https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/install_coyote.sh | bash
```

#### Windows/Linux/MacOS (`PowerShell`)
You can use the following command to run a PowerShell script that downloads and installs the latest version of `coyote`
for your OS (Windows/Linux/MacOS) and architecture (x86_64/arm64):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "iwr -useb https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/install_coyote.ps1 | iex"
```

### Manual
Binaries are available on the [releases](https://github.com/Dark-Alex-17/coyote/releases) page for the following platforms:

| Platform       | Architecture(s) |
|----------------|-----------------|
| macOS          | x86_64, arm64   |
| Linux GNU/MUSL | x86_64, aarch64 |
| Windows        | x86_64, aarch64 |

#### Windows Instructions
To use a binary from the releases page on Windows, do the following:

1. Download the latest [binary](https://github.com/Dark-Alex-17/coyote/releases) for your OS.
2. Use 7-Zip or TarTool to unpack the Tar file.
3. Run the executable `coyote.exe`!

Coyote's function tools run through `bash`: install [Git for Windows](https://gitforwindows.org/) and put
`C:\Program Files\Git\bin` (not only `\cmd`) on your `Path`. Building from source on Windows also needs NASM, CMake
and LLVM; see [Building from source on Windows](https://github.com/Dark-Alex-17/coyote/wiki/Installation#building-from-source-on-windows).

#### Linux/MacOS Instructions
To use a binary from the releases page on Linux/MacOS, do the following:

1. Download the latest [binary](https://github.com/Dark-Alex-17/coyote/releases) for your OS.
2. `cd` to the directory where you downloaded the binary.
3. Extract the binary with `tar -C /usr/local/bin -xzf coyote-<arch>.tar.gz` (Note: This may require `sudo`)
4. Now you can run `coyote`!

## Updating
Coyote can update itself in place to the latest GitHub release. Run `coyote --update`
for the newest release, or `coyote --update v0.4.0` for a specific version:

```shell
coyote --update
coyote --update v0.4.0
```

The same is available from within the REPL via `.update` and `.update v0.4.0`.

If Coyote was installed with a package manager, prefer that package manager so its
records stay in sync with the binary on disk; i.e. `brew upgrade coyote` for Homebrew,
or `cargo install --locked coyote-ai` for Cargo.

When Coyote detects a package-manager install it prints a warning and asks for
confirmation. In a non-interactive shell (no TTY), pass `--force` to update
anyway:

```shell
coyote --update --force
```

## Getting Started
After installation, you can generate the configuration files and directories by simply running:

```sh
coyote --info
```

Then, you need to set up the Coyote vault by creating a vault password file. Coyote will do this for you automatically and
guide you through the process when you first attempt to access the vault. So, to get started, you can run:

```sh
coyote vault list
```

### Management commands
Coyote groups its management tasks into three commands. Run `coyote <command> --help` for the verbs and examples of
each.

* `coyote vault` manages the secrets in the [vault](https://github.com/Dark-Alex-17/coyote/wiki/Vault):
  ```sh
  coyote vault add OPENAI_API_KEY
  ```
* `coyote mcp` manages the configured [MCP servers](https://github.com/Dark-Alex-17/coyote/wiki/MCP-Servers):
  ```sh
  coyote mcp add fs -- npx <your-mcp-server>
  ```
* `coyote runs` queues, inspects and controls background [runs](https://github.com/Dark-Alex-17/coyote/wiki/Runs):
  ```sh
  coyote runs submit --label x -- -a reviewer "p"
  ```

Flat flags such as `--add-secret`, `--mcp-add` and `--run` are also available. A prompt that starts
with `vault`, `mcp` or `runs` must be quoted, e.g. `coyote "runs are fast?"`.

### Authentication
Each client in your configuration needs authentication (with a few exceptions; e.g. ollama). Most clients use an API key
(set via `api_key` in the config or through the [vault](https://github.com/Dark-Alex-17/coyote/wiki/Vault)). For providers that support OAuth (e.g. Claude Pro/Max 
subscribers, Google Gemini), you can authenticate with your existing subscription instead:

```yaml
# In your config.yaml
clients:
  - type: claude
    name: my-claude-oauth
    auth: oauth # Indicate you want to authenticate with OAuth instead of an API key
```

```sh
coyote --authenticate my-claude-oauth
# Or via the REPL: .authenticate
```

For full details, see the [authentication documentation](https://github.com/Dark-Alex-17/coyote/wiki/Clients#authentication).

### Tab-Completions
You can also enable tab completions to make using Coyote easier. To do so, add the following to your shell profile:
```shell
# Bash
# (add to: `~/.bashrc`)
source <(COMPLETE=bash coyote) 

# Zsh
# (add to: `~/.zshrc`)
source <(COMPLETE=zsh coyote)

# Fish
# (add to: `~/.config/fish/config.fish`)
source <(COMPLETE=fish coyote | psub)

# Elvish
# (add to: `~/.elvish/rc.elv`)
eval (E:COMPLETE=elvish coyote | slurp)

# PowerShell
# (add to: `$PROFILE`)
$env:COMPLETE = "powershell"
coyote | Out-String | Invoke-Expression
```

### Shell Integration
You can integrate Coyote's Shell Assistant into your shell for enhanced command-line assistance. Add the code in the
corresponding [shell integration script](https://github.com/Dark-Alex-17/coyote/tree/main/scripts/shell-integration) to your shell. Then, you can invoke Coyote to convert natural language to 
shell commands by pressing `Alt-e`. For example:

```shell
$ find all markdown files<Alt-e>
# Will be converted to:
find . -name "*.md"
```

## Configuration
The location of the global Coyote configuration varies between systems, so you can use the following command to find your
`config.yaml` file:

```shell
coyote --info | grep 'config_file' | awk '{print $2}'
```

The configuration file consists of a number of settings. To see a full example configuration file with every setting
defined, refer to the [example configuration file](https://github.com/Dark-Alex-17/coyote/blob/main/config.example.yaml).

### Default LLM
The following settings are available to configure the default LLM that is used when you start Coyote, and its
hyperparameters:

| Setting       | Description                                                                                                                                             |
|---------------|---------------------------------------------------------------------------------------------------------------------------------------------------------|
| `model`       | The default LLM to use when no model is provided                                                                                                        |
| `temperature` | The default `temperature` parameter for all models (0,1); Used unless explicitly overridden                                                             |
| `top_p`       | The default `top_p` hyperparameter value to use for all models, with a range of (0,1) (or (0,2) for some models); <br>Used unless explicitly overridden |

### CLI Behavior
You can use the following settings to modify the behavior of Coyote:

| Setting       | Default Value | Description                                                                                                                         |
|---------------|---------------|-------------------------------------------------------------------------------------------------------------------------------------|
| `stream`      | `true`        | Controls whether to use stream-style APIs when querying for completions from LLM providers                                          |
| `save`        | `true`        | Controls whether to save each query/response to every model to `messages.md` for posterity; Useful for debugging                    |
| `keybindings` | `emacs`       | Specifies which keybinding schema to use; can either be `emacs` or `vi`                                                             |
| `command_prefix` | `dot`      | Which sigil starts a REPL command: `dot` (`.info`), `slash` (`/info`), or `both` (either). Set at runtime with `.set command_prefix`. Hints printed outside the REPL (for example by `coyote --auth-mcp`) always use the `.` form. Macro steps are always accepted in the `.` form regardless of this setting. |
| `ui`          | `null`        | Which shell starts for an interactive run: `tui` (the full-screen [TUI](https://github.com/Dark-Alex-17/coyote/wiki/TUI)) or `repl` (the line-editor [REPL](https://github.com/Dark-Alex-17/coyote/wiki/REPL)); <br>`null` starts the TUI when stdin and stdout are terminals and the REPL otherwise. Also `--tui` / `--repl` for one run |
| `editor`      | `null`        | What text editor Coyote should use to edit the input buffer or session (e.g. `vim`, `emacs`, `nano`, `hx`); <br>Defaults to `$VISUAL`, then `$EDITOR` |
| `wrap`        | `no`          | Controls whether text is wrapped (can be `no`, `auto`, or some `<max_width>`                                                        |
| `wrap_code`   | `false`       | Enables or disables the wrapping of code blocks                                                                                     |

### Preludes
Preludes let you define the default behavior for the different operating modes of Coyote. The available settings are
shown below:

| Setting         | Description                                                                                                                                                                                                                                                                                                 |
|-----------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `repl_prelude`  | This setting lets you specify a default `session` or `role` to use when starting Coyote in [REPL](https://github.com/Dark-Alex-17/coyote/wiki/REPL) mode. <br>Values can be <ul><li>`role:<name>` to define a role</li><li>`session:<name>` to define a session</li><li>`<session>:<role>` to define both a session and a role to use</li></ul> |
| `cmd_prelude`   | This setting lets you specify a default `session` or `role` to use when running one-off queries in Coyote via the CLI. <br>Values can be <ul><li>`role:<name>` to define a role</li><li>`session:<name>` to define a session</li><li>`<session>:<role>` to define both a session and a role to use</li></ul>  |
| `agent_session` | This setting is used to specify a default session that all agents should start into, unless otherwise specified in the agent configuration. (e.g. `temp`, `default`)                                                                                                                                        |

### Appearance
The appearance of Coyote can be modified using the following settings:

| Setting       | Default Value | Description                                          |
|---------------|---------------|------------------------------------------------------|
| `highlight`   | `true`        | This setting enables or disables syntax highlighting |
| `theme`       | `null`        | `null` asks the terminal for its background and uses the matching built-in theme (dark when the terminal does not answer); `light` or `dark` picks one. `COYOTE_THEME` is used while `theme` is null. See [Themes](https://github.com/Dark-Alex-17/coyote/wiki/Themes) |

### Miscellaneous Settings
| Setting              | Default Value | Description                                                                                                      |
|----------------------|---------------|------------------------------------------------------------------------------------------------------------------|
| `user_agent`         | `null`        | The name of the `User-Agent` that should be passed in the `User-Agent` header on all requests to model providers |
| `save_shell_history` | `true`        | Enables or disables REPL command history                                                                         |

### Mesh
SCOPE: Session Coordination & Presence Exchange. SCOPE is a peer protocol by which running LLM sessions announce
presence, share status, and exchange messages on their owners' behalf, over Reticulum, without a broker. Coyote is
the reference implementation of SCOPE, and "mesh" is Coyote's name for its SCOPE feature.

The `mesh` block controls the [Coyote Mesh](https://github.com/Dark-Alex-17/coyote/wiki/Mesh), which lets Coyote
sessions find and message each other. It is off by default, and setting `mesh.enabled: true` requires
`function_calling_support: true`; config loading is refused otherwise. The `mesh` keys (the mesh service under `mesh.rnsd`,
rate limits, retention, the function-calling requirement) are only checked when `mesh.enabled` is `true`.
The wire protocol is specified separately in the [SCOPE repository](https://github.com/Dark-Alex-17/scope-protocol).
Trusted peers can also fetch the files you share and ask for others; see
[Mesh File Sharing](https://github.com/Dark-Alex-17/coyote/wiki/Mesh-File-Sharing).
Interoperability with the reference implementation of the protocols the mesh runs on is exercised by the
[mesh interop harness](https://github.com/Dark-Alex-17/coyote/blob/main/scripts/mesh-interop/README.md),
run in the informational `Mesh Interop` CI job.
A mailbox server is optional: it gives store-and-forward across devices for a team, and any mailbox server your mesh
service reaches works, one you run or a public one (held messages are fetched automatically every
`mesh.propagation_sync_interval_secs` seconds and on demand with `.mesh messaging sync`).
It is not how sessions on one host reach each other; those connect through the local mesh service named under
[Prerequisites](#prerequisites), which is also the relay to the rest of your team.
By default the envoy that answers trusted peers for you keeps the peer's turns and what your session sent back per
(sender identity, sending destination, thread), so a follow-up in the same thread is answered in context;
`mesh.envoy_memory.enabled: false` makes every run start with no memory of the peer, answering a follow-up as if it
were the first message. The record never holds your own transcript, is bounded by the five `mesh.envoy_memory.*` limits,
goes with the user's trust when you `.mesh access revoke --identity` or `.mesh access block` them (revoking one of their
sessions leaves it), and `.mesh envoy memory forget <identity|all> [thread]` wipes it at will. See
[Conversation memory](https://github.com/Dark-Alex-17/coyote/wiki/Mesh#conversation-memory).
Worker mode (`coyote --worker`) runs the tasks that users you grant work send from their sessions, under the
profiles you declare in `mesh.worker`; `.mesh work` grants work and `.mesh task` sends tasks. See
[Mesh Workers](https://github.com/Dark-Alex-17/coyote/wiki/Mesh-Workers).

| Setting                           | Default Value   | Description                                                                                                                                                                  |
|-----------------------------------|-----------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `mesh.enabled`                    | `false`         | Join the mesh whenever the REPL has a session (at start with `--session` or when you enter one with `.session`; `.mesh off` keeps it off for the rest of the run; one-shot runs never join); nothing leaves the machine while this is `false` |
| `mesh.announce`                   | `true`          | Let peers see this session online; `false` is outbound-only (see peers without being seen); also turns the automatic mailbox server sync off (`.mesh messaging sync` still works) |
| `mesh.display_name`               | `null`          | Opt-in plaintext label shown to every peer that sees this session online                                                                                                     |
| `mesh.share_session_name`         | `true`          | Carry this session's name on the status card to trusted peers only (never shown to peers that only see it online, never in a request to be trusted or a message, never logged); Coyote shares it by default; the SCOPE spec's default is off |
| `mesh.person_name`                | `null`          | The name you prefer to be called, at most 64 characters; carried on the status card to trusted peers only; `null` sends no name                                             |
| `mesh.about`                      | `null`          | One human-written line on what this session's envoy can help with, at most 200 characters; shown on the status card to trusted peers, never to peers that only see it online |
| `mesh.rnsd.instance`              | `default`       | The name of the local mesh service the session joins, its only way onto the mesh; on Linux and Android, with `mesh.rnsd.port` unset, the session dials the abstract socket `@rns/<instance>` |
| `mesh.rnsd.port`                  | `null`          | The mesh service's loopback TCP port. Set, the session dials TCP `127.0.0.1:<port>` on every platform; unset, it dials the abstract socket on Linux and Android and `127.0.0.1:37428` elsewhere |
| `mesh.brief`                      | `auto`          | `auto` (status card + session digest + user brief), `manual` (card + user brief; no digest, so no model spend), or `off` (status card only)                                  |
| `mesh.digest_prompt`              | `null`          | Prompt used to build the shareable session digest; `null` or blank uses the built-in default                                                                                 |
| `mesh.brief_model`                | `null`          | Model used to build the digest; `null` uses the session's current model                                                                                                      |
| `mesh.envoy_model`                | `null`          | Model the envoy answers peers with; `null` uses the configured `model_id` (the envoy never follows a `.model` switch). Behaviour varies by model: if the default refuses or over-escalates, point this at a cheaper model or one from another provider |
| `mesh.envoy_escalation_timeout`   | `0`             | Seconds the envoy holds a peer's question open for the human before handing it off; `0` hands off at once (the question stays open for `.mesh envoy answer`); a hold longer than the 120 s run ceiling is cut to it |
| `mesh.knock_retention_hours`      | `24`            | How long unanswered requests to be trusted from known users are kept; must be `1` or more                                                                                    |
| `mesh.collision_protection`       | `false`         | Whether a user you trust for every session is refused when it advertises or claims an instance id recorded under another user, or heard in the people list under one trusted for every session (default: false = served, with a warning to you; true = refused with an error until you trust its new session address with `.mesh access trust`; a session you trusted on its own is served either way) |
| `mesh.peer_max_concurrent`        | `1`             | Envoy runs one sending user may have queued or running at once; `0` = unlimited. Over a live connection a message that would start a run while the sender already has that many queued or running is refused before it is acknowledged with the bare throttled code, which names no reason, and is not filed; through a mailbox server it is filed in the inbox for the human without an envoy run and the peer gets one typed reply per user, per reason, per hour |
| `mesh.peer_max_messages_per_hour` | `60`            | Messages accepted from one sending user per hour, in fixed hourly windows kept in memory (a restart opens a fresh window); `0` = unlimited. Further messages are refused: over a live connection with the bare throttled code before acknowledgement, not filed; through a mailbox server with one typed reply per user, per reason, per hour, the message filed in the inbox for the human without an envoy run; plus one folded REPL line per user, per reason, per hour, with the folded count reported the next time that peer is seen after the hour rolls over |
| `mesh.peer_max_tokens_per_hour`   | `100000`        | Model tokens one sending user may cost per hour, counted after each envoy run, so the runs in flight may overshoot the ceiling by at most `peer_max_concurrent` runs; `0` = unlimited. Over a live connection a message that would start a run after the hour's token ceiling is already spent is refused before it is acknowledged with the bare throttled code, which names no reason, and is not filed; one acknowledged before the ceiling was reached and refused when its turn comes is filed in the inbox and answered with the typed `budget_exhausted` reply; through a mailbox server it is filed in the inbox for the human without an envoy run and the peer gets one typed reply per user, per reason, per hour |
| `mesh.peer_max_cost_usd_per_hour` | `0`             | USD one sending user may cost per hour, counted like the token ceiling and enforced only when the envoy model's prices are known; `0` = no cost ceiling, otherwise a positive amount. Over a live connection a message that would start a run after the hour's cost ceiling is already spent is refused before it is acknowledged with the bare throttled code, which names no reason, and is not filed; one acknowledged before the ceiling was reached and refused when its turn comes is filed in the inbox and answered with the typed `budget_exhausted` reply; through a mailbox server it is filed in the inbox for the human without an envoy run and the peer gets one typed reply per user, per reason, per hour |
| `mesh.request_timeout_secs`       | `null`          | Seconds to wait for a peer's answer on `/message`, `/knock`, `/list`, `/access` and `/status`; raises a request's built-in deadline (15 s; 30 s for `/status`) and never lowers one, so a value under `15` or over `31536000` (one year) is refused; `null` keeps each request's built-in deadline; `/fetch` keeps its own 120 s and the `mesh__peers` status sweep its 5 s |
| `mesh.link_timeout_secs`          | `null`          | Seconds to wait for the connection to open and identify before one of the same five requests; raises the built-in 10 s and never lowers it, so a value under `10` or over `31536000` (one year) is refused; `null` keeps the 10 s |
| `mesh.propagation_sync_interval_secs` | `300`       | Seconds between automatic fetches of the messages a mailbox server holds for this session; the first fetch runs once a mailbox server is seen after the session joins; `0` = fetch only on `.mesh messaging sync`; at most `31536000`; off while `announce` is false |
| `mesh.fetch.inline_max_bytes`     | `65536`         | Largest file a peer may attach inline to one message; larger ones are dropped from the message and counted; `1` to `98304`, the per-message inline total                      |
| `mesh.fetch.max_bytes`            | `4194304`       | Largest file this session serves to a peer that fetches it; a larger one is refused with `too_large` and the limit applied; `1` to `4194304` (4 MiB) |
| `mesh.fetch.inbox_dir`            | `null`          | Absolute directory where files peers send inline, and files this session fetches, are staged, under `<inbox_dir>/<instance id>`; `null` stages them under `<cache dir>/mesh/inbox/<instance id>`; keep it outside any workspace you share, or peers could fetch each other's staged files |
| `mesh.envoy_memory.enabled`       | `true`          | Remember a trusted peer's thread between messages, so the envoy answers a follow-up in context: the peer's turns and what your session said, keyed by the sender's proved user ID, sending session address and thread, kept owner-only under `<cache dir>/mesh/envoy-sessions/<instance id>`; `false` carries nothing a peer says into its next run (the inbox still files every message) |
| `mesh.envoy_memory.max_sessions`  | `256`           | Most threads remembered across all peers; the least recently used go first; must be `1` or more                                                                              |
| `mesh.envoy_memory.max_per_identity` | `16`         | Most threads remembered for one peer user; the least recently used go first; must be `1` or more                                                                             |
| `mesh.envoy_memory.max_turns`     | `40`            | Most turns kept per thread; the oldest exchange goes first; must be `1` or more                                                                                              |
| `mesh.envoy_memory.max_bytes`     | `65536`         | Most bytes of turn text kept per thread; the oldest exchange goes first, and kept turns that do not fit the envoy model's context are left out of the run, oldest first, and stay remembered; must be `1` or more |
| `mesh.envoy_memory.ttl_hours`     | `168`           | Hours a thread is remembered after its last written exchange; must be `1` or more                                                                                            |
| `mesh.envoy_memory.prune_unused_after_days` | `null` | Days a session's whole store may go unused (its envoy neither loading nor saving a thread) before any session that joins the mesh deletes it, at join and once a day after, even with memory off; `null` keeps only each session's own pruning; must be `1` or more |
| `mesh.worker.enabled`             | `false`         | Whether `--worker` may start, running tasks for users granted work; it refuses to while this is `false`. Every `mesh.worker.*` key is read from the global config only |
| `mesh.worker.work_root`           | `null`          | Absolute directory where task sessions and artifacts live; `null` puts them under `<cache dir>/mesh/work`                                                                   |
| `mesh.worker.default_profile`     | `null`          | The profile a task that names none runs; `null` refuses a task naming no profile                                                                                             |
| `mesh.worker.max_queued_per_identity` | `4`         | Tasks one requester user may have queued or running; `0` = unlimited                                                                                                         |
| `mesh.worker.queue_max`           | `16`            | Tasks queued or running across all requesters; `0` = unlimited                                                                                                               |
| `mesh.worker.max_tokens_per_day`  | `2000000`       | Model tokens one requester user may cost per day; `0` = unlimited                                                                                                            |
| `mesh.worker.max_cost_usd_per_day` | `0.0`          | USD one requester user may cost per day; `0` = unlimited                                                                                                                     |
| `mesh.worker.run_timeout_secs`    | `3600`          | Seconds a task's run may take before it is stopped; a profile's own `run_timeout_secs` takes its place; `0` = unlimited                                                      |
| `mesh.worker.artifact_retention_days` | `7`         | Days a finished task's artifacts stay fetchable                                                                                                                              |
| `mesh.worker.artifact_grant_uses` | `3`             | Fetches the requester gets of each of a finished task's artifacts; must be `1` or more                                                                                       |
| `mesh.worker.session_ttl_days`    | `30`            | Days a task session is kept after its last task                                                                                                                              |
| `mesh.worker.profiles`            | `[]`            | The kinds of task a user may name, at most 16, each with a `name` of 1 to 32 characters used once, a non-empty `macro`, and optional `params` (at most 8, names of 1 to 32 characters other than `prompt` and `work_dir`; `type` is `str`, `uint` or `bool`; `max_chars`, `values` of 1 to 8 entries of 1 to 32 characters, `pattern` and `path` are for `str` only), `outputs`, `run_timeout_secs` and `restartable` (default `false`). Every task runs in an sbx box |
| `mesh.steering.enabled`           | `false`         | The node opt-in for trusted peers steering this node's sessions; changed only in the config file, no command flips it                                                      |
| `mesh.steering.max_per_hour`      | `6`             | Steers accepted from one sending identity per hour; `0` = unlimited                                                                                                          |
| `mesh.steering.autonomous_turns`  | `false`         | Default for whether a steer may start a turn on its own; a session's own setting always wins, and a session without one follows this                                       |

#### Install the mesh service yourself
`.mesh setup` offers to install the mesh service for you when none is running. It runs the relay script that ships
with Coyote, then checks that the mesh service answers. To install it yourself instead, install `rnsd`, the program that
is the mesh service:

1. Install uv (`curl -LsSf https://astral.sh/uv/install.sh | sh`; on Windows `winget install astral-sh.uv`), or pipx.
2. `uv tool install rns==1.6.2`, or `pipx install rns==1.6.2`.
3. Start it with `rnsd`. To keep it running in the background, run `nohup rnsd -s >/dev/null 2>&1 &` (Linux, macOS)
   or `Start-Process rnsd -ArgumentList '-s' -WindowStyle Hidden` (Windows). To start it at every login, use the mesh
   relay script from [Prerequisites](#prerequisites).
4. If a step fails, follow the [Reticulum install guide](https://reticulum.network/manual/gettingstartedfast.html).

---

## History

Coyote began as a fork of [AIChat CLI](https://github.com/sigoden/aichat) and has since evolved into an independent project.

See [CREDITS.md](https://github.com/Dark-Alex-17/coyote/blob/main/CREDITS.md) for full attribution and background.

---

## Creator
* [Alex Clarke](https://github.com/Dark-Alex-17)

---

## License

Coyote is licensed under the [GNU Affero General Public License v3.0](https://github.com/Dark-Alex-17/coyote/blob/main/LICENSE)
(AGPL-3.0-only).

Coyote began as a fork of [AIChat](https://github.com/sigoden/aichat)
(Copyright (c) sigoden), which is licensed under the MIT License. Substantial
portions of Coyote are derived from AIChat and remain available under the MIT
License, preserved in [LICENSE-MIT](https://github.com/Dark-Alex-17/coyote/blob/main/LICENSE-MIT). See [NOTICE](https://github.com/Dark-Alex-17/coyote/blob/main/NOTICE) and
[CREDITS.md](https://github.com/Dark-Alex-17/coyote/blob/main/CREDITS.md) for details.
