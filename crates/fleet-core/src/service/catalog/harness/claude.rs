//! Claude Code renderer, scanner and installed-asset enumeration.

use super::{
    canonical_json, dir_hash, mcp_secret_like, ConfigMerge, FileWrite, Harness, HostSnapshot,
    InstalledAsset, ManifestMerge, MergeMode, RenderPlan, Unsupported,
};
use crate::ipc_error::IpcError;
use crate::service::catalog::model::{sha256_hex, Asset, AssetSpec, Kind};
use serde_json::{json, Value};

pub const SETTINGS_PATH: &str = "~/.claude/settings.json";
pub const CLAUDE_JSON_PATH: &str = "~/.claude.json";
pub const PLUGINS_PATH: &str = "~/.claude/plugins/installed_plugins.json";
pub const MANIFEST_PATH: &str = "~/.claude/.fleet-assets.json";
pub const SKILLS_DIR: &str = "~/.claude/skills";
pub const AGENTS_DIR: &str = "~/.claude/agents";
pub const COMMANDS_DIR: &str = "~/.claude/commands";

const TOOL_MAP: &[(&str, &str)] = &[
    ("read", "Read"),
    ("edit", "Edit"),
    ("write", "Write"),
    ("bash", "Bash"),
    ("grep", "Grep"),
    ("glob", "Glob"),
    ("web_search", "WebSearch"),
    ("web_fetch", "WebFetch"),
    (
        "browser",
        "mcp__plugin_superpowers-chrome_chrome__use_browser",
    ),
    ("agent", "Agent"),
    ("*", "*"),
];
const TIER_MAP: &[(&str, &str)] = &[("fast", "haiku"), ("default", "sonnet"), ("strong", "opus")];
const EVENT_MAP: &[(&str, &str)] = &[
    ("session_start", "SessionStart"),
    ("prompt_submit", "UserPromptSubmit"),
    ("before_tool", "PreToolUse"),
    ("after_tool", "PostToolUse"),
    ("stop", "Stop"),
    ("subagent_stop", "SubagentStop"),
];

pub fn map_tool(neutral: &str) -> String {
    if let Some(server) = neutral.strip_prefix("mcp:") {
        return format!("mcp__{server}__*");
    }
    TOOL_MAP
        .iter()
        .find(|(n, _)| *n == neutral)
        .map(|(_, c)| c.to_string())
        .unwrap_or_else(|| neutral.to_string())
}
pub fn unmap_tool(claude: &str) -> Option<&'static str> {
    TOOL_MAP.iter().find(|(_, c)| *c == claude).map(|(n, _)| *n)
}
pub fn map_tier(tier: &str) -> &'static str {
    TIER_MAP
        .iter()
        .find(|(t, _)| *t == tier)
        .map(|(_, m)| *m)
        .unwrap_or("sonnet")
}
pub fn unmap_tier(model: &str) -> Option<&'static str> {
    TIER_MAP.iter().find(|(_, m)| *m == model).map(|(t, _)| *t)
}
pub fn map_event(event: &str) -> Option<&'static str> {
    EVENT_MAP.iter().find(|(n, _)| *n == event).map(|(_, c)| *c)
}
pub fn unmap_event(claude: &str) -> Option<&'static str> {
    EVENT_MAP
        .iter()
        .find(|(_, c)| *c == claude)
        .map(|(n, _)| *n)
}

/// Name of a hook asset derived from its Claude event and matcher, e.g.
/// `before-tool-bash`. Used by both the importer and `installed()` so the
/// two agree on identity.
pub fn hook_asset_name(claude_event: &str, matcher: Option<&str>) -> String {
    let event = unmap_event(claude_event)
        .unwrap_or(claude_event)
        .replace('_', "-")
        .to_lowercase();
    let m: String = matcher
        .unwrap_or("")
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if m.is_empty() {
        event
    } else {
        format!("{event}-{m}")
    }
}

/// Render a YAML frontmatter block. Values are emitted with `serde_yaml`,
/// which leaves an unambiguous plain scalar (e.g. `Make a worktree.`)
/// unquoted and quotes anything that would otherwise reparse differently or
/// not at all (a `": "`, a leading `#`/`-`/`:`/`*`, embedded newlines, ...) —
/// the rendered file must be YAML Claude Code can parse back, so quoting is
/// never optional here.
pub fn frontmatter(fields: &[(&str, serde_yaml::Value)]) -> String {
    let mut map = serde_yaml::Mapping::new();
    for (k, v) in fields {
        map.insert(serde_yaml::Value::String(k.to_string()), v.clone());
    }
    let body = serde_yaml::to_string(&serde_yaml::Value::Mapping(map)).unwrap_or_default();
    format!("---\n{body}---\n")
}

fn yaml_str(s: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(s.to_string())
}

fn json_to_yaml(v: &Value) -> serde_yaml::Value {
    serde_yaml::to_value(v).unwrap_or(serde_yaml::Value::Null)
}

pub struct Claude;

impl Claude {
    fn render_skill(&self, a: &Asset, plan: &mut RenderPlan) {
        let AssetSpec::Skill {
            allowed_tools,
            triggers,
            ..
        } = &a.spec
        else {
            return;
        };
        let t = a.target("claude");
        let mut description = a.header.description.clone();
        if !triggers.is_empty() {
            description = format!(
                "{} Triggers: {}",
                description.trim_end(),
                triggers.join(", ")
            );
        }
        let mut fields: Vec<(&str, serde_yaml::Value)> = vec![
            ("name", yaml_str(&a.header.name)),
            ("description", yaml_str(&description)),
        ];
        let mut mapped: Vec<String> = allowed_tools.iter().map(|x| map_tool(x)).collect();
        if let Some(arr) = t.extra.get("tools").and_then(Value::as_array) {
            mapped.extend(arr.iter().filter_map(Value::as_str).map(String::from));
        }
        if !mapped.is_empty() {
            fields.push(("allowed-tools", yaml_str(&mapped.join(", "))));
        }
        for (k, v) in t.extra.iter().filter(|(k, _)| k.as_str() != "tools") {
            fields.push((k.as_str(), json_to_yaml(v)));
        }
        let text = format!("{}{}", frontmatter(&fields), a.body);
        plan.note_placeholders(&text);
        let dir = format!("{SKILLS_DIR}/{}", a.install_name());
        plan.files.push(FileWrite {
            path: format!("{dir}/SKILL.md"),
            bytes: text.into_bytes(),
        });
        for r in &a.resources {
            let rel = r.rel_path.strip_prefix("resources/").unwrap_or(&r.rel_path);
            plan.files.push(FileWrite {
                path: format!("{dir}/{rel}"),
                bytes: r.bytes.clone(),
            });
        }
    }

    fn render_agent(&self, a: &Asset, plan: &mut RenderPlan) {
        let AssetSpec::Agent { tools, model } = &a.spec else {
            return;
        };
        let t = a.target("claude");
        let mut fields: Vec<(&str, serde_yaml::Value)> = vec![
            ("name", yaml_str(&a.header.name)),
            ("description", yaml_str(&a.header.description)),
        ];
        let mut mapped: Vec<String> = tools.iter().map(|x| map_tool(x)).collect();
        if let Some(arr) = t.extra.get("tools").and_then(Value::as_array) {
            mapped.extend(arr.iter().filter_map(Value::as_str).map(String::from));
        }
        if !mapped.is_empty() {
            fields.push(("tools", yaml_str(&mapped.join(", "))));
        }
        let model_id = t
            .model
            .clone()
            .unwrap_or_else(|| map_tier(model).to_string());
        fields.push(("model", yaml_str(&model_id)));
        for (k, v) in t.extra.iter().filter(|(k, _)| k.as_str() != "tools") {
            fields.push((k.as_str(), json_to_yaml(v)));
        }
        let text = format!("{}{}", frontmatter(&fields), a.body);
        plan.note_placeholders(&text);
        plan.files.push(FileWrite {
            path: format!("{AGENTS_DIR}/{}.md", a.install_name()),
            bytes: text.into_bytes(),
        });
    }

    /// A slash command (G2.6): `~/.claude/commands/<name>.md`, its
    /// frontmatter Claude Code's own (`description`, `argument-hint`,
    /// `allowed-tools`, `model`), its prompt the body.
    fn render_command(&self, a: &Asset, plan: &mut RenderPlan) {
        let AssetSpec::Command {
            allowed_tools,
            argument_hint,
            model,
        } = &a.spec
        else {
            return;
        };
        let t = a.target("claude");
        let mut fields: Vec<(&str, serde_yaml::Value)> =
            vec![("description", yaml_str(&a.header.description))];
        if let Some(h) = argument_hint.as_deref().filter(|h| !h.trim().is_empty()) {
            fields.push(("argument-hint", yaml_str(h)));
        }
        let mut mapped: Vec<String> = allowed_tools.iter().map(|x| map_tool(x)).collect();
        if let Some(arr) = t.extra.get("tools").and_then(Value::as_array) {
            mapped.extend(arr.iter().filter_map(Value::as_str).map(String::from));
        }
        if !mapped.is_empty() {
            fields.push(("allowed-tools", yaml_str(&mapped.join(", "))));
        }
        if let Some(m) = t
            .model
            .clone()
            .or_else(|| model.as_deref().map(|m| map_tier(m).to_string()))
        {
            fields.push(("model", yaml_str(&m)));
        }
        for (k, v) in t.extra.iter().filter(|(k, _)| k.as_str() != "tools") {
            fields.push((k.as_str(), json_to_yaml(v)));
        }
        let text = format!("{}{}", frontmatter(&fields), a.body);
        plan.note_placeholders(&text);
        plan.files.push(FileWrite {
            path: format!("{COMMANDS_DIR}/{}.md", a.install_name()),
            bytes: text.into_bytes(),
        });
    }

    fn render_hook(&self, a: &Asset, plan: &mut RenderPlan) {
        let AssetSpec::Hook {
            event,
            r#match,
            action,
        } = &a.spec
        else {
            return;
        };
        let Some(claude_event) = map_event(event) else {
            plan.warnings.push(format!("unknown hook event '{event}'"));
            return;
        };
        let mut entry = serde_json::Map::new();
        if let Some(m) = r#match {
            entry.insert("matcher".into(), json!(map_tool(&m.tool)));
        }
        let mut inner = serde_json::Map::new();
        inner.insert("type".into(), json!(action.kind));
        // Note placeholders in field order (command, then url, then
        // headers, ...) rather than from the final serialized JSON: a
        // `serde_json::Map` without the `preserve_order` feature is
        // BTreeMap-backed, so serializing it sorts keys alphabetically and
        // would report placeholders in that (alphabetical-key) order
        // instead of the order fields appear in the source asset.
        if let Some(c) = &action.command {
            plan.note_placeholders(c);
            inner.insert("command".into(), json!(c));
        }
        if let Some(u) = &action.url {
            plan.note_placeholders(u);
            inner.insert("url".into(), json!(u));
        }
        if !action.headers.is_empty() {
            for v in action.headers.values() {
                plan.note_placeholders(v);
            }
            inner.insert("headers".into(), json!(action.headers));
        }
        if let Some(t) = action.timeout_s {
            inner.insert("timeout".into(), json!(t));
        }
        for (k, v) in &a.target("claude").extra {
            plan.note_placeholders(&v.to_string());
            inner.insert(k.clone(), v.clone());
        }
        entry.insert("hooks".into(), json!([Value::Object(inner)]));
        let value = Value::Object(entry);
        plan.merges.push(ConfigMerge {
            file: SETTINGS_PATH.into(),
            json_path: vec!["hooks".into(), claude_event.into()],
            mode: MergeMode::AppendUnique,
            value,
        });
    }

    fn render_mcp(&self, a: &Asset, plan: &mut RenderPlan) {
        let AssetSpec::McpServer {
            transport,
            url,
            headers,
            command,
            args,
            env,
        } = &a.spec
        else {
            return;
        };
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!(transport));
        // Note placeholders per field, in the same order the value is
        // built (url, headers, command, args, env, extra), rather than
        // from the finished JSON: a `serde_json::Map` without the
        // `preserve_order` feature is BTreeMap-backed, so serializing it
        // sorts keys alphabetically and would report placeholders in that
        // order instead of the order fields appear in the source asset
        // (matches the same fix in `render_hook`).
        if transport == "http" {
            if let Some(u) = url {
                plan.note_placeholders(u);
            }
            obj.insert("url".into(), json!(url.clone().unwrap_or_default()));
            if !headers.is_empty() {
                for v in headers.values() {
                    plan.note_placeholders(v);
                }
                obj.insert("headers".into(), json!(headers));
            }
        } else {
            if let Some(c) = command {
                plan.note_placeholders(c);
            }
            obj.insert("command".into(), json!(command.clone().unwrap_or_default()));
            if !args.is_empty() {
                for arg in args {
                    plan.note_placeholders(arg);
                }
                obj.insert("args".into(), json!(args));
            }
            if !env.is_empty() {
                for v in env.values() {
                    plan.note_placeholders(v);
                }
                obj.insert("env".into(), json!(env));
            }
        }
        for (k, v) in &a.target("claude").extra {
            plan.note_placeholders(&v.to_string());
            obj.insert(k.clone(), v.clone());
        }
        let value = Value::Object(obj);
        plan.merges.push(ConfigMerge {
            file: CLAUDE_JSON_PATH.into(),
            json_path: vec!["mcpServers".into(), a.install_name().to_string()],
            mode: MergeMode::Set,
            value,
        });
    }

    fn render_plugin(&self, a: &Asset, plan: &mut RenderPlan) {
        let AssetSpec::PluginRef {
            marketplace,
            plugin,
            version,
            ..
        } = &a.spec
        else {
            return;
        };
        let entry = if version == "latest" {
            json!({})
        } else {
            json!({ "version": version })
        };
        plan.merges.push(ConfigMerge {
            file: PLUGINS_PATH.into(),
            json_path: vec!["plugins".into(), format!("{plugin}@{}", marketplace.name)],
            mode: MergeMode::Subset,
            value: json!([entry]),
        });
    }
}

const CONFIG_FILES: &[&str] = &[SETTINGS_PATH, CLAUDE_JSON_PATH, PLUGINS_PATH, MANIFEST_PATH];

impl Harness for Claude {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn render(&self, asset: &Asset) -> Result<RenderPlan, Unsupported> {
        let mut plan = RenderPlan::default();
        if !asset.target("claude").enabled {
            plan.warnings
                .push("disabled for claude by targets.claude.enabled".into());
            return Ok(plan);
        }
        match asset.kind() {
            Kind::Skill => self.render_skill(asset, &mut plan),
            Kind::Agent => self.render_agent(asset, &mut plan),
            Kind::Hook => self.render_hook(asset, &mut plan),
            Kind::McpServer => self.render_mcp(asset, &mut plan),
            Kind::PluginRef => self.render_plugin(asset, &mut plan),
            Kind::Command => self.render_command(asset, &mut plan),
            Kind::FleetAgent => plan
                .warnings
                .push("a fleet agent's definition is the hub's: nothing to install".into()),
        }
        Ok(plan)
    }

    /// Prints `##HASHES` + `<sha256>  <home-relative path>` lines for every
    /// file under skills/, agents/ and commands/ (symlinks followed), then one
    /// `##CONFIG <path>` block per config file with its base64 content on
    /// one line, then `##END`. No single quotes: the caller wraps the whole
    /// script in `shell::quote`.
    fn scan_script(&self) -> Option<String> {
        let mut s = String::new();
        s.push_str("cd \"$HOME\" || exit 0; ");
        s.push_str(
            "if command -v sha256sum >/dev/null 2>&1; then H=sha256sum; else H=\"shasum -a 256\"; fi; ",
        );
        s.push_str("echo \"##HASHES\"; ");
        // `-exec $H {} +` (not `-print0 | xargs -0 $H`): `-exec ... +` only
        // ever runs the hasher when find has at least one match, so an
        // existing-but-empty directory produces no output instead of
        // invoking the hasher with zero paths (which reads stdin, producing
        // a bogus `<hash>  -` line or hanging on an open pipe).
        s.push_str(
            "for d in .claude/skills .claude/agents .claude/commands; do if [ -d \"$d\" ]; then find -L \"$d\" -type f ! -name \"*.fleet-bak-*\" ! -name \"*.fleet-tmp\" -exec $H {} + 2>/dev/null; fi; done; ",
        );
        // Also hash the config files themselves (`~/.claude/settings.json`
        // etc.) so `snap.files` carries a content hash for them alongside
        // the parsed `snap.configs` entry.
        let config_rel: Vec<&str> = CONFIG_FILES
            .iter()
            .map(|f| f.trim_start_matches("~/"))
            .collect();
        s.push_str(&format!(
            "for f in {}; do if [ -f \"$f\" ]; then $H \"$f\"; fi; done; ",
            config_rel.join(" ")
        ));
        for f in CONFIG_FILES {
            let rel = f.trim_start_matches("~/");
            s.push_str(&format!(
                "echo \"##CONFIG {f}\"; if [ -f \"{rel}\" ]; then base64 < \"{rel}\" | tr -d \"\\n\"; fi; echo; "
            ));
        }
        s.push_str("echo \"##END\"");
        Some(s)
    }

    fn parse_scan(&self, stdout: &str) -> Result<HostSnapshot, IpcError> {
        super::parse_scan_blocks(stdout, &|_path, bytes| {
            serde_json::from_slice::<Value>(bytes).ok()
        })
    }

    fn installed(&self, snap: &HostSnapshot) -> Vec<(Kind, String)> {
        let mut out: Vec<(Kind, String)> = Vec::new();
        let mut push = |k: Kind, n: String| {
            if !out.iter().any(|(kk, nn)| *kk == k && *nn == n) {
                out.push((k, n));
            }
        };
        for path in snap.files.keys() {
            if let Some(rest) = path.strip_prefix(&format!("{SKILLS_DIR}/")) {
                if let Some((name, _)) = rest.split_once('/') {
                    push(Kind::Skill, name.to_string());
                }
            } else if let Some(rest) = path.strip_prefix(&format!("{AGENTS_DIR}/")) {
                if let Some(stem) = rest.strip_suffix(".md") {
                    if !stem.contains('/') {
                        push(Kind::Agent, stem.to_string());
                    }
                }
            } else if let Some(rest) = path.strip_prefix(&format!("{COMMANDS_DIR}/")) {
                if let Some(stem) = rest.strip_suffix(".md") {
                    if !stem.contains('/') {
                        push(Kind::Command, stem.to_string());
                    }
                }
            }
        }
        if let Some(hooks) = snap
            .configs
            .get(SETTINGS_PATH)
            .and_then(|v| v.get("hooks"))
            .and_then(Value::as_object)
        {
            for (event, entries) in hooks {
                for e in entries.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                    let matcher = e.get("matcher").and_then(Value::as_str);
                    push(Kind::Hook, hook_asset_name(event, matcher));
                }
            }
        }
        if let Some(servers) = snap
            .configs
            .get(CLAUDE_JSON_PATH)
            .and_then(|v| v.get("mcpServers"))
            .and_then(Value::as_object)
        {
            for name in servers.keys() {
                push(Kind::McpServer, name.clone());
            }
        }
        if let Some(plugins) = snap
            .configs
            .get(PLUGINS_PATH)
            .and_then(|v| v.get("plugins"))
            .and_then(Value::as_object)
        {
            for key in plugins.keys() {
                let name = key.split('@').next().unwrap_or(key).to_string();
                push(Kind::PluginRef, name);
            }
        }
        out
    }

    fn installed_detail(&self, snap: &HostSnapshot) -> Vec<InstalledAsset> {
        use crate::service::hooks_install::is_fleet_owned_hook;
        use crate::service::provision::{FLEET_MCP_SERVER, FLEET_SKILL_NAMES};
        // `is_fleet_owned_hook` covers every shape fleet has ever installed a
        // hook as, including the pre-Track-B legacy `curl … /hook?token=`
        // command hook that the two narrower checks alone miss (S1a review
        // finding 5 — same gap Security fix round 1, IMPORTANT 1 already
        // fixed for `scrub_fleet_entries`).
        let is_fleet = is_fleet_owned_hook;
        self.installed(snap)
            .into_iter()
            .map(|(kind, name)| {
                let (hash, secret_like, fleet_owned) = match kind {
                    // Never installed, so never found on a host.
                    Kind::FleetAgent => (None, false, false),
                    Kind::Skill => (
                        dir_hash(snap, &format!("{SKILLS_DIR}/{name}/")),
                        false,
                        FLEET_SKILL_NAMES.contains(&name.as_str()),
                    ),
                    Kind::Agent => (
                        snap.files.get(&format!("{AGENTS_DIR}/{name}.md")).cloned(),
                        false,
                        false,
                    ),
                    Kind::Command => (
                        snap.files
                            .get(&format!("{COMMANDS_DIR}/{name}.md"))
                            .cloned(),
                        false,
                        false,
                    ),
                    Kind::Hook => {
                        let mut groups: Vec<Value> = Vec::new();
                        let (mut any, mut all_fleet, mut secret) = (false, true, false);
                        if let Some(hooks) = snap
                            .configs
                            .get(SETTINGS_PATH)
                            .and_then(|v| v.get("hooks"))
                            .and_then(Value::as_object)
                        {
                            for (event, entries) in hooks {
                                for g in entries.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                                    let matcher = g.get("matcher").and_then(Value::as_str);
                                    if hook_asset_name(event, matcher) != name {
                                        continue;
                                    }
                                    let inner: Vec<Value> = g
                                        .get("hooks")
                                        .and_then(Value::as_array)
                                        .cloned()
                                        .unwrap_or_default();
                                    let own: Vec<Value> =
                                        inner.iter().filter(|e| !is_fleet(e)).cloned().collect();
                                    any |= !inner.is_empty();
                                    all_fleet &= own.is_empty();
                                    secret |= own.iter().any(|e| {
                                        e.get("headers")
                                            .and_then(Value::as_object)
                                            .is_some_and(|h| !h.is_empty())
                                    });
                                    if !own.is_empty() {
                                        let mut kept = serde_json::Map::new();
                                        if let Some(m) = matcher {
                                            kept.insert("matcher".into(), Value::String(m.into()));
                                        }
                                        kept.insert("hooks".into(), Value::Array(own));
                                        groups.push(Value::Object(kept));
                                    }
                                }
                            }
                        }
                        let hash = (!groups.is_empty())
                            .then(|| sha256_hex(canonical_json(&Value::Array(groups)).as_bytes()));
                        (hash, secret, any && all_fleet)
                    }
                    Kind::McpServer => {
                        let v = snap
                            .configs
                            .get(CLAUDE_JSON_PATH)
                            .and_then(|c| c.get("mcpServers"))
                            .and_then(|m| m.get(&name));
                        (
                            v.map(|v| sha256_hex(canonical_json(v).as_bytes())),
                            v.is_some_and(mcp_secret_like),
                            name == FLEET_MCP_SERVER,
                        )
                    }
                    Kind::PluginRef => {
                        let entry = snap
                            .configs
                            .get(PLUGINS_PATH)
                            .and_then(|v| v.get("plugins"))
                            .and_then(Value::as_object)
                            .and_then(|m| {
                                m.iter()
                                    .find(|(k, _)| k.split('@').next() == Some(name.as_str()))
                            });
                        (
                            entry.map(|(k, v)| {
                                sha256_hex(
                                    canonical_json(&serde_json::json!({"key": k, "value": v}))
                                        .as_bytes(),
                                )
                            }),
                            false,
                            false,
                        )
                    }
                };
                InstalledAsset {
                    kind,
                    name,
                    hash,
                    secret_like,
                    fleet_owned,
                }
            })
            .collect()
    }

    fn manifest_path(&self) -> &'static str {
        MANIFEST_PATH
    }

    fn merge_config(
        &self,
        file: &str,
        existing: &str,
        merges: &[ConfigMerge],
        remove: &[ManifestMerge],
    ) -> Result<String, IpcError> {
        let mut root: Value = if existing.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(existing).map_err(|e| {
                tracing::warn!(file, error = %e, "config file is not valid JSON");
                IpcError::new(
                    crate::ipc_error::codes::E_INVALID,
                    format!("{file} is not a JSON object"),
                )
            })?
        };
        super::apply_merges(&mut root, merges);
        super::remove_merges(&mut root, remove);
        let mut out = serde_json::to_string_pretty(&root).unwrap_or_default();
        out.push('\n');
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::catalog::harness::{MergeMode, RenderPlan};
    use crate::service::catalog::model::{Asset, Resource};

    fn render(yaml: &str, body: &str) -> RenderPlan {
        let mut a = Asset::from_yaml(None, yaml).expect("parse");
        a.body = body.to_string();
        Claude.render(&a).expect("render")
    }

    #[test]
    fn skill_renders_skill_md_and_resources() {
        let mut a = Asset::from_yaml(
            None,
            "kind: skill\nname: worktree\ndescription: Make a worktree.\nallowed_tools: [bash, read]\ntargets:\n  claude:\n    extra:\n      disable-model-invocation: true\n",
        )
        .unwrap();
        a.body = "# Worktree\n\nDo it.\n".into();
        a.resources.push(Resource {
            rel_path: "resources/scripts/go.sh".into(),
            bytes: b"echo hi\n".to_vec(),
        });
        let plan = Claude.render(&a).unwrap();
        assert_eq!(plan.files.len(), 2);
        let skill = plan
            .files
            .iter()
            .find(|f| f.path == "~/.claude/skills/worktree/SKILL.md")
            .unwrap();
        let text = String::from_utf8(skill.bytes.clone()).unwrap();
        assert_eq!(
            text,
            "---\nname: worktree\ndescription: Make a worktree.\nallowed-tools: Bash, Read\ndisable-model-invocation: true\n---\n# Worktree\n\nDo it.\n"
        );
        let res = plan
            .files
            .iter()
            .find(|f| f.path == "~/.claude/skills/worktree/scripts/go.sh")
            .unwrap();
        assert_eq!(res.bytes, b"echo hi\n");
        assert!(plan.merges.is_empty());
    }

    /// Parse the YAML frontmatter block out of a rendered `SKILL.md`/agent
    /// file (`---\n<yaml>---\n<body>`) into a mapping, so tests can assert
    /// on the semantic value of a field regardless of whether `serde_yaml`
    /// chose to quote it.
    fn parse_frontmatter(text: &str) -> serde_yaml::Mapping {
        let yaml = text.split("---\n").nth(1).expect("frontmatter block");
        serde_yaml::from_str(yaml).expect("frontmatter is valid YAML")
    }

    #[test]
    fn skill_triggers_fold_into_description() {
        // The controller's ruling on this golden: rendered SKILL.md must be
        // YAML Claude Code can parse back, so this asserts the semantic
        // value of `description` (via a YAML parse) rather than pinning the
        // exact quoting `serde_yaml` chooses to emit.
        let plan = render(
            "kind: skill\nname: s\ndescription: Base.\ntriggers: [\"foo\", \"bar\"]\n",
            "b\n",
        );
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        let map = parse_frontmatter(&text);
        assert_eq!(
            map.get("description").and_then(|v| v.as_str()),
            Some("Base. Triggers: foo, bar"),
            "{text}"
        );
    }

    #[test]
    fn skill_description_needing_quotes_round_trips_through_yaml() {
        // `": "` would be misread as a mapping separator and `#` would
        // start a comment if either were emitted unquoted; `frontmatter`
        // must quote this description so it reparses to the exact string.
        let plan = render(
            "kind: skill\nname: s\ndescription: \"Use when: sorting #1 items\"\n",
            "b\n",
        );
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        let map = parse_frontmatter(&text);
        assert_eq!(
            map.get("description").and_then(|v| v.as_str()),
            Some("Use when: sorting #1 items"),
            "{text}"
        );
    }

    #[test]
    fn skill_renders_under_install_as() {
        let plan = render(
            "kind: skill\nname: s\ndescription: d\ninstall_as: foo_bar\n",
            "b\n",
        );
        assert_eq!(plan.files[0].path, "~/.claude/skills/foo_bar/SKILL.md");
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        let map = parse_frontmatter(&text);
        assert_eq!(
            map.get("name").and_then(|v| v.as_str()),
            Some("s"),
            "{text}"
        );
    }

    #[test]
    fn agent_renders_markdown_with_mapped_tools_and_model() {
        let plan = render(
            "kind: agent\nname: pm-qa\ndescription: QA lens.\ntools: [read, grep, bash]\nmodel: strong\n",
            "You are QA.\n",
        );
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].path, "~/.claude/agents/pm-qa.md");
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        assert_eq!(
            text,
            "---\nname: pm-qa\ndescription: QA lens.\ntools: Read, Grep, Bash\nmodel: opus\n---\nYou are QA.\n"
        );
    }

    #[test]
    fn command_renders_a_slash_command_file() {
        let plan = render(
            "kind: command\nname: ship-it\ndescription: Ship the branch.\nallowed_tools: [bash, read]\nargument_hint: \"[ticket]\"\nmodel: fast\n",
            "Ship $ARGUMENTS.\n",
        );
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].path, "~/.claude/commands/ship-it.md");
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        assert_eq!(
            text,
            "---\ndescription: Ship the branch.\nargument-hint: '[ticket]'\nallowed-tools: Bash, Read\nmodel: haiku\n---\nShip $ARGUMENTS.\n"
        );
        // No model: the session's own runs it, so nothing is written.
        let plain = render("kind: command\nname: c\ndescription: d\n", "p\n");
        let text = String::from_utf8(plain.files[0].bytes.clone()).unwrap();
        assert_eq!(text, "---\ndescription: d\n---\np\n");
    }

    #[test]
    fn installed_lists_commands_and_hashes_them() {
        let snap = Claude
            .parse_scan("##HASHES\nffff  .claude/commands/ship-it.md\neeee  .claude/commands/nested/x.md\n##END\n")
            .unwrap();
        assert_eq!(
            Claude.installed(&snap),
            vec![(Kind::Command, "ship-it".to_string())]
        );
        let d = Claude.installed_detail(&snap);
        assert_eq!(d[0].hash.as_deref(), Some("ffff"));
        assert!(Claude.scan_script().unwrap().contains(".claude/commands"));
    }

    #[test]
    fn agent_explicit_model_override_wins() {
        let plan = render(
            "kind: agent\nname: a\ndescription: d\nmodel: fast\ntargets:\n  claude:\n    model: claude-haiku-4-5-20251001\n",
            "p\n",
        );
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        assert!(text.contains("model: claude-haiku-4-5-20251001"), "{text}");
    }

    #[test]
    fn agent_renders_under_install_as() {
        let plan = render(
            "kind: agent\nname: a\ndescription: d\ninstall_as: foo_bar\n",
            "p\n",
        );
        assert_eq!(plan.files[0].path, "~/.claude/agents/foo_bar.md");
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        let map = parse_frontmatter(&text);
        assert_eq!(
            map.get("name").and_then(|v| v.as_str()),
            Some("a"),
            "{text}"
        );
    }

    #[test]
    fn hook_renders_append_unique_merge_into_settings() {
        let plan = render(
            "kind: hook\nname: rtk\ndescription: d\nevent: before_tool\nmatch: { tool: bash }\naction:\n  type: command\n  command: \"exec rtk hook claude\"\n  timeout_s: 5\n",
            "",
        );
        assert!(plan.files.is_empty());
        assert_eq!(plan.merges.len(), 1);
        let m = &plan.merges[0];
        assert_eq!(m.file, SETTINGS_PATH);
        assert_eq!(m.json_path, vec!["hooks", "PreToolUse"]);
        assert_eq!(m.mode, MergeMode::AppendUnique);
        assert_eq!(
            m.value,
            serde_json::json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "exec rtk hook claude", "timeout": 5}]})
        );
    }

    #[test]
    fn http_hook_keeps_placeholders_and_reports_them() {
        let plan = render(
            "kind: hook\nname: fleet-stop\ndescription: d\nevent: stop\naction:\n  type: http\n  url: \"http://127.0.0.1:${FLEET_MCP_PORT}/hook\"\n  headers: { Authorization: \"Bearer ${FLEET_MCP_TOKEN}\" }\n",
            "",
        );
        let m = &plan.merges[0];
        assert_eq!(m.json_path, vec!["hooks", "Stop"]);
        assert_eq!(
            m.value,
            serde_json::json!({"hooks": [{"type": "http", "url": "http://127.0.0.1:${FLEET_MCP_PORT}/hook", "headers": {"Authorization": "Bearer ${FLEET_MCP_TOKEN}"}}]})
        );
        assert_eq!(plan.placeholders, vec!["FLEET_MCP_PORT", "FLEET_MCP_TOKEN"]);
    }

    #[test]
    fn hook_with_unknown_event_warns_and_renders_nothing() {
        let plan = render(
            "kind: hook\nname: h\ndescription: d\nevent: on_full_moon\naction:\n  type: command\n  command: \"echo hi\"\n",
            "",
        );
        assert!(plan.files.is_empty());
        assert!(plan.merges.is_empty());
        assert_eq!(plan.warnings, vec!["unknown hook event 'on_full_moon'"]);
    }

    #[test]
    fn mcp_http_and_stdio_render_set_merges() {
        let http = render(
            "kind: mcp_server\nname: claude-fleet\ndescription: d\ntransport: http\nurl: http://127.0.0.1:4180/mcp\nheaders: { Authorization: \"Bearer ${T}\" }\n",
            "",
        );
        let m = &http.merges[0];
        assert_eq!(m.file, CLAUDE_JSON_PATH);
        assert_eq!(m.json_path, vec!["mcpServers", "claude-fleet"]);
        assert_eq!(m.mode, MergeMode::Set);
        assert_eq!(
            m.value,
            serde_json::json!({"type": "http", "url": "http://127.0.0.1:4180/mcp", "headers": {"Authorization": "Bearer ${T}"}})
        );
        let stdio = render(
            "kind: mcp_server\nname: jira\ndescription: d\ntransport: stdio\ncommand: npx\nargs: [\"-y\", \"jira-mcp\"]\nenv: { JIRA_TOKEN: \"${JIRA_TOKEN}\" }\n",
            "",
        );
        assert_eq!(
            stdio.merges[0].value,
            serde_json::json!({"type": "stdio", "command": "npx", "args": ["-y", "jira-mcp"], "env": {"JIRA_TOKEN": "${JIRA_TOKEN}"}})
        );
    }

    #[test]
    fn mcp_server_merges_under_install_as() {
        let plan = render(
            "kind: mcp_server\nname: docs\ndescription: d\ntransport: http\nurl: u\ninstall_as: claude_ai_Docs\n",
            "",
        );
        assert_eq!(
            plan.merges[0].json_path,
            vec!["mcpServers", "claude_ai_Docs"]
        );
    }

    #[test]
    fn plugin_ref_renders_subset_merge_on_installed_plugins() {
        let pinned = render(
            "kind: plugin_ref\nname: superpowers\ndescription: d\nharness: claude\nmarketplace: { name: superpowers-marketplace, source: github, repo: obra/superpowers-marketplace }\nplugin: superpowers\nversion: \"6.3.0\"\n",
            "",
        );
        let m = &pinned.merges[0];
        assert_eq!(m.file, PLUGINS_PATH);
        assert_eq!(
            m.json_path,
            vec!["plugins", "superpowers@superpowers-marketplace"]
        );
        assert_eq!(m.mode, MergeMode::Subset);
        assert_eq!(m.value, serde_json::json!([{"version": "6.3.0"}]));
        let latest = render(
            "kind: plugin_ref\nname: superpowers\ndescription: d\nharness: claude\nmarketplace: { name: m, source: github, repo: o/r }\nplugin: superpowers\nversion: latest\n",
            "",
        );
        assert_eq!(latest.merges[0].value, serde_json::json!([{}]));
    }

    #[test]
    fn disabled_target_yields_empty_plan_with_warning() {
        let plan = render(
            "kind: skill\nname: s\ndescription: d\ntargets:\n  claude:\n    enabled: false\n",
            "b",
        );
        assert!(plan.files.is_empty());
        assert_eq!(
            plan.warnings,
            vec!["disabled for claude by targets.claude.enabled"]
        );
    }

    const SCAN_OUT: &str = "##HASHES\n\
aaaa  .claude/skills/worktree/SKILL.md\n\
bbbb  .claude/skills/worktree/scripts/go.sh\n\
cccc  .claude/agents/pm-qa.md\n\
##CONFIG ~/.claude/settings.json\n\
eyJob29rcyI6eyJTdG9wIjpbeyJob29rcyI6W3sidHlwZSI6ImNvbW1hbmQiLCJjb21tYW5kIjoieCJ9XX1dLCJQcmVUb29sVXNlIjpbeyJtYXRjaGVyIjoiQmFzaCIsImhvb2tzIjpbXX1dfX0=\n\
##CONFIG ~/.claude.json\n\
eyJtY3BTZXJ2ZXJzIjp7ImNsYXVkZS1mbGVldCI6eyJ0eXBlIjoiaHR0cCJ9fX0=\n\
##CONFIG ~/.claude/plugins/installed_plugins.json\n\
eyJwbHVnaW5zIjp7InN1cGVycG93ZXJzQHN1cGVycG93ZXJzLW1hcmtldHBsYWNlIjpbeyJ2ZXJzaW9uIjoiNi4zLjAifV19fQ==\n\
##END\n";

    #[test]
    fn parse_scan_reads_hashes_and_configs() {
        let snap = Claude.parse_scan(SCAN_OUT).unwrap();
        assert_eq!(snap.files["~/.claude/skills/worktree/SKILL.md"], "aaaa");
        assert_eq!(snap.files["~/.claude/agents/pm-qa.md"], "cccc");
        assert_eq!(
            snap.configs[SETTINGS_PATH]["hooks"]["Stop"][0]["hooks"][0]["command"],
            "x"
        );
        assert_eq!(
            snap.configs[CLAUDE_JSON_PATH]["mcpServers"]["claude-fleet"]["type"],
            "http"
        );
        assert_eq!(
            snap.configs[PLUGINS_PATH]["plugins"]["superpowers@superpowers-marketplace"][0]
                ["version"],
            "6.3.0"
        );
    }

    #[test]
    fn parse_scan_tolerates_empty_or_invalid_config_blocks() {
        let snap = Claude.parse_scan("##HASHES\n##CONFIG ~/.claude/settings.json\n\n##CONFIG ~/.claude.json\nbm90IGpzb24=\n##END\n").unwrap();
        assert!(!snap.configs.contains_key(SETTINGS_PATH));
        assert!(!snap.configs.contains_key(CLAUDE_JSON_PATH));
    }

    /// Regression test: output cut off before the `##END` sentinel (a killed
    /// or timed-out scan, a truncated SSH transfer) must be rejected rather
    /// than parsed as a (falsely complete) empty-ish snapshot.
    #[test]
    fn parse_scan_rejects_truncated_output_missing_end_sentinel() {
        let err = Claude
            .parse_scan("##HASHES\naaaa  .claude/skills/x/SKILL.md\n")
            .unwrap_err();
        assert_eq!(err.code, "E_SCAN");
        assert!(err.message.contains("##END"), "{}", err.message);

        // Completely empty output (e.g. `cd "$HOME" || exit 0` firing before
        // any `echo` ran) is truncated too, not an empty-but-valid snapshot.
        assert_eq!(Claude.parse_scan("").unwrap_err().code, "E_SCAN");
    }

    #[test]
    fn installed_enumerates_every_kind() {
        let snap = Claude.parse_scan(SCAN_OUT).unwrap();
        let mut got = Claude.installed(&snap);
        got.sort();
        assert_eq!(
            got,
            vec![
                (Kind::Skill, "worktree".to_string()),
                (Kind::Agent, "pm-qa".to_string()),
                (Kind::Hook, "before-tool-bash".to_string()),
                (Kind::Hook, "stop".to_string()),
                (Kind::McpServer, "claude-fleet".to_string()),
                (Kind::PluginRef, "superpowers".to_string()),
            ]
        );
    }

    #[test]
    fn scan_script_is_home_relative_and_quoted() {
        let s = Claude.scan_script().unwrap();
        assert!(s.contains("##HASHES"));
        assert!(s.contains("##CONFIG ~/.claude/settings.json"));
        assert!(s.contains("base64"));
        assert!(
            !s.contains('\''),
            "no single quotes: the whole script is passed through shell::quote"
        );
    }

    #[test]
    fn merge_config_json_round_trip_and_empty_existing() {
        let m = ConfigMerge {
            file: SETTINGS_PATH.into(),
            json_path: vec!["hooks".into(), "Stop".into()],
            mode: MergeMode::AppendUnique,
            value: json!({"hooks":[{"type":"command","command":"x"}]}),
        };
        let out = Claude
            .merge_config(SETTINGS_PATH, "", std::slice::from_ref(&m), &[])
            .unwrap();
        assert!(out.ends_with('\n'));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "x");
        let again = Claude.merge_config(SETTINGS_PATH, &out, &[m], &[]).unwrap();
        assert_eq!(again, out);
        assert!(Claude
            .merge_config(SETTINGS_PATH, "not json", &[], &[])
            .is_err());
    }

    #[test]
    fn scan_script_hashes_config_files_and_manifest() {
        let s = Claude.scan_script().unwrap();
        assert!(s.contains("##CONFIG ~/.claude/.fleet-assets.json"));
        assert!(s.contains(".claude/settings.json"));
        assert!(!s.contains('\''));
        assert_eq!(Claude.manifest_path(), MANIFEST_PATH);
    }

    #[test]
    fn hook_names_are_stable() {
        assert_eq!(
            hook_asset_name("PreToolUse", Some("Bash")),
            "before-tool-bash"
        );
        assert_eq!(hook_asset_name("Stop", None), "stop");
        assert_eq!(hook_asset_name("Stop", Some("")), "stop");
        assert_eq!(
            hook_asset_name("PostToolUse", Some("EnterWorktree|ExitWorktree")),
            "after-tool-enterworktree-exitworktree"
        );
    }

    /// Runs the real `scan_script()` under `bash -lc` (through `shell::quote`,
    /// same as the real caller) against a temp `$HOME` with one real skill
    /// file plus an existing-but-empty `.claude/agents` dir, and feeds the
    /// output back through `parse_scan`. Regression test for the `-exec ...
    /// +` vs `xargs` fix: an empty scanned directory must not produce a
    /// bogus `~/-` entry (or hang), and only the one real file is reported.
    #[cfg(unix)]
    #[test]
    fn scan_script_runs_under_bash_and_parses_cleanly() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path();
        let skill_dir = home.join(".claude/skills/worktree");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            b"---\nname: worktree\n---\nbody\n",
        )
        .unwrap();
        // Exists but has no files: the case that hung / produced a bogus
        // `<hash>  -` line under `xargs -0` with zero input paths.
        std::fs::create_dir_all(home.join(".claude/agents")).unwrap();
        std::fs::write(home.join(".claude/settings.json"), b"{}").unwrap();

        // `bash -lc <script>` via `std::process::Command` passes `script` as
        // one argv element straight to bash, with no intervening shell to
        // re-parse it — unlike the eventual remote caller (Task 8), which
        // embeds this same script, `shell::quote`d, inside an outer `ssh ...
        // bash -lc <quoted>` command line. Quoting here would double-quote:
        // the literal quote characters would become part of the script text
        // bash executes.
        let script = Claude.scan_script().unwrap();
        let out = std::process::Command::new("bash")
            .arg("-lc")
            .arg(&script)
            .env("HOME", home)
            .output()
            .expect("run scan script");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        let snap = Claude.parse_scan(&stdout).unwrap();
        assert_eq!(
            snap.files.keys().collect::<Vec<_>>(),
            vec![
                "~/.claude/settings.json",
                "~/.claude/skills/worktree/SKILL.md"
            ]
        );
        assert!(!snap.files.contains_key("~/-"));
        assert_eq!(snap.configs[SETTINGS_PATH], serde_json::json!({}));
        let settings_hash = &snap.files["~/.claude/settings.json"];
        assert_eq!(settings_hash.len(), 64, "{settings_hash}");
        assert!(
            settings_hash.chars().all(|c| c.is_ascii_hexdigit()),
            "{settings_hash}"
        );
    }

    #[test]
    fn extra_tools_are_appended_not_duplicated() {
        let plan = render("kind: agent\nname: a\ndescription: d\ntools: [read]\ntargets:\n  claude:\n    extra:\n      tools: [Weird]\n", "p\n");
        let text = String::from_utf8(plan.files[0].bytes.clone()).unwrap();
        assert!(text.contains("tools: Read, Weird"), "{text}");
        assert_eq!(text.matches("tools:").count(), 1);
    }

    #[test]
    fn vocab_maps_round_trip() {
        assert_eq!(map_tool("read"), "Read");
        assert_eq!(map_tool("mcp:claude-fleet"), "mcp__claude-fleet__*");
        assert_eq!(map_tool("*"), "*");
        assert_eq!(unmap_tool("WebFetch"), Some("web_fetch"));
        assert_eq!(unmap_tool("Weird"), None);
        assert_eq!(map_tier("fast"), "haiku");
        assert_eq!(unmap_tier("opus"), Some("strong"));
        assert_eq!(map_event("after_tool"), Some("PostToolUse"));
        assert_eq!(unmap_event("UserPromptSubmit"), Some("prompt_submit"));
    }

    fn detail_snap() -> HostSnapshot {
        let mut s = HostSnapshot::default();
        s.files
            .insert(format!("{SKILLS_DIR}/worktree/SKILL.md"), "aa".into());
        s.files
            .insert(format!("{SKILLS_DIR}/worktree/scripts/go.sh"), "bb".into());
        s.files.insert(
            format!("{SKILLS_DIR}/claude-fleet-control/SKILL.md"),
            "cc".into(),
        );
        s.files
            .insert(format!("{AGENTS_DIR}/pm-qa.md"), "dd".into());
        s.configs.insert(
            SETTINGS_PATH.into(),
            serde_json::json!({"hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": "node stop.mjs"}]},
                    {"hooks": [{"type": "http", "url": "http://127.0.0.1:4180/hook",
                                 "headers": {"Authorization": "Bearer T"}, "timeout": 5}]}
                ],
                "UserPromptSubmit": [
                    {"hooks": [{"type": "http", "url": "http://127.0.0.1:4180/hook",
                                 "headers": {"Authorization": "Bearer T"}, "timeout": 5}]}
                ]
            }}),
        );
        s.configs.insert(
            CLAUDE_JSON_PATH.into(),
            serde_json::json!({"mcpServers": {
                "claude-fleet": {"type": "http", "url": "http://x/mcp", "headers": {"Authorization": "Bearer T"}},
                "jira": {"type": "stdio", "command": "npx", "env": {"JIRA_TOKEN": "abc"}},
                "fs": {"type": "stdio", "command": "mcp-fs"}
            }}),
        );
        s
    }

    fn detail<'a>(d: &'a [InstalledAsset], kind: Kind, name: &str) -> &'a InstalledAsset {
        d.iter().find(|a| a.kind == kind && a.name == name).unwrap()
    }

    #[test]
    fn installed_detail_hashes_skill_dirs_order_independently() {
        let d = Claude.installed_detail(&detail_snap());
        let want = sha256_hex(b"SKILL.md=aa\nscripts/go.sh=bb");
        assert_eq!(
            detail(&d, Kind::Skill, "worktree").hash.as_deref(),
            Some(want.as_str())
        );
        assert_eq!(detail(&d, Kind::Agent, "pm-qa").hash.as_deref(), Some("dd"));
    }

    #[test]
    fn installed_detail_marks_fleet_internals() {
        let d = Claude.installed_detail(&detail_snap());
        assert!(detail(&d, Kind::Skill, "claude-fleet-control").fleet_owned);
        assert!(!detail(&d, Kind::Skill, "worktree").fleet_owned);
        assert!(detail(&d, Kind::McpServer, "claude-fleet").fleet_owned);
        // `hook_asset_name("UserPromptSubmit", None)` is "prompt-submit" —
        // pinned via `Claude.installed(&detail_snap())` rather than an `a ||
        // b` guess (controller ruling).
        assert!(detail(&d, Kind::Hook, "prompt-submit").fleet_owned);
        // "stop" mixes the user's hook with fleet's: not fleet-owned, and the
        // hash covers the user's entry only (no token in it).
        let stop = detail(&d, Kind::Hook, "stop");
        assert!(!stop.fleet_owned);
        let user_only =
            serde_json::json!([{"hooks": [{"type": "command", "command": "node stop.mjs"}]}]);
        assert_eq!(
            stop.hash.as_deref(),
            Some(sha256_hex(canonical_json(&user_only).as_bytes()).as_str())
        );
    }

    /// S1a review finding 5: a host provisioned before Track-B still has its
    /// hook installed as the legacy `curl … /hook?token=` command shape —
    /// neither `is_fleet_hook_entry` (http shape) nor `is_fleet_command_entry`
    /// (the headers-file async command shape) recognises it, so
    /// `installed_detail` must go through `is_fleet_owned_hook` (which does)
    /// or such a hook reads as a foreign, not-fleet-owned asset.
    #[test]
    fn installed_detail_marks_legacy_token_hook_as_fleet_owned() {
        let mut s = HostSnapshot::default();
        s.configs.insert(
            SETTINGS_PATH.into(),
            serde_json::json!({"hooks": {
                "Stop": [
                    {"hooks": [{"type": "command",
                                 "command": "curl -sS -X POST --data-binary @- 'http://127.0.0.1:4180/hook?token=old' 2>/dev/null || true"}]}
                ]
            }}),
        );
        let d = Claude.installed_detail(&s);
        assert!(detail(&d, Kind::Hook, "stop").fleet_owned);
    }

    #[test]
    fn installed_detail_flags_secret_like_mcp_servers() {
        let d = Claude.installed_detail(&detail_snap());
        assert!(detail(&d, Kind::McpServer, "jira").secret_like);
        assert!(!detail(&d, Kind::McpServer, "fs").secret_like);
    }

    #[test]
    fn canonical_json_sorts_keys_recursively() {
        let a = serde_json::json!({"b": 1, "a": {"d": 2, "c": [ {"y": 1, "x": 2} ]}});
        assert_eq!(
            canonical_json(&a),
            r#"{"a":{"c":[{"x":2,"y":1}],"d":2},"b":1}"#
        );
    }
}
