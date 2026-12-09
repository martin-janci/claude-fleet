//! Tracker providers (work graph M3, design §0.4): the trait every tracker
//! adapter implements, the normalised snapshot it produces, and the errors it
//! maps its HTTP answers onto. Jira Cloud is [`jira`]; the sync tick that
//! drives a provider is [`sync`]; the admin surface (`work_admin`) is
//! [`admin`].
//!
//! Trackers **enrich and never gate**: every function here is reached only
//! from the sync tick, `work_admin`'s `test`, or a `work { lookup }` that
//! falls through the cache. Nothing in M1/M2 waits on a tracker.

pub mod admin;
pub mod asana;
#[cfg(test)]
pub mod conformance;
pub mod github;
pub mod infer;
pub mod jira;
pub mod jira_common;
pub mod jira_dc;
pub mod linear;
pub mod sync;
#[cfg(test)]
#[path = "tests_comments.rs"]
mod tests_comments;
#[cfg(test)]
#[path = "tests_e2e_override.rs"]
mod tests_e2e_override;
#[cfg(test)]
#[path = "tests_isolation_providers.rs"]
mod tests_isolation_providers;
#[cfg(test)]
#[path = "tests_shared_key.rs"]
mod tests_shared_key;
#[cfg(test)]
#[path = "tests_status.rs"]
mod tests_status;
pub mod tickets;
pub mod write_back;

use crate::net::https::{DirectTransport, HostPolicy, HttpTransport};
use crate::store::{TrackerConfig, TrackerCredential, TrackerRow};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// How a provider reads only what changed (M6.0).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Incremental {
    /// A time watermark per view (`updated >= since`), minus an overlap.
    #[default]
    Watermark,
    /// An opaque per-view sync token ([`TrackerProvider::changes`]); an
    /// expired token means one whole listing (Asana's events API).
    SyncToken,
    /// Every pass lists every view whole.
    None,
}

/// What a provider can do; the UI degrades on what is missing (M6.0).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    /// `jql` (Jira), `gql` (Linear, GitHub), `search`, or none.
    #[serde(default)]
    pub query_lang: Option<String>,
    /// Items have parents (epics, sub-issues, subtasks).
    #[serde(default)]
    pub hierarchy: bool,
    /// Sprints / cycles.
    #[serde(default)]
    pub iterations: bool,
    /// Items have human keys (`ABC-123`) with prefixes the probe learns;
    /// without them, detection is by URL (and repo-relative `#n`) only.
    #[serde(default)]
    pub human_keys: bool,
    /// A bare `#123` names an item of the session's own `owner/repo`.
    #[serde(default)]
    pub repo_relative: bool,
    /// One item can sit in several containers (Asana projects).
    #[serde(default)]
    pub multi_container: bool,
    #[serde(default)]
    pub incremental: Incremental,
    /// Release-like containers with a target date (Jira `fixVersions`, a
    /// GitHub milestone, a Linear project milestone) — design 2026-09-28
    /// §4. Without it a native release still works; it simply cannot adopt
    /// one, and nothing offers "adopt from tracker".
    #[serde(default)]
    pub versions: bool,
    /// The provider implements [`TrackerProvider::write`] for some op: the
    /// sync pass drains its outbox. Which ops is the provider's own (a PR
    /// remote link is Jira's alone; a comment, every provider's).
    #[serde(default)]
    pub write: bool,
    /// The provider can serve one item's WHOLE description on demand
    /// (`work { action: describe }`). Without it the UI and an agent are
    /// pointed at the ticket instead.
    #[serde(default)]
    pub describe: bool,
    /// The provider reads an item's comments on demand
    /// ([`TrackerProvider::comments`], `work { action: tracker_comments }`)
    /// and posts one ([`WriteOp::Comment`]).
    #[serde(default)]
    pub comments: bool,
    /// The provider lists an item's attachments on demand
    /// ([`TrackerProvider::attachments`]): the task page's Comments tab and
    /// a start's brief name them with their links.
    #[serde(default)]
    pub attachments: bool,
}

/// Most attachments one read answers with.
pub const TRACKER_ATTACHMENTS_MAX: usize = 50;
/// Longest attachment name kept, in characters.
pub const TRACKER_ATTACHMENT_NAME_MAX_CHARS: usize = 200;

/// One file attached to a ticket, as the tracker lists it. Third-party
/// text: `name` is flattened and capped, and `url` is kept only when it is a
/// plain `https` link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerAttachment {
    /// The tracker's own id for it.
    pub id: String,
    pub name: String,
    /// Where the tracker opens it (behind the tracker's own sign-in).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Bytes, when the tracker says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Unix seconds, when the tracker says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

impl TrackerAttachment {
    /// An attachment from an answer's fields, capped and checked: `None`
    /// for an id that is empty, long or not printable, or an empty name.
    pub fn from_parts(
        id: &str,
        name: &str,
        url: Option<&str>,
        size: Option<u64>,
        created: Option<&str>,
    ) -> Option<TrackerAttachment> {
        let id = id.trim();
        if id.is_empty()
            || id.len() > 200
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=' | b':'))
        {
            return None;
        }
        let name: String = name
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(TRACKER_ATTACHMENT_NAME_MAX_CHARS)
            .collect();
        if name.is_empty() {
            return None;
        }
        let url = url
            .map(str::trim)
            .filter(|u| {
                u.starts_with("https://")
                    && u.len() <= 2048
                    && !u.chars().any(|c| c.is_control() || c.is_whitespace())
            })
            .map(str::to_string);
        Some(TrackerAttachment {
            id: id.to_string(),
            name,
            url,
            size,
            created_at: created.and_then(parse_timestamp),
        })
    }
}

/// Most tracker comments one read answers with: the newest.
pub const TRACKER_COMMENTS_MAX: usize = 50;
/// Longest tracker comment body kept, in characters.
pub const TRACKER_COMMENT_MAX_CHARS: usize = 8000;
/// Longest tracker comment author name kept, in characters.
pub const TRACKER_COMMENT_AUTHOR_MAX_CHARS: usize = 120;

/// One comment as the tracker holds it, normalised. Third-party text: the
/// service fences `body` for an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerComment {
    /// The tracker's own id for it.
    pub id: String,
    /// Its author's display name at the tracker.
    pub author: String,
    /// Plain text (Jira's ADF flattened), at most
    /// [`TRACKER_COMMENT_MAX_CHARS`].
    pub body: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Where the tracker shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl TrackerComment {
    /// A comment from an answer's fields, capped and checked: `None` for an
    /// id that is empty, long or not printable, or a time that does not
    /// parse. A URL is kept only under `url_prefix` (the tracker's own
    /// site), whatever the answer says.
    pub fn from_parts(
        id: &str,
        author: &str,
        body: &str,
        created: &str,
        url: Option<&str>,
        url_prefix: &str,
    ) -> Option<TrackerComment> {
        let id = id.trim();
        if id.is_empty()
            || id.len() > 200
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=' | b':'))
        {
            return None;
        }
        let created_at = parse_timestamp(created)?;
        let author: String = author
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(TRACKER_COMMENT_AUTHOR_MAX_CHARS)
            .collect();
        let url = url
            .map(str::trim)
            .filter(|u| {
                !url_prefix.is_empty()
                    && u.starts_with(url_prefix)
                    && u.len() <= 2048
                    && !u.chars().any(|c| c.is_control() || c.is_whitespace())
            })
            .map(str::to_string);
        Some(TrackerComment {
            id: id.to_string(),
            author: if author.is_empty() {
                "Someone".into()
            } else {
                author
            },
            body: body
                .trim()
                .chars()
                .take(TRACKER_COMMENT_MAX_CHARS)
                .collect(),
            created_at,
            url,
        })
    }
}

/// PURE: the newest `limit` of `comments`, oldest first.
pub fn newest_comments(mut comments: Vec<TrackerComment>, limit: usize) -> Vec<TrackerComment> {
    comments.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let cut = comments.len().saturating_sub(limit);
    comments.split_off(cut)
}

/// What a write left at the tracker, when it says: the id and the URL of
/// what was written (a comment's, a created ticket's). A PR remote link
/// needs neither.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteOutcome {
    pub remote_id: Option<String>,
    pub url: Option<String>,
    /// A created ticket's key as the tracker names it (`ENG-123`,
    /// `asana:<gid>`): what the promoted fleet task is keyed by after.
    pub key: Option<String>,
}

/// What a probe learned: the site's instance id and the config to store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackerInfo {
    pub instance_id: Option<String>,
    pub config: TrackerConfig,
}

/// One query a sync runs (a built-in or a favourite filter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewDef {
    pub id: String,
    pub label: String,
    pub query: String,
}

/// An item's status, normalised.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    /// The tracker's own name ("In Review").
    pub name: String,
    /// todo | in_progress | done.
    pub category: String,
    /// completed | not_planned | duplicate, once resolved.
    #[serde(default)]
    pub resolution: Option<String>,
}

/// One tracker item, normalised (review §1, C24–C28). Identity is
/// `external_id`; everything else is an attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkItemSnapshot {
    pub external_id: String,
    pub key: Option<String>,
    /// Former keys, when the tracker says (or a by-key fetch reveals) the
    /// item moved.
    pub aliases: Vec<String>,
    pub title: String,
    pub url: Option<String>,
    pub kind: Option<String>,
    pub hierarchy_level: Option<i64>,
    pub status: StatusSnapshot,
    pub parent_external_id: Option<String>,
    pub parent_key: Option<String>,
    /// The project key(s) the item lives in.
    pub containers: Vec<String>,
    /// Display names.
    pub assignees: Vec<String>,
    /// The assignee's account id, for the local `mine` view.
    pub assignee_id: Option<String>,
    /// The current sprint's name.
    pub iteration: Option<String>,
    /// The sprint named in `iteration` is active.
    pub iteration_active: bool,
    /// The versions the item is planned into, by name (`Caps.versions`).
    pub versions: Vec<String>,
    /// The due date, `YYYY-MM-DD` (Jira `duedate`); `None` where the
    /// tracker has none or the adapter does not read it.
    pub due_at: Option<String>,
    /// `urgent | high | medium | low`, normalised from the tracker's own
    /// scale (Jira's priority name, Linear's 1-4); `None` where it has none.
    pub priority: Option<String>,
    /// Label names, in the tracker's order (Jira `labels`, GitHub and
    /// Linear labels, Asana tags).
    pub labels: Vec<String>,
    /// The estimate, in `estimate_unit`: story points (Linear, a Jira
    /// story-points field) or hours (Jira's original time estimate).
    pub estimate: Option<crate::store::Estimate>,
    /// `points | hours`.
    pub estimate_unit: Option<String>,
    /// The tracker's `updated`, unix seconds.
    pub updated: Option<i64>,
    /// The first [`DESCRIPTION_MAX_CHARS`] of the description as plain text.
    /// Third-party text: anything that reaches an agent goes through
    /// `mark_untrusted`.
    pub description: Option<String>,
    /// How many characters the description has AT THE TRACKER, before
    /// [`DESCRIPTION_MAX_CHARS`]. `None` when the adapter does not report it.
    /// Read only to say that text was cut — never to widen a cap.
    pub description_chars: Option<i64>,
}

/// Longest description excerpt kept (plan: the first 2k chars).
pub const DESCRIPTION_MAX_CHARS: usize = 2000;

/// Longest full description `describe` returns. Deliberately far above
/// [`DESCRIPTION_MAX_CHARS`]: this text never enters a sync frame, a session
/// row or the phone projection, so it costs no replay-ring pressure.
pub const DESCRIBE_MAX_CHARS: usize = 32_000;

/// `describe`'s answer: the whole description, capped at
/// [`DESCRIBE_MAX_CHARS`], with its length AT THE TRACKER. `chars` is at
/// least `text`'s own length; above it exactly when fleet's cap cut the
/// text, which is what lets a reader say "shown N of M" rather than serve a
/// cut body as the whole requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullDescription {
    pub text: String,
    pub chars: i64,
}

impl FullDescription {
    /// A plain-text body cut at [`DESCRIBE_MAX_CHARS`], its true length kept.
    pub fn capped(text: &str) -> FullDescription {
        FullDescription {
            text: text.chars().take(DESCRIBE_MAX_CHARS).collect(),
            chars: text.chars().count() as i64,
        }
    }
}

/// The description as plain text, capped at [`DESCRIPTION_MAX_CHARS`], with
/// its length AT THE TRACKER — what a later reader needs to say that text
/// was cut.
pub(super) fn description_and_len(text: &str) -> (Option<String>, Option<i64>) {
    let full = text.chars().count() as i64;
    if full == 0 {
        return (None, None);
    }
    (
        Some(text.chars().take(DESCRIPTION_MAX_CHARS).collect()),
        Some(full),
    )
}

/// A by-id fetch's answer for one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Found(Box<WorkItemSnapshot>),
    /// Deleted, or no longer visible to the API user — a tracker cannot
    /// tell the two apart (C25), so neither may fleet.
    Unavailable {
        reference: String,
        reason: String,
    },
}

/// `Unavailable.reason` for a 404 or an id missing from a bulk answer.
pub const NOT_FOUND_OR_NO_PERMISSION: &str = "not_found_or_no_permission";

/// A reference to an item recognised in text (or stored on a link).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ItemRef {
    /// The tracker's own id (`external_id`).
    Id(String),
    /// A human key (`ABC-123`), or the canonical reference of a provider
    /// without human keys (`owner/repo#42`, `asana:<gid>`).
    Key(String),
    /// An issue number in a repository (`owner/repo`, lower case).
    RepoNumber { repo: String, n: u64 },
    /// An item's web URL, as pasted.
    Url(String),
}

impl ItemRef {
    /// The canonical text of the reference: what `Fetched::Unavailable`
    /// carries back and what a link's `ref_key` holds.
    pub fn reference(&self) -> String {
        match self {
            ItemRef::Id(s) | ItemRef::Key(s) | ItemRef::Url(s) => s.clone(),
            ItemRef::RepoNumber { repo, n } => format!("{repo}#{n}"),
        }
    }

    /// A stored reference (`ref_key`, a lookup's text) as an [`ItemRef`]:
    /// `owner/repo#n` is a repo number, a URL is a URL, anything else a key.
    pub fn parse(r: &str) -> ItemRef {
        let r = r.trim();
        if r.starts_with("https://") || r.starts_with("http://") {
            return ItemRef::Url(r.to_string());
        }
        if let Some((repo, n)) = r.rsplit_once('#') {
            if repo.contains('/') {
                if let Ok(n) = n.parse::<u64>() {
                    return ItemRef::RepoNumber {
                        repo: repo.to_ascii_lowercase(),
                        n,
                    };
                }
            }
        }
        ItemRef::Key(r.to_string())
    }
}

/// What recognition knows besides the text (M6.0).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefCtx<'a> {
    /// The session's GitHub `owner/repo`, for a bare `#123`.
    pub repo: Option<&'a str>,
}

/// What [`TrackerProvider::changes`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// Items that changed since the mark (already normalised).
    pub items: Vec<WorkItemSnapshot>,
    /// The mark to pass next time (opaque, per provider).
    pub mark: Option<String>,
    /// The mark was missing or had expired: the caller lists the view
    /// whole once, then continues from `mark`.
    pub expired: bool,
}

/// One page of a view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub items: Vec<WorkItemSnapshot>,
    /// Opaque; never persisted (C23).
    pub next: Option<String>,
}

/// Why a provider call failed, and what it means for the tracker's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackerError {
    /// 401, or a 403 on the identity call: the credential is wrong or
    /// expired (Atlassian API tokens expire within a year).
    Auth(String),
    /// Atlassian wants a browser login first (`X-Seraph-LoginReason:
    /// AUTHENTICATION_DENIED`).
    Captcha,
    /// 429 (or 503 with `Retry-After`).
    RateLimited { retry_after_secs: Option<u64> },
    /// Network: DNS, TCP, TLS, timeout.
    Unreachable(String),
    /// A 403 on one query: that view is disabled, the tracker stays ok.
    Forbidden(String),
    /// 404.
    NotFound,
    /// Refused before sending (a host outside the fence, plaintext).
    Refused(String),
    /// An answer fleet could not use (bad JSON, a redirect, a 5xx).
    Invalid(String),
    /// No credential is set, or the reference cannot be read.
    Unconfigured,
    /// The tracker has no way to do what was asked (a workflow with no
    /// transition to that status, a board with no such section). Nothing
    /// was sent that changed anything; the sentence is for the person.
    Unsupported(String),
}

/// What [`TrackerError::not_sent`] puts before the transport's message.
const NOT_SENT_PREFIX: &str = "before sending: ";

impl TrackerError {
    /// Whether a write that failed with this may still have landed at the
    /// tracker (w07-1): the request went out and its answer was lost (it
    /// timed out, the body was cut off, the read failed, curl got no
    /// reply). A write that is not idempotent (a new ticket, a comment) is
    /// not sent again after one, or the tracker gets two.
    pub fn maybe_delivered(&self) -> bool {
        let TrackerError::Unreachable(m) = self else {
            return false;
        };
        m == TIMED_OUT
            || m.starts_with(crate::net::https::TRUNCATED)
            || m.starts_with("read from ")
            || (m.starts_with("curl on ") && (m.contains("(exit 52)") || m.contains("(exit 56)")))
    }

    /// The status of a 5xx answer (`Invalid("HTTP 5xx")`, as `check_http`
    /// and Jira's `check` word it), which may be a passing outage (w32-1).
    pub fn server_status(&self) -> Option<u16> {
        let TrackerError::Invalid(m) = self else {
            return None;
        };
        m.strip_prefix("HTTP ")
            .and_then(|n| n.parse::<u16>().ok())
            .filter(|s| (500..=599).contains(s))
    }

    /// This error as one of a read that comes BEFORE a write is sent
    /// (Jira's `createmeta`, Linear's team lookup, GitHub's node id): a
    /// timeout or a cut answer there is not "the write may have landed",
    /// nothing was sent yet, so [`Self::maybe_delivered`] must not match and
    /// the drain backs off and retries (w16-2).
    pub fn not_sent(self) -> Self {
        match self {
            TrackerError::Unreachable(m) => {
                TrackerError::Unreachable(format!("{NOT_SENT_PREFIX}{m}"))
            }
            e => e,
        }
    }

    /// The same error naming the call it came from (`createmeta for PD`),
    /// where a sentence carries a detail; the other kinds are unchanged.
    pub fn during(self, call: &str) -> Self {
        match self {
            TrackerError::Invalid(m) => TrackerError::Invalid(format!("{call}: {m}")),
            TrackerError::Forbidden(m) => TrackerError::Forbidden(format!("{call}: {m}")),
            e => e,
        }
    }

    /// The `trackers.state` this error leaves the tracker in; `None` when
    /// the tracker's state is unaffected (one view, one item, a bad page).
    pub fn state(&self) -> Option<&'static str> {
        match self {
            TrackerError::Auth(_) => Some("auth_failed"),
            TrackerError::Captcha => Some("captcha"),
            TrackerError::RateLimited { .. } => Some("rate_limited"),
            TrackerError::Unreachable(_) => Some("unreachable"),
            TrackerError::Unconfigured => Some("unconfigured"),
            TrackerError::Refused(_) => Some("unreachable"),
            TrackerError::Forbidden(_)
            | TrackerError::NotFound
            | TrackerError::Invalid(_)
            | TrackerError::Unsupported(_) => None,
        }
    }

    /// A sentence for `last_error` and the UI.
    pub fn explain(&self) -> String {
        match self {
            TrackerError::Auth(m) => format!(
                "the tracker refused the credential ({m}); set a new one, then test again \
                 (an Atlassian API token expires within a year; a GitHub tracker uses the \
                 host's gh login: run gh auth login there)"
            ),
            TrackerError::Captcha => "Atlassian wants a browser login first (CAPTCHA); log in \
                 to the site in a browser, then test again"
                .into(),
            TrackerError::RateLimited { retry_after_secs } => match retry_after_secs {
                Some(s) => format!("rate-limited by the tracker; retrying after {s}s"),
                None => "rate-limited by the tracker; backing off".into(),
            },
            TrackerError::Unreachable(m) => format!("the tracker could not be reached: {m}"),
            TrackerError::Forbidden(m) => format!("not permitted: {m}"),
            TrackerError::NotFound => "not found, or not visible to this account".into(),
            TrackerError::Refused(m) => format!("refused: {m}"),
            TrackerError::Invalid(m) => format!("unexpected answer from the tracker: {m}"),
            TrackerError::Unconfigured => {
                "no credential is set (or its env:/file: reference cannot be read)".into()
            }
            TrackerError::Unsupported(m) => m.clone(),
        }
    }

    /// As an [`IpcError`](crate::ipc_error::IpcError) for a live call.
    pub fn to_ipc(&self) -> crate::ipc_error::IpcError {
        use crate::ipc_error::{codes, IpcError};
        let code = match self {
            TrackerError::NotFound => codes::E_NOTFOUND,
            TrackerError::Forbidden(_) => codes::E_FORBIDDEN,
            TrackerError::Unsupported(_) => codes::E_UNSUPPORTED,
            _ => codes::E_TRACKER,
        };
        let mut e = IpcError::new(code, crate::logging::redact(&self.explain()).into_owned());
        if let Some(state) = self.state() {
            e = e.with_details(serde_json::json!({ "state": state }));
        }
        e
    }
}

/// The provider trait (design §0.4). Async methods are one HTTP exchange or
/// a short fixed sequence of them; the paging loop and every decision about
/// what to store live in [`sync`].
#[async_trait::async_trait]
pub trait TrackerProvider: Send + Sync {
    fn caps(&self) -> Caps;
    /// Who am I, which site is this, which keys and sprints does it have.
    async fn probe(&self) -> Result<TrackerInfo, TrackerError>;
    /// The views a sync runs, given what the probe learned.
    async fn views(&self, config: &TrackerConfig) -> Result<Vec<ViewDef>, TrackerError>;
    /// One page of `view`, restricted to items updated since `since` (unix
    /// seconds, already including any overlap) when given.
    async fn list(
        &self,
        view: &ViewDef,
        since: Option<i64>,
        cursor: Option<String>,
    ) -> Result<Page, TrackerError>;
    /// Items by id or key; every reference gets an answer.
    async fn fetch(&self, refs: &[ItemRef]) -> Result<Vec<Fetched>, TrackerError>;
    /// Item references in free text: this site's URLs, keys with a known
    /// prefix, and (where `caps.repo_relative`) a bare `#n` of `ctx.repo`.
    fn recognize(&self, text: &str, ctx: RefCtx<'_>) -> Vec<ItemRef>;
    /// What changed in `view` since `mark`, for a provider whose
    /// `caps.incremental` is [`Incremental::SyncToken`]. The default says
    /// the view has no token, so the caller lists it whole.
    async fn changes(&self, _view: &ViewDef, _mark: Option<&str>) -> Result<Changes, TrackerError> {
        Ok(Changes {
            expired: true,
            ..Default::default()
        })
    }
    /// Write `op` to the tracker (work graph M13.4e, decision D3 / D29).
    /// Only a provider whose `caps.write` is true implements it; the default
    /// refuses, so a write can never reach a read-only provider, and an op a
    /// provider does not take is refused the same way.
    async fn write(&self, _op: &WriteOp) -> Result<WriteOutcome, TrackerError> {
        Err(TrackerError::Refused(
            "this tracker does not accept writes".into(),
        ))
    }
    /// One item's full description, uncapped by [`DESCRIPTION_MAX_CHARS`]
    /// and capped by [`DESCRIBE_MAX_CHARS`], with its true length (see
    /// [`FullDescription`]). `None` means this provider does not serve one;
    /// the default says so for every adapter that has not implemented it.
    /// The issues `jql` matches (at most `max`), each with its description
    /// and newest comments as plain text, for the support agent's poll
    /// (`service::agents::support`). Only Jira Cloud answers; the default
    /// refuses.
    async fn issue_threads(
        &self,
        _jql: &str,
        _max: usize,
    ) -> Result<Vec<IssueThread>, TrackerError> {
        Err(TrackerError::Refused(
            "this tracker does not list issues with their comments".into(),
        ))
    }
    async fn describe(&self, _r: &ItemRef) -> Result<Option<FullDescription>, TrackerError> {
        Ok(None)
    }
    /// One item's comments, the newest `limit` (at most
    /// [`TRACKER_COMMENTS_MAX`]), oldest first. Only a provider whose
    /// `caps.comments` is true implements it; the default refuses.
    async fn comments(
        &self,
        _r: &ItemRef,
        _limit: usize,
    ) -> Result<Vec<TrackerComment>, TrackerError> {
        Err(TrackerError::Refused(
            "this tracker does not serve comments".into(),
        ))
    }
    /// One item's attachments, at most `limit` (at most
    /// [`TRACKER_ATTACHMENTS_MAX`]), oldest first. Only a provider whose
    /// `caps.attachments` is true implements it; the default refuses.
    async fn attachments(
        &self,
        _r: &ItemRef,
        _limit: usize,
    ) -> Result<Vec<TrackerAttachment>, TrackerError> {
        Err(TrackerError::Refused(
            "this tracker does not list attachments".into(),
        ))
    }
}

/// A write fleet may make to a tracker (work graph M13.4e).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOp {
    /// Add `url` to item `key` as a remote link titled `title`, idempotent
    /// by a global id derived from the URL. Jira only.
    PrRemoteLink {
        key: String,
        url: String,
        title: String,
    },
    /// Post `body` (plain text) as a comment on the item: `key` is its key
    /// (or reference), `external_id` its tracker id where the provider
    /// addresses an item by it (GitHub, Linear, Asana). Not idempotent at
    /// the tracker: the outbox sends it once.
    Comment {
        key: String,
        external_id: Option<String>,
        body: String,
    },
    /// Post a formatted comment on Jira issue `key`: `adf` to Jira Cloud,
    /// `wiki` (the same text as wiki markup) to Jira Data Center. Jira
    /// only; the support agent's (`service::agents::support`).
    RichComment {
        key: String,
        adf: serde_json::Value,
        wiki: String,
    },
    /// Create an issue of `issue_type` in `project`; the outcome's
    /// `remote_id` is its key. The description is `adf` on Cloud, `wiki` on
    /// Data Center. Jira only.
    CreateIssue {
        project: String,
        issue_type: String,
        summary: String,
        adf: serde_json::Value,
        wiki: String,
        labels: Vec<String>,
    },
    /// Link two issues: `inward` `link_type` `outward` (a `Causes` link:
    /// the bug causes the ticket). Jira only.
    LinkIssues {
        link_type: String,
        inward: String,
        outward: String,
    },
    /// Create a ticket from a fleet task (owner decision 2026-10-11:
    /// promoting a local task to a tracked one). Under `parent` — a ticket
    /// of this tracker — it is that ticket's subtask; otherwise it goes into
    /// `container` (a Jira project key, an Asana project gid or none for
    /// the Asana workspace, a Linear team key, a GitHub `owner/repo`).
    /// `description` is plain text. Not idempotent at the tracker: the
    /// outbox sends it once. Every provider in [`CREATE_PROVIDERS`].
    CreateItem {
        container: Option<String>,
        parent: Option<CreateParent>,
        title: String,
        description: String,
    },
    /// Move the item to another status (owner decision 2026-10-12, CF-6):
    /// a Jira transition, a Linear workflow state, an Asana section or its
    /// completed flag, a GitHub issue closed or reopened. `key` and
    /// `external_id` address it as [`Self::Comment`]'s do. `category` is
    /// fleet's (`todo | in_progress | done`); `name` is the tracker's own
    /// name for the column the card was dropped on, when it has one — the
    /// status of that name is preferred, else the first one of `category`.
    /// A tracker with no such move answers [`TrackerError::Unsupported`].
    /// Every provider.
    SetStatus {
        key: String,
        external_id: Option<String>,
        category: String,
        name: Option<String>,
    },
}

/// PURE: two status names are one (a column's label against a tracker's
/// status): case and spacing aside, as the Board's own `laneKey` reads them.
pub fn same_status_name(a: &str, b: &str) -> bool {
    let fold = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    fold(a) == fold(b)
}

/// PURE: how a person reads one of fleet's three status categories.
pub fn category_label(category: &str) -> &'static str {
    match category {
        "in_progress" => "In progress",
        "done" => "Done",
        _ => "To do",
    }
}

/// The ticket a created ticket goes under: its key and, for a provider that
/// addresses an item by it (Asana), its tracker id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateParent {
    pub key: String,
    pub external_id: Option<String>,
}

/// The providers that create a ticket from a fleet task
/// ([`WriteOp::CreateItem`]).
pub const CREATE_PROVIDERS: &[&str] = &["jira", "jira_dc", "asana", "linear", "github"];

/// PURE: `provider` creates tickets ([`CREATE_PROVIDERS`]).
pub fn creates_items(provider: &str) -> bool {
    CREATE_PROVIDERS.contains(&provider)
}

/// PURE: a Jira project key (`PD`, `L2S`, `ABC_2`).
pub fn is_project_key(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_uppercase()
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// PURE: the body of a Jira issue-create call (API v3 with ADF, v2 with wiki text).
pub(crate) fn create_issue_body(op: &WriteOp, v3: bool) -> Result<serde_json::Value, TrackerError> {
    let WriteOp::CreateIssue {
        project,
        issue_type,
        summary,
        adf,
        wiki,
        labels,
    } = op
    else {
        return Err(TrackerError::Invalid("not an issue to create".into()));
    };
    if !is_project_key(project) {
        return Err(TrackerError::Invalid(format!(
            "{project:?} is not a Jira project key"
        )));
    }
    if summary.trim().is_empty() || summary.contains('\n') {
        return Err(TrackerError::Invalid(
            "an issue summary is one non-empty line".into(),
        ));
    }
    let description = if v3 {
        adf.clone()
    } else {
        serde_json::Value::String(wiki.clone())
    };
    Ok(serde_json::json!({
        "fields": {
            "project": { "key": project },
            "issuetype": { "name": issue_type },
            "summary": summary,
            "description": description,
            "labels": labels,
        }
    }))
}

/// PURE: the body of a Jira issue-link call, the keys checked.
pub(crate) fn link_issues_body(
    link_type: &str,
    inward: &str,
    outward: &str,
) -> Result<serde_json::Value, TrackerError> {
    for k in [inward, outward] {
        if !jira_common::is_key(k) {
            return Err(TrackerError::Invalid(format!("{k:?} is not a Jira key")));
        }
    }
    Ok(serde_json::json!({
        "type": { "name": link_type },
        "inwardIssue": { "key": inward.to_ascii_uppercase() },
        "outwardIssue": { "key": outward.to_ascii_uppercase() },
    }))
}

/// One issue with its comments, as the support agent reads it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IssueThread {
    pub key: String,
    pub summary: String,
    /// Plain text, capped at [`DESCRIBE_MAX_CHARS`].
    pub description: String,
    /// The assignee's account id.
    pub assignee_id: Option<String>,
    pub status: String,
    /// Unix seconds.
    pub updated: Option<i64>,
    /// Oldest first.
    pub comments: Vec<IssueComment>,
}

/// One comment of an [`IssueThread`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IssueComment {
    pub id: String,
    pub author_id: Option<String>,
    pub author: String,
    /// Plain text, capped at [`DESCRIPTION_MAX_CHARS`].
    pub body: String,
    /// Unix seconds.
    pub created: Option<i64>,
}

/// The provider for `row`, over the transport `net` picks for it. `cred` is
/// `None` when no credential is set; a provider that needs one then fails
/// every call [`TrackerError::Unconfigured`] (GitHub through `gh` needs
/// none: the host's own `gh` login is used).
pub fn provider_for(
    row: &TrackerRow,
    cred: Option<TrackerCredential>,
    net: &TrackerNet,
) -> Result<Box<dyn TrackerProvider>, TrackerError> {
    let transport = net.transport_for(row)?;
    Ok(match row.provider.as_str() {
        "jira" => Box::new(jira::JiraCloud::new(
            &row.site_url,
            row.config.clone(),
            cred,
            transport,
        )),
        "asana" => Box::new(asana::Asana::new(
            &row.site_url,
            row.config.clone(),
            row.settings.clone(),
            cred,
            transport,
        )),
        "jira_dc" => Box::new(jira_dc::JiraDc::new(
            &row.site_url,
            row.config.clone(),
            cred,
            transport,
        )),
        "linear" => Box::new(linear::Linear::new(
            &row.site_url,
            row.config.clone(),
            cred,
            transport,
        )),
        // Through `gh` the host's own login is used: never a token.
        "github" => Box::new(github::GitHub::new(
            &row.site_url,
            row.config.clone(),
            row.settings.clone(),
            transport,
        )),
        other => {
            return Err(TrackerError::Refused(format!(
                "this build has no {other:?} tracker provider"
            )))
        }
    })
}

/// A tracker row's caps without building a transport: the caps of its
/// provider kind, mirrored literally from each adapter's own `caps()`.
/// `provider_for` may need SSH (`via_host` / `via_cli`) to even construct a
/// provider, and a credential to answer most of its other calls — a
/// capability question must never depend on either, so this never goes
/// through it. `tests::provider_caps_pins_to_each_adapters_own_caps` keeps
/// the two literals from drifting apart, over every provider in
/// [`crate::store::TRACKER_PROVIDERS`] — so a new provider with no arm here
/// (which would silently degrade to `Caps::default()`) fails that test.
pub fn provider_caps(row: &TrackerRow) -> Caps {
    match row.provider.as_str() {
        "jira" => Caps {
            query_lang: Some("jql".into()),
            hierarchy: true,
            iterations: true,
            versions: true,
            human_keys: true,
            repo_relative: false,
            multi_container: false,
            incremental: Incremental::Watermark,
            write: true,
            describe: true,
            comments: true,
            attachments: false,
        },
        "jira_dc" => Caps {
            query_lang: Some("jql".into()),
            hierarchy: true,
            iterations: true,
            versions: true,
            human_keys: true,
            repo_relative: false,
            multi_container: false,
            incremental: Incremental::Watermark,
            write: true,
            describe: true,
            comments: true,
            attachments: false,
        },
        "asana" => Caps {
            query_lang: None,
            hierarchy: true,
            iterations: false,
            versions: false,
            human_keys: false,
            repo_relative: false,
            multi_container: true,
            incremental: Incremental::SyncToken,
            write: true,
            describe: false,
            comments: true,
            attachments: true,
        },
        "linear" => Caps {
            query_lang: Some("gql".into()),
            hierarchy: true,
            iterations: true,
            versions: true,
            human_keys: true,
            repo_relative: false,
            multi_container: false,
            incremental: Incremental::Watermark,
            write: true,
            describe: false,
            comments: true,
            attachments: false,
        },
        "github" => Caps {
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
        },
        _ => Caps::default(),
    }
}

/// Whether a provider needs a credential stored in fleet. GitHub through
/// `gh` uses the host's own login, so fleet never holds its token.
pub fn needs_credential(row: &TrackerRow) -> bool {
    !matches!(
        TransportKind::parse(&row.transport),
        Ok(TransportKind::ViaCli(_))
    )
}

/// Where a tracker's requests leave from (`trackers.transport`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportKind {
    /// HTTPS from this process (the hub or a standalone desktop).
    Direct,
    /// `curl` on that host, the token piped on stdin (M6.3).
    ViaHost(String),
    /// A trusted CLI on that host (`gh`), with its own login (M6.1).
    ViaCli(String),
}

impl TransportKind {
    pub fn parse(s: &str) -> Result<TransportKind, TrackerError> {
        let s = s.trim();
        if s.is_empty() || s == "direct" {
            return Ok(TransportKind::Direct);
        }
        let alias = |a: &str| -> Result<String, TrackerError> {
            crate::validate::host_alias(a)
                .map(|_| a.to_string())
                .map_err(|e| TrackerError::Refused(e.message))
        };
        if let Some(a) = s.strip_prefix("via_host:") {
            return Ok(TransportKind::ViaHost(alias(a)?));
        }
        if let Some(a) = s.strip_prefix("via_cli:") {
            return Ok(TransportKind::ViaCli(alias(a)?));
        }
        Err(TrackerError::Refused(format!(
            "unknown tracker transport {s:?}"
        )))
    }
}

/// What a tracker's transport is built from: the process's own HTTPS, and
/// SSH for `via_host` / `via_cli`. Tests put a fake in front of all of it.
#[derive(Clone, Default)]
pub struct TrackerNet {
    /// Every request goes here instead (tests).
    fake: Option<Arc<dyn HttpTransport>>,
    ssh: Option<Arc<dyn crate::ssh::SshExec>>,
    /// The e2e fake tracker's port (test-only; see [`e2e_loopback_port`]):
    /// a `direct` Jira Cloud tracker's requests go there, fenced as usual.
    #[cfg(feature = "e2e")]
    e2e_loopback: Option<u16>,
}

impl TrackerNet {
    /// The real thing: direct HTTPS fenced per provider, and `ssh` (when
    /// this process has hosts) for `via_host` / `via_cli`.
    pub fn real(ssh: Option<Arc<dyn crate::ssh::SshExec>>) -> Self {
        TrackerNet {
            ssh,
            ..TrackerNet::default()
        }
    }

    /// Every tracker, whatever its transport, talks to `t` (tests).
    pub fn fake(t: Arc<dyn HttpTransport>) -> Self {
        TrackerNet {
            fake: Some(t),
            ..TrackerNet::default()
        }
    }

    /// Real transport selection over a scripted SSH (tests of `via_host` /
    /// `via_cli`).
    pub fn with_ssh(ssh: Arc<dyn crate::ssh::SshExec>) -> Self {
        TrackerNet {
            ssh: Some(ssh),
            ..TrackerNet::default()
        }
    }

    /// Apply the e2e fake-tracker override `raw` (the value of
    /// [`E2E_TRACKER_PORT_ENV`], if set). `Err` — the process must not start
    /// — whenever it is set in a build that may not honour it (see
    /// [`e2e_loopback_port`]); unset, this is `self` unchanged.
    pub fn with_e2e_override(self, raw: Option<&str>) -> Result<TrackerNet, String> {
        let port = e2e_loopback_port(raw)?;
        #[cfg(feature = "e2e")]
        {
            Ok(TrackerNet {
                e2e_loopback: port,
                ..self
            })
        }
        #[cfg(not(feature = "e2e"))]
        {
            debug_assert!(port.is_none(), "refused above without the feature");
            Ok(self)
        }
    }

    /// The transport `row` says, with the provider's host fence.
    pub fn transport_for(&self, row: &TrackerRow) -> Result<Arc<dyn HttpTransport>, TrackerError> {
        if let Some(f) = &self.fake {
            return Ok(Arc::clone(f));
        }
        let policy = host_policy(row);
        // The e2e fake tracker (test-only): a direct Jira Cloud tracker
        // only, its host policy kept. Everything else — Data Center's
        // loopback refusal included — takes the real path below.
        #[cfg(feature = "e2e")]
        if let Some(port) = self.e2e_loopback {
            if row.provider == "jira"
                && TransportKind::parse(&row.transport)? == TransportKind::Direct
            {
                return Ok(Arc::new(crate::net::e2e_loopback::LoopbackTransport::new(
                    policy, port,
                )));
            }
        }
        let ssh = |h: &str| {
            self.ssh.clone().ok_or_else(|| {
                TrackerError::Unreachable(format!("this process has no SSH to reach {h} with"))
            })
        };
        match TransportKind::parse(&row.transport)? {
            // An admin-configured site (Data Center): resolve first, refuse
            // loopback / link-local / unspecified unless opted in, connect
            // to the checked address, and trust the admin's extra CA.
            TransportKind::Direct if row.provider == "jira_dc" => Ok(Arc::new(
                DirectTransport::new(policy)
                    .with_address_guard(row.settings.allow_private_network)
                    .with_extra_ca(row.settings.extra_ca.clone()),
            )),
            TransportKind::Direct => Ok(Arc::new(DirectTransport::new(policy))),
            TransportKind::ViaCli(h) => match row.provider.as_str() {
                // An enterprise instance (M11.4): `gh --hostname` it.
                "github" => Ok(Arc::new(
                    crate::net::via_host::GhCliTransport::new(ssh(&h)?, h)
                        .with_enterprise(row.settings.hostname.clone()),
                )),
                p => Err(TrackerError::Refused(format!(
                    "no trusted CLI is known for {p} trackers"
                ))),
            },
            TransportKind::ViaHost(h) => Ok(Arc::new(crate::net::via_host::CurlTransport::new(
                ssh(&h)?,
                h,
                policy,
            ))),
        }
    }
}

/// The environment variable that points Jira Cloud at a loopback fake
/// tracker in `scripts/hub-e2e.sh` (work graph M10.2): a TCP port on
/// `127.0.0.1`.
pub const E2E_TRACKER_PORT_ENV: &str = "FLEET_E2E_TRACKER_PORT";

/// The e2e fake tracker's port from [`E2E_TRACKER_PORT_ENV`]'s value.
/// Unset or blank: `Ok(None)`. Set: honoured only by a build with the
/// test-only `e2e` cargo feature AND debug assertions; every other build —
/// the shipped hub and desktop, and any `--release` build — refuses it with
/// `Err`, so a stray variable can never quietly send a tracker's credential
/// to this machine. The fences of every real tracker are untouched.
pub fn e2e_loopback_port(raw: Option<&str>) -> Result<Option<u16>, String> {
    e2e_loopback_port_in(raw, cfg!(feature = "e2e"), cfg!(debug_assertions))
}

/// [`e2e_loopback_port`] for a build with (or without) the feature and
/// debug assertions: pure, so every combination is tested in one build.
fn e2e_loopback_port_in(
    raw: Option<&str>,
    feature: bool,
    debug: bool,
) -> Result<Option<u16>, String> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    if !feature {
        return Err(format!(
            "{E2E_TRACKER_PORT_ENV} is set, but this build has no fake-tracker override \
             (it exists only with the test-only `e2e` cargo feature); unset it"
        ));
    }
    if !debug {
        return Err(format!(
            "{E2E_TRACKER_PORT_ENV} is set, but a release build never honours the \
             fake-tracker override; unset it"
        ));
    }
    match raw.parse::<u16>() {
        Ok(p) if p != 0 => Ok(Some(p)),
        _ => Err(format!(
            "{E2E_TRACKER_PORT_ENV}={raw:?} is not a TCP port on 127.0.0.1"
        )),
    }
}

static DEFAULT_NET: std::sync::OnceLock<TrackerNet> = std::sync::OnceLock::new();

/// Install the process's tracker network once at startup (the hub and a
/// standalone desktop, with their SSH client, so `via_host` / `via_cli`
/// trackers work). A second call is ignored.
pub fn install_default_net(net: TrackerNet) {
    let _ = DEFAULT_NET.set(net);
}

/// The process's tracker network: what [`install_default_net`] set, else
/// direct HTTPS only.
pub fn default_net() -> TrackerNet {
    DEFAULT_NET.get().cloned().unwrap_or_default()
}

/// The hosts a tracker's requests may go to: its provider's API only (the
/// SSRF fence, enforced by every transport before anything is sent).
pub fn host_policy(row: &TrackerRow) -> HostPolicy {
    match row.provider.as_str() {
        "github" => match row.settings.hostname.as_deref() {
            // An enterprise instance (M11.4): its own host, nothing else.
            Some(ghes) => {
                let host = crate::store::ghes_host_part(ghes).to_ascii_lowercase();
                Arc::new(move |h: &str| h.eq_ignore_ascii_case(&host))
            }
            None => Arc::new(|h: &str| h == crate::net::via_host::GITHUB_API_HOST),
        },
        "asana" => Arc::new(|h: &str| h == asana::API_HOST),
        "linear" => Arc::new(|h: &str| h == linear::API_HOST),
        // Exactly the configured site's host: nothing else, not a subdomain.
        "jira_dc" => {
            let site_host = row
                .site_url
                .trim_start_matches("https://")
                .split('/')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            Arc::new(move |h: &str| h.eq_ignore_ascii_case(&site_host))
        }
        _ => Arc::new(crate::store::is_allowed_tracker_host),
    }
}

/// Which call a response answers; decides what a 403 means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallKind {
    /// Who am I: a 403 here is an auth failure.
    Identity,
    /// A view's query: a 403 disables that view only.
    View,
    Other,
}

/// What [`map_transport`] says of a request that outlived its timeout.
const TIMED_OUT: &str = "timed out";

/// A transport failure → the tracker error it means.
pub(crate) fn map_transport(e: crate::net::https::TransportError) -> TrackerError {
    use crate::net::https::TransportError as T;
    match e {
        T::Refused(m) => TrackerError::Refused(m),
        T::Connect(m) => TrackerError::Unreachable(m),
        T::Timeout => TrackerError::Unreachable(TIMED_OUT.into()),
        T::TooLarge(m) | T::Protocol(m) => TrackerError::Invalid(m),
    }
}

/// The longest wait a tracker's `Retry-After` or reset header can ask for:
/// anything longer would park the tracker's sync until a restart.
pub const MAX_RETRY_AFTER_SECS: u64 = 3600;

/// `Retry-After` in seconds, else the seconds until `X-RateLimit-Reset`
/// (a unix time: GitHub, Linear) when the quota is spent; never more than
/// [`MAX_RETRY_AFTER_SECS`].
pub(crate) fn retry_after(resp: &crate::net::https::Response) -> Option<u64> {
    if let Some(s) = resp
        .header("Retry-After")
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Some(s.min(MAX_RETRY_AFTER_SECS));
    }
    let spent = resp
        .header("X-RateLimit-Remaining")
        .or_else(|| resp.header("X-RateLimit-Requests-Remaining"))
        .is_some_and(|v| v.trim() == "0");
    if !spent {
        return None;
    }
    let reset = resp
        .header("X-RateLimit-Reset")
        .or_else(|| resp.header("X-RateLimit-Requests-Reset"))
        .and_then(|v| v.trim().parse::<i64>().ok())?;
    // Linear sends milliseconds.
    let reset = if reset > 10_000_000_000 {
        reset / 1000
    } else {
        reset
    };
    Some((reset - crate::service::catalog::now_secs()).clamp(1, MAX_RETRY_AFTER_SECS as i64) as u64)
}

/// A 403 body that is a rate limit, not a refusal (GitHub's secondary and
/// abuse limits answer without `Retry-After` or `X-RateLimit-Remaining`).
fn secondary_rate_limit(body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    b.contains("secondary rate limit") || b.contains("abuse detection")
}

/// Map a non-2xx answer for the providers after Jira (GitHub, Asana,
/// Linear, Jira DC): the same table as Jira's, plus a 403 that is really a
/// spent rate limit.
pub(crate) fn check_http(
    resp: &crate::net::https::Response,
    call: CallKind,
) -> Result<(), TrackerError> {
    if resp.is_success() {
        return Ok(());
    }
    let wait = retry_after(resp);
    Err(match resp.status {
        401 => TrackerError::Auth("401 Unauthorized".into()),
        403 | 429 if wait.is_some() => TrackerError::RateLimited {
            retry_after_secs: wait,
        },
        429 => TrackerError::RateLimited {
            retry_after_secs: None,
        },
        // GitHub's secondary rate limit is a 403 with neither header ("You
        // have exceeded a secondary rate limit … wait at least one minute"):
        // a wait, not a view to switch off for good (w32-3).
        403 if secondary_rate_limit(&resp.text()) => TrackerError::RateLimited {
            retry_after_secs: None,
        },
        403 if call == CallKind::Identity => TrackerError::Auth("403 on the identity call".into()),
        403 if call == CallKind::View => TrackerError::Forbidden("403 on this view's query".into()),
        403 => TrackerError::Forbidden("403".into()),
        404 => TrackerError::NotFound,
        503 if wait.is_some() => TrackerError::RateLimited {
            retry_after_secs: wait,
        },
        300..=399 => TrackerError::Invalid(format!("{} redirect (not followed)", resp.status)),
        s => TrackerError::Invalid(format!("HTTP {s}")),
    })
}

/// Unix seconds → `YYYY-MM-DDTHH:MM:SSZ` (the inverse of
/// [`parse_timestamp`] for UTC).
pub fn format_timestamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Most pages one view listing reads in one pass.
pub const MAX_PAGES: usize = 20;

/// Every page of `view`, following cursors until the last one. A cursor
/// that repeats ends the listing (C23: `search/jql`'s token has been seen to
/// loop) with what was read; so does [`MAX_PAGES`].
pub async fn list_all(
    p: &dyn TrackerProvider,
    view: &ViewDef,
    since: Option<i64>,
) -> Result<Vec<WorkItemSnapshot>, TrackerError> {
    Ok(list_all_complete(p, view, since).await?.0)
}

/// [`list_all`], also saying whether the listing reached its last page.
/// `false` when it was cut at [`MAX_PAGES`] or at a repeated cursor: what
/// came back is then NOT the view's whole membership, and a caller that
/// replaces membership from it would drop every item past the cut (w16-4).
pub async fn list_all_complete(
    p: &dyn TrackerProvider,
    view: &ViewDef,
    since: Option<i64>,
) -> Result<(Vec<WorkItemSnapshot>, bool), TrackerError> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let page = p.list(view, since, cursor.clone()).await?;
        out.extend(page.items);
        match page.next {
            Some(next) if seen.insert(next.clone()) => cursor = Some(next),
            Some(_) => {
                tracing::warn!(view = %view.id, "tracker page token repeated; stopping the listing");
                return Ok((out, false));
            }
            None => return Ok((out, true)),
        }
    }
    tracing::warn!(view = %view.id, pages = MAX_PAGES, "tracker listing cut at the page cap");
    Ok((out, false))
}

/// Parse a tracker timestamp (`2026-09-20T10:15:30.123+0200`, `…Z`,
/// `…+02:00`) to unix seconds. `None` when it is not one.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        let digits = r.bytes().take_while(u8::is_ascii_digit).count();
        rest = &r[digits..];
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let hhmm: String = rest[1..].chars().filter(|c| *c != ':').collect();
            if hhmm.len() != 4 || !hhmm.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let oh: i64 = hhmm[..2].parse().ok()?;
            let om: i64 = hhmm[2..].parse().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// w32-3: GitHub's secondary rate limit (a 403 with no header) waits;
    /// it does not switch the view off. A plain 403 on a view still does.
    #[test]
    fn a_secondary_rate_limit_403_waits_rather_than_disabling_the_view() {
        let limited = crate::net::https::Response::new(
            403,
            "{\"message\":\"You have exceeded a secondary rate limit. Please wait a few minutes before you try again.\"}",
        );
        assert!(matches!(
            check_http(&limited, CallKind::View),
            Err(TrackerError::RateLimited {
                retry_after_secs: None
            })
        ));
        let refused =
            crate::net::https::Response::new(403, "{\"message\":\"Resource not accessible\"}");
        assert!(matches!(
            check_http(&refused, CallKind::View),
            Err(TrackerError::Forbidden(_))
        ));
        assert_eq!(
            TrackerError::Invalid("HTTP 502".into()).server_status(),
            Some(502)
        );
        assert_eq!(
            TrackerError::Invalid("HTTP 404".into()).server_status(),
            None
        );
    }

    /// w16-2: a timeout of the read that comes before a write is not "the
    /// write may have landed"; a timeout of the write itself still is.
    #[test]
    fn a_failed_read_before_a_write_is_not_maybe_delivered() {
        let sent = TrackerError::Unreachable(TIMED_OUT.into());
        assert!(sent.maybe_delivered());
        let before = TrackerError::Unreachable(TIMED_OUT.into()).not_sent();
        assert!(!before.maybe_delivered(), "{before:?}");
        assert_eq!(before.state(), Some("unreachable"), "still backs off");
        let cut =
            TrackerError::Unreachable(format!("{} after 10 bytes", crate::net::https::TRUNCATED));
        assert!(cut.maybe_delivered());
        assert!(!TrackerError::Unreachable(format!(
            "{} after 10 bytes",
            crate::net::https::TRUNCATED
        ))
        .not_sent()
        .maybe_delivered());
        // Other kinds pass through unchanged.
        assert!(matches!(
            TrackerError::NotFound.not_sent(),
            TrackerError::NotFound
        ));
    }

    /// w16-9: a repository may start with a dot, an owner may not.
    #[test]
    fn a_repository_name_may_start_with_a_dot() {
        use super::github::normalize_repo;
        assert_eq!(
            normalize_repo("Acme/.github").as_deref(),
            Some("acme/.github")
        );
        for bad in ["acme/-x", "acme/.", "acme/..", ".acme/x", "acme/"] {
            assert_eq!(normalize_repo(bad), None, "{bad}");
        }
    }

    #[test]
    fn timestamps_parse_with_every_offset_shape() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp("1970-01-01T01:00:00.000+0100"), Some(0));
        assert_eq!(parse_timestamp("1970-01-01T00:00:00-01:30"), Some(5400));
        assert_eq!(
            parse_timestamp("2026-09-20T10:15:30.123+0200"),
            Some(1_789_892_130)
        );
        assert_eq!(parse_timestamp("2024-02-29T12:00:00Z"), Some(1_709_208_000));
        for bad in [
            "",
            "yesterday",
            "2026-13-01T00:00:00Z",
            "2026-09-20T10:15:30+2",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn timestamps_format_back() {
        for t in [0, 1_789_892_130, 1_709_208_000, 951_782_400] {
            assert_eq!(parse_timestamp(&format_timestamp(t)), Some(t));
        }
        assert_eq!(format_timestamp(0), "1970-01-01T00:00:00Z");
    }

    /// An unbounded `Retry-After` (or reset) would park a tracker's sync
    /// until a restart: the wait is capped.
    #[test]
    fn retry_after_is_bounded() {
        use crate::net::https::Response;
        let r = Response::new(429, "").with_header("Retry-After", "4000000000000000000");
        assert_eq!(retry_after(&r), Some(MAX_RETRY_AFTER_SECS));
        assert_eq!(
            check_http(&r, CallKind::Other),
            Err(TrackerError::RateLimited {
                retry_after_secs: Some(MAX_RETRY_AFTER_SECS)
            })
        );
        let r = Response::new(429, "").with_header("Retry-After", "30");
        assert_eq!(retry_after(&r), Some(30));
        let r = Response::new(403, "")
            .with_header("X-RateLimit-Remaining", "0")
            .with_header("X-RateLimit-Reset", "9999999999");
        assert_eq!(retry_after(&r), Some(MAX_RETRY_AFTER_SECS));
    }

    #[test]
    fn errors_map_to_states_and_never_carry_a_secret() {
        assert_eq!(
            TrackerError::Auth("401".into()).state(),
            Some("auth_failed")
        );
        assert_eq!(TrackerError::Captcha.state(), Some("captcha"));
        assert_eq!(TrackerError::Forbidden("view".into()).state(), None);
        let e =
            TrackerError::Unreachable("Authorization: Basic bWVAeDpBVEFUVHh4eHh4eHh4eA==".into())
                .to_ipc();
        assert_eq!(e.code, crate::ipc_error::codes::E_TRACKER);
        assert!(!e.message.contains("bWVAeD"), "{}", e.message);
        assert!(TrackerError::Auth("x".into()).explain().contains("expire"));
    }

    /// [`provider_caps`] must answer exactly what each adapter's own
    /// `caps()` answers, without a credential — or a transport at all — ever
    /// being built. If the two literals ever drift apart, this catches it.
    ///
    /// Driven by [`crate::store::TRACKER_PROVIDERS`], the one list of
    /// providers this build accepts, and each provider's own caps are read
    /// through `provider_for` rather than restated here: a sixth provider
    /// added to that list and forgotten in `provider_caps` would fall through
    /// to `Caps::default()` — `describe: false`, `write: false` — which is the
    /// quietest possible failure (honest degradation, no error), so it must
    /// fail here or it ships.
    #[test]
    fn provider_caps_pins_to_each_adapters_own_caps() {
        use crate::net::https::{FakeTransport, HttpTransport};
        use crate::store::{TrackerSettings, TRACKER_PROVIDERS};

        let fake: Arc<dyn HttpTransport> = Arc::new(FakeTransport::new());
        let row = |provider: &str| TrackerRow {
            id: 1,
            provider: provider.into(),
            name: "t".into(),
            instance_id: None,
            site_url: "https://example.com".into(),
            transport: String::new(),
            config: TrackerConfig::default(),
            state: "unconfigured".into(),
            last_sync_at: None,
            last_error: None,
            created_at: 1,
            has_credential: false,
            credential_hint: None,
            auth_kind: None,
            username: None,
            org_id: None,
            settings: TrackerSettings::default(),
        };
        let net = TrackerNet::fake(Arc::clone(&fake));
        assert!(!TRACKER_PROVIDERS.is_empty());
        for provider in TRACKER_PROVIDERS {
            let r = row(provider);
            // The adapter itself, over a fake transport: its `caps()` is the
            // authority, and no arm of this test restates it.
            let want = provider_for(&r, None, &net)
                .unwrap_or_else(|e| panic!("{provider}: {e:?}"))
                .caps();
            assert_eq!(
                provider_caps(&r),
                want,
                "{provider}: provider_caps has no arm for it, or its literal drifted"
            );
        }
        // A row whose provider this build has none for: no capability is
        // claimed on a guess.
        assert_eq!(provider_caps(&row("bogus")), Caps::default());
    }
}
