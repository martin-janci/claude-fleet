# claude-fleet — core concepts

claude-fleet manages long-lived Claude Code processes running in tmux across multiple machines, presenting them as a unified fleet from a single Tauri 2 desktop app.

## Sessions

A session is a tmux window on some host that runs a Claude Code process; claude-fleet attaches to it, streams its output, and can send prompts or keystrokes. Sessions that should run unattended are created as **background sessions** (`kind: 'bg'`): they are headless, supervised by the reconcile tick, and never attach a terminal. Work sessions and background sessions share the same lifecycle model — create, peek, kill — but only work sessions get an interactive terminal view.

## Hosts & accounts

Hosts are discovered from `~/.ssh/config` plus a built-in `local` entry for the machine running the app. SSH connections to each remote host are multiplexed through a per-host `ControlMaster` socket so subsequent commands reuse the same authenticated channel without re-negotiating. The app probes each host's `~/.claude.json` to surface the signed-in account (email, org, tier). A host can hold more logins as profiles (Accounts → **+ Add account**, by subscription or API key), and a session can be switched to another login, by hand or automatically after a limit. The usage poll reads a profile's credentials on the host; claude-fleet never stores them. See [accounts.md](accounts.md).

## Projects & worktrees

Each host has a **projects base**, the directory that holds its repositories, set in Settings → Projects. The layout under that base is either `github` (`<base>/<owner>/<repo>`) or `flat` (`<base>/<repo>`). When a host has no base configured, the default is `~/projects/github.com` (`~/projects` for `flat`). On the local machine the `CLAUDE_FLEET_PROJECTS_BASE` environment variable is checked before that default. The app scans the local base for repositories and their git worktrees. For a remote host it derives the project directory from that host's base and clones the repository on first use. Sessions are associated with the project whose working directory they were started from, so the UI can group and filter sessions by repository and branch.

## Control API & tunnels

An embedded MCP server (disabled by default, bound to `localhost`, protected by a bearer token, default port 4180) exposes the full fleet API so an AI assistant can drive sessions programmatically — creating sessions, sending prompts, reading output. When the control API is enabled, **reverse SSH tunnels** (`ssh -R`) forward that localhost port to each remote host's localhost, allowing remote agents to call back to the central server. Each tunnel is supervised: if the `ssh` process exits it restarts with capped exponential backoff. The same fleet can instead be run headless as the `fleet-hub` daemon, with the control API always on and bound to a configurable address; a hub given a public URL is reached directly by every host, and reverse tunnels exist only for a hub left on loopback. The desktop can also be paired with a hub as an ordinary client (Settings → Hub & sync), and it then becomes a live window onto the hub's fleet rather than a second owner of it; which fleet that is (its own, or the paired hub's) is decided once at startup. Further hubs can be added beside it at runtime, each its own pairing ([More than one hub in one window](hub.md#more-than-one-hub-in-one-window)). See [control-api.md](control-api.md) for the full tool reference and [hub.md](hub.md) for the daemon and for pointing a desktop at it.

## Work

A session can say **what work** it is doing: a ticket key (`ABC-123`) or a
free-form workstream, linked to the session's identity so it survives moves
and restarts. Keys found in branch names group sessions in the sidebar with
no setup; an explicit link (from the UI, or the in-session agent) wins over
recognition, and "Not this" is sticky. When a session ends its link ends
with a snapshot, and the work journal keeps what its conversations did, so
the work can be resumed later — continued, or started fresh with a handover
brief. A **tracker** (Jira Cloud, GitHub Issues through `gh`, Asana, Linear
or Jira Data Center, configured on the hub) only enriches
this: titles and status on the chips, tickets in ⌘K, and starting a session
from a ticket in one step. Trackers are polled and never gate anything.
They are read-only unless a tracker admin turns on write-back (off by
default; [work guide](work-graph.md) → Write-back), which moves and
creates tickets.

Detection keeps this current without anyone typing it: a key or ticket URL
in a branch, a prompt or a pull request becomes a link only when it is
unambiguous, and otherwise a **suggestion** that never regroups a session
until a person confirms it. Every link carries the evidence it came from,
shown in the work chip's popover. **Today** (⌘⇧T) digests the day, and a
ticket's card shows its acceptance criteria. The whole feature, with every
`work.*` setting, is in the [work guide](work-graph.md); the tools are in
[control-api.md](control-api.md) (`work`, `work_link`, `work_admin`) and the
hub's side in [hub.md](hub.md) → *Trackers*.

**Organisations** are optional. A session belongs to at most one: the most
specific text rule (path, `owner/repo`, owner, host) else its host's org; a
ticket belongs to its tracker's. For people an org is a view — the
sidebar's scope selector, shown only when there are two or more scopes
(named orgs, or GitHub owners when none are named). For the Claude on a host
it is a boundary: a host placed in an org reads only that org's work and
unassigned work, and `isolate_sessions` can fence the sessions themselves.
See [hub.md](hub.md) → *Organisations and isolation*.

## Lifecycle

Fleet keeps the sidebar about current work without destroying anything
useful. It **suggests** cleaning up — "Tidy up · n" in the attention strip,
shown only when there is something to tidy — and a person confirms in one
sheet; nothing is killed automatically unless `work.auto_tidy` is turned on
(off by default, see [hub.md](hub.md) → *Tidy-up and auto-tidy*). A
suggestion has a reason: the linked ticket is done (for
`work.tidy_done_days`) and the session idle (for `work.tidy_idle_hours`), its
PR is merged, the ticket was closed as won't-do or duplicate, two sessions
work in one worktree, or a lost session is a day from being reaped. Work that
comes back — a ticket moved out of done — shows as **Reopened** with its past
sessions and Resume.

A "session" is six things, and fleet may touch only the first three, only on
a confirm (or opt-in auto-tidy):

| Layer | Fleet may… | Fleet never… |
|---|---|---|
| work link | end it (with its snapshot) when the session is killed; **archive** a live session, UI-only | delete it |
| sidebar visibility | collapse archived or done work into the group's *Done* | hide a session that needs you |
| tmux session | kill it through **safe kill** (Claude commits and pushes first); plain-kill a session that shares its worktree with another | kill a dirty or unpushed worktree any other way |
| Claude conversation / transcript | — | delete it |
| worktree / branch | — (safe kill removes the worktree only after the push succeeded) | delete a branch with unpushed commits |
| journal / history | — (retention is `work.retention.*`, see `docs/hub.md`) | delete it while anything live points at it |

**Archive** collapses a live session into its work group's Done; tmux keeps
running, and the next prompt or attach brings it back. **Snooze 7 d** and
**Never for this work** are per link. No setting overrides the protections:
a session that is working, blocked, stuck or waiting on a dialog, one linked
to an in-progress ticket, the controller and the operator, a session
prompted or attached to within the hour, a session with a prompt still
queued (or Send later), a session on a hidden host, and a background agent
with open tasks are never suggested.

## Environment

Every session fleet starts gets environment variables from five scopes,
`global` < `host` < `project` (`owner/repo`) < `person` < `session`, the
narrower winning (Settings › Environment; the `env_vars` tool; `new_session
{ env }` for a session's own plain values). `person` is the session
OWNER's (`sessions.owner_person_id` at launch, keyed by the person's id): it
beats a host or project default and loses only to one session's own
override. An unclaimed session gets no person scope, and a disabled
person's is no longer applied. Each person lists, sets and unsets only their
own person variables (scope key empty or `me`), from any of their paired
devices; nobody else — the hub owner included — reads or writes them, and
the shared scopes stay a fleet admin's. Settings › Environment follows the
same line: a person's untrusted device adds and removes only "Me" rows, a
trusted fleet admin's device every scope, and with more than one fleet in
the window its Fleet picker chooses whose hub the page reads and writes.
Its *Git & tokens…* form sets the recipe below in one go.

**Recipe: per-person git identity and `GH_TOKEN`.** Each person sets, with
scope `person`, `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`,
`GIT_COMMITTER_EMAIL` (plain) and `GH_TOKEN` (secret). Their sessions then
commit as them, and `gh` — and git over https through gh's credential
helper (`gh auth setup-git`) — pushes and opens PRs under their GitHub
account. Keep a fleet-wide or per-host `GH_TOKEN` (or the host's own
environment) as the fallback for unclaimed sessions and people who set none:
the launch file is sourced by the pane command, so a person's value
overrides whatever the host, pod or tmux server exported, and a person
without one keeps that. An entry is a plain value, a secret
(write-only: never listed again) or, from the master only, a reference
(`env:NAME` or `file:/abs`) that the hub or desktop starting the session
reads at launch, trimmed; an unresolved reference refuses the start
(`E_ENV_UNRESOLVED`). A change applies when a session next starts or
restarts, never to a running pane. At launch the merged set is written to a
0600 file under `~/.claude-fleet/env` on the host, the pane sources it, and
the tick sweep deletes files older than 10 minutes; no value is ever in an
argv or the tmux environment. A form's `secret` field with an `env_target`
stores its answer as the session's secret variable (`docs/forms.md`).
Values rest unencrypted in `state.db`, like the other fleet secrets. On a
paired desktop, a device bound to a person edits its own rows; the shared
scopes need a fleet admin's trusted device.

## Asset catalog

Skills, subagents, hooks, MCP servers and plugin references can be kept in a
git repo in a harness-neutral format and managed from the **Assets** tab.
Fleet loads the repo on the controller, renders every asset the way each
harness expects it (Claude Code fully; Codex CLI for skills, subagents and MCP servers),
scans hosts read-only for what is actually installed, and shows each asset
as in sync, drifted, missing or unsupported per host. Assets found on a host
but not in the catalog are listed as unmanaged and can be imported.

A **fleet agent** (`kind: fleet_agent`, folder `fleet-agents/<name>/` with
`asset.yaml` and `skill.md`) is a configurable agent's definition: its
inputs, the stores it needs, its trigger, its run and the actions its answer
may become (`docs/superpowers/specs/2026-10-12-configurable-agents-design.md`).
It is the hub's alone: no harness installs it on a host, so it is always in
sync. The catalog checks it when it loads it, an invalid one is listed as a
problem, and `fleet-hub agents define <dir>` checks one by hand. An example
is in `docs/fleet-agent-examples/`.

Skills, agents and MCP servers have an optional `install_as` field naming the
identifier a harness installs them under, when it differs from the catalog
name (the Claude Code skill/agent directory or `mcpServers.<key>`; the Codex
skill directory or `mcp_servers.<key>`) — hooks and plugin references derive
their host key from other fields and cannot set it. Importing a host sets
`install_as` whenever slugifying its identifier into a kebab-case catalog
name changes it (`~/.claude/skills/foo_bar` becomes catalog `skill/foo-bar`
with `install_as: foo_bar`), so the rendered asset keeps installing under the
original identifier and that host copy reads as in sync rather than
unmanaged; when the original identifier is not itself a valid install name
(a space, a slash, or exactly `.` or `..`), the import proceeds under the slug without
`install_as` and the report lists it as a warning instead. The asset editor
exposes an "Installs as" field for the kinds that support it, and the detail
view shows "installs as `<name>`" when one is set.

**Harnesses per host.** Claude Code is synced on every host. Codex is synced
only where the host has it: by default (*auto*) where the scan finds the
`codex` CLI on the PATH, Codex's login (`~/.codex/auth.json`) or its session
logs (`~/.codex/sessions`) — never `~/.codex` alone, which a Codex sync
creates itself — or where fleet already manages Codex assets
(`~/.codex/.fleet-assets.json` names some). Host
detail's **Codex** control — `auto` / `on` / `off`, the `set_host_harnesses`
tool (`null` = auto, or a list that always includes `claude`) — overrides
it. A host with Codex turned off that still holds what fleet installed for
Codex is *retiring*: its Codex plan only removes those assets, and once
they are gone Codex is neither planned nor listed there. Every reachable
host is still scanned for Codex, since the scan is what detects it. A
catalog agent becomes a Codex subagent at `~/.codex/agents/<install
name>.toml` — `name`, `description`, `developer_instructions` (the
prompt), `model` only when `targets.codex.model` is set (no tier mapping),
plus `targets.codex.extra`; `targets.codex.render_as: skill` renders it as
a Codex skill instead, and the lint refuses such an agent whose install
name a skill also uses. Codex subagents have no tool allowlist, so an
agent's `tools` do not apply there (the Codex preview says so). A `${NAME}`
secret inside a subagent's TOML is substituted as a TOML string value, so
any characters in the secret are safe there.

*Upgrading to per-host harnesses.* A host that fleet has already synced Codex
assets to keeps Codex on under *auto* (its manifest names them) and gains
Codex subagents on its next sync — every catalog agent now also lands in
`~/.codex/agents/`. To retire Codex there instead, set Codex to `off` in
Host detail: the next sync removes only what fleet installed. A Codex MCP
server merge re-serializes `~/.codex/config.toml`, dropping its comments
(a limitation that predates this change).

*Codex skills live in `~/.agents/skills`.* Codex reads user skills from
`~/.agents/skills/<install name>/` (a directory several agent CLIs share),
not from `~/.codex/skills`, which it keeps for its own built-ins
(`.system`). Fleet renders Codex skills — and an agent with
`targets.codex.render_as: skill` — there. A host synced by an older fleet
moves on its next sync: the plan writes each fleet-managed Codex skill to
`~/.agents/skills/` and deletes the copy its manifest names under
`~/.codex/skills/` (a `.fleet-bak-*` backup of it stays beside it), so
Codex starts seeing them. Nothing else under `~/.codex/skills` is touched —
not `.system`, not a skill you put there yourself. Codex cannot see such a
skill, so fleet no longer lists it either; move it to `~/.agents/skills/`
to use it. Where `~/.agents/skills` already holds a same-named skill fleet
did not write, the plan adopts it when identical and otherwise shows an
`overwrite`, as for any unmanaged copy. If `~/.agents`, `~/.agents/skills`,
a skill directory in it, or `~/.codex/skills` is a symlink — some setups
point `~/.agents/skills` at `~/.claude/skills` — every Codex action that
would write, adopt or delete through it is `blocked`, with the link's
target in the reason: Codex's copy would replace Claude's, and the two
would undo each other on every sync. Replace the link with a real
directory, or turn Codex off for that host (for `~/.codex/skills` only the
first helps). Only links on the Codex side are detected so far: a link
from Claude's side into `~/.agents/skills` (say `~/.claude/skills/<name>`
pointing at `~/.agents/skills/<name>`) is not, and Claude and Codex would
then both write one file — don't link Claude skills into
`~/.agents/skills`; detecting this is planned. A plan also blocks any
action whose file another harness's plan on the same host would write too.
A skill fleet withholds from a host, or one that is blocked, while its
manifest entry still points at `~/.codex/skills` stays there — where Codex
no longer reads it — until the block is resolved.

**Sync** is plan-first: `plan_sync` scans the selected hosts and computes
which assets to create, update, overwrite, adopt, or remove, returning a plan
valid for 10 minutes. `apply_sync` applies the plan using compare-and-swap on
every file against the scan-time hash, and creates `.fleet-bak-<time>-<pid>`
backups before overwriting or removing files and keeps the three newest
backups of each file. Config merges (JSON for Claude
Code, TOML for Codex) are applied on the controller and written through the
secure 0600 path; plugins are installed via `claude plugin install` on the
host. A pinned plugin is updated through the harness CLI only when the
catalog's pin changes; `latest` refs are never updated automatically. A
per-harness managed manifest (`~/.claude/.fleet-assets.json` and
`~/.codex/.fleet-assets.json`) records what fleet installed, so only managed
assets are ever removed. Secrets referenced as `${NAME}` in assets are resolved
at apply time from the fleet database (global with per-host override) and never
leave the controller. Secret values are stored in the fleet SQLite database in
plaintext, the same as host tokens — there is no at-rest encryption layer.
Codex support is experimental; TOML comments are not
preserved during config merges, and config files containing TOML datetimes are
rejected. The format and implementation are specified in
`docs/superpowers/specs/2026-09-14-asset-catalog-design.md` and
`docs/superpowers/specs/2026-09-14-asset-sync-design.md`.

The **Assets** tab provides a graphical editor for authoring: create assets from templates, edit them in a form with a text editor for the body, lint before saving (errors block save, warnings do not), and every save auto-commits with a `catalog: create|update|delete <kind>/<name>` message; push to the upstream is explicit. **Open in session** hands an asset to an interactive fleet session whose working directory is the catalog repo; that session, like any other, edits the repo directly and commits with `catalog:` messages, which the app picks up on its next catalog load.

## The terminal

The in-app terminal is a hand-rolled ANSI screen-buffer renderer (`src/lib/ansi.ts` + `TerminalView.svelte`), not xterm.js. xterm.js was tried first but its renderer silently no-ops after the first write in the Tauri 2 + macOS WKWebView environment, producing a blank terminal. The custom renderer covers the escape-sequence surface area that tmux and Claude's TUI actually emit — SGR colors, cursor positioning, clear-screen/line, basic scrolling — and renders into a plain DOM node where repaint is reliable. The trade-off is fewer features: no application keypad and no scrollback beyond the visible window (tmux's copy-mode scrolls instead). tmux's mouse reporting is forwarded, so clicks and the wheel reach tmux. Several PTYs can be open at once, the session's pane plus shell terminals, up to 16.

---

Going deeper: see [../CLAUDE.md](../CLAUDE.md) for architecture details and conventions, and [specs/](specs/) for in-progress design documents.
