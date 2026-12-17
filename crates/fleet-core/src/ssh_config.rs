//! Pure parser of OpenSSH client config (~/.ssh/config or any file path).
//!
//! Returns the list of named Host blocks with optional Hostname/User/Port.
//! Wildcards (Host *), the literal `github.com` host, and `*` patterns are
//! intentionally skipped — we only surface real, user-defined machine aliases
//! in the AddHostPicker UI.
//!
//! Resilient to malformed lines; never panics on unknown keywords.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// The block reaches the host through another one (`ProxyJump` /
    /// `ProxyCommand`, not `none`): a failure to connect may be the jump's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub proxied: bool,
}

/// Parse a slice of `~/.ssh/config` lines into a list of named hosts. We
/// drop wildcards and a small denylist of well-known non-machine aliases.
///
/// As `ssh` reads it: every alias on a `Host` line (`Host a b`) is a host of
/// its own sharing the block's values, a negated one (`!c`) none; the first
/// value given for a host wins, across repeated blocks too; and a `Match`
/// block's values belong to no host here. `Include` is resolved by
/// [`load_user_config`] before this runs.
///
/// An `Include` under a `Host` / `Match` block is conditional on that block,
/// and the block is active again after it (review w20-6; the include's text
/// arrives between [`INCLUDE_PUSH`] and [`INCLUDE_POP`] lines). A host that
/// is only ever named inside such an include is not listed: `ssh <alias>`
/// does not resolve it, since its block is read only when the target
/// matches the including one. Its values belong to no host here either.
pub fn parse(input: &str) -> Vec<SshHost> {
    let mut hosts: Vec<SshHost> = Vec::new();
    // Parallel to `hosts`: named by a `Host` line outside any conditional
    // include.
    let mut listed: Vec<bool> = Vec::new();
    // Indices into `hosts` of the block being read.
    let mut current: Vec<usize> = Vec::new();
    // Whether a `Host` / `Match` line opened a block in the file being read.
    let mut in_block = false;
    // How many conditional includes deep the line is, and whether a `Host` /
    // `Match` line was read since the outermost of them began.
    let mut conditional = 0usize;
    let mut nested_block = false;
    // One frame per open include: what to restore at its end.
    let mut frames: Vec<(Vec<usize>, bool, bool, bool)> = Vec::new();
    // Indices into `hosts` that already took a ProxyJump / ProxyCommand.
    let mut proxy_seen: Vec<usize> = Vec::new();
    // A byte-order mark is not part of the first keyword: Windows editors
    // (older Notepad) save `.ssh\config` with one, and the first `Host` line
    // would otherwise be lost.
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    for raw_line in input.lines() {
        if raw_line == INCLUDE_PUSH {
            let was_conditional = in_block || conditional > 0;
            frames.push((current.clone(), in_block, was_conditional, nested_block));
            if was_conditional {
                conditional += 1;
            }
            // The included file starts with no block of its own: its first
            // lines belong to the including block.
            in_block = false;
            continue;
        }
        if raw_line == INCLUDE_POP {
            if let Some((cur, block, was_conditional, nested)) = frames.pop() {
                current = cur;
                in_block = block;
                if was_conditional {
                    conditional -= 1;
                }
                nested_block = if conditional == 0 { false } else { nested };
            }
            continue;
        }
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = match split_kv(line) {
            Some(kv) => kv,
            None => continue,
        };
        let key_l = key.to_ascii_lowercase();
        if key_l == "host" {
            current.clear();
            in_block = true;
            nested_block = conditional > 0;
            for alias in value.split_ascii_whitespace() {
                if !is_real_alias(alias) {
                    continue;
                }
                let idx = match hosts.iter().position(|h| h.alias == alias) {
                    Some(i) => i,
                    None => {
                        hosts.push(SshHost {
                            alias: alias.to_string(),
                            hostname: None,
                            user: None,
                            port: None,
                            proxied: false,
                        });
                        listed.push(false);
                        hosts.len() - 1
                    }
                };
                if conditional == 0 {
                    listed[idx] = true;
                }
                if !current.contains(&idx) {
                    current.push(idx);
                }
            }
            continue;
        }
        if key_l == "match" {
            current.clear();
            in_block = true;
            nested_block = conditional > 0;
            continue;
        }
        // Inside a conditional include's own `Host` block: the value holds
        // only when the target also matches the including block.
        if nested_block {
            continue;
        }
        let value = value.trim();
        if matches!(key_l.as_str(), "proxyjump" | "proxycommand") {
            // The first value wins here too, and `none` is a value: it
            // turns a later (wildcard) proxy off for this host.
            for &i in &current {
                if !proxy_seen.contains(&i) {
                    proxy_seen.push(i);
                    hosts[i].proxied = !value.eq_ignore_ascii_case("none");
                }
            }
            continue;
        }
        for &i in &current {
            let host = &mut hosts[i];
            match key_l.as_str() {
                "hostname" if host.hostname.is_none() => host.hostname = Some(value.to_string()),
                "user" if host.user.is_none() => host.user = Some(value.to_string()),
                "port" if host.port.is_none() => host.port = value.parse::<u16>().ok(),
                _ => {}
            }
        }
    }
    let mut listed = listed.into_iter();
    hosts.retain(|_| listed.next().unwrap_or(true));
    hosts
}

/// Lines [`inline_includes`] puts around an include's text, for [`parse`].
/// A control character no config line starts with.
const INCLUDE_PUSH: &str = "\u{1}include-begin";
const INCLUDE_POP: &str = "\u{1}include-end";

/// How deep `Include` may nest, as in `ssh` (a loop stops here too).
const MAX_INCLUDE_DEPTH: usize = 16;

/// A config file's text with every `Include` replaced by the files it names,
/// as `ssh_config(5)` reads them: a relative path is under `ssh_dir` (the
/// user config's `~/.ssh`), `~/` is the home, and a `*` / `?` in the last
/// component matches files there in lexical order. A file that is missing
/// or unreadable adds nothing, like in `ssh`.
fn inline_includes(
    text: &str,
    ssh_dir: &std::path::Path,
    home: Option<&std::path::Path>,
    depth: usize,
) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = String::with_capacity(text.len());
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if let Some((key, value)) = split_kv(line) {
            if key.eq_ignore_ascii_case("include") {
                if depth < MAX_INCLUDE_DEPTH {
                    for pattern in split_quoted(value) {
                        for file in include_files(&pattern, ssh_dir, home) {
                            if let Some(t) = read_lossy(&file) {
                                out.push_str(INCLUDE_PUSH);
                                out.push('\n');
                                out.push_str(&inline_includes(&t, ssh_dir, home, depth + 1));
                                out.push('\n');
                                out.push_str(INCLUDE_POP);
                                out.push('\n');
                            }
                        }
                    }
                }
                continue;
            }
        }
        out.push_str(raw);
        out.push('\n');
    }
    out
}

/// A config file's text. ssh reads bytes, so one non-UTF-8 byte (a cp1252
/// comment) must not drop the whole file (w78-2): keywords and aliases are
/// ASCII, and a lossy comment changes nothing.
fn read_lossy(path: &std::path::Path) -> Option<String> {
    std::fs::read(path)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `value`'s words as ssh splits them (argv_split): whitespace separates,
/// double quotes keep a path with a space together (w78-8).
fn split_quoted(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in value.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_ascii_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut word));
                    any = false;
                }
            }
            c => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(word);
    }
    out
}

/// The files one `Include` pattern names (see [`inline_includes`]).
fn include_files(
    pattern: &str,
    ssh_dir: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Vec<std::path::PathBuf> {
    let pattern = pattern.trim_matches('"');
    let tilde = pattern
        .strip_prefix("~/")
        .or_else(|| pattern.strip_prefix("~\\").filter(|_| cfg!(windows)));
    let path = match tilde {
        Some(rest) => match home {
            Some(h) => h.join(rest),
            None => return Vec::new(),
        },
        None if std::path::Path::new(pattern).is_absolute() => std::path::PathBuf::from(pattern),
        None => ssh_dir.join(pattern),
    };
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return Vec::new();
    };
    if !name.contains(['*', '?']) {
        return vec![path];
    }
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .filter_map(Result::ok)
        // `metadata` follows a symlink (`file_type` does not): dotfile
        // managers (stow, home-manager) link `config.d/*.conf` in, and
        // `ssh` reads those.
        .filter(|e| std::fs::metadata(e.path()).is_ok_and(|m| m.is_file()))
        .filter(|e| glob_match(&name, &e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

/// `*` (any run) and `?` (any one character) against a whole file name.
fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Convenience wrapper: load and parse the user's `~/.ssh/config` — every
/// file [`config_paths`] names, the first one's hosts first. A file that does
/// not exist or cannot be read contributes nothing.
pub fn load_user_config() -> Vec<SshHost> {
    let home = dirs_home();
    let parsed = config_paths()
        .into_iter()
        .filter_map(|p| {
            let text = read_lossy(&p)?;
            let ssh_dir = p.parent()?.to_path_buf();
            Some(parse(&inline_includes(&text, &ssh_dir, home.as_deref(), 0)))
        })
        .collect();
    merge_hosts(parsed)
}

/// The config files host discovery reads: `<home>/.ssh/config`, plus, on
/// Windows, the one under `$HOME` when fleet runs an `ssh` other than the
/// system OpenSSH ([`crate::ssh::default_ssh_binary`]): a Cygwin or MSYS2
/// `ssh.exe` reads its own `HOME`, which Cygwin sets to its own home tree,
/// not the Windows profile.
pub fn config_paths() -> Vec<std::path::PathBuf> {
    let Some(home) = dirs_home() else {
        return Vec::new();
    };
    let mut out = vec![home.join(".ssh").join("config")];
    if cfg!(windows) {
        let system_ssh = crate::ssh::windows_openssh() == Some(crate::ssh::default_ssh_binary());
        if let Some(extra) = extra_home_config(
            &home,
            std::env::var_os("HOME").map(std::path::PathBuf::from),
            system_ssh,
        ) {
            out.push(extra);
        }
    }
    out
}

/// `$HOME/.ssh/config` as a second config file, when it applies: a non-system
/// `ssh` is in use, `HOME` is set to an absolute path of this platform
/// (Cygwin converts it for a native child, `C:\cygwin64\home\me`; a
/// POSIX-form value is skipped), and it is not the profile itself.
fn extra_home_config(
    profile: &std::path::Path,
    home_env: Option<std::path::PathBuf>,
    system_ssh: bool,
) -> Option<std::path::PathBuf> {
    if system_ssh {
        return None;
    }
    let home = home_env?;
    if !home.is_absolute() || home == profile {
        return None;
    }
    Some(home.join(".ssh").join("config"))
}

/// Concatenate host lists, keeping the first definition of each alias.
fn merge_hosts(lists: Vec<Vec<SshHost>>) -> Vec<SshHost> {
    let mut out: Vec<SshHost> = Vec::new();
    for h in lists.into_iter().flatten() {
        if !out.iter().any(|o| o.alias == h.alias) {
            out.push(h);
        }
    }
    out
}

fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(i) => &line[..i],
        None => line,
    }
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    // `key value`, `key=value` or `key = value`: OpenSSH splits the keyword
    // at the first whitespace or `=`, then allows whitespace around ONE `=`
    // (ssh_config(5)). `Hostname = a.lan` is a host name of `a.lan`, not
    // `= a.lan`.
    let line = line.trim();
    let key_end = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = &line[..key_end];
    let rest = line[key_end..].trim_start();
    let val = rest.strip_prefix('=').unwrap_or(rest).trim();
    if key.is_empty() || val.is_empty() {
        return None;
    }
    Some((key, val))
}

fn is_real_alias(alias: &str) -> bool {
    // Reject anything that isn't a safe machine alias: empty, wildcards
    // (`*`/`?`), an option-like leading `-` (an alias beginning with `-`
    // could be parsed by `ssh` as an option — arbitrary local command
    // execution), whitespace, and non-alias characters. All of these are
    // caught by the shared validator.
    if crate::validate::host_alias(alias).is_err() {
        return false;
    }
    // github.com etc. are valid aliases but used to pin IdentityFile, not
    // machine aliases the user can ssh to for tmux.
    const DENYLIST: &[&str] = &["github.com", "gitlab.com", "bitbucket.org"];
    !DENYLIST.contains(&alias)
}

fn dirs_home() -> Option<std::path::PathBuf> {
    crate::home::home_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = "
Host alpha
    Hostname 10.0.0.5
    User martin
    Port 2222

Host beta
    Hostname beta.lan
";

    #[test]
    fn every_alias_on_a_host_line_is_a_host_and_the_first_value_wins() {
        let cfg = "Host a b !c *.lan\n  HostName shared\n  User one\n  User two\n\
                   Host b\n  HostName later\n  Port 2200\n";
        let hosts = parse(cfg);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, ["a", "b"]);
        assert_eq!(hosts[0].hostname.as_deref(), Some("shared"));
        assert_eq!(hosts[0].user.as_deref(), Some("one"), "first value wins");
        assert_eq!(
            hosts[1].hostname.as_deref(),
            Some("shared"),
            "first block wins"
        );
        assert_eq!(
            hosts[1].port,
            Some(2200),
            "a later block fills what was unset"
        );
    }

    #[test]
    fn a_match_block_gives_its_values_to_no_host() {
        let cfg =
            "Host a\n  HostName real\nMatch host a exec \"true\"\n  HostName other\n  Port 1\n";
        let hosts = parse(cfg);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("real"));
        assert_eq!(hosts[0].port, None);
    }

    #[test]
    fn includes_are_inlined_relative_to_the_ssh_dir_with_globs_and_a_depth_limit() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("config.d")).unwrap();
        std::fs::write(
            ssh.join("config.d").join("20-b.conf"),
            "Host b\n  HostName bee\n",
        )
        .unwrap();
        std::fs::write(
            ssh.join("config.d").join("10-a.conf"),
            "\u{feff}Host a\n  HostName ay\n",
        )
        .unwrap();
        std::fs::write(ssh.join("config.d").join("skip.txt"), "Host nope\n").unwrap();
        std::fs::write(ssh.join("extra"), "Host c\n").unwrap();
        // A file that includes itself stops at the depth limit.
        std::fs::write(ssh.join("loop"), "Host d\nInclude loop\n").unwrap();
        let top = "Include config.d/*.conf ~/.ssh/extra missing\nInclude loop\nHost z\n";
        let text = inline_includes(top, &ssh, Some(dir.path()), 0);
        let aliases: Vec<String> = parse(&text).into_iter().map(|h| h.alias).collect();
        assert_eq!(aliases, ["a", "b", "c", "d", "z"]);
    }

    /// w78-2 / w78-8: a quoted include path with a space is one path, and a
    /// non-UTF-8 byte in a comment does not drop the file.
    #[test]
    fn a_quoted_include_with_a_space_and_a_cp1252_comment_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("my hosts")).unwrap();
        let bytes = b"# caf\xe9 hosts\nHost q\n  HostName queue\n";
        std::fs::write(ssh.join("my hosts").join("work.conf"), bytes).unwrap();
        let top = "Include \"my hosts/work.conf\"\nHost z\n";
        let text = inline_includes(top, &ssh, Some(dir.path()), 0);
        let aliases: Vec<String> = parse(&text).into_iter().map(|h| h.alias).collect();
        assert_eq!(aliases, ["q", "z"]);
        assert_eq!(split_quoted(r#"a "b c" d"#), ["a", "b c", "d"]);
    }

    /// w20-6: an include under a `Host` block is conditional on it, and the
    /// block goes on after it.
    #[test]
    fn an_include_under_a_host_block_does_not_take_the_block_over() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("work.conf"), "Host db\n  Port 2200\n").unwrap();
        std::fs::write(ssh.join("vals.conf"), "User ops\n").unwrap();
        std::fs::write(ssh.join("top.conf"), "Host web\n  HostName w\n").unwrap();
        let top = "Include top.conf\nPort 9\nHost bastion\n  Include work.conf vals.conf\n  \
                   HostName 10.0.0.1\nHost db2\n  HostName d2\n";
        let hosts = parse(&inline_includes(top, &ssh, Some(dir.path()), 0));
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        // `db` is read only when the target matches `bastion`: not a host.
        assert_eq!(aliases, ["web", "bastion", "db2"]);
        // A top-level include's last block ends with its file.
        assert_eq!(hosts[0].port, None);
        // The including block is active again after the include, and an
        // included file's own first lines belong to it.
        assert_eq!(hosts[1].hostname.as_deref(), Some("10.0.0.1"));
        assert_eq!(hosts[1].user.as_deref(), Some("ops"));
        assert_eq!(hosts[1].port, None);
        assert_eq!(hosts[2].hostname.as_deref(), Some("d2"));
    }

    #[test]
    fn globs_match_whole_names() {
        assert!(glob_match("*.conf", "a.conf"));
        assert!(glob_match("a?c*", "abcdef"));
        assert!(glob_match("*", ""));
        assert!(!glob_match("*.conf", "a.conf.bak"));
        assert!(!glob_match("a?", "a"));
    }

    #[test]
    fn a_second_config_adds_only_aliases_the_first_lacks() {
        let first = parse(SIMPLE);
        let second = parse("Host beta\n    Hostname elsewhere\nHost gamma\n    Hostname g\n");
        let merged = merge_hosts(vec![first, second]);
        let aliases: Vec<&str> = merged.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, ["alpha", "beta", "gamma"]);
        assert_eq!(
            merged[1].hostname.as_deref(),
            Some("beta.lan"),
            "the first wins"
        );
    }

    #[test]
    fn home_config_is_read_only_for_a_non_system_ssh_with_its_own_home() {
        let profile = std::env::temp_dir().join("profile");
        let other = std::env::temp_dir().join("cygwin-home");
        assert_eq!(
            extra_home_config(&profile, Some(other.clone()), false),
            Some(other.join(".ssh").join("config"))
        );
        assert_eq!(extra_home_config(&profile, Some(other), true), None);
        assert_eq!(
            extra_home_config(&profile, Some(profile.clone()), false),
            None
        );
        assert_eq!(extra_home_config(&profile, None, false), None);
        assert_eq!(
            extra_home_config(&profile, Some("relative/home".into()), false),
            None
        );
    }

    /// A Windows-edited config: a byte-order mark and CRLF line ends.
    #[test]
    fn a_bom_and_crlf_config_keeps_its_first_host() {
        let windows = format!("\u{feff}{}", SIMPLE.replace('\n', "\r\n"));
        let hosts = parse(&windows);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "alpha");
        assert_eq!(hosts[0].hostname.as_deref(), Some("10.0.0.5"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[1].hostname.as_deref(), Some("beta.lan"));
    }

    #[test]
    fn parses_two_simple_hosts() {
        let hosts = parse(SIMPLE);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "alpha");
        assert_eq!(hosts[0].hostname.as_deref(), Some("10.0.0.5"));
        assert_eq!(hosts[0].user.as_deref(), Some("martin"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[1].alias, "beta");
        assert_eq!(hosts[1].hostname.as_deref(), Some("beta.lan"));
        assert_eq!(hosts[1].user, None);
    }

    #[test]
    fn drops_wildcard_blocks() {
        let cfg = "
Host *
    StrictHostKeyChecking ask
Host real
    Hostname real.example.com
";
        let hosts = parse(cfg);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].alias, "real");
    }

    #[test]
    fn drops_github_alias() {
        let cfg = "
Host github.com
    IdentityFile ~/.ssh/github_ed25519
Host work
    Hostname work.lan
";
        let hosts = parse(cfg);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].alias, "work");
    }

    #[test]
    fn comments_are_stripped() {
        let cfg = "
# top-level comment
Host x  # trailing comment
    Hostname x.lan # this too
";
        let hosts = parse(cfg);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].alias, "x");
        assert_eq!(hosts[0].hostname.as_deref(), Some("x.lan"));
    }

    #[test]
    fn supports_equals_form() {
        let cfg = "
Host eq
    Hostname=eq.lan
    Port=2244
";
        let hosts = parse(cfg);
        assert_eq!(hosts[0].hostname.as_deref(), Some("eq.lan"));
        assert_eq!(hosts[0].port, Some(2244));
    }

    #[test]
    fn supports_equals_with_surrounding_spaces() {
        let cfg = "
Host a
    Hostname = a.lan
    User = me
    Port = 2222
Host b
    Port =2244
    User= x
";
        let hosts = parse(cfg);
        assert_eq!(hosts[0].hostname.as_deref(), Some("a.lan"));
        assert_eq!(hosts[0].user.as_deref(), Some("me"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[1].port, Some(2244));
        assert_eq!(hosts[1].user.as_deref(), Some("x"));
        // A value that itself holds `=` keeps it.
        assert_eq!(
            split_kv("ProxyCommand ssh -o A=b jump"),
            Some(("ProxyCommand", "ssh -o A=b jump"))
        );
        assert_eq!(split_kv("Port ="), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_include_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("config.d")).unwrap();
        std::fs::create_dir_all(dir.path().join("real")).unwrap();
        let real = dir.path().join("real").join("w.conf");
        std::fs::write(&real, "Host work\n").unwrap();
        std::os::unix::fs::symlink(&real, ssh.join("config.d").join("w.conf")).unwrap();
        let text = inline_includes("Include config.d/*.conf\n", &ssh, Some(dir.path()), 0);
        let aliases: Vec<String> = parse(&text).into_iter().map(|h| h.alias).collect();
        assert_eq!(aliases, ["work"]);
    }

    #[test]
    fn handles_every_alias_in_multi_alias_line() {
        // OpenSSH allows `Host a b c` to share a block; each is a host the
        // user can `ssh` to, so each is offered, with the block's values.
        let cfg = "
Host primary backup tertiary
    Hostname pool.lan
";
        let hosts = parse(cfg);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, ["primary", "backup", "tertiary"]);
        assert!(hosts
            .iter()
            .all(|h| h.hostname.as_deref() == Some("pool.lan")));
    }

    #[test]
    fn empty_input_returns_empty_vec() {
        assert!(parse("").is_empty());
    }

    #[test]
    fn unknown_keywords_are_ignored() {
        let cfg = "
Host h
    Hostname h.lan
    ServerAliveInterval 30
    PermitLocalCommand yes
";
        let hosts = parse(cfg);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("h.lan"));
    }
}
