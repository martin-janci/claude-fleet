# Getting started with claude-fleet

claude-fleet is a Tauri 2 desktop app for managing long-lived Claude Code sessions running in tmux across multiple machines over SSH. This guide walks you from a fresh install to your first active session.

For background on the core concepts (hosts, sessions, projects, the Control API), see [concepts.md](concepts.md).

---

## Quickstart: one host

The shortest path to a working fleet is this machine plus one remote host, such as a VPS. Your repositories do not need to follow any particular layout.

### 1. Build and launch the app

Download a build from the [releases page](https://github.com/martin-janci/claude-fleet/releases), or run claude-fleet from source. From source you need Node with pnpm, a Rust toolchain, and the Tauri system libraries. The [README](../README.md) lists the exact versions.

```bash
git clone https://github.com/martin-janci/claude-fleet.git
cd claude-fleet
pnpm install
pnpm tauri dev
```

The app drives the `claude` CLI and `tmux`, so both must be on your local `PATH` (`claude --version`, `tmux -V`).

Each release carries a `.dmg` for macOS (`aarch64` for Apple Silicon, `x64` for Intel), an `.AppImage` and a `.deb` for Linux, and an `_x64-setup.exe` for Windows. The macOS builds are signed but not notarized, and the Linux and Windows ones are unsigned:

- **macOS:** Gatekeeper blocks the first launch of a download (some macOS versions call the app *"damaged"*). Drag it to `/Applications`, then clear the quarantine flag with `xattr -dr com.apple.quarantine /Applications/claude-fleet.app`. Full instructions are in the README's [Installing a release build](../README.md#installing-a-release-build) section.
- **Linux:** mark the AppImage executable (`chmod +x`) before running it, or install the `.deb` with `sudo apt install ./claude-fleet_*.deb`.
- **Windows:** SmartScreen stops the first run; click **More info → Run anyway**. Windows is a desktop client only; see [windows.md](windows.md).

### 2. Add one host

The remote host needs:

- **key-based SSH** with no password prompt,
- an entry in `~/.ssh/config`, which is how the app discovers it,
- `claude` and `tmux` installed. The app checks for both when you add the host.

On first launch the app shows the "Welcome to Orbit Fleet" dialog. Click **"Let's set up →"** to open the **Get started** checklist in the bottom-right corner, or **"Skip for now"** to open it later. The dialog appears once, and only while no hosts have been added.

In the checklist, click **Add a host**, pick the alias from your `~/.ssh/config`, and confirm with **Add** once the probe shows the `claude` and `tmux` versions.

### 3. Set the host's projects base

Open **Settings → Projects**. Pick a layout, then enter the directory that holds the repositories for each host:

| Layout | Where a project lives | Example base |
|---|---|---|
| `github` (default) | `<base>/<owner>/<repo>` | `~/projects/github.com` |
| `flat` | `<base>/<repo>` | `~/code`, for `~/code/my-app` |

- A path must be absolute or start with `~/`. The `~/` part is expanded against that host's home directory.
- The line under each field previews where a project ends up.
- Click **Save & rescan** to apply.

A host left blank uses the default: `~/projects/github.com` (`~/projects` with the `flat` layout). On this machine, the `CLAUDE_FLEET_PROJECTS_BASE` environment variable is checked before that default, so existing setups keep working unchanged.

Repositories on this machine are found by scanning the base. On a remote host, the app clones `git@github.com:<owner>/<repo>.git` into that host's base the first time you start a session there. The host therefore needs GitHub SSH access for any repository that is not already present.

### 4. Create a session

Click **Start your first session** in the checklist, or use the new-session button in the sidebar. Choose the host and a project, then start. Claude Code launches in a tmux session on that host and the terminal attaches to it.

Nothing about this changed when fleet became multi-user: there is no registration and no login, the install creates its own personal owner on first run, every session you start is attributed to it, and the sessions fleet did not start stay visible to you exactly as before. Sharing a session with somebody else needs a hub — see [hub.md](hub.md#who-owns-a-session).

---

## Guided setup — the "Get started" checklist

The app has one layout, Orbit: a rail on the left, a filterable list beside it and the session inspector on the right (there is no layout switch any more; the Classic layout and its sidebar card were removed). On first run a short tour starts after the welcome dialog, and a floating **Get started** checklist sits in the bottom-right corner. It counts what is done (**{n} of {m}**) and has six rows: **Add a host**, **Sign in a Claude account**, **Start your first session**, **Connect GitHub for PRs**, **Pair your phone** and **Turn on a routine**. Click a row to open the place that does it. **–** folds the checklist to its title line and **✕** hides it; when every row is done it says **Your fleet is set up.** In **Settings → Appearance → Setup guide**, **Replay setup guide** brings the checklist back and **Take the tour** runs the tour again.

What each row opens, and when it counts as done:

### Add a host

Opens **Accounts & hosts** with the **Add SSH host** picker, which scans `~/.ssh/config` for candidate aliases. Click an alias to probe it — the app connects over SSH, checks the `claude` and `tmux` versions, and reads the logged-in Claude account. Confirm with **Add** to register the host. Add your local machine as well if you want to manage local sessions. Done once the fleet has a host you can see.

### Sign in a Claude account

Opens **Accounts**. Done once the fleet knows at least one Claude account (a host signed in to one counts).

### Start your first session

Opens the Get started wizard: host, project and agent in one place. Done once a session with a pane is running.

The dialog offers a generated name ("blue sirius") so you never have to invent one — press **🎲** or **Ctrl/⌘+R** to roll another, type over it to use your own, and **Enter** to create. The name becomes the session label, the branch/worktree slug (`blue-sirius`) and the tail of the tmux name (`dev-<owner>-<repo>--blue-sirius`); leave the tmux name empty and fleet picks one. The dialog remembers the host, worktree and type you last used per project.

### Connect GitHub for PRs

Opens **Settings → Trackers**. Done once a GitHub tracker has synced successfully (see *Connect a tracker* below).

### Pair your phone

Opens **Settings → Devices**, where you mint a pairing code. Done once a device other than this one is paired.

### Turn on a routine

Opens the Routines in **Automation**, on the morning PR sweep template. Done once a routine is switched on.

### Control API (optional, not a checklist row)

Starts a localhost-only MCP server that lets an AI assistant drive the fleet. It is **off by default**. Turn it on in **Settings → Control API**.

Once enabled, that page shows the port and a masked bearer token with a **Copy config** button. The default port is **4180** and the endpoint is `http://127.0.0.1:4180/mcp`. You can change the port and regenerate the token in Settings → **Control API**.

That token is the **master token**, for the assistant you configure yourself. Hosts use their own tokens instead. **Provision hosts** (Settings → Control API) creates a separate **per-host token** for each host, `local` included, and writes only that token into the host's `~/.claude.json` and hook config. A per-host token can only act as sessions on its own host, and it cannot run fleet-admin tools such as `add_host` or `provision_hosts`. That way a token copied from one machine cannot pose as another. You can set each host's token to `full` or `readonly` in the **Token** field of the host's detail in **Accounts & hosts** (⌘I, or Ctrl+Shift+H on Linux and Windows). After upgrading from a build without per-host tokens, re-provision every host. See [Per-host tokens](control-api.md#per-host-tokens).

See [control-api.md](control-api.md) for a full reference.

Tunnels to the hosts start with the Control API. The tunnel badge reflects the current state:

| Badge | Meaning |
|---|---|
| `tunnel: starts with Control API` | Host is provisioned, but the Control API is not enabled — the tunnel starts when you enable it. |
| `tunnel: up` | Control API is enabled and the SSH reverse tunnel is established. |
| `tunnel: down — retrying` | Control API is enabled but the tunnel has not connected yet; the app retries automatically. |
| `tunnel: flapping — N failed attempts` | `ssh` keeps exiting before the tunnel is up; the row's sublabel shows its last error. See [Tunnel shows "flapping"](troubleshooting.md#tunnel-shows-flapping). |

### Connect a tracker (optional)

Sessions already group by the ticket keys in their branch names (sidebar **View ▾ → Work**) with nothing set up. To see ticket titles and statuses, list *My work* in ⌘K and start a session from a ticket, connect your tracker in **Settings → Trackers → Add tracker**: paste any ticket or issue URL, give the credential the next step asks for (a Jira API token with your Atlassian email, an Asana or Linear token; GitHub needs none, only a host where `gh` is logged in) and press **Test**. On a hub, use `fleet-hub tracker add <ticket-url>` and `fleet-hub tracker set-credential <id> < token.txt` on the hub machine. Trackers never block anything, and are read-only unless a tracker admin turns on write-back (off by default). See the [work guide](work-graph.md#trackers).

---

## Feature hints

The first time you use certain features, a small bubble appears near the relevant UI element with a short explanation. Dismiss a hint with **Got it** or **✕**; it will not appear again.

Manage hints in Settings:

- **Show feature hints** — toggle the hint system on or off globally.
- **Reset hints** — marks all hints as unseen so they show again from the beginning.

---

## Everyday use

Once you have at least one session running:

- **Attach** — click a session row to open it. The Session tab opens in the [Conversation view](conversation-view.md), which shows the transcript and takes prompts; ⌘J (Ctrl+Shift+J on Linux and Windows) flips it to the live terminal.
- **Quick switcher (⌘K / ⌘P on macOS, Ctrl+Shift+K / Ctrl+Shift+P on Linux and Windows)** — works even while the terminal has focus; plain Ctrl+K and Ctrl+P still go to the terminal (readline kill-line / previous history). Type any part of a session's name, project, host, branch or status; recently opened sessions come first. **Enter** attaches and reveals the session in the sidebar (its project is expanded and the row scrolled into view), **Ctrl/⌘+Enter** opens the new-session dialog with what you typed as the name, and the "New session in <project>" rows start one for that project.
- **Copy and select in the terminal** — selection works like a text field: drag to select, double-click a word (paths and flags count as one word), triple-click a line, Shift+click to extend, ⌘A / Ctrl+Shift+A for the whole screen. Copy with ⌘C (Ctrl+Shift+C on Linux and Windows), paste with ⌘V (Ctrl+Shift+V) or the right-click menu; **Copy on select** in Settings copies as soon as you release the mouse. Typing drops the highlight. The cursor is a solid block while the terminal has keyboard focus and a hollow outline when it does not.
- **Send a prompt** — type in the prompt bar to send text to the active session. To send the same prompt to several sessions at once, use the broadcast feature.
- **Background sessions (⚡)** — sessions marked with ⚡ run without an attached terminal. They continue working while you watch other sessions.
- **Files, diffs, commit graph, branches** — the sidebar panels give you a read-only view of the repository state on the host where the session is running.
- **Work** — group the sidebar by ticket (**View ▾ → Work**), start work from a ticket in ⌘K, see the day in **Today** (⌘⇧T / Ctrl+Shift+T) and confirm clean-ups in **Tidy up**. See the [work guide](work-graph.md).
- **Filter** — use the host picker and recency filter in the sidebar to narrow the session list when you manage many machines.

For a deeper explanation of how hosts, sessions, projects, and the event bus fit together, see [concepts.md](concepts.md). If something is not working as expected, see [troubleshooting.md](troubleshooting.md).
