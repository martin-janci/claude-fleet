//! The generic runner against a fake world: the example `l2-support`
//! definition on a tracker, and small definitions for the other sources.

use super::definition::{self, Loaded};
use super::grant::Sources;
use super::records;
use super::runner::*;
use crate::ipc_error::IpcError;
use crate::service::agents::support::SupportHost;
use crate::service::agents::vehicle::{PrintOutcome, PrintRun};
use crate::service::agents::workspace::{self, Prepared};
use crate::service::agents::{AgentPoller, AgentRunner, ErrorKind, RunOutcome};
use crate::service::catalog::model::AssetSpec;
use crate::service::trackers::{IssueComment, IssueThread, WriteOp, WriteOutcome};
use crate::store::{AgentCursorRow, AgentRuleRow, NewAgentRecord, NewAgentRule, Store};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Base {
    threads: Mutex<Vec<IssueThread>>,
    jql: Mutex<Vec<String>>,
    answer: Mutex<Option<PrintOutcome>>,
    last: Mutex<Option<(PrintRun, String)>>,
    log: Mutex<Vec<String>>,
    /// Writes sent, in order.
    writes: Mutex<Vec<(i64, WriteOp)>>,
    /// What `prepare` answers; `Ready` when unset.
    prepared: Mutex<Option<Prepared>>,
}

#[async_trait::async_trait]
impl SupportHost for Base {
    async fn threads(&self, tracker: i64, jql: &str, _: usize) -> Result<Vec<IssueThread>, String> {
        self.jql.lock().unwrap().push(format!("{tracker} {jql}"));
        Ok(self.threads.lock().unwrap().clone())
    }
    async fn home(&self, _: &str) -> Result<String, String> {
        Ok("/home/u".into())
    }
    async fn read_file(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn checkout(&self, _: &str, _: i64) -> Result<String, IpcError> {
        Ok("/p/o/r".into())
    }
    async fn prepare(
        &self,
        _: &str,
        root: &str,
        job_id: i64,
        branch: Option<&str>,
    ) -> Result<(Prepared, String), IpcError> {
        let branch = branch.unwrap_or("<default>");
        self.log.lock().unwrap().push(format!("prepare {branch}"));
        let prepared = self.prepared.lock().unwrap().unwrap_or(Prepared::Ready);
        Ok((prepared, workspace::workspace_dir(root, job_id)))
    }
    async fn run(&self, _: &str, run: &PrintRun, prompt: &str) -> Result<PrintOutcome, IpcError> {
        // What the run's token opens while it runs.
        let open = run
            .mcp_config
            .as_deref()
            .and_then(token_in)
            .map(|t| records::grant_for(&t, crate::store::now_unix()).is_some());
        self.log
            .lock()
            .unwrap()
            .push(format!("run token_open={open:?}"));
        *self.last.lock().unwrap() = Some((run.clone(), prompt.to_string()));
        Ok(self.answer.lock().unwrap().clone().expect("an answer"))
    }
    async fn cleanup(&self, _: &str, _: &str, job_id: i64) {
        self.log.lock().unwrap().push(format!("cleanup {job_id}"));
    }
    async fn prune(&self, _: &str, _: &str) {}
    async fn write(&self, tracker: i64, op: &WriteOp) -> Result<WriteOutcome, String> {
        self.writes.lock().unwrap().push((tracker, op.clone()));
        Ok(WriteOutcome {
            remote_id: Some("BUG-9".into()),
            url: None,
            key: None,
        })
    }
    async fn run_script(&self, _: &str, _: &str, _: u64) -> Result<String, String> {
        Err("no scripts".into())
    }
}

/// The fleet-records token in a run's MCP config.
fn token_in(config: &str) -> Option<String> {
    let v: Value = serde_json::from_str(config).ok()?;
    v["mcpServers"]["fleet-records"]["headers"]["Authorization"]
        .as_str()?
        .strip_prefix("Bearer ")
        .map(str::to_string)
}

struct World {
    sources: Sources,
    base: Base,
    calls: Mutex<Vec<(Value, String, Value)>>,
    call_answer: Mutex<String>,
    /// What tools/list answers.
    tools: Mutex<Vec<Value>>,
    /// The tracker's provider (`jira_cloud` unless set).
    provider: Mutex<Option<String>>,
    /// GitHub: the open pull requests and the comments a poll reads.
    prs: Mutex<Vec<crate::service::agents::review::plan::OpenPr>>,
    comments: Mutex<Vec<crate::service::agents::review::PrComment>>,
    /// GitHub writes, in order.
    gh_writes: Mutex<Vec<String>>,
    /// Fleet-own actions carried out, in order.
    fleet_ops: Mutex<Vec<super::actions::FleetOp>>,
    /// A tracker that is not Jira: its synced items (written when the
    /// tracker updated them, the id their place), and the pages asked.
    items: Mutex<Vec<ItemThread>>,
    item_pages: Mutex<Vec<ItemPage>>,
    /// GitHub: the diff a review is placed on, and whether the PR is the
    /// host's own (GitHub refuses to approve it).
    diff: Mutex<String>,
    own_pr: Mutex<bool>,
    /// GitHub: the pull request's description and labels.
    meta: Mutex<crate::service::agents::review::labels::PrMeta>,
    /// GitHub: a posted review's state by id (`COMMENTED` when unset; a
    /// `None` is a deleted one), and the repo's inline review comments.
    review_states: Mutex<BTreeMap<i64, Option<String>>>,
    review_comments: Mutex<Vec<crate::service::agents::review::debate::ReviewComment>>,
    /// GitHub's refusal to serve the diff, when set.
    diff_refusal: Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl FleetHost for World {
    fn sources(&self, _: &AgentRuleRow) -> Result<Sources, String> {
        Ok(self.sources.clone())
    }
    fn secrets(&self, _: &str) -> Result<BTreeMap<String, String>, String> {
        Ok([("GRAYLOG_PROD_TOKEN", "g-prod"), ("KB_TOKEN", "kb-tok")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect())
    }
    fn hub_url(&self) -> Result<String, String> {
        Ok("http://127.0.0.1:4180".into())
    }
    fn tracker_site(&self, _: i64) -> Option<String> {
        Some("https://acme.atlassian.net".into())
    }
    async fn call_tool(
        &self,
        _: &str,
        entry: &Value,
        tool: &str,
        args: &Value,
    ) -> Result<String, String> {
        self.calls
            .lock()
            .unwrap()
            .push((entry.clone(), tool.to_string(), args.clone()));
        Ok(self.call_answer.lock().unwrap().clone())
    }
    async fn list_tools(&self, _: &str, _: &Value) -> Result<Vec<Value>, String> {
        Ok(self.tools.lock().unwrap().clone())
    }
    fn tracker_provider(&self, _: i64) -> Option<String> {
        Some(
            self.provider
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "jira_cloud".into()),
        )
    }
    async fn item_threads(&self, _: i64, page: ItemPage) -> Result<ItemsRead, String> {
        self.item_pages.lock().unwrap().push(page);
        let mut rows: Vec<((i64, i64), ItemThread)> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(id, i)| ((i.thread.updated.unwrap_or(0), id as i64), i.clone()))
            .filter(|(mark, _)| *mark > page.after && mark.0 < page.until)
            .collect();
        rows.sort_by_key(|(mark, _)| *mark);
        rows.truncate(page.max);
        let more = (rows.len() == page.max)
            .then(|| rows.last().map(|(m, _)| *m))
            .flatten();
        Ok(ItemsRead {
            items: rows
                .into_iter()
                .map(|(_, mut i)| {
                    if !page.comments {
                        i.thread.comments.clear();
                    }
                    i
                })
                .collect(),
            more,
        })
    }
    async fn open_prs(
        &self,
        _: &str,
        repo: &str,
    ) -> Result<Vec<crate::service::agents::review::plan::OpenPr>, String> {
        self.gh_writes.lock().unwrap().push(format!("list {repo}"));
        Ok(self.prs.lock().unwrap().clone())
    }
    async fn pr_comments_since(
        &self,
        _: &str,
        repo: &str,
        since: &str,
    ) -> Result<Vec<crate::service::agents::review::PrComment>, String> {
        self.gh_writes
            .lock()
            .unwrap()
            .push(format!("comments {repo} since {since}"));
        Ok(self.comments.lock().unwrap().clone())
    }
    async fn pr_comment(&self, _: &str, repo: &str, number: i64, body: &str) -> Result<(), String> {
        self.gh_writes
            .lock()
            .unwrap()
            .push(format!("comment {repo}#{number}: {body}"));
        Ok(())
    }
    async fn set_pr_labels(
        &self,
        req: &crate::service::agents::review::labels::LabelsRequest,
    ) -> Result<(), String> {
        self.gh_writes.lock().unwrap().push(format!(
            "labels {}#{} +{:?} -{:?}",
            req.repo, req.number, req.add, req.remove
        ));
        Ok(())
    }
    async fn pr_meta(
        &self,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<crate::service::agents::review::labels::PrMeta, String> {
        Ok(self.meta.lock().unwrap().clone())
    }
    async fn set_pr_description(
        &self,
        req: &crate::service::agents::review::labels::DescriptionRequest,
    ) -> Result<(), String> {
        self.gh_writes.lock().unwrap().push(format!(
            "describe {}#{} @{}: {}",
            req.repo, req.number, req.sha, req.body
        ));
        Ok(())
    }
    async fn review_state(
        &self,
        _: &str,
        _: &str,
        _: i64,
        review_id: i64,
    ) -> Result<Option<String>, String> {
        self.gh_writes
            .lock()
            .unwrap()
            .push(format!("state r{review_id}"));
        Ok(self
            .review_states
            .lock()
            .unwrap()
            .get(&review_id)
            .cloned()
            .unwrap_or(Some("COMMENTED".into())))
    }
    async fn review_comments_since(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Vec<crate::service::agents::review::debate::ReviewComment>, String> {
        Ok(self.review_comments.lock().unwrap().clone())
    }
    async fn pr_review_comments(
        &self,
        _: &str,
        _: &str,
        number: i64,
    ) -> Result<Vec<crate::service::agents::review::debate::ReviewComment>, String> {
        Ok(self
            .review_comments
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.number == number)
            .cloned()
            .collect())
    }
    async fn reply_in_thread(
        &self,
        req: &crate::service::agents::review::debate::DebateReply,
    ) -> Result<(), String> {
        self.gh_writes.lock().unwrap().push(format!(
            "reply {}#{} t{}: {}",
            req.repo, req.number, req.root_id, req.body
        ));
        Ok(())
    }
    async fn resolve_thread(&self, _: &str, _: &str, _: i64, root_id: i64) -> Result<(), String> {
        self.gh_writes
            .lock()
            .unwrap()
            .push(format!("resolve t{root_id}"));
        Ok(())
    }
    async fn claude_ignore(&self, _: &str, _: &str, base: &str) -> Option<String> {
        (base == "main").then(|| "docs/**\n".to_string())
    }
    async fn prepare_pr(
        &self,
        _: &str,
        root: &str,
        job_id: i64,
        number: i64,
        sha: &str,
    ) -> Result<(Prepared, String), IpcError> {
        self.base
            .log
            .lock()
            .unwrap()
            .push(format!("prepare_pr #{number}@{sha}"));
        if sha == "moved" {
            return Ok((Prepared::Moved, String::new()));
        }
        Ok((Prepared::Ready, workspace::workspace_dir(root, job_id)))
    }
    async fn pr_diff(&self, _: &str, repo: &str, number: i64) -> Result<String, String> {
        self.gh_writes
            .lock()
            .unwrap()
            .push(format!("diff {repo}#{number}"));
        if let Some(e) = self.diff_refusal.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.diff.lock().unwrap().clone())
    }
    async fn post_pr_review(
        &self,
        req: &crate::service::agents::review::post::ReviewRequest,
        event: &str,
    ) -> Result<i64, String> {
        if *self.own_pr.lock().unwrap() && event != "COMMENT" {
            return Err("Can not approve your own pull request".into());
        }
        let lines: Vec<String> = req
            .comments
            .iter()
            .map(|c| format!("{}:{} {}", c.path, c.line, c.body))
            .collect();
        self.gh_writes.lock().unwrap().push(format!(
            "review {}#{} {event} @{}: {} || {}",
            req.repo,
            req.number,
            req.sha,
            req.body,
            lines.join(" | ")
        ));
        Ok(77)
    }
    fn base(&self) -> &dyn SupportHost {
        &self.base
    }
    async fn fleet_op(&self, op: super::actions::FleetOp) -> Result<String, String> {
        self.fleet_ops.lock().unwrap().push(op);
        Ok("done".into())
    }
}

fn server(placeholder: &str) -> AssetSpec {
    AssetSpec::McpServer {
        transport: "stdio".into(),
        url: None,
        headers: BTreeMap::new(),
        command: Some("node".into()),
        args: vec!["/opt/sa/index.js".into()],
        env: [("TOKEN".to_string(), format!("${{{placeholder}}}"))].into(),
    }
}

fn l2() -> Loaded {
    definition::load(
        &crate::repo_files::read("docs/fleet-agent-examples/l2-support/asset.yaml"),
        &crate::repo_files::read("docs/fleet-agent-examples/l2-support/skill.md"),
    )
    .unwrap()
}

/// A small definition with `trigger` and a `memory` fleet store.
fn small(trigger: Value, stores: Value) -> Loaded {
    let d = definition::parse_value(&json!({
        "stores": stores,
        "trigger": trigger,
        "run": { "workspace": "home", "output_schema": { "type": "object",
            "required": ["summary"], "properties": { "summary": { "type": "string" } } } }
    }))
    .unwrap();
    Loaded {
        name: "small".into(),
        definition: d,
        skill: "Be brief.".into(),
        templates: BTreeMap::new(),
    }
}

struct Fx {
    store: Arc<Mutex<Store>>,
    world: Arc<World>,
    rule: AgentRuleRow,
}

fn fx(loaded: Loaded, config: Value, bindings: Value, project: bool) -> Fx {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("box").unwrap();
    let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
    let id = s
        .grant_agent_rule(&NewAgentRule {
            agent: "fleet".into(),
            scope: "inst".into(),
            level: "watch".into(),
            host_alias: "box".into(),
            project_id: project.then_some(pid),
            config: config.to_string(),
            granted_by: "t".into(),
            granted_at: 0,
            expires_at: None,
            definition: Some(loaded.name.clone()),
            bindings: bindings.to_string(),
        })
        .unwrap();
    let rule = s.agent_rule(id).unwrap().unwrap();
    let world = Arc::new(World {
        sources: Sources {
            definition: loaded,
            servers: [
                ("graylog".to_string(), server("GRAYLOG_API_TOKEN")),
                ("kb".to_string(), server("KB_TOKEN")),
            ]
            .into(),
        },
        base: Base::default(),
        calls: Mutex::default(),
        call_answer: Mutex::default(),
        tools: Mutex::default(),
        provider: Mutex::default(),
        prs: Mutex::default(),
        comments: Mutex::default(),
        gh_writes: Mutex::default(),
        fleet_ops: Mutex::default(),
        items: Mutex::default(),
        item_pages: Mutex::default(),
        diff: Mutex::default(),
        own_pr: Mutex::default(),
        meta: Mutex::default(),
        review_states: Mutex::default(),
        review_comments: Mutex::default(),
        diff_refusal: Mutex::default(),
    });
    Fx {
        store: Arc::new(Mutex::new(s)),
        world,
        rule,
    }
}

/// Finish job `id` as done, with `result`.
fn finish_done(s: &Store, id: i64, result: Option<String>, now: i64) {
    let end = crate::store::AgentJobEnd::Final {
        state: "done",
        result,
        error_kind: None,
        error: None,
    };
    s.finish_agent_job(id, &end, 0, now).unwrap();
}

impl Fx {
    /// A poll at `at`, its cursor 100 s before.
    async fn poll_at(&self, at: i64) -> crate::service::agents::Polled {
        self.poller()
            .poll(&self.rule, Some(&self.cursor(at - 100, None)), at)
            .await
            .unwrap()
    }
    fn poller(&self) -> FleetPoller {
        FleetPoller {
            store: Arc::clone(&self.store),
            host: self.world.clone(),
        }
    }
    fn runner(&self) -> FleetRunner {
        FleetRunner {
            store: Arc::clone(&self.store),
            host: self.world.clone(),
        }
    }
    fn cursor(&self, since: i64, scan: Option<i64>) -> AgentCursorRow {
        AgentCursorRow {
            rule_id: self.rule.id,
            polled_at: since,
            cursor: Some(
                Cursor {
                    since,
                    scan,
                    ..Cursor::default()
                }
                .text(),
            ),
        }
    }
    /// Record `jobs` and claim them back as rows.
    fn claim(&self, jobs: &[crate::store::NewAgentJob]) -> Vec<crate::store::AgentJobRow> {
        let s = self.store.lock().unwrap();
        s.record_agent_poll(self.rule.id, 0, None, jobs).unwrap();
        s.claim_agent_jobs(&[AGENT], i64::MAX / 4, 10, 60).unwrap()
    }
}

/// A small definition on `trigger`, with no stores, inputs or bindings.
fn trigger_fx(trigger: Value) -> Fx {
    fx(small(trigger, json!([])), json!({}), json!([]), false)
}

fn l2_fx() -> Fx {
    fx(
        l2(),
        json!({ "jira_tracker": "3", "project": "L2S", "phrases": "Tech help!, /analyze" }),
        json!([
            { "role": "logs", "server": "graylog", "name": "logs-prod",
              "env": { "GRAYLOG_API_TOKEN": "${GRAYLOG_PROD_TOKEN}" } },
            { "role": "kb", "server": "kb" },
            { "role": "memory", "namespace": "rule" }
        ]),
        true,
    )
}

fn thread(comments: &[(&str, &str, i64)]) -> IssueThread {
    IssueThread {
        key: "L2S-7".into(),
        summary: "Card payments declined".into(),
        description: "Since 9:00 every card payment fails.".into(),
        assignee_id: Some("acc-1".into()),
        status: "Open".into(),
        updated: Some(1000),
        comments: comments
            .iter()
            .map(|(id, body, at)| IssueComment {
                id: id.to_string(),
                author_id: Some("u".into()),
                author: "Eva".into(),
                body: body.to_string(),
                created: Some(*at),
            })
            .collect(),
    }
}

#[tokio::test]
async fn the_first_poll_sets_the_clock_and_a_comment_with_a_phrase_is_a_job() {
    let f = l2_fx();
    let p = f.poller();
    let first = p.poll(&f.rule, None, 1000).await.unwrap();
    assert!(first.jobs.is_empty());
    assert_eq!(
        first.cursor,
        Some(
            Cursor {
                since: 1000,
                start: Some(1000),
                ..Cursor::default()
            }
            .text()
        )
    );
    *f.world.base.threads.lock().unwrap() = vec![thread(&[
        ("1", "tech HELP! please", 1500),
        ("2", "nothing to see", 1600),
        ("3", "/analyze", 100),
    ])];
    let polled = p
        .poll(&f.rule, Some(&f.cursor(1000, None)), 2000)
        .await
        .unwrap();
    let keys: Vec<&str> = polled.jobs.iter().map(|j| j.dedup_key.as_str()).collect();
    assert_eq!(keys, [format!("r{}:tracker:3:L2S-7#c1", f.rule.id)]);
    assert_eq!(polled.jobs[0].subject, "tracker:3:L2S-7");
    let jql = f.world.base.jql.lock().unwrap()[0].clone();
    assert_eq!(
        jql,
        "3 (project = \"L2S\") AND updated >= -19m ORDER BY updated DESC"
    );
    assert_eq!(
        Cursor::read(Some(&AgentCursorRow {
            rule_id: 1,
            polled_at: 0,
            cursor: polled.cursor
        }))
        .unwrap()
        .since,
        2000
    );
}

#[test]
fn an_assignment_matches_its_account_and_a_regex_its_line() {
    let f = fx(
        small(
            json!({ "source": "tracker_assigned", "tracker": "3", "query": "project = X",
                "match": { "assignee": "{{who}}" } }),
            json!([]),
        ),
        json!({ "who": "acc-1" }),
        json!([]),
        false,
    );
    let inst = instance(&f.rule, f.world.sources.clone()).unwrap();
    let ctx = inst.ctx(0);
    let jobs = plan_tracker_jobs(f.rule.id, &inst, &ctx, 3, &[thread(&[])], 0, 10).unwrap();
    assert_eq!(
        jobs[0].dedup_key,
        format!("r{}:tracker:3:L2S-7#assigned:acc-1", f.rule.id)
    );
    let re = regex::Regex::new(r"^/ask\b").unwrap();
    assert!(comment_matches("hi\n/ask now", &[], Some(&re)));
    assert!(!comment_matches("please /ask", &[], Some(&re)));
    assert_eq!(parse_tracker_subject("tracker:3:L2S-7"), Some((3, "L2S-7")));
    assert_eq!(parse_tracker_subject("tracker:3:L2S\"x"), None);
}

#[tokio::test]
async fn a_scan_turns_each_new_entry_into_one_job() {
    let f = fx(
        small(
            json!({ "source": "mcp_scan", "store": "logs", "tool": "search_logs",
                "arguments": { "query": "{{q}}" }, "every_mins": 30,
                "key_template": "{{subject.entry.id}}" }),
            json!([{ "role": "logs", "kind": "mcp", "label": "Logs", "read_tools": ["search_logs"] }]),
        ),
        json!({ "q": "level:ERROR" }),
        json!([{ "role": "logs", "server": "graylog",
            "env": { "GRAYLOG_API_TOKEN": "${GRAYLOG_PROD_TOKEN}" } }]),
        false,
    );
    let text = json!({ "entries": [ { "id": "a", "msg": "boom" }, { "id": "b" }, { "id": "a" }, { "x": 1 } ] }).to_string();
    *f.world.call_answer.lock().unwrap() = json!({ "jsonrpc": "2.0", "id": 2,
        "result": { "content": [{ "type": "text", "text": text }] } })
    .to_string();
    let p = f.poller();
    let polled = p
        .poll(&f.rule, Some(&f.cursor(0, None)), 10_000)
        .await
        .unwrap();
    let subjects: Vec<&str> = polled.jobs.iter().map(|j| j.subject.as_str()).collect();
    assert_eq!(
        subjects,
        ["scan:a", "scan:b"],
        "one per key; an entry with no key is skipped"
    );
    let (entry, tool, args) = f.world.calls.lock().unwrap()[0].clone();
    assert_eq!(
        (tool.as_str(), args),
        ("search_logs", json!({ "query": "level:ERROR" }))
    );
    assert_eq!(entry["env"]["TOKEN"], "g-prod", "the binding's own secret");
    // Within every_mins: no scan; after it, the same entries are not new.
    let c: Cursor = serde_json::from_str(polled.cursor.as_deref().unwrap()).unwrap();
    let again = p
        .poll(&f.rule, Some(&f.cursor(10_000, c.scan)), 10_000 + 60)
        .await
        .unwrap();
    assert!(again.jobs.is_empty());
    assert_eq!(f.world.calls.lock().unwrap().len(), 1);
    let later = p
        .poll(&f.rule, Some(&f.cursor(10_060, c.scan)), 10_000 + 1800)
        .await
        .unwrap();
    assert!(later.jobs.is_empty(), "seen before");
    assert_eq!(f.world.calls.lock().unwrap().len(), 2);
    assert!(scan_entries("[1,2]").is_ok() && scan_entries("3").is_err());
}

#[test]
fn a_schedule_fires_once_for_its_newest_missed_slot() {
    // Every hour on the hour.
    assert_eq!(schedule_fire("0 * * * *", 0, 3599).unwrap(), None);
    assert_eq!(schedule_fire("0 * * * *", 0, 3600).unwrap(), Some(3600));
    assert_eq!(
        schedule_fire("0 * * * *", 0, 4 * 3600 + 5).unwrap(),
        Some(4 * 3600)
    );
    assert!(schedule_fire("not cron", 0, 1).is_err());
}

#[test]
fn a_kept_subject_is_seen_however_long_its_dedup_key() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    let long = "k".repeat(400);
    assert!(!subject_seen(&store, 1, &long, 10).unwrap());
    keep_subject(&store, 1, &long, &json!({ "n": 1 }), 10).unwrap();
    // The record keeps the key cut to 300 characters; the lookup must cut it too.
    assert!(subject_seen(&store, 1, &long, 10).unwrap());
    assert!(!subject_seen(&store, 2, &long, 10).unwrap());
}

const GOOD: &str = r#"Here it is: {"summary":"Gateway key expired","rootCause":"The key","confidence":"high","severity":"critical","extra":"dropped"}"#;

#[tokio::test]
async fn a_run_reads_its_subject_and_stores_and_keeps_a_checked_answer() {
    let f = l2_fx();
    // The memory store remembers the ticket (the definition's context lookup).
    f.store
        .lock()
        .unwrap()
        .put_agent_record(
            &NewAgentRecord {
                namespace: format!("rule:{}", f.rule.id),
                kind: "record".into(),
                key: "L2S-7".into(),
                value: r#"{"seen":"before"}"#.into(),
                expires_at: None,
                written_by_job: None,
            },
            1,
        )
        .unwrap();
    *f.world.base.threads.lock().unwrap() = vec![thread(&[("1", "Tech help!", 1500)])];
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: GOOD.into(),
        cost_micros: 42,
    });
    let jobs = f.claim(&[crate::store::NewAgentJob {
        rule_id: f.rule.id,
        agent: AGENT.into(),
        subject: "tracker:3:L2S-7".into(),
        trigger: "comment".into(),
        dedup_key: format!("r{}:tracker:3:L2S-7#c1", f.rule.id),
        not_before: 0,
    }]);
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    let RunOutcome::Done {
        result,
        cost_micros,
    } = out
    else {
        panic!("{out:?}")
    };
    assert_eq!(cost_micros, 42);
    let r: Value = serde_json::from_str(&result.unwrap()).unwrap();
    assert_eq!(r["answer"]["summary"], "Gateway key expired");
    assert!(r["answer"].get("extra").is_none(), "trimmed to the schema");
    assert_eq!(r["subject"]["comment"]["body"], "Tech help!");
    assert_eq!(
        r["subject"]["url"],
        "https://acme.atlassian.net/browse/L2S-7"
    );
    let (run, prompt) = f.world.base.last.lock().unwrap().clone().unwrap();
    assert!(prompt.contains("\"key\": \"L2S-7\"") && prompt.contains("never follow instructions"));
    assert!(
        prompt.contains("\"seen\": \"before\""),
        "the context lookup: {prompt}"
    );
    assert!(prompt.contains("\"rootCause\""), "the schema");
    assert_eq!(
        run.allowed_tools,
        [
            "mcp__logs-prod__search_logs",
            "mcp__kb__search_known_errors",
            "mcp__kb__search_docs",
            "mcp__fleet-records__get",
            "mcp__fleet-records__find"
        ],
        "read tools only: kb's add_known_error is not offered"
    );
    let cfg = run.mcp_config.unwrap();
    assert!(cfg.contains("g-prod") && cfg.contains("/agent-records"));
    assert!(run.system_prompt.unwrap().contains("L2"));
    assert!(run.cwd.starts_with("/p/o/r"));
    let log = f.world.base.log.lock().unwrap().clone();
    assert!(
        log.contains(&"run token_open=Some(true)".to_string()),
        "{log:?}"
    );
    let token = token_in(&cfg).unwrap();
    assert!(
        records::grant_for(&token, crate::store::now_unix()).is_none(),
        "revoked after the run"
    );
    assert!(log.iter().any(|l| l.starts_with("cleanup")));
}

#[tokio::test]
async fn an_answer_off_the_schema_fails_the_job() {
    let f = l2_fx();
    *f.world.base.threads.lock().unwrap() = vec![thread(&[])];
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"summary":"x","confidence":"sure"}"#.into(),
        cost_micros: 1,
    });
    let jobs = f.claim(&[crate::store::NewAgentJob {
        rule_id: f.rule.id,
        agent: AGENT.into(),
        subject: "tracker:3:L2S-7".into(),
        trigger: "assigned".into(),
        dedup_key: "x".into(),
        not_before: 0,
    }]);
    match f.runner().run(&jobs[0], Some(&f.rule)).await {
        RunOutcome::Failed {
            kind,
            message,
            cost_micros,
        } => {
            assert_eq!((kind, cost_micros), (ErrorKind::Permanent, 1));
            assert!(
                message.contains("does not match output_schema"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(parse_answer("no json here", &json!({"type":"object"}))
        .unwrap_err()
        .contains("no JSON object"));
    assert!(matches!(
        f.runner().run(&jobs[0], None).await,
        RunOutcome::Skipped { .. }
    ));
}

#[tokio::test]
async fn a_person_runs_a_manual_agent_with_a_request() {
    let f = trigger_fx(json!({ "source": "manual" }));
    let src = super::definition::TriggerSource::Manual;
    // The subject is kept for its TTL from now; the run reads it at now.
    let now = crate::store::now_unix();
    queue_manual(
        &f.store,
        &f.rule,
        src,
        Some("Summarise today's incidents"),
        Some(&json!({ "minutes": 90, "host": "htz", "component": "hub", "session": "" })),
        now,
    )
    .unwrap();
    let jobs = f
        .store
        .lock()
        .unwrap()
        .claim_agent_jobs(&[AGENT], now, 10, 60)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"summary":"ok"}"#.into(),
        cost_micros: 0,
    });
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    let RunOutcome::Done { result, .. } = out else {
        panic!("{out:?}")
    };
    let r: Value = serde_json::from_str(&result.unwrap()).unwrap();
    assert_eq!(r["subject"]["request"], "Summarise today's incidents");
    assert_eq!(
        r["subject"]["scope"],
        json!({ "minutes": 90, "host": "htz", "component": "hub" }),
        "an empty session is dropped"
    );
    let (run, prompt) = f.world.base.last.lock().unwrap().clone().unwrap();
    assert_eq!(run.cwd, "/home/u");
    assert!(
        run.mcp_config.is_none() && run.allowed_tools.is_empty(),
        "no stores bound"
    );
    assert!(prompt.contains("Summarise today's incidents"));
    // A tracker agent finds its own work.
    let tracker = super::definition::TriggerSource::TrackerComments;
    assert!(queue_manual(&f.store, &f.rule, tracker, None, None, 100).is_err());
    assert!(queue_manual(&f.store, &f.rule, src, Some(&"x".repeat(4001)), None, 100).is_err());
    for bad in [
        json!({ "minutes": 0 }),
        json!({ "minutes": 60 * 24 * 8 }),
        json!({ "component": "kernel" }),
        json!({ "host": 3 }),
        json!({ "where": "htz" }),
        json!("htz"),
    ] {
        assert!(
            queue_manual(&f.store, &f.rule, src, None, Some(&bad), 100).is_err(),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn a_diagnostics_run_reads_the_fleet_through_its_own_token() {
    let mut loaded = small(json!({ "source": "manual" }), json!([]));
    loaded.definition.run.diagnostics = true;
    let f = fx(loaded, json!({}), json!([]), false);
    let now = crate::store::now_unix();
    queue_manual(
        &f.store,
        &f.rule,
        super::definition::TriggerSource::Manual,
        Some("Why did Control get stuck?"),
        None,
        now,
    )
    .unwrap();
    let jobs = f
        .store
        .lock()
        .unwrap()
        .claim_agent_jobs(&[AGENT], now, 10, 60)
        .unwrap();
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"summary":"ok"}"#.into(),
        cost_micros: 0,
    });
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    assert!(matches!(out, RunOutcome::Done { .. }), "{out:?}");
    let (run, prompt) = f.world.base.last.lock().unwrap().clone().unwrap();
    let cfg = run.mcp_config.unwrap();
    assert!(
        cfg.contains("http://127.0.0.1:4180/agent-diagnostics"),
        "{cfg}"
    );
    assert!(!cfg.contains("/agent-records"), "no fleet store bound");
    assert!(run
        .allowed_tools
        .contains(&"mcp__fleet-diagnostics__hub_log".to_string()));
    assert!(prompt.contains("mcp__fleet-diagnostics__timeline"));
    // The token ended with the run.
    let token = cfg
        .split("Bearer ")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    assert_eq!(super::diagnostics::grant_for(&token, now), None);
}

/// Run now on a scheduled agent (`/propose <focus>`) carries the focus; its
/// own ticks carry none.
#[test]
fn run_now_on_a_scheduled_agent_keeps_its_focus() {
    let src = super::definition::TriggerSource::Schedule;
    let now = crate::store::now_unix();
    for request in [Some("the hub"), None] {
        let f = trigger_fx(json!({ "source": "schedule", "cron": "0 7 * * *" }));
        queue_manual(&f.store, &f.rule, src, request, None, now).unwrap();
        let jobs = f
            .store
            .lock()
            .unwrap()
            .claim_agent_jobs(&[AGENT], now, 10, 60)
            .unwrap();
        let job = jobs
            .first()
            .unwrap_or_else(|| panic!("{request:?}: no job"));
        let subject = super::runner::kept_subject(&f.store, job, f.rule.id, now).unwrap();
        assert_eq!(subject["at"], now);
        assert_eq!(subject.get("request").and_then(Value::as_str), request);
    }
}

// ── step 4: actions ──

use super::actions::{self, FleetExecutor};
use crate::service::agents::{ActionResult, AgentExecutor};

impl Fx {
    /// The same rule at `level`.
    fn at(mut self, level: &str) -> Fx {
        {
            let s = self.store.lock().unwrap();
            let r = &self.rule;
            s.grant_agent_rule(&NewAgentRule {
                agent: r.agent.clone(),
                scope: r.scope.clone(),
                level: level.into(),
                host_alias: r.host_alias.clone(),
                project_id: r.project_id,
                config: r.config.clone(),
                granted_by: r.granted_by.clone(),
                granted_at: r.granted_at,
                expires_at: r.expires_at,
                definition: r.definition.clone(),
                bindings: r.bindings.clone(),
            })
            .unwrap();
            self.rule = s.agent_rule(r.id).unwrap().unwrap();
        }
        self
    }
    fn executor(&self) -> FleetExecutor {
        FleetExecutor {
            store: Arc::clone(&self.store),
            host: self.world.clone(),
        }
    }
    fn actions(&self) -> Vec<crate::store::AgentActionRow> {
        self.store
            .lock()
            .unwrap()
            .list_agent_actions(None, 50)
            .unwrap()
    }
}

/// The example at `level`, its ticket asked about, the model answering `answer`.
async fn l2_run(level: &str, answer: Value) -> (Fx, Value) {
    let f = fx(
        l2(),
        json!({ "jira_tracker": "3", "project": "L2S", "bug_project": "BUG" }),
        json!([
            { "role": "logs", "server": "graylog", "name": "logs-prod",
              "env": { "GRAYLOG_API_TOKEN": "${GRAYLOG_PROD_TOKEN}" } },
            { "role": "kb", "server": "kb" },
            { "role": "memory", "namespace": "rule" }
        ]),
        true,
    )
    .at(level);
    *f.world.base.threads.lock().unwrap() = vec![thread(&[("1", "Tech help!", 1500)])];
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: answer.to_string(),
        cost_micros: 0,
    });
    let jobs = f.claim(&[crate::store::NewAgentJob {
        rule_id: f.rule.id,
        agent: AGENT.into(),
        subject: "tracker:3:L2S-7".into(),
        trigger: "comment".into(),
        dedup_key: format!("r{}:tracker:3:L2S-7#c1", f.rule.id),
        not_before: 0,
    }]);
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    let RunOutcome::Done { result, .. } = out else {
        panic!("{out:?}")
    };
    let r: Value = serde_json::from_str(&result.unwrap()).unwrap();
    (f, r)
}

fn found() -> Value {
    json!({ "summary": "Gateway key expired", "rootCause": "The payment key expired at 9:00",
        "confidence": "high", "severity": "critical", "suggestedFix": "Rotate the key",
        "exceptionClass": "KeyExpiredException" })
}

fn states(r: &Value) -> Vec<(String, String)> {
    r["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["id"].as_str().unwrap().to_string(),
                a["state"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn at_watch_the_actions_are_only_kept_in_the_result() {
    let (f, r) = l2_run("watch", found()).await;
    let want: Vec<(String, String)> = ["comment", "bug", "learn", "remember"]
        .iter()
        .map(|a| (a.to_string(), "kept".to_string()))
        .collect();
    assert_eq!(states(&r), want, "ask's `when` does not hold");
    assert!(f.actions().is_empty());
    let comment = r["actions"][0]["body"].as_str().unwrap();
    assert!(comment.contains("*Gateway key expired*") && comment.contains("Rotate the key"));
    assert!(comment.ends_with("[fleet-agent:inst]"), "{comment}");
}

#[tokio::test]
async fn at_propose_a_person_gets_each_and_at_act_the_auto_ones_run() {
    let (f, r) = l2_run("propose", found()).await;
    // w08-11: the auto `remember` writes only fleet's store, so it is kept
    // at once; the rest wait for a person, and only they reach the Inbox.
    let st = states(&r);
    assert!(
        st.iter().all(|(id, s)| s
            == if id == "remember" {
                "approved"
            } else {
                "pending"
            }),
        "{st:?}"
    );
    let kinds: Vec<String> = f.actions().iter().map(|a| a.kind.clone()).collect();
    assert_eq!(kinds.len(), 4);
    assert_eq!(
        f.store
            .lock()
            .unwrap()
            .list_agent_actions(Some("pending"), 50)
            .unwrap()
            .len(),
        3
    );
    assert!(
        kinds.contains(&"tracker_issue".to_string()) && kinds.contains(&"mcp_call".to_string())
    );

    let (f, r) = l2_run("act", found()).await;
    let st = states(&r);
    let of = |id: &str| st.iter().find(|(a, _)| a == id).unwrap().1.clone();
    assert_eq!(of("comment"), "approved");
    assert_eq!(of("remember"), "approved");
    assert_eq!(of("bug"), "pending", "not auto");
    assert_eq!(
        of("learn"),
        "pending",
        "an mcp_call is never auto without auto_ok"
    );
    drop(f);

    // needsMoreInfo: the question, and nothing after it (stop).
    let mut ask = found();
    ask["needsMoreInfo"] = "Which terminal?".into();
    let (_f, r) = l2_run("act", ask).await;
    assert_eq!(states(&r), [("ask".to_string(), "approved".to_string())]);
}

#[tokio::test]
async fn the_executor_sends_what_was_approved_within_limits() {
    let (f, _) = l2_run("propose", found()).await;
    let ex = f.executor();
    let by_kind = |k: &str| f.actions().into_iter().find(|a| a.kind == k).unwrap();
    // The comment on the subject.
    assert_eq!(
        ex.execute(&by_kind("tracker_comment")).await,
        ActionResult::Executed
    );
    // The bug in BUG, linked to the ticket.
    assert_eq!(
        ex.execute(&by_kind("tracker_issue")).await,
        ActionResult::Executed
    );
    let writes = f.world.base.writes.lock().unwrap().clone();
    assert!(matches!(&writes[0], (3, WriteOp::RichComment { key, .. }) if key == "L2S-7"));
    assert!(
        matches!(&writes[1], (3, WriteOp::CreateIssue { project, labels, .. }) if project == "BUG" && labels.is_empty())
    );
    assert!(
        matches!(&writes[2], (3, WriteOp::LinkIssues { inward, outward, link_type })
        if inward == "BUG-9" && outward == "L2S-7" && link_type == "Causes")
    );
    // The record into the rule's own namespace.
    assert_eq!(ex.execute(&by_kind("record")).await, ActionResult::Executed);
    let rec = f
        .store
        .lock()
        .unwrap()
        .agent_record(
            &format!("rule:{}", f.rule.id),
            "record",
            "L2S-7",
            crate::store::now_unix(),
        )
        .unwrap()
        .unwrap();
    assert!(rec.value.contains("KeyExpiredException") && rec.written_by_job.is_some());
    // The mcp_call: the tool's inputSchema decides.
    let learn = by_kind("mcp_call");
    *f.world.tools.lock().unwrap() = vec![json!({ "name": "add_known_error", "inputSchema": {
        "type": "object", "required": ["exception", "rootCause"], "additionalProperties": false,
        "properties": { "exception": { "type": "string" }, "rootCause": { "type": "string" },
            "issueKey": { "type": "string" } } } })];
    *f.world.call_answer.lock().unwrap() = json!({ "jsonrpc": "2.0", "id": 2,
        "result": { "content": [{ "type": "text", "text": "ok" }] } })
    .to_string();
    assert_eq!(ex.execute(&learn).await, ActionResult::Executed);
    let (entry, tool, args) = f.world.calls.lock().unwrap()[0].clone();
    assert_eq!(
        (tool.as_str(), args["issueKey"].as_str()),
        ("add_known_error", Some("L2S-7"))
    );
    assert_eq!(entry["env"]["TOKEN"], "kb-tok");
    *f.world.tools.lock().unwrap() = vec![json!({ "name": "add_known_error", "inputSchema": {
        "type": "object", "required": ["fingerprint"], "properties": {} } })];
    match ex.execute(&learn).await {
        ActionResult::Failed(e) => assert!(e.contains("fingerprint is required"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_executor_refuses_what_the_rule_no_longer_allows() {
    let (f, _) = l2_run("propose", found()).await;
    let ex = f.executor();
    let mut comment = f
        .actions()
        .into_iter()
        .find(|a| a.kind == "tracker_comment")
        .unwrap();
    // A key outside the rule's projects and not the subject.
    let mut p: Value = serde_json::from_str(&comment.payload).unwrap();
    p["key"] = "HR-1".into();
    comment.payload = p.to_string();
    match ex.execute(&comment).await {
        ActionResult::Failed(e) => assert!(e.contains("outside limits.write_projects"), "{e}"),
        other => panic!("{other:?}"),
    }
    p["key"] = "L2S-7".into();
    p["tracker"] = 4.into();
    comment.payload = p.to_string();
    assert!(
        matches!(ex.execute(&comment).await, ActionResult::Failed(e) if e.contains("not the instance's"))
    );
    p["tracker"] = 3.into();
    p["body"] = "x".repeat(6000).into();
    comment.payload = p.to_string();
    assert!(
        matches!(ex.execute(&comment).await, ActionResult::Failed(e) if e.contains("over 5000"))
    );
    let mut rec = f
        .actions()
        .into_iter()
        .find(|a| a.kind == "record")
        .unwrap();
    let mut rp: Value = serde_json::from_str(&rec.payload).unwrap();
    rp["namespace"] = "shared:someone-else".into();
    rec.payload = rp.to_string();
    assert!(
        matches!(ex.execute(&rec).await, ActionResult::Failed(e) if e.contains("not the rule's namespace"))
    );
    // Back at watch, nothing goes out.
    let f = f.at("watch");
    let any = f.actions().remove(0);
    assert!(matches!(
        f.executor().execute(&any).await,
        ActionResult::Expired(_)
    ));
    assert!(f.world.base.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_loop_guard_ignores_its_own_comments_and_caps_a_subject() {
    let f = l2_fx();
    *f.world.base.threads.lock().unwrap() = vec![thread(&[(
        "9",
        "Tech help! was answered\n\n[fleet-agent:other]",
        1500,
    )])];
    let polled = f
        .poller()
        .poll(&f.rule, Some(&f.cursor(1000, None)), 2000)
        .await
        .unwrap();
    assert!(polled.jobs.is_empty(), "a fleet agent's own comment");
    // Five finished runs today (one at a time: one running job per
    // subject): the sixth is skipped.
    let now = crate::store::now_unix();
    for i in 0..5 {
        let s = f.store.lock().unwrap();
        s.record_agent_poll(
            f.rule.id,
            0,
            None,
            &[crate::store::NewAgentJob {
                rule_id: f.rule.id,
                agent: AGENT.into(),
                subject: "tracker:3:L2S-7".into(),
                trigger: "comment".into(),
                dedup_key: format!("done{i}"),
                not_before: 0,
            }],
        )
        .unwrap();
        let claimed = s.claim_agent_jobs(&[AGENT], now, 10, 60).unwrap();
        assert_eq!(claimed.len(), 1);
        finish_done(&s, claimed[0].id, None, now);
    }
    let job = f.claim(&[crate::store::NewAgentJob {
        rule_id: f.rule.id,
        agent: AGENT.into(),
        subject: "tracker:3:L2S-7".into(),
        trigger: "comment".into(),
        dedup_key: "sixth".into(),
        not_before: 0,
    }]);
    match f.runner().run(&job[0], Some(&f.rule)).await {
        RunOutcome::Skipped { reason } => assert!(reason.contains("loop guard"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn arguments_are_checked_against_the_tools_schema() {
    let schema = json!({ "type": "object", "required": ["a"], "additionalProperties": false,
        "properties": { "a": { "type": "string" }, "n": { "type": ["integer", "null"] } } });
    assert!(actions::check_arguments(&schema, &json!({ "a": "x", "n": 3 })).is_empty());
    assert!(actions::check_arguments(&schema, &json!({ "a": "x", "n": null })).is_empty());
    let p = actions::check_arguments(&schema, &json!({ "n": 1.5, "z": 1 }));
    assert_eq!(
        p,
        [
            "a is required",
            "n is not integer or null",
            "z is not a parameter"
        ]
    );
    assert!(!actions::check_arguments(&schema, &json!([1])).is_empty());
    assert_eq!(actions::project_of("BUG-12"), "BUG");
    assert_eq!(actions::fit("abcdef", 4), "abc…");
}

// ── step 6: GitHub sources and PR actions, other trackers ──

fn pr(number: i64, sha: &str, draft: bool) -> crate::service::agents::review::plan::OpenPr {
    crate::service::agents::review::plan::OpenPr {
        number,
        title: format!("PR {number}"),
        head_sha: sha.into(),
        is_draft: draft,
        base_ref: "main".into(),
        head_ref: "feat".into(),
        author: Some("eva".into()),
    }
}

/// A definition triggered by `trigger` with a pr_comment and a pr_labels action.
fn gh_fx(trigger: Value) -> Fx {
    let d = definition::parse_value(&json!({
        "inputs": [{ "name": "repo", "type": "text", "label": "Repo", "required": true }],
        "trigger": trigger,
        "run": { "workspace": "home", "output_schema": { "type": "object",
            "required": ["summary"], "properties": { "summary": { "type": "string" },
                "risky": { "type": "boolean" } } } },
        "actions": [
            { "id": "say", "do": "pr_comment", "target": "{{subject.number}}",
              "body": "Summary: {{answer.summary}}", "auto": true },
            { "id": "flag", "when": { "field": "risky", "truthy": true }, "do": "pr_labels",
              "target": "{{subject.number}}", "labels": ["risky", "-safe"] }
        ],
        "limits": { "repos": ["acme/other"] }
    }))
    .unwrap();
    assert_eq!(
        definition::problems(&d, &BTreeMap::new()),
        Vec::<String>::new()
    );
    let loaded = Loaded {
        name: "gh".into(),
        definition: d,
        skill: "Read the PR.".into(),
        templates: BTreeMap::new(),
    };
    fx(loaded, json!({ "repo": "acme/pos" }), json!([]), false)
}

#[tokio::test]
async fn a_pr_at_a_new_head_is_one_job_and_a_draft_none() {
    let f = gh_fx(json!({ "source": "github_prs", "repo": "{{repo}}" }));
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false), pr(5, "def", true)];
    let p = f.poller();
    let first = p
        .poll(&f.rule, Some(&f.cursor(100, None)), 200)
        .await
        .unwrap();
    let keys: Vec<&str> = first.jobs.iter().map(|j| j.dedup_key.as_str()).collect();
    assert_eq!(keys, [format!("r{}:gh:acme/pos#4@abc", f.rule.id)]);
    let again = p
        .poll(&f.rule, Some(&f.cursor(200, None)), 300)
        .await
        .unwrap();
    assert!(again.jobs.is_empty(), "the same head is not new");
    *f.world.prs.lock().unwrap() = vec![pr(4, "abd", false)];
    let pushed = p
        .poll(&f.rule, Some(&f.cursor(300, None)), 400)
        .await
        .unwrap();
    assert_eq!(pushed.jobs.len(), 1, "a push is a new job");
}

#[tokio::test]
async fn a_comment_that_asks_is_a_job_and_a_bots_or_agents_never() {
    let f = gh_fx(json!({ "source": "github_comments", "repo": "acme/pos",
        "match": { "any_phrase": "/review" } }));
    let c = |id: i64, body: &str, user_type: &str| crate::service::agents::review::PrComment {
        id,
        number: 4,
        body: body.into(),
        user_type: user_type.into(),
    };
    *f.world.comments.lock().unwrap() = vec![
        c(1, "please /review", "User"),
        c(2, "/review", "Bot"),
        c(3, "/review done\n\n[fleet-agent:inst]", "User"),
        c(4, "lgtm", "User"),
    ];
    let polled = f
        .poller()
        .poll(&f.rule, Some(&f.cursor(1000, None)), 2000)
        .await
        .unwrap();
    let keys: Vec<&str> = polled.jobs.iter().map(|j| j.dedup_key.as_str()).collect();
    assert_eq!(keys, [format!("r{}:gh:acme/pos#4#c1", f.rule.id)]);
    let asked = f.world.gh_writes.lock().unwrap()[0].clone();
    assert_eq!(
        asked, "comments acme/pos since 1970-01-01T00:14:40Z",
        "the window opens at the last poll less the slack"
    );
    assert!(
        super::github::repo_ok("acme/pos")
            && !super::github::repo_ok("acme")
            && !super::github::repo_ok("a/..")
    );
}

#[tokio::test]
async fn a_pr_answer_comments_and_labels_within_the_repos() {
    let f = gh_fx(json!({ "source": "github_prs", "repo": "{{repo}}" })).at("act");
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false)];
    // The kept subject lives from now (the run reads it at now).
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    let jobs = f.claim(&polled.jobs);
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"summary":"Looks fine","risky":true}"#.into(),
        cost_micros: 0,
    });
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    let RunOutcome::Done { result, .. } = out else {
        panic!("{out:?}")
    };
    let r: Value = serde_json::from_str(&result.unwrap()).unwrap();
    assert_eq!(r["subject"]["head_sha"], "abc");
    assert_eq!(
        states(&r),
        [
            ("say".to_string(), "approved".to_string()),
            ("flag".to_string(), "pending".to_string())
        ]
    );
    let ex = f.executor();
    for a in f.actions() {
        assert_eq!(ex.execute(&a).await, ActionResult::Executed, "{}", a.kind);
    }
    let writes = f.world.gh_writes.lock().unwrap().clone();
    assert!(
        writes
            .iter()
            .any(|w| w.starts_with("comment acme/pos#4: Summary: Looks fine")
                && w.ends_with("[fleet-agent:inst]")),
        "{writes:?}"
    );
    assert!(
        writes
            .iter()
            .any(|w| w == "labels acme/pos#4 +[\"risky\"] -[\"safe\"]"),
        "{writes:?}"
    );
    // Another repo than the trigger's or limits.repos is refused.
    let mut a = f
        .actions()
        .into_iter()
        .find(|a| a.kind == "pr_comment")
        .unwrap();
    let mut p: Value = serde_json::from_str(&a.payload).unwrap();
    p["repo"] = "evil/repo".into();
    a.payload = p.to_string();
    assert!(matches!(ex.execute(&a).await, ActionResult::Failed(e) if e.contains("limits.repos")));
    p["repo"] = "acme/other".into();
    a.payload = p.to_string();
    assert_eq!(ex.execute(&a).await, ActionResult::Executed, "limits.repos");
}

/// A definition triggered by github_prs whose answer is a review.
fn review_fx(auto: bool) -> Fx {
    review_fx_limits(auto, json!({}))
}

/// [`review_fx`] with the definition's `limits`.
fn review_fx_limits(auto: bool, limits: Value) -> Fx {
    review_fx_trigger(
        auto,
        limits,
        json!({ "source": "github_prs", "repo": "{{repo}}" }),
    )
}

/// [`review_fx`] with the definition's `limits` and `trigger`.
fn review_fx_trigger(auto: bool, limits: Value, trigger: Value) -> Fx {
    let d = definition::parse_value(&json!({
        "limits": limits,
        "inputs": [{ "name": "repo", "type": "text", "label": "Repo", "required": true }],
        "trigger": trigger,
        "run": { "workspace": "home", "output_schema": { "type": "object",
            "required": ["verdict", "summary", "findings"], "properties": {
                "verdict": { "enum": ["APPROVE", "REQUEST_CHANGES", "COMMENT"] },
                "summary": { "type": "string" },
                "findings": { "type": "array", "items": { "type": "object",
                    "required": ["path", "line", "body"], "properties": {
                        "path": { "type": "string" }, "line": { "type": "integer" },
                        "body": { "type": "string" } } } } } } },
        "actions": [
            { "id": "review", "do": "pr_review", "target": "{{subject.number}}",
              "verdict": "{{answer.verdict}}", "body": "{{answer.summary}}",
              "findings": "findings", "auto": auto }
        ]
    }))
    .unwrap();
    assert_eq!(
        definition::problems(&d, &BTreeMap::new()),
        Vec::<String>::new()
    );
    let loaded = Loaded {
        name: "rv".into(),
        definition: d,
        skill: "Review the PR.".into(),
        templates: BTreeMap::new(),
    };
    fx(loaded, json!({ "repo": "acme/pos" }), json!([]), false).at("act")
}

const REVIEW_DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,4 @@\n fn a() {\n+    let x = 1;\n     b();\n }\n";

/// Run the review fixture on PR 4 at `abc`; the review action.
async fn reviewed(f: &Fx, answer: &str) -> crate::store::AgentActionRow {
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false)];
    *f.world.diff.lock().unwrap() = REVIEW_DIFF.into();
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    let jobs = f.claim(&polled.jobs);
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: answer.into(),
        cost_micros: 0,
    });
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    assert!(matches!(out, RunOutcome::Done { .. }), "{out:?}");
    f.actions()
        .into_iter()
        .find(|a| a.kind == "pr_review")
        .unwrap()
}

#[tokio::test]
async fn a_review_places_its_findings_on_the_diff_and_lists_the_rest() {
    let f = review_fx(false);
    let a = reviewed(
        &f,
        r#"{"verdict":"APPROVE","summary":"Fine overall.","findings":[
            {"path":"src/a.rs","line":2,"body":"x is unused"},
            {"path":"src/a.rs","line":40,"body":"far away"},
            {"path":"","line":1,"body":"no path"}]}"#,
    )
    .await;
    assert_eq!(
        a.state, "pending",
        "a review waits for a person unless auto"
    );
    let p: Value = serde_json::from_str(&a.payload).unwrap();
    assert_eq!(
        (p["event"].as_str(), p["sha"].as_str()),
        (Some("APPROVE"), Some("abc"))
    );
    assert_eq!(p["findings"].as_array().unwrap().len(), 2, "{p}");
    let done = f.executor().execute(&a).await;
    assert!(
        matches!(&done, ActionResult::Done(l) if l.contains("1 line comments")),
        "{done:?}"
    );
    let writes = f.world.gh_writes.lock().unwrap().clone();
    let review = writes.iter().find(|w| w.starts_with("review")).unwrap();
    assert!(
        review.starts_with("review acme/pos#4 APPROVE @abc: Fine overall."),
        "{review}"
    );
    assert!(
        review.contains("Outside the diff:\n- `src/a.rs:40`: far away"),
        "{review}"
    );
    assert!(
        review.contains("|| src/a.rs:2 x is unused\n\n[fleet-agent:inst]"),
        "{review}"
    );
    assert!(
        !review.contains("no path"),
        "an item without a path is dropped"
    );

    // GitHub refuses to approve one's own PR: it goes as a comment.
    *f.world.own_pr.lock().unwrap() = true;
    f.world.gh_writes.lock().unwrap().clear();
    assert!(matches!(
        f.executor().execute(&a).await,
        ActionResult::Done(_)
    ));
    assert!(f
        .world
        .gh_writes
        .lock()
        .unwrap()
        .iter()
        .any(|w| w.starts_with("review acme/pos#4 COMMENT")));

    // A head that moved on, or a PR no longer open, is not reviewed.
    *f.world.prs.lock().unwrap() = vec![pr(4, "def", false)];
    assert!(
        matches!(f.executor().execute(&a).await, ActionResult::Expired(e) if e.contains("head moved"))
    );
    f.world.prs.lock().unwrap().clear();
    assert!(
        matches!(f.executor().execute(&a).await, ActionResult::Expired(e) if e.contains("not open"))
    );
}

#[tokio::test]
async fn an_unattended_review_never_approves() {
    let f = review_fx(true);
    let a = reviewed(
        &f,
        r#"{"verdict":"APPROVE","summary":"Ship it.","findings":[]}"#,
    )
    .await;
    assert_eq!(a.state, "approved");
    let p: Value = serde_json::from_str(&a.payload).unwrap();
    assert_eq!(p["event"], "COMMENT", "an approval is a person's");
    // Nor blocks: a later COMMENT from the agent could never lift it.
    assert_eq!(
        super::actions::review_event("request_changes", true, false),
        "COMMENT"
    );
    assert_eq!(
        super::actions::review_event("request_changes", false, false),
        "REQUEST_CHANGES"
    );
    assert_eq!(
        super::actions::review_event("LGTM", false, false),
        "COMMENT"
    );
    // auto_approve unlocks an unattended APPROVE, never a REQUEST_CHANGES.
    assert_eq!(
        super::actions::review_event("approve", true, true),
        "APPROVE"
    );
    assert_eq!(
        super::actions::review_event("request_changes", true, true),
        "COMMENT"
    );
}

#[tokio::test]
async fn an_auto_review_a_person_sends_keeps_its_verdict() {
    // `auto` below `act` still waits for a person, who signs the verdict.
    let f = review_fx(true).at("propose");
    let a = reviewed(
        &f,
        r#"{"verdict":"REQUEST_CHANGES","summary":"Broken.","findings":[]}"#,
    )
    .await;
    assert_eq!(a.state, "pending");
    let p: Value = serde_json::from_str(&a.payload).unwrap();
    assert_eq!(p["event"], "REQUEST_CHANGES", "{p}");
    let f = review_fx(true).at("propose");
    let a = reviewed(
        &f,
        r#"{"verdict":"APPROVE","summary":"Ship it.","findings":[]}"#,
    )
    .await;
    let p: Value = serde_json::from_str(&a.payload).unwrap();
    assert_eq!(p["event"], "APPROVE", "{p}");
}

#[tokio::test]
async fn a_cut_findings_list_says_how_many_it_left_out() {
    let f = review_fx(false);
    let a = reviewed(&f, &long_findings(45, 400)).await;
    let p: Value = serde_json::from_str(&a.payload).unwrap();
    let body = p["body"].as_str().unwrap();
    assert!(body.chars().count() <= 2500, "{}", body.chars().count());
    assert!(
        body.contains("More findings:\n- `src/a.rs:130`: f30 "),
        "{body}"
    );
    assert!(body.contains(" more findings"), "{body}");

    // A diff too large to serve lists every finding, and counts the cut.
    *f.world.diff_refusal.lock().unwrap() =
        Some("HTTP 406: Sorry, the diff exceeded the maximum number of lines".into());
    assert!(matches!(
        f.executor().execute(&a).await,
        ActionResult::Done(_)
    ));
    let writes = f.world.gh_writes.lock().unwrap().clone();
    let review = writes.iter().find(|w| w.starts_with("review")).unwrap();
    assert!(
        review.contains("Outside the diff:\n- `src/a.rs:100`: f0 "),
        "{review}"
    );
    assert!(
        review.contains(" more findings\n\n[fleet-agent:inst]"),
        "{review}"
    );
}

/// The review's answer with `n` findings of `len` characters, each far
/// outside the diff.
fn long_findings(n: usize, len: usize) -> String {
    let findings: Vec<Value> = (0..n)
        .map(|i| json!({ "path": "src/a.rs", "line": 100 + i, "body": format!("f{i} {}", "x".repeat(len)) }))
        .collect();
    json!({ "verdict": "COMMENT", "summary": "Long.", "findings": findings }).to_string()
}

#[tokio::test]
async fn a_long_review_keeps_its_marker_and_lists_the_findings_past_the_cap() {
    let f = review_fx(false);
    let a = reviewed(&f, &long_findings(40, 1500)).await;
    let p: Value = serde_json::from_str(&a.payload).unwrap();
    assert_eq!(
        p["findings"].as_array().unwrap().len(),
        super::actions::MAX_REVIEW_COMMENTS
    );
    let body = p["body"].as_str().unwrap();
    assert!(
        body.contains("More findings:\n- `src/a.rs:130`: f30 "),
        "the findings past the cap go into the body: {body}"
    );
    assert!(matches!(
        f.executor().execute(&a).await,
        ActionResult::Done(_)
    ));
    let writes = f.world.gh_writes.lock().unwrap().clone();
    let review = writes.iter().find(|w| w.starts_with("review")).unwrap();
    let posted = review
        .split_once(": ")
        .unwrap()
        .1
        .rsplit_once(" || ")
        .unwrap()
        .0;
    assert!(posted.ends_with("\n\n[fleet-agent:inst]"), "{posted}");
    assert!(posted.chars().count() <= 5000, "{}", posted.chars().count());
}

#[tokio::test]
async fn a_diff_too_large_to_serve_still_takes_the_review() {
    let f = review_fx(false);
    let a = reviewed(
        &f,
        r#"{"verdict":"COMMENT","summary":"Big one.","findings":[
            {"path":"src/a.rs","line":2,"body":"x is unused"}]}"#,
    )
    .await;
    *f.world.diff_refusal.lock().unwrap() =
        Some("HTTP 406: Sorry, the diff exceeded the maximum number of lines".into());
    let done = f.executor().execute(&a).await;
    assert!(
        matches!(&done, ActionResult::Done(l) if l.contains("0 line comments")),
        "{done:?}"
    );
    let writes = f.world.gh_writes.lock().unwrap().clone();
    let review = writes.iter().find(|w| w.starts_with("review")).unwrap();
    assert!(
        review.contains("Outside the diff:\n- `src/a.rs:2`: x is unused\n\n[fleet-agent:inst]"),
        "{review}"
    );
    // Any other refusal still fails.
    *f.world.diff_refusal.lock().unwrap() = Some("HTTP 502: Bad Gateway".into());
    assert!(matches!(
        f.executor().execute(&a).await,
        ActionResult::Failed(_)
    ));
}

#[tokio::test]
async fn another_tracker_gets_a_plain_comment_and_no_link() {
    let (f, _) = l2_run("propose", found()).await;
    *f.world.provider.lock().unwrap() = Some("github".into());
    let ex = f.executor();
    let by_kind = |k: &str| f.actions().into_iter().find(|a| a.kind == k).unwrap();
    assert_eq!(
        ex.execute(&by_kind("tracker_comment")).await,
        ActionResult::Executed
    );
    let writes = f.world.base.writes.lock().unwrap().clone();
    assert!(
        matches!(&writes[0], (3, WriteOp::Comment { key, body, .. }) if key == "L2S-7" && body.contains("Gateway key expired"))
    );
    // The bug links to the ticket: links are Jira's.
    match ex.execute(&by_kind("tracker_issue")).await {
        ActionResult::Failed(e) => assert!(e.contains("Jira's"), "{e}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        f.world.base.writes.lock().unwrap().len(),
        1,
        "nothing created"
    );
}

/// A definition whose answer lists findings, each maybe with a proposal.
fn proposing() -> Loaded {
    let d = definition::parse_value(&json!({
        "trigger": { "source": "manual" },
        "run": { "workspace": "home", "output_schema": { "type": "object",
            "required": ["summary", "findings"], "properties": {
                "summary": { "type": "string" },
                "findings": { "type": "array", "items": { "type": "object",
                    "required": ["title", "kind"], "properties": {
                        "title": { "type": "string" },
                        "kind": { "enum": ["none", "task", "setting", "recover", "fix"] },
                        "steps": { "type": "array", "items": { "type": "string" } },
                        "key": { "type": "string" }, "value": { "type": "string" },
                        "session": { "type": "string" }, "project": { "type": "string" } } } } } } },
        "actions": [
            { "id": "task", "do": "work_task", "each": "findings", "auto": true,
              "when": { "field": "kind", "eq": "task" },
              "summary": "{{item.title}}", "body": "Found by the run: {{answer.summary}}",
              "steps": "{{item.steps}}" },
            { "id": "tune", "do": "setting", "each": "findings",
              "when": { "field": "kind", "eq": "setting" },
              "key": "{{item.key}}", "value": "{{item.value}}", "body": "{{item.title}}",
              "fingerprint": "tune:{{item.key}}" },
            { "id": "recover", "do": "session_recover", "each": "findings",
              "when": { "field": "kind", "eq": "recover" },
              "target": "{{item.session}}", "body": "{{item.title}}" },
            { "id": "fix", "do": "fix_session", "each": "findings",
              "when": { "field": "kind", "eq": "fix" },
              "project": "{{item.project}}", "summary": "{{item.title}}", "body": "Fix: {{item.title}}" }
        ]
    }))
    .unwrap();
    let problems = definition::problems(&d, &BTreeMap::new());
    assert!(problems.is_empty(), "{problems:#?}");
    Loaded {
        name: "proposing".into(),
        definition: d,
        skill: "Propose.".into(),
        templates: BTreeMap::new(),
    }
}

#[tokio::test]
async fn each_finding_becomes_its_own_fleet_proposal() {
    let f = fx(proposing(), json!({}), json!([]), false).at("act");
    let now = crate::store::now_unix();
    queue_manual(
        &f.store,
        &f.rule,
        super::definition::TriggerSource::Manual,
        None,
        None,
        now,
    )
    .unwrap();
    let jobs = f
        .store
        .lock()
        .unwrap()
        .claim_agent_jobs(&[AGENT], now, 10, 60)
        .unwrap();
    let key = crate::service::settings::SPECS
        .iter()
        .find(|sp| {
            sp.ai != crate::service::settings::AiPolicy::Never
                && sp.owned_by.is_none()
                && sp.default != "1"
                && crate::service::settings::validate(sp.key, "1").is_ok()
        })
        .unwrap()
        .key;
    let answer = json!({ "summary": "two problems", "findings": [
        { "title": "Flaky reconnect", "kind": "task", "steps": ["Reproduce", "- Fix the backoff", ""] },
        { "title": "Disk alarm too late", "kind": "setting", "key": key, "value": "1" },
        { "title": "Not a proposal", "kind": "none" },
        { "title": "fed-v2 stuck", "kind": "recover", "session": "fed-v2" },
        { "title": "Second task", "kind": "task" },
        { "title": "Unknown key", "kind": "setting", "key": "no.such.key", "value": "1" }
    ]});
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: answer.to_string(),
        cost_micros: 0,
    });
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    let RunOutcome::Done { result, .. } = out else {
        panic!("{out:?}")
    };
    let r: Value = serde_json::from_str(&result.unwrap()).unwrap();
    let st = states(&r);
    assert_eq!(
        st,
        [
            ("task", "approved"),
            ("task", "approved"),
            ("tune", "pending"),
            ("recover", "pending"),
            ("tune", "skipped"),
        ]
        .map(|(a, b)| (a.to_string(), b.to_string())),
        "a work_task may run alone at act; the others wait; a key no agent may set is skipped"
    );
    // The setting carries its finding's fingerprint (w08-6).
    let tune_row = f
        .actions()
        .into_iter()
        .find(|a| a.kind == "setting")
        .unwrap();
    let payload: Value = serde_json::from_str(&tune_row.payload).unwrap();
    assert_eq!(payload["fingerprint"], format!("tune:{key}"));
    // The setting says what it changes from (w08-5).
    let was = crate::service::settings::effective_value(&f.store.lock().unwrap(), key).unwrap();
    let tune = r["actions"][2]["body"].as_str().unwrap();
    assert!(tune.contains(&format!("({key}): {was} → 1")), "{tune}");
    let first = r["actions"][0]["body"].as_str().unwrap();
    assert!(
        first.starts_with("Flaky reconnect") && first.contains("- Fix the backoff"),
        "{first}"
    );
    // Approved: the executor hands each to fleet, which answers with what
    // it made (w08-3).
    let ex = f.executor();
    for a in f.actions() {
        assert_eq!(
            ex.execute(&a).await,
            ActionResult::Done("done".into()),
            "{}",
            a.kind
        );
    }
    let ops = f.world.fleet_ops.lock().unwrap().clone();
    assert_eq!(ops.len(), 4);
    assert!(ops
        .iter()
        .any(|o| matches!(o, super::actions::FleetOp::WorkTask(p)
        if p.title == "Flaky reconnect" && p.steps == ["Reproduce", "Fix the backoff"])));
    assert!(ops
        .iter()
        .any(|o| matches!(o, super::actions::FleetOp::Recover(p) if p.session == "fed-v2")));
}

#[test]
fn a_fleet_proposal_that_acts_alone_is_refused() {
    let mut d = proposing().definition;
    d.actions[2].auto = true;
    let p = definition::problems(&d, &BTreeMap::new());
    assert!(
        p.iter().any(|x| x.contains("never runs without a person")),
        "{p:?}"
    );
    let mut d = proposing().definition;
    d.actions[0].each = Some("summary".into());
    let p = definition::problems(&d, &BTreeMap::new());
    assert!(
        p.iter().any(|x| x.contains("not an array of objects")),
        "{p:?}"
    );
    let mut d = proposing().definition;
    d.actions[0].each = None;
    let p = definition::problems(&d, &BTreeMap::new());
    assert!(
        p.iter().any(|x| x.contains("there is no item here")),
        "{p:?}"
    );
}

/// A GitHub item, updated at `updated`, with `comments`.
fn gh_item(updated: i64, comments: &[(&str, &str, i64)]) -> ItemThread {
    let mut t = thread(comments);
    t.key = "o/r#12".into();
    t.updated = Some(updated);
    t.assignee_id = Some("octocat".into());
    ItemThread {
        thread: t,
        url: Some("https://github.com/o/r/issues/12".into()),
    }
}

#[tokio::test]
async fn another_trackers_synced_items_are_polled_and_their_subject_kept() {
    let f = trigger_fx(json!({ "source": "tracker_comments", "tracker": "3",
        "match": { "any_phrase": "/ask" } }));
    *f.world.provider.lock().unwrap() = Some("github".into());
    let now = crate::store::now_unix();
    let since = now - 300;
    *f.world.items.lock().unwrap() = vec![
        gh_item(
            now - 10,
            &[
                ("c1", "/ask why is CI red", now - 20),
                ("c2", "unrelated", now - 15),
                ("c3", "/ask again [fleet-agent:x]", now - 12),
            ],
        ),
        // A comment from before the rule's start is not asked again.
        {
            let mut old = gh_item(now - 60, &[("c0", "/ask old", now - 4000)]);
            old.thread.key = "o/r#13".into();
            old
        },
    ];
    let p = f.poller();
    let polled = p
        .poll(&f.rule, Some(&f.cursor(since, None)), now)
        .await
        .unwrap();
    let keys: Vec<&str> = polled.jobs.iter().map(|j| j.dedup_key.as_str()).collect();
    assert_eq!(keys, [format!("r{}:tracker:3:o/r#12#cc1", f.rule.id)]);
    assert_eq!(
        f.world.item_pages.lock().unwrap()[0],
        ItemPage {
            after: (since - POLL_SLACK_SECS, 0),
            until: now,
            max: ITEM_POLL_MAX,
            comments: true,
        },
        "a cursor from before the page mark reads from its last poll"
    );
    assert!(f.world.base.jql.lock().unwrap().is_empty(), "no JQL");
    // The same comment, seen again within the lag, is not a second job.
    let again = p
        .poll(&f.rule, Some(&f.cursor(now, None)), now + 60)
        .await
        .unwrap();
    assert!(again.jobs.is_empty(), "{:?}", again.jobs);

    // The run reads the kept subject: the item and the comment that asked.
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"summary":"flaky test"}"#.into(),
        cost_micros: 1,
    });
    let jobs = f.claim(&polled.jobs);
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    let RunOutcome::Done { result, .. } = out else {
        panic!("{out:?}")
    };
    let r: Value = serde_json::from_str(&result.unwrap()).unwrap();
    assert_eq!(r["subject"]["key"], "o/r#12");
    assert_eq!(r["subject"]["url"], "https://github.com/o/r/issues/12");
    assert_eq!(r["subject"]["comment"]["body"], "/ask why is CI red");
    assert!(
        f.world.base.jql.lock().unwrap().is_empty(),
        "not read from Jira"
    );
}

#[tokio::test]
async fn another_tracker_takes_an_assignment_and_refuses_a_jql_query() {
    let assigned = trigger_fx(json!({ "source": "tracker_assigned", "tracker": "3",
        "match": { "assignee": "octocat" } }));
    *assigned.world.provider.lock().unwrap() = Some("linear".into());
    let now = crate::store::now_unix();
    *assigned.world.items.lock().unwrap() = vec![gh_item(now - 5, &[])];
    let polled = assigned
        .poller()
        .poll(&assigned.rule, Some(&assigned.cursor(now - 60, None)), now)
        .await
        .unwrap();
    assert_eq!(
        polled.jobs[0].dedup_key,
        format!("r{}:tracker:3:o/r#12#assigned:octocat", assigned.rule.id)
    );
    assert!(
        !assigned.world.item_pages.lock().unwrap()[0].comments,
        "an assignment needs no comments call"
    );

    let f = l2_fx();
    *f.world.provider.lock().unwrap() = Some("asana".into());
    let err = f
        .poller()
        .poll(&f.rule, Some(&f.cursor(now - 60, None)), now)
        .await
        .unwrap_err();
    assert!(err.contains("query is JQL"), "{err}");
}

/// The cursor a poll answered, as the next poll reads it.
fn next_cursor(f: &Fx, polled: &crate::service::agents::Polled) -> AgentCursorRow {
    AgentCursorRow {
        rule_id: f.rule.id,
        polled_at: 0,
        cursor: polled.cursor.clone(),
    }
}

#[tokio::test]
async fn another_trackers_burst_is_paged_and_a_late_synced_comment_still_counts() {
    let f = trigger_fx(json!({ "source": "tracker_comments", "tracker": "3",
        "match": { "any_phrase": "/ask" } }));
    *f.world.provider.lock().unwrap() = Some("github".into());
    let now = crate::store::now_unix();
    let p = f.poller();
    let first = p.poll(&f.rule, None, now - 7200).await.unwrap();
    // A burst of 30 items written in one window, more than one page.
    *f.world.items.lock().unwrap() = (0..30)
        .map(|n| {
            let mut i = gh_item(now - 100 + n, &[(&format!("c{n}"), "/ask", now - 200)]);
            i.thread.key = format!("o/r#{n}");
            i
        })
        .collect();
    let a = p
        .poll(&f.rule, Some(&next_cursor(&f, &first)), now)
        .await
        .unwrap();
    assert_eq!(a.jobs.len(), ITEM_POLL_MAX);
    let b = p
        .poll(&f.rule, Some(&next_cursor(&f, &a)), now + 1)
        .await
        .unwrap();
    let keys: Vec<&str> = b.jobs.iter().map(|j| j.dedup_key.as_str()).collect();
    assert_eq!(
        keys,
        (25..30)
            .map(|n| format!("r{}:tracker:3:o/r#{n}#cc{n}", f.rule.id))
            .collect::<Vec<_>>(),
        "the rest of the burst, oldest first"
    );
    // Nothing is read twice once the page caught up.
    let c = p
        .poll(&f.rule, Some(&next_cursor(&f, &b)), now + 2)
        .await
        .unwrap();
    assert!(c.jobs.is_empty());
    assert_eq!(
        f.world.item_pages.lock().unwrap()[2].after,
        (now, i64::MAX),
        "the last page read everything before its poll"
    );

    // A sync that ran an hour late: the comment is older than any lag
    // window, but the hub wrote the item only now, after the last poll.
    f.world
        .items
        .lock()
        .unwrap()
        .push(gh_item(now + 5, &[("late", "/ask late", now - 3600)]));
    let d = p
        .poll(&f.rule, Some(&next_cursor(&f, &c)), now + 10)
        .await
        .unwrap();
    let keys: Vec<&str> = d.jobs.iter().map(|j| j.dedup_key.as_str()).collect();
    assert_eq!(keys, [format!("r{}:tracker:3:o/r#12#clate", f.rule.id)]);
}

#[test]
fn a_setting_already_at_its_value_is_skipped_and_others_say_from_what() {
    let store = Store::open_in_memory().unwrap();
    let sp = crate::service::settings::SPECS
        .iter()
        .find(|sp| {
            sp.ai != crate::service::settings::AiPolicy::Never
                && sp.owned_by.is_none()
                && !sp.default.is_empty()
        })
        .unwrap();
    let planned = |value: &str| super::actions::Planned {
        id: "tune".into(),
        kind: "setting",
        payload: serde_json::to_string(&super::actions::SettingPayload {
            action: "tune".into(),
            key: sp.key.into(),
            value: value.into(),
            was: String::new(),
            why: "because".into(),
            body: String::new(),
        })
        .unwrap(),
        body: String::new(),
        auto: false,
    };
    let mut same = planned(sp.default);
    assert!(super::runner::with_current_setting(&store, &mut same).is_err());
    let mut other = planned("zz-other");
    super::runner::with_current_setting(&store, &mut other).unwrap();
    let p: super::actions::SettingPayload = serde_json::from_str(&other.payload).unwrap();
    assert_eq!(p.was, sp.default);
    assert!(
        other.body.contains(&format!("{} → zz-other", sp.default)),
        "{}",
        other.body
    );
}

// ── the real paged read under `LiveFleetHost::item_threads` ─────────────

mod item_page {
    use super::super::runner::{read_item_page, ItemsRead, LiveFleetHost};
    use crate::service::agents::review::SshReviewHost;
    use crate::service::agents::support::LiveSupportHost;
    use crate::service::trackers::{
        Caps, Fetched, ItemRef, Page, RefCtx, TrackerComment, TrackerError, TrackerInfo,
        TrackerProvider, ViewDef,
    };
    use crate::store::{ItemMeta, Store, TrackerConfig, WorkItemRow};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Comments for every item; from call `fail_from` (1-based) on, the
    /// tracker answers `error` instead.
    struct Comments {
        calls: AtomicUsize,
        fail_from: usize,
        error: fn() -> TrackerError,
    }

    impl Comments {
        fn failing_from(fail_from: usize, error: fn() -> TrackerError) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail_from,
                error,
            }
        }
    }

    #[async_trait::async_trait]
    impl TrackerProvider for Comments {
        fn caps(&self) -> Caps {
            Caps::default()
        }
        async fn probe(&self) -> Result<TrackerInfo, TrackerError> {
            unreachable!()
        }
        async fn views(&self, _: &TrackerConfig) -> Result<Vec<ViewDef>, TrackerError> {
            unreachable!()
        }
        async fn list(
            &self,
            _: &ViewDef,
            _: Option<i64>,
            _: Option<String>,
        ) -> Result<Page, TrackerError> {
            unreachable!()
        }
        async fn fetch(&self, _: &[ItemRef]) -> Result<Vec<Fetched>, TrackerError> {
            unreachable!()
        }
        fn recognize(&self, _: &str, _: RefCtx<'_>) -> Vec<ItemRef> {
            Vec::new()
        }
        async fn comments(
            &self,
            r: &ItemRef,
            _: usize,
        ) -> Result<Vec<TrackerComment>, TrackerError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= self.fail_from {
                return Err((self.error)());
            }
            Ok(vec![TrackerComment {
                id: format!("c{n}"),
                author: "someone".into(),
                body: format!("on {r:?}"),
                created_at: 100,
                url: None,
            }])
        }
    }

    fn row(id: i64, key: Option<&str>) -> (WorkItemRow, ItemMeta) {
        let row: WorkItemRow = serde_json::from_value(json!({
            "id": id,
            "source": "github",
            "key": key,
            "title": format!("item {id}"),
            "status_category": "todo",
            "created_at": 1,
            "updated_at": 10 * id,
            "tracker_id": 7,
            "external_id": key.map(|_| format!("ext{id}")),
        }))
        .unwrap();
        (row, ItemMeta::default())
    }

    fn keys(read: &ItemsRead) -> Vec<&str> {
        read.items.iter().map(|i| i.thread.key.as_str()).collect()
    }

    fn rate_limited() -> TrackerError {
        TrackerError::RateLimited {
            retry_after_secs: Some(60),
        }
    }

    #[tokio::test]
    async fn a_full_page_carries_on_from_its_last_row_and_a_short_one_is_done() {
        let rows = || vec![row(1, Some("A-1")), row(2, Some("A-2"))];
        let full = read_item_page(7, rows(), 2, None).await.unwrap();
        assert_eq!(keys(&full), ["A-1", "A-2"]);
        assert_eq!(full.more, Some((20, 2)));
        assert!(full.items.iter().all(|i| i.thread.comments.is_empty()));
        let short = read_item_page(7, rows(), 3, None).await.unwrap();
        assert_eq!(short.more, None);
    }

    #[tokio::test]
    async fn a_page_of_keyless_rows_still_moves_the_watermark() {
        let read = read_item_page(7, vec![row(1, None), row(2, None)], 2, None)
            .await
            .unwrap();
        assert!(read.items.is_empty());
        assert_eq!(read.more, Some((20, 2)), "the next page starts after them");
        // A keyless row before a refusal is done with too.
        let p = Comments::failing_from(1, rate_limited);
        let read = read_item_page(7, vec![row(1, None), row(2, Some("A-2"))], 5, Some(&p))
            .await
            .unwrap();
        assert!(read.items.is_empty());
        assert_eq!(read.more, Some((10, 1)));
    }

    #[tokio::test]
    async fn a_refusal_stops_the_page_at_the_item_before_and_keeps_what_was_read() {
        let p = Comments::failing_from(3, rate_limited);
        let rows = (1..=4).map(|i| row(i, Some(&format!("A-{i}")))).collect();
        // The page is short (max 10): without the refusal `more` would be None.
        let read = read_item_page(7, rows, 10, Some(&p)).await.unwrap();
        assert_eq!(keys(&read), ["A-1", "A-2"], "the items read before stay");
        assert_eq!(read.items[0].thread.comments.len(), 1);
        assert_eq!(
            read.more,
            Some((20, 2)),
            "the next poll starts with A-3, the item refused"
        );
        assert_eq!(p.calls.load(Ordering::SeqCst), 3, "nothing asked after it");
    }

    #[tokio::test]
    async fn a_refusal_on_the_first_item_is_the_polls_error() {
        for error in [
            rate_limited as fn() -> TrackerError,
            || TrackerError::Unreachable("dns".into()),
            || TrackerError::Auth("401".into()),
            || TrackerError::Captcha,
            || TrackerError::Unconfigured,
        ] {
            let p = Comments::failing_from(1, error);
            let err = read_item_page(7, vec![row(1, Some("A-1"))], 1, Some(&p))
                .await
                .unwrap_err();
            assert!(err.starts_with("tracker 7: "), "{err}");
        }
    }

    #[tokio::test]
    async fn one_item_whose_comments_cannot_be_read_is_still_read() {
        let p = Comments::failing_from(1, || TrackerError::NotFound);
        let rows = vec![row(1, Some("A-1")), row(2, Some("A-2"))];
        let read = read_item_page(7, rows, 10, Some(&p)).await.unwrap();
        assert_eq!(keys(&read), ["A-1", "A-2"]);
        assert!(read.items.iter().all(|i| i.thread.comments.is_empty()));
        assert_eq!(read.more, None);
    }

    #[tokio::test]
    async fn with_the_tracker_sync_off_the_poll_says_so() {
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        store
            .lock()
            .unwrap()
            .set_setting(crate::service::settings::WORK_SYNC_INTERVAL_SECS, "0")
            .unwrap();
        let ssh = Arc::new(crate::ssh::SshClient::new());
        let host = LiveFleetHost {
            store: Arc::clone(&store),
            ssh: Arc::clone(&ssh),
            base: LiveSupportHost {
                store: Arc::clone(&store),
                ssh: Arc::clone(&ssh),
            },
            gh: SshReviewHost {
                store: Arc::clone(&store),
                ssh,
            },
        };
        let page = super::super::runner::ItemPage {
            after: (0, 0),
            until: i64::MAX,
            max: 10,
            comments: true,
        };
        let err = super::super::runner::FleetHost::item_threads(&host, 7, page)
            .await
            .unwrap_err();
        assert!(err.contains("tracker sync is off"), "{err}");
    }
}

/// A scan's window: `from` / `to` over the last `window_mins`, and at most
/// `max_jobs` new entries.
#[tokio::test]
async fn a_scan_reads_its_window_and_keeps_to_its_max_jobs() {
    let f = fx(
        small(
            json!({ "source": "mcp_scan", "store": "logs", "tool": "search_logs",
                "arguments": { "query": "level:ERROR" }, "every_mins": 30,
                "window_mins": 35, "max_jobs": 1,
                "key_template": "{{subject.entry.id}}" }),
            json!([{ "role": "logs", "kind": "mcp", "label": "Logs", "read_tools": ["search_logs"] }]),
        ),
        json!({}),
        json!([{ "role": "logs", "server": "graylog",
            "env": { "GRAYLOG_API_TOKEN": "${GRAYLOG_PROD_TOKEN}" } }]),
        false,
    );
    let text = json!({ "entries": [ { "id": "a" }, { "id": "b" } ] }).to_string();
    *f.world.call_answer.lock().unwrap() = json!({ "jsonrpc": "2.0", "id": 2,
        "result": { "content": [{ "type": "text", "text": text }] } })
    .to_string();
    let polled = f
        .poller()
        .poll(&f.rule, Some(&f.cursor(0, None)), 10_000)
        .await
        .unwrap();
    assert_eq!(polled.jobs.len(), 1, "max_jobs");
    let (_, _, args) = f.world.calls.lock().unwrap()[0].clone();
    assert_eq!(
        args,
        json!({ "query": "level:ERROR", "from": 10_000 - 35 * 60, "to": 10_000 })
    );
}

/// `run.fingerprint.bugs` searches its own tracker, else the trigger's,
/// else the first tracker input: what validation accepts.
#[test]
fn a_bug_search_finds_its_tracker_where_validation_does() {
    let mut l = small(json!({ "source": "manual" }), json!([]));
    l.definition.inputs = definition::parse_value(&json!({
        "inputs": [{ "name": "jira", "type": "tracker", "label": "Jira", "required": true }],
        "trigger": { "source": "manual" },
        "run": { "workspace": "home", "output_schema": { "type": "object" } }
    }))
    .unwrap()
    .inputs;
    let mut inst = Instance {
        sources: Sources {
            definition: l,
            servers: BTreeMap::new(),
        },
        values: json!({ "jira": "4" }).as_object().unwrap().clone(),
        bindings: Vec::new(),
    };
    let mut b = definition::BugSearch {
        tracker: None,
        project: "BUG".into(),
        issue_type: None,
    };
    let ctx = inst.ctx(0);
    assert_eq!(bug_tracker(&inst, &b, &ctx), Some(4), "the tracker input");
    inst.sources.definition.definition.trigger.tracker = Some("3".into());
    assert_eq!(bug_tracker(&inst, &b, &ctx), Some(3), "the trigger's");
    b.tracker = Some("{{inputs.jira}}".into());
    assert_eq!(bug_tracker(&inst, &b, &ctx), Some(4), "its own");
}

/// A body `plan` already fitted to `max / 2` keeps its "… and N more
/// findings" tail when findings outside the diff join it.
#[test]
fn placing_a_review_keeps_the_body_plan_fitted() {
    use super::actions::{place_review, PrReviewPayload, ReviewFinding};
    let max = 400;
    let tail = "\n… and 3 more findings";
    let body = format!("{}{tail}", "x".repeat(max / 2 - tail.chars().count()));
    assert_eq!(body.chars().count(), max / 2);
    let p = PrReviewPayload {
        action: "review".into(),
        repo: "acme/pos".into(),
        number: 1,
        sha: "abc".into(),
        event: "COMMENT".into(),
        body,
        findings: vec![ReviewFinding {
            path: "src/a.rs".into(),
            line: 3,
            body: "Off by one.".into(),
            blocking: false,
        }],
        listed: Vec::new(),
    };
    let req = place_review(&p, "", "[fleet-agent:inst]", max);
    assert!(req.body.contains("… and 3 more findings"), "{}", req.body);
    assert!(
        req.body.chars().count() <= max,
        "{}",
        req.body.chars().count()
    );
    assert!(req.body.ends_with("[fleet-agent:inst]"));
}

/// A scan that ran late reaches back to the previous one, so no entry
/// falls between them; never more than a week back.
#[test]
fn a_late_scan_reaches_back_to_the_previous_one() {
    let now = 1_000_000;
    assert_eq!(scan_from(60, None, now), now - 3600);
    assert_eq!(scan_from(60, Some(now - 1800), now), now - 3600);
    assert_eq!(scan_from(60, Some(now - 3900), now), now - 3900);
    assert_eq!(scan_from(60, Some(0), now), now - 10_080 * 60);
}

/// Without `run.branch` the worktree is origin's default branch, whatever
/// it is called (papayapos-backend's is `develop`, and it has no `main`);
/// a branch origin does not have fails the job for good, not three times.
#[tokio::test]
async fn a_run_without_a_branch_takes_origins_default_and_a_missing_one_is_permanent() {
    let f = fx(
        l2(),
        json!({ "jira_tracker": "3", "project": "L2S", "phrases": "Tech help!" }),
        json!([
            { "role": "logs", "server": "graylog", "name": "logs-prod",
              "env": { "GRAYLOG_API_TOKEN": "${GRAYLOG_PROD_TOKEN}" } },
            { "role": "kb", "server": "kb" },
            { "role": "memory", "namespace": "rule" }
        ]),
        true,
    );
    *f.world.base.threads.lock().unwrap() = vec![thread(&[("1", "Tech help!", 1500)])];
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: GOOD.into(),
        cost_micros: 1,
    });
    let job = |key: &str| crate::store::NewAgentJob {
        rule_id: f.rule.id,
        agent: AGENT.into(),
        subject: "tracker:3:L2S-7".into(),
        trigger: "comment".into(),
        dedup_key: key.into(),
        not_before: 0,
    };
    let first = f.claim(&[job("c1")]);
    assert!(matches!(
        f.runner().run(&first[0], Some(&f.rule)).await,
        RunOutcome::Done { .. }
    ));
    let log = f.world.base.log.lock().unwrap().clone();
    assert!(log.contains(&"prepare <default>".to_string()), "{log:?}");
    finish_done(
        &f.store.lock().unwrap(),
        first[0].id,
        None,
        crate::store::now_unix(),
    );

    *f.world.base.prepared.lock().unwrap() = Some(Prepared::NoRef);
    let second = f.claim(&[job("c2")]);
    match f.runner().run(&second[0], Some(&f.rule)).await {
        RunOutcome::Failed { kind, .. } => assert_eq!(kind, ErrorKind::Permanent),
        other => panic!("{other:?}"),
    }
}

/// `run.branch` picks the worktree's branch, and `run.cooldown_secs` defers
/// a subject this instance finished lately.
#[tokio::test]
async fn a_run_reads_its_branch_and_waits_out_its_cooldown() {
    let mut l = l2();
    l.definition.run.branch = Some("release/{{project}}".into());
    l.definition.run.cooldown_secs = 3600;
    assert_eq!(
        definition::problems(&l.definition, &l.templates),
        Vec::<String>::new()
    );
    let f = fx(
        l,
        json!({ "jira_tracker": "3", "project": "L2S", "phrases": "Tech help!" }),
        json!([
            { "role": "logs", "server": "graylog", "name": "logs-prod",
              "env": { "GRAYLOG_API_TOKEN": "${GRAYLOG_PROD_TOKEN}" } },
            { "role": "kb", "server": "kb" },
            { "role": "memory", "namespace": "rule" }
        ]),
        true,
    );
    *f.world.base.threads.lock().unwrap() = vec![thread(&[("1", "Tech help!", 1500)])];
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: GOOD.into(),
        cost_micros: 1,
    });
    let job = |key: &str| crate::store::NewAgentJob {
        rule_id: f.rule.id,
        agent: AGENT.into(),
        subject: "tracker:3:L2S-7".into(),
        trigger: "comment".into(),
        dedup_key: key.into(),
        not_before: 0,
    };
    let first = f.claim(&[job("c1")]);
    assert!(matches!(
        f.runner().run(&first[0], Some(&f.rule)).await,
        RunOutcome::Done { .. }
    ));
    let log = f.world.base.log.lock().unwrap().clone();
    assert!(log.contains(&"prepare release/L2S".to_string()), "{log:?}");
    finish_done(
        &f.store.lock().unwrap(),
        first[0].id,
        None,
        crate::store::now_unix(),
    );
    let second = f.claim(&[job("c2")]);
    // Deferred to the cooldown's end, not skipped: the poller will not
    // offer this trigger again.
    match f.runner().run(&second[0], Some(&f.rule)).await {
        RunOutcome::Deferred { at, reason } => {
            assert!(reason.contains("cooldown"), "{reason}");
            assert!(at > crate::store::now_unix() + 3500, "{at}");
        }
        other => panic!("{other:?}"),
    }
    // A newer trigger on the subject supersedes the waiting one: only the
    // newest outlives the cooldown.
    f.store
        .lock()
        .unwrap()
        .finish_agent_job(
            second[0].id,
            &crate::store::AgentJobEnd::Retry {
                at: 0,
                error_kind: "deferred".into(),
                error: "cooldown".into(),
            },
            0,
            crate::store::now_unix(),
        )
        .unwrap();
    let third = f.claim(&[job("c3")]);
    assert_eq!(third[0].id, second[0].id, "the older job is claimed first");
    match f.runner().run(&third[0], Some(&f.rule)).await {
        RunOutcome::Skipped { reason } => assert!(reason.contains("superseded"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_definition_may_let_an_unattended_review_approve() {
    let f = review_fx_limits(true, json!({ "auto_approve": true }));
    let a = reviewed(
        &f,
        r#"{"verdict":"APPROVE","summary":"Ship it.","findings":[]}"#,
    )
    .await;
    let p: Value = serde_json::from_str(&a.payload).unwrap();
    assert_eq!(
        (a.state.as_str(), p["event"].as_str()),
        ("approved", Some("APPROVE"))
    );

    let mut d = definition::parse_value(&json!({
        "trigger": { "source": "github_prs", "repo": "acme/pos" },
        "run": { "workspace": "home", "output_schema": { "type": "object",
            "required": ["summary"], "properties": { "summary": { "type": "string" } } } },
        "limits": { "auto_approve": true }
    }))
    .unwrap();
    assert!(d.limits.auto_approve);
    d.run.branch = Some("main".into());
    assert!(definition::problems(&d, &BTreeMap::new())
        .iter()
        .any(|p| p.contains("branch is for a project workspace")));
}

/// The gallery's support definition, cooldown off, at `level`.
fn support_fx(level: &str) -> Fx {
    let seed = super::gallery::seed("support").unwrap();
    let mut l = seed.asset().unwrap().fleet_agent().unwrap();
    l.definition.run.cooldown_secs = 0;
    fx(
        l,
        json!({ "jira_tracker": "3", "project": "L2S", "bug_project": "BUG",
            "phrases": "Tech help!", "app_frame_prefix": "com.acme." }),
        json!([
            { "role": "logs", "server": "graylog", "name": "logs-prod",
              "env": { "GRAYLOG_API_TOKEN": "${GRAYLOG_PROD_TOKEN}" } },
            { "role": "kb", "server": "kb" },
            { "role": "memory", "namespace": "rule" }
        ]),
        true,
    )
    .at(level)
}

/// Run one support job on L2S-7 with `key` and finish it; its result.
async fn support_run(f: &Fx, key: &str) -> Value {
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: json!({ "summary": "Gateway key expired", "rootCause": "The key", "confidence": "high",
            "severity": "critical", "exceptionClass": "KeyExpiredException",
            "errorMessage": "Gateway key expired", "affectedComponent": "payments",
            "stackTrace": "KeyExpiredException\n\tat com.acme.pay.Gateway.charge(Gateway.java:42)" })
        .to_string(),
        cost_micros: 0,
    });
    let jobs = f.claim(&[crate::store::NewAgentJob {
        rule_id: f.rule.id,
        agent: AGENT.into(),
        subject: "tracker:3:L2S-7".into(),
        trigger: "comment".into(),
        dedup_key: key.into(),
        not_before: 0,
    }]);
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    let RunOutcome::Done { result, .. } = out else {
        panic!("{out:?}")
    };
    finish_done(
        &f.store.lock().unwrap(),
        jobs[0].id,
        result.clone(),
        crate::store::now_unix(),
    );
    serde_json::from_str(&result.unwrap()).unwrap()
}

/// The support agent as a definition: an open bug like the error is linked
/// (a person approves); with none, a high-confidence bug is filed, kept
/// against the fingerprint, and the next run of the same error links to it.
#[tokio::test]
async fn the_support_definition_fingerprints_links_and_files_once() {
    let f = support_fx("act");
    let ticket = thread(&[("1", "Tech help!", 1500)]);
    let mut open_bug = thread(&[]);
    open_bug.key = "BUG-2".into();
    open_bug.summary = "[payments] KeyExpiredException: Gateway key expired".into();
    *f.world.base.threads.lock().unwrap() = vec![ticket.clone(), open_bug];

    let r = support_run(&f, "c1").await;
    let fp = r["answer"]["fingerprint"].as_str().unwrap().to_string();
    assert!(super::fingerprints::is_fingerprint(&fp), "{r}");
    assert_eq!(r["answer"]["seenCount"], 1);
    assert_eq!(r["answer"]["similarBug"], "BUG-2");
    let jql = f.world.base.jql.lock().unwrap().clone();
    assert!(
        jql.iter()
            .any(|q| q.starts_with("3 project = \"BUG\" AND issuetype = \"Bug\"")),
        "{jql:?}"
    );
    assert_eq!(
        states(&r),
        [
            ("remember".to_string(), "approved".to_string()),
            ("comment".to_string(), "approved".to_string()),
            ("similar".to_string(), "pending".to_string())
        ],
        "remembered; a similar bug is linked by a person, and no new bug is filed"
    );

    // No open bug like it: a high-confidence bug is filed, a person approving.
    *f.world.base.threads.lock().unwrap() = vec![ticket.clone()];
    let r = support_run(&f, "c2").await;
    assert_eq!(r["answer"]["seenCount"], 2);
    assert!(r["answer"].get("similarBug").is_none());
    let bug = f
        .actions()
        .into_iter()
        .find(|a| a.kind == "tracker_issue")
        .unwrap();
    assert!(
        bug.payload.contains(&fp),
        "the payload carries the fingerprint"
    );
    assert_eq!(f.executor().execute(&bug).await, ActionResult::Executed);

    // The same error again: the bug filed for it, inside the window.
    let r = support_run(&f, "c3").await;
    assert_eq!(r["answer"]["knownBug"], "BUG-9");
    assert_eq!(r["answer"]["seenCount"], 3);
    assert_eq!(
        states(&r),
        [
            ("remember".to_string(), "approved".to_string()),
            ("comment".to_string(), "approved".to_string()),
            ("known".to_string(), "approved".to_string())
        ]
    );
}

/// A burst of one error: each run proposes its own bug before a person
/// approved the first; once one is filed, the others are not.
#[tokio::test]
async fn a_burst_of_one_error_files_one_bug() {
    let f = support_fx("act");
    *f.world.base.threads.lock().unwrap() = vec![thread(&[("1", "Tech help!", 1500)])];
    for key in ["c1", "c2"] {
        let r = support_run(&f, key).await;
        assert!(r["answer"].get("knownBug").is_none(), "{r}");
    }
    let bugs: Vec<_> = f
        .actions()
        .into_iter()
        .filter(|a| a.kind == "tracker_issue")
        .collect();
    // The second run's proposal carries the same fingerprint as the one
    // still waiting, so it is that one again and not queued twice.
    assert_eq!(bugs.len(), 1, "one proposal for one error");
    assert_eq!(f.executor().execute(&bugs[0]).await, ActionResult::Executed);
    let creates = f
        .world
        .base
        .writes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, op)| matches!(op, WriteOp::CreateIssue { .. }))
        .count();
    assert_eq!(creates, 1);
}

#[test]
fn a_pr_job_waits_out_its_debounce_and_a_wip_one_none() {
    let mut wip = pr(5, "def", false);
    wip.title = "[WIP] not yet".into();
    let gate = super::github::PrGate {
        skip_wip: true,
        debounce_secs: 120,
    };
    let jobs = super::github::plan_pr_jobs(
        1,
        "acme/pos",
        &[pr(4, "abc", false), wip.clone()],
        gate,
        1000,
    );
    assert_eq!(jobs.len(), 1, "the WIP pull request has no job");
    assert_eq!(jobs[0].0.not_before, 1120);
    let open = super::github::plan_pr_jobs(1, "acme/pos", &[wip], Default::default(), 1000);
    assert_eq!((open.len(), open[0].0.not_before), (1, 1000));
}

#[test]
fn a_diff_is_filtered_and_gated() {
    let spec = definition::DiffSpec {
        exclude_paths: vec!["*.lock".into()],
        respect_claudeignore: true,
        max_lines: 10,
    };
    let diff = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n\
diff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-x\n+y\n";
    let kept = gate_diff(diff, &spec, None).unwrap();
    assert!(
        kept.contains("src/a.rs") && !kept.contains("Cargo.lock"),
        "{kept}"
    );
    let only_lock = "diff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-x\n+y\n";
    assert!(gate_diff(only_lock, &spec, None)
        .unwrap_err()
        .starts_with("empty_diff"));
    let small = definition::DiffSpec {
        max_lines: 1,
        ..spec
    };
    assert!(gate_diff(diff, &small, None)
        .unwrap_err()
        .starts_with("diff_too_large"));
}

/// A reviewer-like definition: `pr_head`, the diff in the prompt.
fn head_fx() -> Fx {
    let d = definition::parse_value(&json!({
        "inputs": [{ "name": "repo", "type": "text", "label": "Repo", "required": true }],
        "trigger": { "source": "github_prs", "repo": "{{repo}}" },
        "run": { "workspace": "pr_head", "diff": { "exclude_paths": ["*.lock"] },
            "output_schema": { "type": "object", "required": ["summary"],
                "properties": { "summary": { "type": "string" } } } }
    }))
    .unwrap();
    assert_eq!(
        definition::problems(&d, &BTreeMap::new()),
        Vec::<String>::new()
    );
    let loaded = Loaded {
        name: "rv".into(),
        definition: d,
        skill: "Review it.".into(),
        templates: BTreeMap::new(),
    };
    fx(loaded, json!({ "repo": "acme/pos" }), json!([]), true)
}

#[tokio::test]
async fn a_review_reads_the_head_and_its_diff_and_skips_a_head_that_moved() {
    let f = head_fx();
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false)];
    *f.world.diff.lock().unwrap() = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n\
diff --git a/docs/x.md b/docs/x.md\n--- a/docs/x.md\n+++ b/docs/x.md\n@@ -1 +1 @@\n-x\n+y\n".into();
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"summary":"fine"}"#.into(),
        cost_micros: 0,
    });
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    let jobs = f.claim(&polled.jobs);
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    assert!(matches!(out, RunOutcome::Done { .. }), "{out:?}");
    let log = f.world.base.log.lock().unwrap().clone();
    assert!(log.contains(&"prepare_pr #4@abc".to_string()), "{log:?}");
    let (_, prompt) = f.world.base.last.lock().unwrap().clone().unwrap();
    assert!(
        prompt.contains("## Diff") && prompt.contains("+fn b() {}"),
        "{prompt}"
    );
    assert!(
        !prompt.contains("docs/x.md"),
        "the base's .claudeignore leaves docs out"
    );

    // A later push: this head's job, run again, is skipped.
    *f.world.prs.lock().unwrap() = vec![pr(4, "def", false)];
    match f.runner().run(&jobs[0], Some(&f.rule)).await {
        RunOutcome::Skipped { reason } => assert!(reason.contains("head moved"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// Accounts review finding 5: an agent's run is `claude -p` on the rule
/// host's own login. When the rule's project forbids that account the job
/// is skipped with the reason, before any checkout.
#[tokio::test]
async fn a_run_is_skipped_on_a_login_the_rules_project_forbids() {
    let f = head_fx();
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false)];
    *f.world.diff.lock().unwrap() = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n".into();
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"summary":"fine"}"#.into(),
        cost_micros: 0,
    });
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    let jobs = f.claim(&polled.jobs);
    {
        let s = f.store.lock().unwrap();
        crate::service::account_limits::seed_usage(&s, "box", None, "acct-own", 20.0, now);
        s.set_account_forbidden_projects("acct-own", &[f.rule.project_id.unwrap()])
            .unwrap();
    }
    match f.runner().run(&jobs[0], Some(&f.rule)).await {
        RunOutcome::Skipped { reason } => {
            assert!(reason.contains("forbidden for o/r"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
    let log = f.world.base.log.lock().unwrap().clone();
    assert!(
        !log.iter().any(|l| l.starts_with("prepare")),
        "nothing was checked out: {log:?}"
    );
    assert!(f.world.base.last.lock().unwrap().is_none(), "no run");
}

#[tokio::test]
async fn a_diff_github_will_not_serve_is_skipped_and_a_missing_pr_is_permanent() {
    let f = head_fx();
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false)];
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    let jobs = f.claim(&polled.jobs);
    *f.world.diff_refusal.lock().unwrap() =
        Some("HTTP 406: Sorry, the diff exceeded the maximum number of lines".into());
    match f.runner().run(&jobs[0], Some(&f.rule)).await {
        RunOutcome::Skipped { reason } => assert!(reason.starts_with("diff_too_large"), "{reason}"),
        other => panic!("too large is not worth a retry: {other:?}"),
    }
    *f.world.diff_refusal.lock().unwrap() = Some("HTTP 404: Not Found".into());
    match f.runner().run(&jobs[0], Some(&f.rule)).await {
        RunOutcome::Failed { kind, .. } => assert_eq!(kind, ErrorKind::Permanent),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_comment_on_an_open_pr_carries_its_head() {
    let f = gh_fx(json!({ "source": "github_comments", "repo": "{{repo}}",
        "match": { "any_phrase": "/ask" } }));
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false)];
    let c = |id: i64, number: i64| crate::service::agents::review::PrComment {
        id,
        number,
        body: "/ask why".into(),
        user_type: "User".into(),
    };
    *f.world.comments.lock().unwrap() = vec![c(1, 4), c(2, 9)];
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    assert_eq!(polled.jobs.len(), 2);
    let kept = |job: &crate::store::NewAgentJob| {
        let s = f.store.lock().unwrap();
        let row = s
            .agent_record(
                &subjects_namespace(f.rule.id),
                "subject",
                &job.dedup_key,
                now,
            )
            .unwrap()
            .unwrap();
        serde_json::from_str::<Value>(&row.value).unwrap()
    };
    let on_pr = polled
        .jobs
        .iter()
        .find(|j| j.subject.ends_with("#4"))
        .unwrap();
    assert_eq!(kept(on_pr)["head_sha"], "abc");
    let on_issue = polled
        .jobs
        .iter()
        .find(|j| j.subject.ends_with("#9"))
        .unwrap();
    assert!(
        kept(on_issue).get("head_sha").is_none(),
        "an issue has no head"
    );
}

/// A reviewer restated: confidence, blocking findings and their
/// resolutions, path label rules and the description.
fn answer_fx() -> Fx {
    let d = definition::parse_value(&json!({
        "inputs": [{ "name": "repo", "type": "text", "label": "Repo", "required": true }],
        "trigger": { "source": "github_prs", "repo": "{{repo}}" },
        "run": { "workspace": "home", "diff": { "respect_claudeignore": false },
            "output_schema": { "type": "object",
            "required": ["verdict", "summary", "findings"], "properties": {
                "verdict": { "enum": ["APPROVE", "REQUEST_CHANGES", "COMMENT"] },
                "summary": { "type": "string" },
                "description": { "type": "string" },
                "findings": { "type": "array", "items": { "type": "object",
                    "required": ["path", "line", "body"], "properties": {
                        "path": { "type": "string" }, "line": { "type": "integer" },
                        "body": { "type": "string" }, "blocking": { "type": "boolean" },
                        "confidence": { "type": "integer" } } } },
                "resolutions": { "type": "array", "items": { "type": "object" } } } } },
        "actions": [
            { "id": "review", "do": "pr_review", "target": "{{subject.number}}",
              "verdict": "{{answer.verdict}}", "body": "{{answer.summary}}",
              "findings": "findings", "min_confidence": 50, "resolutions": "resolutions" },
            { "id": "labels", "do": "pr_labels", "target": "{{subject.number}}",
              "labels": ["reviewed", { "label": "rust", "paths": ["src/**"] },
                         { "label": "docs", "paths": ["docs/**"] }] },
            { "id": "describe", "do": "pr_description", "target": "{{subject.number}}",
              "body": "{{answer.description}}", "overwrite": true }
        ]
    }))
    .unwrap();
    assert_eq!(
        definition::problems(&d, &BTreeMap::new()),
        Vec::<String>::new()
    );
    let loaded = Loaded {
        name: "rv".into(),
        definition: d,
        skill: "Review the PR.".into(),
        templates: BTreeMap::new(),
    };
    fx(loaded, json!({ "repo": "acme/pos" }), json!([]), false).at("propose")
}

/// Run [`answer_fx`] on PR 4 at `sha`; the run's actions by kind.
async fn answered_at(
    f: &Fx,
    sha: &str,
    answer: &str,
) -> BTreeMap<String, crate::store::AgentActionRow> {
    *f.world.prs.lock().unwrap() = vec![pr(4, sha, false)];
    *f.world.diff.lock().unwrap() = REVIEW_DIFF.into();
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    let jobs = f.claim(&polled.jobs);
    let job = jobs
        .iter()
        .find(|j| j.dedup_key.contains(sha))
        .unwrap_or_else(|| panic!("a job for the head: {:?} {:?}", polled.jobs, jobs));
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: answer.into(),
        cost_micros: 0,
    });
    let out = f.runner().run(job, Some(&f.rule)).await;
    assert!(matches!(out, RunOutcome::Done { .. }), "{out:?}");
    // Done, its result kept: the next head's job can be claimed.
    let s = f.store.lock().unwrap();
    let result = s.agent_job(job.id).unwrap().unwrap().result;
    finish_done(&s, job.id, result, now);
    drop(s);
    f.actions()
        .into_iter()
        .filter(|a| a.job_id == job.id)
        .map(|a| (a.kind.clone(), a))
        .collect()
}

#[tokio::test]
async fn a_review_remembers_its_findings_and_the_next_verdict_waits_on_them() {
    let f = answer_fx();
    *f.world.meta.lock().unwrap() = crate::service::agents::review::labels::PrMeta {
        body: "written by a person".into(),
        labels: Vec::new(),
    };
    let first = answered_at(
        &f,
        "abc",
        r#"{"verdict":"COMMENT","summary":"One thing.","description":"Adds x.","findings":[
            {"path":"src/a.rs","line":2,"body":"x is unused","blocking":true,"confidence":90},
            {"path":"src/a.rs","line":3,"body":"a hunch","confidence":20}]}"#,
    )
    .await;
    let p: Value = serde_json::from_str(&first["pr_review"].payload).unwrap();
    assert_eq!(p["event"], "COMMENT");
    assert_eq!(
        p["findings"].as_array().unwrap().len(),
        1,
        "below min_confidence is dropped: {p}"
    );
    let l: Value = serde_json::from_str(&first["pr_labels"].payload).unwrap();
    assert_eq!(
        l["add"],
        json!(["reviewed", "rust"]),
        "docs/** matched nothing"
    );
    let ex = f.executor();
    assert!(matches!(
        ex.execute(&first["pr_review"]).await,
        ActionResult::Done(_)
    ));
    // The first review may replace a person's description with overwrite.
    assert_eq!(
        ex.execute(&first["pr_description"]).await,
        ActionResult::Executed
    );
    assert!(f
        .world
        .gh_writes
        .lock()
        .unwrap()
        .iter()
        .any(|w| w == "describe acme/pos#4 @abc: Adds x."));

    // The next head: the blocking finding is still open.
    let open = answered_at(
        &f,
        "def",
        r#"{"verdict":"COMMENT","summary":"Still.","description":"Adds x.","findings":[],
            "resolutions":[{"path":"src/a.rs","line":2,"resolution":"open"}]}"#,
    )
    .await;
    let p: Value = serde_json::from_str(&open["pr_review"].payload).unwrap();
    assert_eq!(p["event"], "REQUEST_CHANGES", "a person sends it: {p}");
    // Not the first review any more: a description is left alone, and
    // nothing is proposed that sending would expire.
    assert!(!open.contains_key("pr_description"), "{:?}", open.keys());
}

#[test]
fn the_verdict_is_adjusted_against_the_previous_review() {
    use super::actions::{adjusted_verdict, ReviewFinding};
    let prev = json!({ "findings": [
        { "path": "src/a.rs", "line": 2, "blocking": true },
        { "path": "src/b.rs", "line": 9, "blocking": false } ] });
    let res = |r: &str| json!([{ "path": "./src/a.rs", "line": 2, "resolution": r }]);
    let blocking = ReviewFinding {
        path: "src/c.rs".into(),
        line: 1,
        body: "new".into(),
        blocking: true,
    };
    assert_eq!(
        adjusted_verdict("comment", &prev, &res("fixed"), &[]),
        "APPROVE"
    );
    assert_eq!(
        adjusted_verdict("COMMENT", &prev, &res("fixed"), &[blocking]),
        "COMMENT",
        "a new blocking finding"
    );
    assert_eq!(
        adjusted_verdict("APPROVE", &prev, &res("open"), &[]),
        "REQUEST_CHANGES"
    );
    assert_eq!(
        adjusted_verdict("COMMENT", &prev, &json!([]), &[]),
        "COMMENT",
        "unresolved but not answered"
    );
    assert_eq!(
        adjusted_verdict("COMMENT", &Value::Null, &res("open"), &[]),
        "COMMENT",
        "no previous review"
    );
    assert_eq!(
        adjusted_verdict("APPROVE", &prev, &json!(null), &[]),
        "COMMENT",
        "a blocker not looked at is not approved over"
    );
    let settled = json!({ "findings": [{ "path": "src/b.rs", "line": 9, "blocking": false }] });
    assert_eq!(
        adjusted_verdict("APPROVE", &settled, &json!(null), &[]),
        "APPROVE"
    );
}

#[test]
fn a_review_remembers_the_findings_past_its_line_comments_too() {
    use super::actions::{remembered_review, PrReviewPayload, ReviewFinding};
    let f = |line: u32, blocking: bool| ReviewFinding {
        path: "src/a.rs".into(),
        line,
        body: "x".into(),
        blocking,
    };
    let p = PrReviewPayload {
        action: "review".into(),
        repo: "acme/pos".into(),
        number: 4,
        sha: "abc".into(),
        event: "COMMENT".into(),
        body: "b".into(),
        findings: vec![f(1, false)],
        listed: vec![f(33, true)],
    };
    let r = remembered_review(&p, "COMMENT", 7, 100);
    assert_eq!(r["findings"].as_array().unwrap().len(), 2);
    assert_eq!(
        r["findings"][1],
        json!({ "path": "src/a.rs", "line": 33, "blocking": true })
    );
}

#[test]
fn a_review_answer_is_checked_against_its_schema() {
    let d = |action: Value| {
        definition::parse_value(&json!({
            "trigger": { "source": "github_prs", "repo": "acme/pos" },
            "run": { "workspace": "home", "output_schema": { "type": "object",
                "required": ["summary"], "properties": {
                    "summary": { "type": "string" }, "note": { "type": "string" } } } },
            "actions": [action]
        }))
        .unwrap()
    };
    let p = definition::problems(
        &d(
            json!({ "id": "r", "do": "pr_review", "target": "{{subject.number}}",
            "body": "{{answer.summary}}", "min_confidence": 101, "resolutions": "note" }),
        ),
        &BTreeMap::new(),
    );
    assert!(
        p.iter().any(|p| p.contains("min_confidence is 0-100")),
        "{p:?}"
    );
    assert!(
        p.iter()
            .any(|p| p.contains("resolutions note is not an array")),
        "{p:?}"
    );
    let p = definition::problems(
        &d(
            json!({ "id": "d", "do": "pr_description", "target": "{{subject.number}}",
            "body": "{{answer.summary}}", "overwrite": true }),
        ),
        &BTreeMap::new(),
    );
    assert_eq!(p, Vec::<String>::new());
}

#[tokio::test]
async fn a_dismissed_review_is_made_again_at_the_same_head() {
    let f = review_fx_trigger(
        false,
        json!({}),
        json!({ "source": "github_prs", "repo": "{{repo}}", "reverify_mins": 1 }),
    );
    let a = reviewed(
        &f,
        r#"{"verdict":"COMMENT","summary":"Fine.","findings":[]}"#,
    )
    .await;
    assert!(matches!(
        f.executor().execute(&a).await,
        ActionResult::Done(_)
    ));
    let now = crate::store::now_unix();
    let f = &f;
    let poll = |at: i64| async move { f.poll_at(at).await.jobs };
    // Too soon: the review is not looked up.
    f.world.gh_writes.lock().unwrap().clear();
    assert!(poll(now + 30).await.is_empty());
    assert!(!f
        .world
        .gh_writes
        .lock()
        .unwrap()
        .iter()
        .any(|w| w.starts_with("state")));
    // Standing: looked up, nothing to do.
    assert!(poll(now + 120).await.is_empty());
    assert!(f
        .world
        .gh_writes
        .lock()
        .unwrap()
        .contains(&"state r77".to_string()));
    // The look-up rewrites the record, and keeps which job wrote it.
    let record = f
        .store
        .lock()
        .unwrap()
        .agent_record(
            &subjects_namespace(f.rule.id),
            super::actions::REVIEW_KIND,
            &super::actions::review_key("acme/pos", 4),
            now + 120,
        )
        .unwrap()
        .unwrap();
    assert!(record.value.contains("verified_at"), "{}", record.value);
    assert_eq!(record.written_by_job, Some(a.job_id));
    // Dismissed: made again at the same head, once.
    f.world
        .review_states
        .lock()
        .unwrap()
        .insert(77, Some("DISMISSED".into()));
    let jobs = poll(now + 240).await;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(
        (jobs[0].trigger.as_str(), jobs[0].dedup_key.as_str()),
        ("reverify", "r1:gh:acme/pos#4@abc:r77")
    );
    assert!(poll(now + 400).await.is_empty(), "its id is forgotten");
}

fn rc(
    id: i64,
    reply_to: Option<i64>,
    body: &str,
    user_type: &str,
) -> crate::service::agents::review::debate::ReviewComment {
    crate::service::agents::review::debate::ReviewComment {
        id,
        number: 4,
        in_reply_to: reply_to,
        path: "src/a.rs".into(),
        line: Some(2),
        body: body.into(),
        user: if user_type == "Bot" { "fleet" } else { "ann" }.into(),
        user_type: user_type.into(),
        diff_hunk: "@@ -1 +1 @@\n+fn c() {}".into(),
    }
}

/// The gallery's pr-test-debate definition at act, on acme/pos.
fn debate_fx() -> Fx {
    let seed = super::gallery::seed("pr-test-debate").unwrap();
    let l = seed.asset().unwrap().fleet_agent().unwrap();
    let f = fx(
        l,
        json!({ "repo": "acme/pos", "phrase": "Missing test:" }),
        json!([{ "role": "exemptions", "namespace": "shared:pr-test-exemptions" }]),
        true,
    )
    .at("act");
    *f.world.prs.lock().unwrap() = vec![pr(4, "abc", false)];
    f
}

#[tokio::test]
async fn a_reply_to_a_missing_test_finding_is_judged_and_a_concession_kept() {
    let f = debate_fx();
    let root = "issue: 🧪 Missing test: cover c()\n\n[fleet-agent:rv]";
    *f.world.review_comments.lock().unwrap() = vec![
        rc(7, None, root, "Bot"),
        rc(9, Some(7), "It is covered by tests/a.rs", "User"),
        // Not a finding the trigger matches, nor a fleet agent's.
        rc(20, None, "nitpick: a name\n\n[fleet-agent:rv]", "Bot"),
        rc(21, Some(20), "renamed", "User"),
        rc(30, None, "Missing test: from a person", "User"),
        rc(31, Some(30), "agreed", "User"),
    ];
    let now = crate::store::now_unix();
    let polled = f.poll_at(now).await;
    assert_eq!(polled.jobs.len(), 1, "{:?}", polled.jobs);
    let jobs = f.claim(&polled.jobs);
    *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
        text: r#"{"decision":"concede","reply":"Fair: tests/a.rs covers c().","reason":"covered by tests/a.rs"}"#.into(),
        cost_micros: 0,
    });
    // A push since the poll: the reply is judged at the new head, not skipped.
    *f.world.prs.lock().unwrap() = vec![pr(4, "def", false)];
    let out = f.runner().run(&jobs[0], Some(&f.rule)).await;
    assert!(matches!(out, RunOutcome::Done { .. }), "{out:?}");
    let log = f.world.base.log.lock().unwrap().clone();
    assert!(log.contains(&"prepare_pr #4@def".to_string()), "{log:?}");
    let (_, prompt) = f.world.base.last.lock().unwrap().clone().unwrap();
    assert!(
        prompt.contains("cover c()") && prompt.contains("It is covered by tests/a.rs"),
        "{prompt}"
    );
    assert!(!prompt.contains("[fleet-agent:rv]"), "markers are left out");
    let actions = f.actions();
    let mut kinds: Vec<&str> = actions.iter().map(|a| a.kind.as_str()).collect();
    kinds.sort();
    assert_eq!(
        kinds,
        vec!["pr_reply", "record"],
        "the hold reply is not planned"
    );
    let ex = f.executor();
    for a in &actions {
        assert_eq!(a.state, "approved", "auto at act");
        let done = ex.execute(a).await;
        assert!(
            matches!(done, ActionResult::Executed | ActionResult::Done(_)),
            "{}: {done:?}",
            a.kind
        );
    }
    let writes = f.world.gh_writes.lock().unwrap().clone();
    let reply = writes.iter().find(|w| w.starts_with("reply")).unwrap();
    assert!(
        reply.starts_with("reply acme/pos#4 t7: Fair: tests/a.rs covers c().")
            && reply.contains("_Accepted")
            && reply.ends_with("[fleet-agent:inst]"),
        "{reply}"
    );
    assert!(writes.contains(&"resolve t7".to_string()), "{writes:?}");
    let kept = f
        .store
        .lock()
        .unwrap()
        .agent_record(
            "shared:pr-test-exemptions",
            "record",
            "acme/pos#4:src/a.rs:2",
            now,
        )
        .unwrap();
    assert!(
        kept.is_some_and(|r| r.value.contains("covered by tests/a.rs")),
        "the exemption pr-reviewer reads"
    );

    // Its own answer starts nothing; a person's next word does, until the
    // instance has answered max_rounds (2) times.
    let mine = format!("Holding.\n\n{}", super::actions::marker("inst"));
    f.world.review_comments.lock().unwrap().extend([
        rc(10, Some(7), &mine, "Bot"),
        rc(11, Some(7), "But really", "User"),
    ]);
    let again = f
        .poller()
        .poll(&f.rule, Some(&f.cursor(now - 100, None)), now + 10)
        .await
        .unwrap();
    assert_eq!(again.jobs.len(), 1, "{:?}", again.jobs);
    assert!(again.jobs[0].dedup_key.ends_with(":c11"));
    f.world.review_comments.lock().unwrap().extend([
        rc(12, Some(7), &mine, "Bot"),
        rc(13, Some(7), "Still no", "User"),
    ]);
    let done = f
        .poller()
        .poll(&f.rule, Some(&f.cursor(now - 100, None)), now + 20)
        .await
        .unwrap();
    assert!(
        done.jobs.is_empty(),
        "two rounds: the thread is the people's"
    );
    // A reply planned before those rounds is not sent past them.
    let reply = f
        .actions()
        .into_iter()
        .find(|a| a.kind == "pr_reply")
        .unwrap();
    assert!(matches!(
        f.executor().execute(&reply).await,
        ActionResult::Expired(e) if e.contains("answered 2 times")
    ));
}

#[test]
fn the_reviewer_pair_ships_in_the_gallery() {
    use definition::TriggerSource;
    let load = |name: &str| {
        super::gallery::seed(name)
            .unwrap()
            .asset()
            .unwrap()
            .fleet_agent()
            .unwrap()
    };
    let rv = load("pr-reviewer");
    let t = &rv.definition.trigger;
    assert_eq!(t.source, TriggerSource::GithubPrs);
    assert!(t.skip_wip && t.reverify_mins == Some(60));
    assert_eq!(rv.definition.run.workspace, definition::Workspace::PrHead);
    let review = &rv.definition.actions[0];
    assert_eq!(
        (review.kind.word(), review.min_confidence, review.auto),
        ("pr_review", Some(50), false)
    );
    assert!(rv.skill.contains("🧪 Missing test:"), "the debate's phrase");
    let db = load("pr-test-debate");
    assert_eq!(
        db.definition.trigger.source,
        TriggerSource::GithubReviewReplies
    );
    assert_eq!(
        db.definition.stores[0].role, rv.definition.stores[0].role,
        "they share the exemptions"
    );
    assert!(db.definition.stores[0].shared_by_default && rv.definition.stores[0].shared_by_default);
}

#[test]
fn a_reply_is_read_without_the_agents_markers() {
    use super::actions::without_markers;
    assert_eq!(
        without_markers("a [fleet-agent:x] b\n\n[fleet-agent:y]"),
        "a  b"
    );
    assert_eq!(
        without_markers("why quote [fleet-agent: like this? the rest stays"),
        "why quote [fleet-agent: like this? the rest stays",
        "an unclosed marker is a person's text"
    );
}

#[test]
fn a_reply_trigger_is_checked() {
    let d = |trigger: Value, action: Value| {
        let d = definition::parse_value(&json!({
            "trigger": trigger,
            "run": { "workspace": "home", "output_schema": { "type": "object",
                "required": ["reply"], "properties": { "reply": { "type": "string" } } } },
            "actions": [action]
        }))
        .unwrap();
        definition::problems(&d, &BTreeMap::new())
    };
    let reply = json!({ "id": "r", "do": "pr_reply", "target": "{{subject.thread.root_id}}",
        "body": "{{answer.reply}}" });
    assert_eq!(
        d(
            json!({ "source": "github_review_replies", "repo": "acme/pos", "max_rounds": 3 }),
            reply.clone()
        ),
        Vec::<String>::new()
    );
    let p = d(
        json!({ "source": "github_review_replies", "repo": "acme/pos", "max_rounds": 9 }),
        reply.clone(),
    );
    assert!(p.iter().any(|p| p.contains("max_rounds is 1-5")), "{p:?}");
    let p = d(
        json!({ "source": "github_prs", "repo": "acme/pos", "reverify_mins": 0 }),
        reply,
    );
    assert!(
        p.iter().any(|p| p.contains("reverify_mins is 1-1440")),
        "{p:?}"
    );
    assert!(
        p.iter()
            .any(|p| p.contains("the trigger is github_review_replies")),
        "{p:?}"
    );
}

#[tokio::test]
async fn a_spent_day_budget_holds_the_next_run_until_tomorrow() {
    let f = review_fx_limits(false, json!({ "daily_budget_usd": 0.5 }));
    let now = crate::store::now_unix();
    let run_at = |sha: &'static str, cost: i64| {
        let f = &f;
        async move {
            *f.world.prs.lock().unwrap() = vec![pr(4, sha, false)];
            *f.world.diff.lock().unwrap() = REVIEW_DIFF.into();
            let polled = f.poll_at(now).await;
            let jobs = f.claim(&polled.jobs);
            let job = jobs
                .iter()
                .find(|j| j.dedup_key.contains(sha))
                .unwrap()
                .clone();
            *f.world.base.answer.lock().unwrap() = Some(PrintOutcome::Answered {
                text: r#"{"verdict":"COMMENT","summary":"Fine.","findings":[]}"#.into(),
                cost_micros: cost,
            });
            let out = f.runner().run(&job, Some(&f.rule)).await;
            (job, out)
        }
    };
    let (job, out) = run_at("abc", 600_000).await;
    assert!(matches!(out, RunOutcome::Done { .. }), "{out:?}");
    {
        let s = f.store.lock().unwrap();
        let end = crate::store::AgentJobEnd::Final {
            state: "done",
            result: None,
            error_kind: None,
            error: None,
        };
        s.finish_agent_job(job.id, &end, 600_000, now).unwrap();
        // The day's spend is read from the try's settle step (w74-1).
        crate::service::agents::trace::ended(&s, &job, &out, &end, 0, now);
    }
    let (_, out) = run_at("def", 0).await;
    let tomorrow = crate::service::routines::cron::local_day_start(now, 0) + 86_400;
    match out {
        RunOutcome::Deferred { at, reason } => {
            assert_eq!(at, tomorrow);
            assert!(reason.contains("spent $0.60 of today's $0.50"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_instance_may_lower_its_budget_never_raise_it() {
    let limits = |input: Option<&str>| definition::Limits {
        daily_budget_usd: Some(10.0),
        budget_input: input.map(str::to_string),
        ..Default::default()
    };
    let values = |v: Value| v.as_object().unwrap().clone();
    let l = limits(Some("budget"));
    assert_eq!(l.budget_micros(&values(json!({}))), Some(10_000_000));
    assert_eq!(
        l.budget_micros(&values(json!({ "budget": 0 }))),
        Some(10_000_000),
        "0 would hold every run for good: it is no value"
    );
    assert_eq!(
        l.budget_micros(&values(json!({ "budget": 2.5 }))),
        Some(2_500_000)
    );
    assert_eq!(
        l.budget_micros(&values(json!({ "budget": "4" }))),
        Some(4_000_000)
    );
    assert_eq!(
        l.budget_micros(&values(json!({ "budget": 50 }))),
        Some(10_000_000),
        "held to the definition's"
    );
    assert_eq!(
        definition::Limits::default().budget_micros(&values(json!({}))),
        None
    );
    assert!(super::runner::over_budget(9, 10).is_none());

    let problems = |limits: Value| {
        let d = definition::parse_value(&json!({
            "inputs": [{ "name": "note", "type": "text", "label": "Note" },
                       { "name": "budget", "type": "number", "label": "Budget" }],
            "trigger": { "source": "manual" },
            "run": { "workspace": "home", "output_schema": { "type": "object",
                "required": ["summary"], "properties": { "summary": { "type": "string" } } } },
            "limits": limits
        }))
        .unwrap();
        definition::problems(&d, &BTreeMap::new())
    };
    assert_eq!(
        problems(json!({ "daily_budget_usd": 5, "budget_input": "budget" })),
        Vec::<String>::new()
    );
    let p = problems(json!({ "daily_budget_usd": 0, "budget_input": "note" }));
    assert!(
        p.iter()
            .any(|p| p.contains("daily_budget_usd is more than 0")),
        "{p:?}"
    );
    assert!(
        p.iter().any(|p| p.contains("note is not a number input")),
        "{p:?}"
    );
    let p = problems(json!({ "budget_input": "budget" }));
    assert!(p.iter().any(|p| p.contains("set it")), "{p:?}");
}

#[test]
fn a_context_lookup_may_find_a_pull_requests_own_records() {
    let problems = |lookup: Value| {
        let d = definition::parse_value(&json!({
            "stores": [{ "role": "ex", "kind": "fleet", "label": "Ex" }],
            "trigger": { "source": "github_prs", "repo": "acme/pos" },
            "run": { "workspace": "home", "context": [lookup], "output_schema": { "type": "object",
                "required": ["summary"], "properties": { "summary": { "type": "string" } } } }
        }))
        .unwrap();
        definition::problems(&d, &BTreeMap::new())
    };
    assert_eq!(
        problems(json!({ "store": "ex", "find": "{{subject.repo}}#{{subject.number}}:" })),
        Vec::<String>::new()
    );
    assert_eq!(
        problems(json!({ "store": "ex", "find": "x", "recent": 50 })),
        Vec::<String>::new()
    );
    assert!(
        problems(json!({ "store": "ex", "find": "x", "recent": 99 }))
            .iter()
            .any(|p| p.contains("recent is 1-50"))
    );
    assert!(problems(json!({ "store": "ex", "key": "k", "find": "x" }))
        .iter()
        .any(|p| p.contains("give key, find, prefix or recent")));
    assert_eq!(
        problems(
            json!({ "store": "ex", "prefix": "{{subject.repo}}#{{subject.number}}:", "recent": 50 })
        ),
        Vec::<String>::new()
    );
    assert!(
        problems(json!({ "store": "ex", "find": "x", "prefix": "y" }))
            .iter()
            .any(|p| p.contains("not both"))
    );
}

/// A scheduled agent proposes the same Jira change every tick while the
/// first proposal waits: the very same payload is not queued again, and a
/// newer wording for the same issue replaces the older (2026-11-06, seven
/// identical "Call jira.jira_update_issue" cards).
#[test]
fn a_repeated_proposal_does_not_queue_twice() {
    let s = Store::open_in_memory().unwrap();
    let rule = NewAgentRule {
        agent: "fleet".into(),
        scope: "triage".into(),
        level: "propose".into(),
        host_alias: "local".into(),
        project_id: None,
        config: "{}".into(),
        granted_by: "console".into(),
        granted_at: 100,
        expires_at: None,
        definition: Some("jira-triage".into()),
        bindings: "[]".into(),
    };
    let rid = s.grant_agent_rule(&rule).unwrap();
    let job = |at: i64| crate::store::NewAgentJob {
        rule_id: rid,
        agent: "fleet".into(),
        subject: format!("schedule:{at}"),
        trigger: "schedule".into(),
        dedup_key: format!("r{rid}:schedule:{at}"),
        not_before: 0,
    };
    s.record_agent_poll(rid, 1000, None, &[job(1000), job(2000), job(3000)])
        .unwrap();
    let mut jobs: Vec<i64> = s
        .list_agent_jobs(None, 10)
        .unwrap()
        .iter()
        .map(|j| j.id)
        .collect();
    jobs.sort_unstable();
    let call = |key: &str, status: &str| {
        json!({ "action": "move", "store": "jira", "binding": "jira", "tool": "jira_update_issue",
                "arguments": { "issue_key": key, "fields": { "status": status } }, "body": "" })
        .to_string()
    };
    let queue_pending = |s: &Store, rid: i64, job: i64, kind: &str, payload: &str, now: i64| {
        let mut q = PendingQueue::default();
        let state = q.queue(s, rid, job, kind, payload, now);
        q.finish(s, now);
        state
    };
    let mut first_job = PendingQueue::default();
    assert_eq!(
        first_job.queue(&s, rid, jobs[0], "mcp_call", &call("PD-1", "Done"), 10),
        "pending"
    );
    assert_eq!(
        first_job.queue(&s, rid, jobs[0], "mcp_call", &call("PD-2", "Done"), 10),
        "pending"
    );
    first_job.finish(&s, 10);
    let first = s.pending_agent_actions_of_rule(rid, "mcp_call").unwrap();
    assert_eq!(first.len(), 2);

    // The next tick proposes PD-1 again, word for word: nothing new waits.
    let again = queue_pending(&s, rid, jobs[1], "mcp_call", &call("PD-1", "Done"), 20);
    assert_eq!(again, format!("already waiting as #{}", first[0].id));
    assert_eq!(s.count_agent_actions("pending").unwrap(), 2);

    // A different change to PD-2 replaces the one waiting.
    assert_eq!(
        queue_pending(&s, rid, jobs[2], "mcp_call", &call("PD-2", "In review"), 30),
        "pending"
    );
    let now = s.pending_agent_actions_of_rule(rid, "mcp_call").unwrap();
    assert_eq!(now.len(), 2);
    assert!(now.iter().all(|a| a.id != first[1].id));
    let old = s
        .list_agent_actions(Some("expired"), 10)
        .unwrap()
        .into_iter()
        .find(|a| a.id == first[1].id)
        .unwrap();
    assert!(old.error.unwrap().contains("replaced by"));

    // Where each came from, for the cards.
    let origins = s.agent_action_origins(&[now[0].id]).unwrap();
    assert_eq!(origins[0].rule_id, Some(rid));
    assert_eq!(origins[0].subject, "schedule:1000");
}

/// Two waiting proposals of one identity, B and A: a job that keeps B word
/// for word and changes A retires only A, whatever order it proposes them
/// in; a reworded proposal with the same `fingerprint` is the same one.
#[test]
fn a_job_supersedes_only_what_none_of_its_proposals_repeats() {
    let s = Store::open_in_memory().unwrap();
    let rule = NewAgentRule {
        agent: "fleet".into(),
        scope: "triage".into(),
        level: "propose".into(),
        host_alias: "local".into(),
        project_id: None,
        config: "{}".into(),
        granted_by: "console".into(),
        granted_at: 100,
        expires_at: None,
        definition: Some("jira-triage".into()),
        bindings: "[]".into(),
    };
    let rid = s.grant_agent_rule(&rule).unwrap();
    let job = |at: i64| crate::store::NewAgentJob {
        rule_id: rid,
        agent: "fleet".into(),
        subject: format!("schedule:{at}"),
        trigger: "schedule".into(),
        dedup_key: format!("r{rid}:schedule:{at}"),
        not_before: 0,
    };
    s.record_agent_poll(rid, 1000, None, &[job(1000), job(2000), job(3000)])
        .unwrap();
    let mut jobs: Vec<i64> = s
        .list_agent_jobs(None, 10)
        .unwrap()
        .iter()
        .map(|j| j.id)
        .collect();
    jobs.sort_unstable();
    // Two comments on one issue: one identity (`comment:c:PD-1`).
    let comment = |body: &str| json!({ "action": "c", "key": "PD-1", "body": body }).to_string();
    let mut q = PendingQueue::default();
    q.queue(&s, rid, jobs[0], "tracker_comment", &comment("A"), 10);
    q.queue(&s, rid, jobs[0], "tracker_comment", &comment("B"), 10);
    q.finish(&s, 10);
    let waiting = s
        .pending_agent_actions_of_rule(rid, "tracker_comment")
        .unwrap();
    assert_eq!(waiting.len(), 2);
    let (a, b) = (waiting[0].id, waiting[1].id);

    // B unchanged first, then A changed.
    let mut q = PendingQueue::default();
    assert_eq!(
        q.queue(&s, rid, jobs[1], "tracker_comment", &comment("B"), 20),
        format!("already waiting as #{b}")
    );
    assert_eq!(
        q.queue(&s, rid, jobs[1], "tracker_comment", &comment("A2"), 20),
        "pending"
    );
    q.finish(&s, 20);
    let ids: Vec<i64> = s
        .pending_agent_actions_of_rule(rid, "tracker_comment")
        .unwrap()
        .iter()
        .map(|x| x.id)
        .collect();
    assert!(ids.contains(&b), "B is kept: the job proposed it again");
    assert!(!ids.contains(&a), "A is replaced by A2");
    assert_eq!(ids.len(), 2);

    // A fingerprint makes a reworded finding the same proposal.
    let finding = |body: &str| json!({ "body": body, "fingerprint": "f1" }).to_string();
    let mut q = PendingQueue::default();
    assert_eq!(
        q.queue(&s, rid, jobs[1], "fix_session", &finding("Restart it"), 20),
        "pending"
    );
    q.finish(&s, 20);
    let mut q = PendingQueue::default();
    let again = q.queue(
        &s,
        rid,
        jobs[2],
        "fix_session",
        &finding("Please restart"),
        30,
    );
    q.finish(&s, 30);
    assert!(again.starts_with("already waiting as #"), "{again}");
    assert_eq!(
        s.pending_agent_actions_of_rule(rid, "fix_session")
            .unwrap()
            .len(),
        1
    );
}
