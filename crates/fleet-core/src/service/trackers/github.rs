//! GitHub Issues, read-only (work graph M6.1).
//!
//! * **Transport.** GraphQL at `https://api.github.com/graphql`, only
//!   through `gh` on a host (`via_cli:<alias>`,
//!   [`crate::net::via_host::GhCliTransport`]): the host's own `gh` login
//!   is used and fleet never reads, stores or sends a GitHub token.
//! * **Enterprise Server** (M11.4): `settings.hostname` names the instance
//!   (`ghe.corp.example[:port]`, admin-fenced); GraphQL is then
//!   `https://<hostname>/api/graphql`, reached by `gh --hostname`.
//! * **Scope.** The site is `https://github.com/<owner>` (or all of
//!   `https://github.com`; an enterprise site is the same on its own host);
//!   `settings.repos` narrows it to named repositories. Views are
//!   `assignee:@me` searches inside that scope — never an org-wide crawl.
//! * **Identity** is the issue's node id, which survives a transfer; the
//!   key is `owner/repo#n` (lower case) on github.com and
//!   `host/owner/repo#n` on an enterprise instance, so the same repository
//!   name on two instances never shares a key. A by-number fetch answered
//!   from another repository is a transfer, and the old key becomes an
//!   alias.
//! * **Status**: `OPEN` is todo, or in_progress when GitHub itself links a
//!   branch or an open pull request that closes it (never guessed);
//!   `CLOSED` is done with `stateReason` → completed / not_planned /
//!   duplicate.
//! * **Hierarchy**: sub-issues' `parent`.

use super::{
    check_http, description_and_len, map_transport, retry_after, CallKind, Caps, Fetched,
    FullDescription, Incremental, ItemRef, Page, RefCtx, StatusSnapshot, TrackerComment,
    TrackerError, TrackerInfo, TrackerProvider, ViewDef, WorkItemSnapshot, WriteOp, WriteOutcome,
    NOT_FOUND_OR_NO_PERMISSION,
};
use crate::net::https::{HttpTransport, Request};
use crate::store::{TrackerConfig, TrackerSettings};
use serde_json::{json, Map, Value};
use std::sync::Arc;

pub const GRAPHQL_URL: &str = "https://api.github.com/graphql";
/// Search page size.
pub const PAGE_SIZE: usize = 50;
/// Most references one by-id / by-number query asks for.
pub const FETCH_MAX: usize = 50;
/// The `recent` view's window when listed whole.
const RECENT_DAYS: i64 = 14;

/// The fields fleet reads of an issue, and nothing else.
const ISSUE_FIELDS: &str = "fragment I on Issue { id number title url state stateReason \
     updatedAt body repository { nameWithOwner } assignees(first: 10) { nodes { login } } \
     issueType { name } parent { id number repository { nameWithOwner } } milestone { title } \
     labels(first: 20) { nodes { name } } \
     linkedBranches(first: 1) { totalCount } \
     closedByPullRequestsReferences(first: 1, includeClosedPrs: false) { totalCount } }";

pub struct GitHub {
    /// `Some(owner)` for `https://github.com/<owner>`.
    owner: Option<String>,
    /// An enterprise instance (M11.4): `gh`'s `hostname` (with its port, if
    /// any) and the lower-case host its keys carry. `None`: github.com.
    enterprise: Option<(String, String)>,
    config: TrackerConfig,
    settings: TrackerSettings,
    transport: Arc<dyn HttpTransport>,
}

/// `https://github.com[/<owner>]` (or an enterprise site) → the owner, if
/// any.
pub fn site_owner(site_url: &str) -> Option<String> {
    crate::store::github_site(site_url).and_then(|(_, o)| o)
}

/// An owner or repository name: `[A-Za-z0-9_.-]`, not starting with a dot
/// or a dash (so it can never read as a search qualifier or a flag).
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `owner/repo`, both halves [`valid_name`], lower-cased.
pub fn normalize_repo(s: &str) -> Option<String> {
    let (o, r) = s.trim().split_once('/')?;
    // A repository may start with a dot (`acme/.github`); it only ever
    // travels as a GraphQL variable or after `repo:`, where that is
    // harmless. A leading dash still is not, and neither are `.` and `..`.
    let repo_ok = valid_name(r.trim_start_matches('.')) && r != "." && r != "..";
    (valid_name(o) && repo_ok).then(|| format!("{o}/{r}").to_ascii_lowercase())
}

/// The key of issue `n` in `repo`.
pub fn issue_key(repo: &str, n: u64) -> String {
    format!("{}#{n}", repo.to_ascii_lowercase())
}

impl GitHub {
    pub fn new(
        site_url: &str,
        config: TrackerConfig,
        settings: TrackerSettings,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        let site_host = crate::store::github_site(site_url).and_then(|(h, _)| h);
        let enterprise = match (&settings.hostname, site_host) {
            (Some(h), _) => Some((
                h.clone(),
                crate::store::ghes_host_part(h).to_ascii_lowercase(),
            )),
            (None, Some(h)) => Some((h.clone(), h)),
            (None, None) => None,
        };
        GitHub {
            owner: site_owner(site_url),
            enterprise,
            config,
            settings,
            transport,
        }
    }

    /// `host/` for an enterprise instance's keys, empty for github.com's.
    fn key_prefix(&self) -> String {
        match &self.enterprise {
            Some((_, h)) => format!("{h}/"),
            None => String::new(),
        }
    }

    /// The key of issue `n` of `repo` (`owner/repo`) on this instance.
    pub fn key(&self, repo: &str, n: u64) -> String {
        issue_key(&format!("{}{repo}", self.key_prefix()), n)
    }

    /// A reference's repository part (`owner/repo`, or `host/owner/repo`)
    /// → `owner/repo` lower case, when it is on this tracker's instance.
    pub fn local_repo(&self, repo: &str) -> Option<String> {
        let (host, or) = crate::store::split_github_repo(repo.trim())?;
        let same = match (host, &self.enterprise) {
            (None, None) => true,
            (Some(h), Some((_, mine))) => h.eq_ignore_ascii_case(mine),
            _ => false,
        };
        same.then(|| normalize_repo(or)).flatten()
    }

    /// The repository `repo` (as a reference writes it: `owner/repo`, or
    /// `host/owner/repo` on an enterprise instance) is inside this
    /// tracker's scope.
    pub fn in_scope(&self, repo: &str) -> bool {
        let Some(repo) = self.local_repo(repo) else {
            return false;
        };
        if !self.settings.repos.is_empty() {
            return self
                .settings
                .repos
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&repo));
        }
        match &self.owner {
            Some(o) => repo.split_once('/').is_some_and(|(ro, _)| ro == o),
            None => true,
        }
    }

    /// The search qualifiers that pin a query to the scope.
    fn scope_query(&self) -> String {
        if !self.settings.repos.is_empty() {
            return self
                .settings
                .repos
                .iter()
                .filter_map(|r| normalize_repo(r))
                .map(|r| format!("repo:{r}"))
                .collect::<Vec<_>>()
                .join(" ");
        }
        match &self.owner {
            Some(o) if valid_name(o) => format!("user:{o}"),
            _ => String::new(),
        }
    }

    async fn gql(
        &self,
        query: &str,
        variables: Value,
        call: CallKind,
    ) -> Result<Value, TrackerError> {
        let url = match &self.enterprise {
            Some((h, _)) => format!("https://{h}/api/graphql"),
            None => GRAPHQL_URL.to_string(),
        };
        let req = Request::post_json(url, &json!({ "query": query, "variables": variables }));
        let resp = self.transport.send(req).await.map_err(map_transport)?;
        check_http(&resp, call)?;
        let v: Value = resp.parse_json().map_err(TrackerError::Invalid)?;
        if !v.is_object() {
            return Err(TrackerError::Invalid("not a GraphQL answer".into()));
        }
        // A mutation GitHub refused answers 200 with its root field null and
        // the reason in `errors` (w39-1): that reason, not "created but did
        // not say which one".
        if query.trim_start().starts_with("mutation") {
            if let Some(e) = mutation_refusal(&v) {
                return Err(e);
            }
        }
        // Errors next to data are per field (a missing node is NOT_FOUND);
        // only the ones that say something about the whole call count.
        for e in v["errors"].as_array().into_iter().flatten() {
            match e["type"].as_str() {
                // The primary limit: a 200 with the reset in the headers.
                Some("RATE_LIMITED") => {
                    return Err(TrackerError::RateLimited {
                        retry_after_secs: retry_after(&resp),
                    })
                }
                Some("FORBIDDEN") if call == CallKind::View => {
                    return Err(TrackerError::Forbidden(
                        "this view's search is forbidden".into(),
                    ))
                }
                Some("NOT_FOUND") => {}
                _ if v["data"].is_null() => {
                    let m = e["message"].as_str().unwrap_or("GraphQL error");
                    return Err(TrackerError::Invalid(
                        crate::logging::redact(m).chars().take(200).collect(),
                    ));
                }
                _ => {}
            }
        }
        if v["data"].is_null() {
            return Err(TrackerError::Invalid(
                "a GraphQL answer without data".into(),
            ));
        }
        Ok(v["data"].clone())
    }

    /// The answer's `viewer { login }` against the login the tracker was
    /// connected as: `gh` on the host follows whichever account is active
    /// there (`gh auth switch`, another `GH_TOKEN`), and a tracker must not
    /// read `assignee:@me` or write as someone else (w16-6). Passes when
    /// either side is unknown.
    fn check_viewer(&self, data: &Value) -> Result<(), TrackerError> {
        let (Some(now), Some(was)) = (
            data["viewer"]["login"].as_str(),
            self.config.account_id.as_deref(),
        ) else {
            return Ok(());
        };
        if now.eq_ignore_ascii_case(was) {
            Ok(())
        } else {
            Err(TrackerError::Auth(format!(
                "GitHub answers as {now}; this tracker was connected as {was} \
                 (switch the account back, or connect the tracker again)"
            )))
        }
    }

    /// Before a write: the account that would write is the connected one.
    async fn ensure_viewer(&self) -> Result<(), TrackerError> {
        let data = self
            .gql("query { viewer { login } }", json!({}), CallKind::Identity)
            .await?;
        self.check_viewer(&data)
    }

    /// Normalise one issue node.
    pub fn snapshot(&self, n: &Value) -> Option<WorkItemSnapshot> {
        let id = n["id"].as_str()?.to_string();
        let number = n["number"].as_u64()?;
        // Both halves validated by `normalize_repo`, so the URL is built
        // from them rather than taken from the answer (`gh` runs on a
        // fleet host, which controls what comes back).
        let name_with_owner = n["repository"]["nameWithOwner"].as_str()?.trim();
        let repo = normalize_repo(name_with_owner)?;
        let assignees: Vec<String> = n["assignees"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["login"].as_str().map(str::to_string))
            .collect();
        let me = self.config.account_id.as_deref();
        let assignee_id = assignees
            .iter()
            .find(|a| Some(a.as_str()) == me)
            .or(assignees.first())
            .cloned();
        let parent = &n["parent"];
        let (description, description_chars) =
            description_and_len(n["body"].as_str().map(str::trim).unwrap_or_default());
        Some(WorkItemSnapshot {
            external_id: id,
            key: Some(self.key(&repo, number)),
            aliases: Vec::new(),
            title: n["title"].as_str().unwrap_or_default().to_string(),
            // On the tracker's own instance: an enterprise hostname is
            // validated when the tracker is added, never taken from here.
            url: Some(format!(
                "https://{}/{name_with_owner}/issues/{number}",
                self.enterprise
                    .as_ref()
                    .map_or("github.com", |(host, _)| host.as_str())
            )),
            kind: Some(
                n["issueType"]["name"]
                    .as_str()
                    .unwrap_or("Issue")
                    .to_string(),
            ),
            hierarchy_level: None,
            status: status_of(n),
            parent_external_id: parent["id"].as_str().map(str::to_string),
            parent_key: match (
                parent["repository"]["nameWithOwner"].as_str(),
                parent["number"].as_u64(),
            ) {
                (Some(r), Some(k)) => Some(self.key(r, k)),
                _ => None,
            },
            containers: vec![format!("{}{repo}", self.key_prefix())],
            assignees,
            assignee_id,
            iteration: None,
            iteration_active: false,
            // An issue has no due date of its own (its milestone's is the
            // release's, not the issue's).
            due_at: None,
            // No priority or estimate of its own (a project's custom field
            // is the project's, not the issue's).
            priority: None,
            labels: n["labels"]["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l["name"].as_str())
                .map(str::to_string)
                .collect(),
            estimate: None,
            estimate_unit: None,
            // A milestone is GitHub's release: a due date and a closed state.
            versions: n["milestone"]["title"]
                .as_str()
                .map(|t| vec![t.to_string()])
                .unwrap_or_default(),
            updated: n["updatedAt"].as_str().and_then(super::parse_timestamp),
            description,
            description_chars,
        })
    }

    /// `(owner, name, number)` a reference names, when it is an issue of a
    /// repository in scope.
    fn repo_number(&self, r: &ItemRef) -> Option<(String, String, u64)> {
        let (repo, n) = match r {
            ItemRef::RepoNumber { repo, n } => (repo.clone(), *n),
            ItemRef::Key(k) | ItemRef::Url(k) => match self.recognize(k, RefCtx::default()).first()
            {
                Some(ItemRef::RepoNumber { repo, n }) => (repo.clone(), *n),
                _ => return None,
            },
            ItemRef::Id(_) => return None,
        };
        let repo = self.local_repo(&repo)?;
        let (o, name) = repo.split_once('/')?;
        Some((o.to_string(), name.to_string(), n))
    }
}

/// PURE: a GitHub node id fleet may send as a GraphQL variable (`I_kwDO…`,
/// or a legacy base64 id).
fn node_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=' | b'+' | b'/'))
}

/// The comment fields fleet reads, and nothing else.
const COMMENT_FIELDS: &str = "id body url createdAt author { login }";

impl GitHub {
    /// Where this instance shows things: the prefix a comment URL from an
    /// answer must have to be kept.
    fn web_prefix(&self) -> String {
        match &self.enterprise {
            Some((_, h)) => format!("https://{h}/"),
            None => "https://github.com/".to_string(),
        }
    }

    /// Create an issue from a fleet task ([`WriteOp::CreateItem`]): in the
    /// repository of `parent` and then its sub-issue, or in repository
    /// `container` (`owner/repo`, inside this tracker's scope).
    async fn create_issue(
        &self,
        container: Option<&str>,
        parent: Option<&super::CreateParent>,
        title: &str,
        description: &str,
    ) -> Result<WriteOutcome, TrackerError> {
        let (repo_id, parent_id) = match parent {
            Some(p) => {
                let r = match &p.external_id {
                    Some(id) => ItemRef::Id(id.clone()),
                    None => ItemRef::parse(&p.key),
                };
                let id = self
                    .issue_node_id(&r)
                    .await
                    .map_err(TrackerError::not_sent)?;
                let d = self
                    .gql(
                        "query($id: ID!) { viewer { login } node(id: $id) { ... on Issue { id \
                         repository { id } } } }",
                        json!({ "id": id }),
                        CallKind::Other,
                    )
                    .await
                    .map_err(TrackerError::not_sent)?;
                self.check_viewer(&d)?;
                let repo = d["node"]["repository"]["id"]
                    .as_str()
                    .filter(|id| node_id_ok(id))
                    .map(str::to_string)
                    .ok_or(TrackerError::NotFound)?;
                (repo, Some(id))
            }
            None => {
                let repo = container
                    .and_then(|c| {
                        let c = c.trim();
                        // A bare `owner/repo` is on this tracker's instance.
                        let full = if c.matches('/').count() >= 2 {
                            c.to_string()
                        } else {
                            format!("{}{c}", self.key_prefix())
                        };
                        self.in_scope(&full)
                            .then(|| self.local_repo(&full))
                            .flatten()
                    })
                    .ok_or_else(|| {
                        TrackerError::Invalid(
                            "no repository of this tracker to create it in".into(),
                        )
                    })?;
                let (o, name) = repo
                    .split_once('/')
                    .ok_or_else(|| TrackerError::Invalid("not a repository".into()))?;
                let d = self
                    .gql(
                        "query($o: String!, $r: String!) { viewer { login } \
                         repository(owner: $o, name: $r) { id } }",
                        json!({ "o": o, "r": name }),
                        CallKind::Other,
                    )
                    .await
                    .map_err(TrackerError::not_sent)?;
                self.check_viewer(&d)?;
                let id = d["repository"]["id"]
                    .as_str()
                    .filter(|id| node_id_ok(id))
                    .map(str::to_string)
                    .ok_or(TrackerError::NotFound)?;
                (id, None)
            }
        };
        let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let data = self
            .gql(
                "mutation($repo: ID!, $title: String!, $body: String) { createIssue(input: { \
                 repositoryId: $repo, title: $title, body: $body }) { issue { id number url \
                 repository { nameWithOwner } } } }",
                json!({
                    "repo": repo_id,
                    "title": title,
                    "body": Some(description).filter(|d| !d.trim().is_empty()),
                }),
                CallKind::Other,
            )
            .await?;
        let issue = &data["createIssue"]["issue"];
        let id = issue["id"]
            .as_str()
            .filter(|id| node_id_ok(id))
            .map(str::to_string);
        let key = match (
            issue["repository"]["nameWithOwner"]
                .as_str()
                .and_then(normalize_repo),
            issue["number"].as_u64(),
        ) {
            (Some(r), Some(n)) => Some(self.key(&r, n)),
            _ => None,
        };
        let (Some(id), Some(key)) = (id, key) else {
            return Err(TrackerError::Invalid(
                "GitHub created the issue but did not say which one".into(),
            ));
        };
        let prefix = self.web_prefix();
        let url = issue["url"]
            .as_str()
            .filter(|u| u.starts_with(&prefix) && u.len() <= 2048)
            .map(str::to_string);
        if let Some(parent) = parent_id {
            // The issue exists now: a sub-issue link that fails leaves it at
            // the top of its repository rather than failing the create, which
            // would send it again.
            if let Err(e) = self
                .gql(
                    "mutation($p: ID!, $c: ID!) { addSubIssue(input: { issueId: $p, \
                     subIssueId: $c }) { issue { id } } }",
                    json!({ "p": parent, "c": id }),
                    CallKind::Other,
                )
                .await
            {
                tracing::warn!(error = %e.explain(), "[github] issue created; not filed under its parent");
            }
        }
        Ok(WriteOutcome {
            remote_id: Some(id),
            url,
            key: Some(key),
        })
    }

    /// An issue's node id: `r` itself when it is one, else looked up by
    /// repository and number.
    async fn issue_node_id(&self, r: &ItemRef) -> Result<String, TrackerError> {
        if let ItemRef::Id(id) = r {
            return node_id_ok(id)
                .then(|| id.clone())
                .ok_or_else(|| TrackerError::Invalid("not a GitHub node id".into()));
        }
        let Some((o, name, n)) = self.repo_number(r) else {
            return Err(TrackerError::Invalid("not an issue of this tracker".into()));
        };
        let data = self
            .gql(
                "query($o: String!, $r: String!, $n: Int!) { repository(owner: $o, name: $r) \
                 { issue(number: $n) { id } } }",
                json!({ "o": o, "r": name, "n": n }),
                CallKind::Other,
            )
            .await?;
        data["repository"]["issue"]["id"]
            .as_str()
            .filter(|id| node_id_ok(id))
            .map(str::to_string)
            .ok_or(TrackerError::NotFound)
    }
}

impl GitHub {
    /// Close or reopen an issue (CF-6). GitHub has two states: done closes
    /// it (as not planned when dropped on that column), anything else
    /// reopens a closed one. An open issue is "in progress" only through a
    /// linked pull request, which is not a move fleet can make.
    async fn set_status(
        &self,
        key: &str,
        external_id: Option<&str>,
        category: &str,
        name: Option<&str>,
    ) -> Result<WriteOutcome, TrackerError> {
        // GitHub's DUPLICATE reason needs the original issue, which a drop
        // on the column does not name; closing it as completed instead would
        // record the wrong reason (w39-5).
        if category == "done"
            && name.is_some_and(|n| super::same_status_name(n, "Closed as duplicate"))
        {
            return Err(TrackerError::Unsupported(
                "closing as a duplicate needs the original issue: close it on GitHub".into(),
            ));
        }
        let r = match external_id {
            Some(id) => ItemRef::Id(id.to_string()),
            None => ItemRef::parse(key),
        };
        let id = self.issue_node_id(&r).await?;
        let data = self
            .gql(
                "query($id: ID!) { viewer { login } node(id: $id) { ... on Issue { state } } }",
                json!({ "id": id }),
                CallKind::Other,
            )
            .await?;
        self.check_viewer(&data)?;
        let closed = match data["node"]["state"].as_str() {
            Some("CLOSED") => true,
            Some("OPEN") => false,
            _ => return Err(TrackerError::NotFound),
        };
        let (query, vars, answer) = if category == "done" {
            let reason = match name {
                Some(n) if super::same_status_name(n, "Closed as not planned") => "NOT_PLANNED",
                _ => "COMPLETED",
            };
            (
                "mutation($id: ID!, $reason: IssueClosedStateReason) { closeIssue(input: \
                 { issueId: $id, stateReason: $reason }) { issue { id } } }",
                json!({ "id": id, "reason": reason }),
                "closeIssue",
            )
        } else if closed {
            (
                "mutation($id: ID!) { reopenIssue(input: { issueId: $id }) { issue { id } } }",
                json!({ "id": id }),
                "reopenIssue",
            )
        } else {
            return Err(TrackerError::Unsupported(format!(
                "{key} is open, and GitHub has no other status for an open issue: it is in \
                 progress while a pull request is linked to it"
            )));
        };
        let data = self.gql(query, vars, CallKind::Other).await?;
        if data[answer]["issue"].is_null() {
            return Err(TrackerError::Invalid(
                "GitHub did not move the issue".into(),
            ));
        }
        Ok(WriteOutcome::default())
    }
}

/// An issue node's status.
pub fn status_of(n: &Value) -> StatusSnapshot {
    let linked = n["linkedBranches"]["totalCount"].as_u64().unwrap_or(0) > 0
        || n["closedByPullRequestsReferences"]["totalCount"]
            .as_u64()
            .unwrap_or(0)
            > 0;
    match n["state"].as_str() {
        Some("CLOSED") => {
            let (name, resolution) = match n["stateReason"].as_str() {
                Some("NOT_PLANNED") => ("Closed as not planned", "not_planned"),
                Some("DUPLICATE") => ("Closed as duplicate", "duplicate"),
                _ => ("Closed", "completed"),
            };
            StatusSnapshot {
                name: name.into(),
                category: "done".into(),
                resolution: Some(resolution.into()),
            }
        }
        _ if linked => StatusSnapshot {
            name: "Open · linked pull request".into(),
            category: "in_progress".into(),
            resolution: None,
        },
        _ => StatusSnapshot {
            name: "Open".into(),
            category: "todo".into(),
            resolution: None,
        },
    }
}

#[async_trait::async_trait]
impl TrackerProvider for GitHub {
    fn caps(&self) -> Caps {
        Caps {
            query_lang: Some("gql".into()),
            hierarchy: true,
            iterations: false,
            versions: true,
            human_keys: false,
            repo_relative: true,
            multi_container: false,
            incremental: Incremental::Watermark,
            write: true,
            describe: true,
            comments: true,
            attachments: false,
        }
    }

    async fn probe(&self) -> Result<TrackerInfo, TrackerError> {
        let data = self
            .gql("query { viewer { login } }", json!({}), CallKind::Identity)
            .await?;
        let login = data["viewer"]["login"]
            .as_str()
            .ok_or_else(|| TrackerError::Invalid("no viewer in the answer".into()))?;
        if let Some(o) = &self.owner {
            let d = self
                .gql(
                    "query($o: String!) { repositoryOwner(login: $o) { login } }",
                    json!({ "o": o }),
                    CallKind::Other,
                )
                .await?;
            if d["repositoryOwner"].is_null() {
                return Err(TrackerError::Invalid(format!(
                    "GitHub has no user or organisation {o:?} visible to {login}"
                )));
            }
        }
        Ok(TrackerInfo {
            instance_id: Some(match &self.enterprise {
                Some((h, _)) => h.clone(),
                None => "github.com".into(),
            }),
            config: TrackerConfig {
                account_id: Some(login.to_string()),
                display_name: Some(login.to_string()),
                tz: Some("UTC".into()),
                ..Default::default()
            },
        })
    }

    async fn views(&self, _config: &TrackerConfig) -> Result<Vec<ViewDef>, TrackerError> {
        let scope = self.scope_query();
        let q = |rest: &str| {
            ["is:issue assignee:@me", rest, scope.as_str()]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        };
        Ok(vec![
            ViewDef {
                id: "mine".into(),
                label: "My issues".into(),
                query: q("is:open"),
            },
            ViewDef {
                id: "recent".into(),
                label: "Recent".into(),
                query: q(""),
            },
        ])
    }

    async fn list(
        &self,
        view: &ViewDef,
        since: Option<i64>,
        cursor: Option<String>,
    ) -> Result<Page, TrackerError> {
        let since = since.or_else(|| {
            (view.id == "recent")
                .then(|| crate::service::catalog::now_secs() - RECENT_DAYS * 86_400)
        });
        let mut q = view.query.clone();
        if let Some(s) = since {
            q.push_str(&format!(" updated:>={}", super::format_timestamp(s)));
        }
        q.push_str(" sort:updated-desc");
        let query = format!(
            "query($q: String!, $after: String) {{ viewer {{ login }} search(query: $q, type: ISSUE, \
             first: {PAGE_SIZE}, after: $after) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ ...I }} }} }} \
             {ISSUE_FIELDS}"
        );
        let data = self
            .gql(&query, json!({ "q": q, "after": cursor }), CallKind::View)
            .await?;
        self.check_viewer(&data)?;
        let s = &data["search"];
        let next = s["pageInfo"]["endCursor"]
            .as_str()
            .filter(|_| s["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false))
            .map(str::to_string);
        Ok(Page {
            items: s["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| self.snapshot(n))
                .collect(),
            next,
        })
    }

    async fn fetch(&self, refs: &[ItemRef]) -> Result<Vec<Fetched>, TrackerError> {
        let mut out: Vec<Option<WorkItemSnapshot>> = vec![None; refs.len()];
        // By node id.
        let ids: Vec<(usize, &str)> = refs
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r {
                ItemRef::Id(id) => Some((i, id.as_str())),
                _ => None,
            })
            .collect();
        for chunk in ids.chunks(FETCH_MAX) {
            let query =
                format!("query($ids: [ID!]!) {{ nodes(ids: $ids) {{ ...I }} }} {ISSUE_FIELDS}");
            let data = self
                .gql(
                    &query,
                    json!({ "ids": chunk.iter().map(|(_, id)| *id).collect::<Vec<_>>() }),
                    CallKind::Other,
                )
                .await?;
            let nodes = data["nodes"].as_array().cloned().unwrap_or_default();
            for (k, (i, id)) in chunk.iter().enumerate() {
                out[*i] = nodes
                    .get(k)
                    .and_then(|n| self.snapshot(n))
                    .filter(|s| s.external_id == *id);
            }
        }
        // By repository and number (keys, URLs, repo numbers).
        let nums: Vec<(usize, (String, String, u64))> = refs
            .iter()
            .enumerate()
            .filter_map(|(i, r)| self.repo_number(r).map(|t| (i, t)))
            .collect();
        for chunk in nums.chunks(FETCH_MAX) {
            let mut decls = Vec::new();
            let mut fields = Vec::new();
            let mut vars = Map::new();
            for (k, (_, (o, name, n))) in chunk.iter().enumerate() {
                decls.push(format!("$o{k}: String!, $r{k}: String!, $n{k}: Int!"));
                fields.push(format!(
                    "i{k}: repository(owner: $o{k}, name: $r{k}) {{ issue(number: $n{k}) {{ ...I }} }}"
                ));
                vars.insert(format!("o{k}"), json!(o));
                vars.insert(format!("r{k}"), json!(name));
                vars.insert(format!("n{k}"), json!(n));
            }
            let query = format!(
                "query({}) {{ {} }} {ISSUE_FIELDS}",
                decls.join(", "),
                fields.join(" ")
            );
            let data = self
                .gql(&query, Value::Object(vars), CallKind::Other)
                .await?;
            for (k, (i, (o, name, n))) in chunk.iter().enumerate() {
                out[*i] = self.snapshot(&data[format!("i{k}")]["issue"]).map(|mut s| {
                    // Answered from another repository or number: transferred.
                    let asked = self.key(&format!("{o}/{name}"), *n);
                    if s.key.as_deref() != Some(asked.as_str()) && !s.aliases.contains(&asked) {
                        s.aliases.push(asked);
                    }
                    s
                });
            }
        }
        Ok(refs
            .iter()
            .zip(out)
            .map(|(r, s)| match s {
                Some(s) => Fetched::Found(Box::new(s)),
                None => Fetched::Unavailable {
                    reference: r.reference(),
                    reason: NOT_FOUND_OR_NO_PERMISSION.into(),
                },
            })
            .collect())
    }

    fn recognize(&self, text: &str, ctx: RefCtx<'_>) -> Vec<ItemRef> {
        use crate::service::work::recognize::{recognize, RecognizeCtx, TrackerHost};
        let rctx = RecognizeCtx {
            repo: ctx
                .repo
                .and_then(|r| crate::store::split_github_repo(r.trim()).map(|_| r.trim()))
                .map(str::to_ascii_lowercase),
            // An enterprise tracker recognises its own host's URLs and
            // `host/owner/repo#n`; nothing else ever names one of its items.
            trackers: self
                .enterprise
                .iter()
                .map(|(_, h)| TrackerHost {
                    id: 0,
                    host: h.clone(),
                    provider: "github".into(),
                })
                .collect(),
            ..Default::default()
        };
        let mut out = Vec::new();
        for m in recognize(text, &rctx) {
            if m.provider.as_deref() != Some("github") {
                continue;
            }
            let Some((repo, n)) = m.key.rsplit_once('#') else {
                continue;
            };
            let (Some(local), Ok(n)) = (self.local_repo(repo), n.parse::<u64>()) else {
                continue;
            };
            if !self.in_scope(repo) {
                continue;
            }
            let r = ItemRef::RepoNumber {
                repo: format!("{}{local}", self.key_prefix()),
                n,
            };
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out
    }

    async fn describe(&self, r: &ItemRef) -> Result<Option<FullDescription>, TrackerError> {
        // The same node fetched by `fetch` — by node id, or by repository and
        // number — but its `body` read straight off the GraphQL answer,
        // never through `snapshot` (which cuts it at DESCRIPTION_MAX_CHARS).
        let node = if let ItemRef::Id(id) = r {
            let query =
                format!("query($ids: [ID!]!) {{ nodes(ids: $ids) {{ ...I }} }} {ISSUE_FIELDS}");
            let data = self
                .gql(&query, json!({ "ids": [id] }), CallKind::Other)
                .await?;
            data["nodes"].get(0).cloned().unwrap_or(Value::Null)
        } else if let Some((o, name, n)) = self.repo_number(r) {
            let query = format!(
                "query($o: String!, $r: String!, $n: Int!) {{ repository(owner: $o, name: $r) \
                 {{ issue(number: $n) {{ ...I }} }} }} {ISSUE_FIELDS}"
            );
            let data = self
                .gql(
                    &query,
                    json!({ "o": o, "r": name, "n": n }),
                    CallKind::Other,
                )
                .await?;
            data["repository"]["issue"].clone()
        } else {
            return Ok(None);
        };
        Ok(node["body"]
            .as_str()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .map(FullDescription::capped))
    }

    async fn comments(
        &self,
        r: &ItemRef,
        limit: usize,
    ) -> Result<Vec<TrackerComment>, TrackerError> {
        let limit = limit.clamp(1, super::TRACKER_COMMENTS_MAX);
        let conn = if let ItemRef::Id(id) = r {
            if !node_id_ok(id) {
                return Err(TrackerError::Invalid("not a GitHub node id".into()));
            }
            let data = self
                .gql(
                    &format!(
                        "query($id: ID!) {{ node(id: $id) {{ ... on Issue {{ \
                         comments(last: {limit}) {{ nodes {{ {COMMENT_FIELDS} }} }} }} }} }}"
                    ),
                    json!({ "id": id }),
                    CallKind::Other,
                )
                .await?;
            data["node"]["comments"].clone()
        } else if let Some((o, name, n)) = self.repo_number(r) {
            let data = self
                .gql(
                    &format!(
                        "query($o: String!, $r: String!, $n: Int!) {{ repository(owner: $o, \
                         name: $r) {{ issue(number: $n) {{ comments(last: {limit}) {{ nodes \
                         {{ {COMMENT_FIELDS} }} }} }} }} }}"
                    ),
                    json!({ "o": o, "r": name, "n": n }),
                    CallKind::Other,
                )
                .await?;
            data["repository"]["issue"]["comments"].clone()
        } else {
            return Err(TrackerError::Invalid("not an issue of this tracker".into()));
        };
        if conn.is_null() {
            return Err(TrackerError::NotFound);
        }
        let prefix = self.web_prefix();
        let out = conn["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                TrackerComment::from_parts(
                    c["id"].as_str()?,
                    c["author"]["login"].as_str().unwrap_or("ghost"),
                    c["body"].as_str().unwrap_or_default(),
                    c["createdAt"].as_str()?,
                    c["url"].as_str(),
                    &prefix,
                )
            })
            .collect();
        Ok(super::newest_comments(out, limit))
    }

    async fn write(&self, op: &WriteOp) -> Result<WriteOutcome, TrackerError> {
        if let WriteOp::CreateItem {
            container,
            parent,
            title,
            description,
        } = op
        {
            return self
                .create_issue(container.as_deref(), parent.as_ref(), title, description)
                .await;
        }
        if let WriteOp::SetStatus {
            key,
            external_id,
            category,
            name,
        } = op
        {
            return self
                .set_status(key, external_id.as_deref(), category, name.as_deref())
                .await;
        }
        let WriteOp::Comment {
            key,
            external_id,
            body,
        } = op
        else {
            return Err(TrackerError::Refused(
                "GitHub takes comments, new issues and status moves only from fleet".into(),
            ));
        };
        let r = match external_id {
            Some(id) => ItemRef::Id(id.clone()),
            None => ItemRef::parse(key),
        };
        // Nothing was sent yet: a comment under another account is one
        // that does not go.
        if self.config.account_id.is_some() {
            self.ensure_viewer().await.map_err(TrackerError::not_sent)?;
        }
        let subject = self
            .issue_node_id(&r)
            .await
            .map_err(TrackerError::not_sent)?;
        let data = self
            .gql(
                "mutation($id: ID!, $body: String!) { addComment(input: { subjectId: $id, \
                 body: $body }) { commentEdge { node { id url } } } }",
                json!({ "id": subject, "body": body }),
                CallKind::Other,
            )
            .await?;
        let node = &data["addComment"]["commentEdge"]["node"];
        if node.is_null() {
            return Err(TrackerError::Invalid(
                "GitHub did not add the comment".into(),
            ));
        }
        let prefix = self.web_prefix();
        Ok(WriteOutcome {
            remote_id: node["id"]
                .as_str()
                .filter(|id| node_id_ok(id))
                .map(str::to_string),
            url: node["url"]
                .as_str()
                .filter(|u| u.starts_with(&prefix) && u.len() <= 2048)
                .map(str::to_string),
            key: None,
        })
    }
}

/// PURE (w39-1): the refusal a GraphQL mutation answer carries: an error
/// (not RATE_LIMITED, which `gql` waits out) whose root field came back
/// null. `FORBIDDEN` is [`TrackerError::Forbidden`], anything else
/// [`TrackerError::Invalid`], each with GitHub's redacted reason.
pub(crate) fn mutation_refusal(v: &Value) -> Option<TrackerError> {
    let data = &v["data"];
    v["errors"].as_array()?.iter().find_map(|e| {
        let kind = e["type"].as_str().unwrap_or("");
        if kind == "RATE_LIMITED" {
            return None;
        }
        let root_null = match e["path"][0].as_str() {
            Some(field) => data.get(field).is_none_or(Value::is_null),
            None => data
                .as_object()
                .is_some_and(|o| o.values().any(Value::is_null)),
        };
        if !root_null || data.is_null() {
            return None;
        }
        let m: String = crate::logging::redact(e["message"].as_str().unwrap_or("no reason given"))
            .chars()
            .take(200)
            .collect();
        Some(if kind == "FORBIDDEN" {
            TrackerError::Forbidden(format!("GitHub refused: {m}"))
        } else {
            TrackerError::Invalid(format!("GitHub refused: {m}"))
        })
    })
}

#[cfg(test)]
#[path = "tests_github.rs"]
mod tests;
