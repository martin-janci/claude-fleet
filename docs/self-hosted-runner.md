# Self-hosted GitHub Actions runners on APOLLO

APOLLO (the owner's Windows 11 desktop, 32 threads, 64 GB) runs GitHub Actions
self-hosted runners for `claude-fleet` and `fleet-mobile`. CI uses them when
they are up and falls back to GitHub-hosted runners when they are not.

## How a run picks its runner

GitHub has no "this runner if online, else that one": a job bound to a
self-hosted label simply waits (up to 24 h) for it. So `ci.yml` starts with a
`placement` job on a hosted runner that lists the repository's runners through
the API and outputs a `runs-on` value for the Linux legs:

| condition                                              | Linux legs run on                 |
|--------------------------------------------------------|-----------------------------------|
| PR from a fork                                         | `ubuntu-24.04` (hosted)           |
| repository variable `CI_SELF_HOSTED` = `off`           | `ubuntu-24.04`                    |
| no `RUNNER_STATUS_TOKEN` secret, or the API call fails | `ubuntu-24.04`                    |
| no APOLLO runner online and idle                       | `ubuntu-24.04`                    |
| at least one APOLLO runner online and idle             | `[self-hosted, linux, apollo]`    |

`placement` runs beside `changes`, so it costs no wall-clock time before the
build. macOS and Windows legs always stay hosted, and so do the release,
nightly and image workflows (artifacts users install are built on clean,
ephemeral machines only).

Trade-offs:

* **The check is a snapshot.** If APOLLO goes offline between `placement`
  and the job's pickup (reboot, crash), the job waits for APOLLO instead of
  failing over. Cancel and re-run: the new `placement` picks hosted.
* **"Idle" is per run, not per job.** One idle runner sends the whole run to
  APOLLO; with every runner busy, the next run goes hosted. Jobs beyond the
  free runners queue on APOLLO for a few minutes rather than splitting.
* **The runners keep state.** That is the point (warm `target/`, cargo and
  pnpm stores), and also why a test that leaves junk behind can affect the
  next run on the same runner. The host wipes `~/ci-target` weekly.

## Setup on the GitHub side

1. **`RUNNER_STATUS_TOKEN` secret** in each repository: a fine-grained personal
   access token, resource owner `martin-janci`, repositories `claude-fleet` and
   `fleet-mobile` only, permission *Administration: Read-only* (nothing else).
   `GITHUB_TOKEN` cannot list self-hosted runners.
2. **Fork PRs need approval** (Settings → Actions → General → *Approval for
   running fork pull request workflows*: *Require approval for all external
   contributors*). This is the real guard: a fork's PR runs the fork's own
   copy of the workflow, so it could ask for `runs-on: self-hosted` directly
   and the `placement` check would never run. With approval required, no
   fork code runs anywhere until the owner has read it.
3. Kill switch: set the repository variable `CI_SELF_HOSTED` to `off`.

## The host

The runners live in a WSL distro of their own, `gha-runner` (Ubuntu 24.04,
the same release as `ubuntu-24.04`), not in the owner's everyday distro:

* `/etc/wsl.conf` turns off automount (no `C:\` inside), interop (no Windows
  executables) and the Windows `PATH`. A job's code cannot reach the owner's
  Windows files or the other distro's home (SSH keys, `gh` tokens).
* User `runner` has passwordless sudo and the `docker` group, as on hosted
  runners (jobs `sudo apt-get install`, `hub-image` and the updater e2e need
  Docker). That is root of this distro only. Docker is the distro's own
  `docker.io`, not Docker Desktop.
* One runner process per slot, each a systemd service
  (`actions.runner.martin-janci-<repo>.apollo-<cf|fm>-<n>`): `claude-fleet`
  ×4, `fleet-mobile` ×2, label `apollo`.
* A Windows scheduled task, *GitHub Actions runner (WSL gha-runner)*, runs at
  logon and keeps the distro alive (`wsl -d gha-runner --exec sleep infinity`
  under a headless console). The runners are online while the owner is logged
  in and the PC is awake.

Provisioning is `deploy/github-runner/provision.sh`, run as root on the new
distro's first boot (while `/mnt/c` is still mounted), with a file of
`<repo> <count> <registration-token>` lines:

```powershell
wsl --install Ubuntu-24.04 --name gha-runner --location C:\wsl\gha-runner --no-launch
wsl -d gha-runner -u root -- bash /mnt/c/path/to/provision.sh /mnt/c/path/to/tokens.txt
wsl --terminate gha-runner   # applies wsl.conf
```

A registration token comes from `gh api -X POST
repos/martin-janci/<repo>/actions/runners/registration-token --jq .token`
(repo admin, valid one hour). Re-running the script skips runners already
configured.

Operations:

```bash
wsl -d gha-runner -- systemctl list-units 'actions.runner.*'      # state
wsl -d gha-runner -- sudo journalctl -u 'actions.runner.*' -n 50  # logs
```

Remove a runner: `sudo ./svc.sh uninstall` and `./config.sh remove --token
<removal token>` in `/opt/actions-runner/<name>`, or delete it under
Settings → Actions → Runners. Removing everything: delete the runners there,
`wsl --unregister gha-runner`, and delete the scheduled task.
