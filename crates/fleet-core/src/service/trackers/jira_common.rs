//! What Jira Cloud (M3) and Jira Data Center (M6.5) share: the error table
//! (CAPTCHA included), status category and resolution, the sprint field,
//! ADF → text, and key recognition. Everything else — the API version,
//! paging, bulk fetch, the epic — is each adapter's own.

use super::{CallKind as Call, TrackerError, DESCRIPTION_MAX_CHARS, MAX_RETRY_AFTER_SECS};
use crate::net::https::Response;
use serde_json::Value;

/// The remote link's global id for a PR (work graph M13.4e): Jira upserts
/// a remote link by it, so writing the same PR twice changes nothing.
pub fn pr_global_id(url: &str) -> String {
    format!("fleet:pr:{url}")
}

/// The body of `POST …/issue/{key}/remotelink` for a PR. Only fleet's own
/// words and the PR's URL: nothing from a transcript or a tracker.
pub fn pr_remote_link_body(url: &str, title: &str) -> Value {
    serde_json::json!({
        "globalId": pr_global_id(url),
        "application": { "type": "claude-fleet", "name": "claude-fleet" },
        "relationship": "pull request",
        "object": { "url": url, "title": title },
    })
}

/// PURE: plain text as an Atlassian Document (Jira Cloud's comment body):
/// a paragraph per blank-line-separated block, a hard break per single
/// newline. No markup is read: the text is posted as written.
pub fn text_to_adf(text: &str) -> Value {
    let text = text.replace("\r\n", "\n");
    let mut paragraphs = Vec::new();
    for block in text.split("\n\n") {
        let block = block.trim_matches('\n');
        if block.trim().is_empty() {
            continue;
        }
        let mut content = Vec::new();
        for (i, line) in block.split('\n').enumerate() {
            if i > 0 {
                content.push(serde_json::json!({ "type": "hardBreak" }));
            }
            if !line.is_empty() {
                content.push(serde_json::json!({ "type": "text", "text": line }));
            }
        }
        paragraphs.push(serde_json::json!({ "type": "paragraph", "content": content }));
    }
    serde_json::json!({ "type": "doc", "version": 1, "content": paragraphs })
}

/// A Jira comment listing (`GET …/issue/{key}/comment`, API v2 or v3) as
/// fleet's comments: the body is ADF (v3) or a string (v2), flattened by
/// the same walk as a description. `key` must already be a validated key:
/// the URL to each comment is built from it on `site`, never read from the
/// answer.
pub(crate) fn comments_of(v: &Value, site: &str, key: &str) -> Vec<super::TrackerComment> {
    v["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let id = match &c["id"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => return None,
            };
            let body = adf_capped(&c["body"], super::TRACKER_COMMENT_MAX_CHARS)
                .map(|(t, _)| t)
                .unwrap_or_default();
            let url = format!("{site}/browse/{key}?focusedCommentId={id}");
            super::TrackerComment::from_parts(
                &id,
                c["author"]["displayName"].as_str().unwrap_or_default(),
                &body,
                c["created"].as_str().unwrap_or_default(),
                Some(&url),
                site,
            )
        })
        .collect()
}

/// The new comment's id and URL from a `POST …/comment` answer.
pub(crate) fn posted_comment(v: &Value, site: &str, key: &str) -> super::WriteOutcome {
    let id = match &v["id"] {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
    .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    super::WriteOutcome {
        url: id
            .as_ref()
            .map(|id| format!("{site}/browse/{key}?focusedCommentId={id}")),
        remote_id: id,
        key: None,
    }
}

/// The longest summary Jira takes, in characters.
pub const SUMMARY_MAX_CHARS: usize = 255;

/// PURE: a fleet title as a Jira summary: one line, at most
/// [`SUMMARY_MAX_CHARS`] characters.
pub fn summary_of(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(SUMMARY_MAX_CHARS)
        .collect()
}

/// PURE: `s` is a Jira project key (the prefix of a ticket key).
pub fn is_project_key(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && (2..=KEY_PREFIX_MAX_CHARS).contains(&s.len())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// PURE: the issue type a ticket fleet creates takes, from a project's
/// create metadata (`GET …/issue/createmeta/{project}/issuetypes`: the
/// list is `issueTypes` on Cloud and `values` on Data Center). A subtask
/// takes the first sub-task type; a task the one named "Task", else the
/// first standard type (hierarchy level 0), else the first that is not a
/// sub-task. `None` when the project offers no such type.
pub fn pick_issue_type(meta: &Value, subtask: bool) -> Option<String> {
    let types = meta["issueTypes"]
        .as_array()
        .or_else(|| meta["values"].as_array())?;
    let id = |t: &Value| match &t["id"] {
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            Some(s.clone())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let is_sub = |t: &Value| t["subtask"].as_bool().unwrap_or(false);
    let pick = if subtask {
        types.iter().find(|t| is_sub(t))
    } else {
        types
            .iter()
            .find(|t| {
                !is_sub(t)
                    && t["name"]
                        .as_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case("task"))
            })
            .or_else(|| {
                types
                    .iter()
                    .find(|t| !is_sub(t) && t["hierarchyLevel"].as_i64() == Some(0))
            })
            .or_else(|| types.iter().find(|t| !is_sub(t)))
    };
    pick.and_then(id)
}

/// The `fields` of `POST …/issue` for a ticket fleet creates. `description`
/// is the API version's own shape (ADF on Cloud, a string on Data Center).
pub fn create_issue_body(
    project: &str,
    issue_type: &str,
    title: &str,
    description: Value,
    parent: Option<&str>,
) -> Value {
    let mut fields = serde_json::json!({
        "project": { "key": project },
        "issuetype": { "id": issue_type },
        "summary": summary_of(title),
    });
    if !description.is_null() {
        fields["description"] = description;
    }
    if let Some(p) = parent {
        fields["parent"] = serde_json::json!({ "key": p });
    }
    serde_json::json!({ "fields": fields })
}

/// What `POST …/issue` answered (`{"id","key","self"}`) as the outcome:
/// the issue id, its key, and its page on `site`. An answer without a
/// valid id and key is `Invalid`: the ticket may exist, but fleet cannot
/// tell which one it is.
pub(crate) fn created_issue(v: &Value, site: &str) -> Result<super::WriteOutcome, TrackerError> {
    let id = match &v["id"] {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
    .filter(|id| !id.is_empty() && id.len() <= 24 && id.bytes().all(|b| b.is_ascii_digit()));
    let key = v["key"]
        .as_str()
        .filter(|k| is_key(k))
        .map(str::to_ascii_uppercase);
    match (id, key) {
        (Some(id), Some(key)) => Ok(super::WriteOutcome {
            url: Some(format!("{site}/browse/{key}")),
            remote_id: Some(id),
            key: Some(key),
        }),
        _ => Err(TrackerError::Invalid(
            "Jira created the issue but did not say which one".into(),
        )),
    }
}

/// The longest detail a Jira 4xx carries into an error, in characters: with
/// the call's name and `explain`'s words it stays inside `last_error`'s
/// [`METRIC_ERROR_MAX_CHARS`](super::sync::METRIC_ERROR_MAX_CHARS).
pub const REJECTION_MAX_CHARS: usize = 200;
/// A 4xx body past this is not read for a reason: Jira's are small.
const REJECTION_BODY_MAX_BYTES: usize = 64 * 1024;

/// PURE: what a Jira 4xx body says was wrong — `errorMessages`, then
/// `errors` (field id → message) sorted by field — as one redacted line of
/// at most [`REJECTION_MAX_CHARS`]. `None` when the body says nothing fleet
/// can read (not JSON, too large, both lists empty).
pub(crate) fn rejection_detail(body: &[u8]) -> Option<String> {
    if body.len() > REJECTION_BODY_MAX_BYTES {
        return None;
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    let mut parts: Vec<String> = v["errorMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(one_line)
        .collect();
    if let Some(errors) = v["errors"].as_object() {
        let mut fields: Vec<(&String, &str)> = errors
            .iter()
            .filter_map(|(k, m)| m.as_str().map(|m| (k, m)))
            .collect();
        fields.sort_by(|a, b| a.0.cmp(b.0));
        parts.extend(
            fields
                .into_iter()
                .map(|(k, m)| format!("{}: {}", one_line(k), one_line(m))),
        );
    }
    parts.retain(|p| !p.is_empty());
    if parts.is_empty() {
        return None;
    }
    // Redacted before the cap, so a token the cap would cut is still whole
    // when the patterns look for it.
    let line = crate::logging::redact(&parts.join("; ")).into_owned();
    Some(capped(&line, REJECTION_MAX_CHARS))
}

/// One line: control characters and runs of whitespace become one space.
fn one_line(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// At most `max` characters, the last one `…` when anything was cut.
fn capped(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// PURE: the fields an issue type requires that have no default and that
/// `body` (what fleet sent to `POST …/issue`) does not fill, as `Name (id)`,
/// from `GET …/issue/createmeta/{project}/issuetypes/{type}` (the list is
/// `fields` on Cloud and `values` on Data Center). Fleet names them; it
/// never guesses a value for one.
pub fn required_fields_unfilled(meta: &Value, body: &Value) -> Vec<String> {
    let sent = body["fields"].as_object();
    meta["fields"]
        .as_array()
        .or_else(|| meta["values"].as_array())
        .into_iter()
        .flatten()
        .filter(|f| f["required"].as_bool() == Some(true))
        .filter(|f| f["hasDefaultValue"].as_bool() != Some(true))
        .filter_map(|f| {
            let id = f["fieldId"].as_str().or_else(|| f["key"].as_str())?;
            if sent.is_some_and(|s| s.contains_key(id)) {
                return None;
            }
            let id = one_line(id);
            Some(match f["name"].as_str().map(one_line) {
                Some(name) if !name.is_empty() && name != id => format!("{name} ({id})"),
                _ => id,
            })
        })
        .collect()
}

/// The issue Jira's answer `resp` to `POST issue` (sent with `body`, in
/// `project`) created, or why it did not. A 400 is most often a field the
/// project requires and fleet does not fill: one read of the type's fields
/// (`meta`) names them; unreadable, Jira's own words stand. Cloud and Data
/// Center alike.
pub(crate) async fn created_or_refused<F>(
    resp: &Response,
    project: &str,
    body: &Value,
    site: &str,
    meta: F,
) -> Result<super::WriteOutcome, TrackerError>
where
    F: std::future::Future<Output = Result<Value, TrackerError>>,
{
    if resp.status == 400 {
        let unfilled = meta
            .await
            .map(|m| required_fields_unfilled(&m, body))
            .unwrap_or_default();
        return Err(create_refused(resp, project, &unfilled));
    }
    check(resp, Call::Other).map_err(|e| e.during(&format!("POST issue in {project}")))?;
    let v = resp.parse_json::<Value>().map_err(TrackerError::Invalid)?;
    created_issue(&v, site)
}

/// The error for a create Jira answered 400 to (`resp`), in `project`. With
/// `unfilled` (from [`required_fields_unfilled`]) it names the required
/// fields fleet does not fill, and Jira's own detail after them; without,
/// Jira's own detail alone. Either way it says which call failed.
fn create_refused(resp: &Response, project: &str, unfilled: &[String]) -> TrackerError {
    let call = format!("POST issue in {project}");
    if unfilled.is_empty() {
        return check(resp, Call::Other).err().map_or_else(
            || TrackerError::Invalid(format!("{call}: HTTP {}", resp.status)),
            |e| e.during(&call),
        );
    }
    // The fields are fleet's guess (a field Jira fills itself can be among
    // them): Jira's own words come along, so another cause is not hidden.
    let names = crate::logging::redact(&unfilled.join(", ")).into_owned();
    let jira = rejection_detail(&resp.body)
        .map(|d| format!(" (Jira: {d})"))
        .unwrap_or_default();
    TrackerError::Invalid(format!(
        "{call}: HTTP {}: required fields fleet does not fill: {}; give them a default \
         in Jira or create the ticket there{jira}",
        resp.status,
        capped(&names, REJECTION_MAX_CHARS / 2)
    ))
}

/// The sprint field's `schema.custom`.
pub const SPRINT_FIELD_SCHEMA: &str = "com.pyxis.greenhopper.jira:gh-sprint";
/// The Epic Link field's `schema.custom` (Data Center; Cloud uses `parent`).
pub const EPIC_LINK_SCHEMA: &str = "com.pyxis.greenhopper.jira:gh-epic-link";

/// Map a non-2xx answer (C25–C28 and the plan's error list).
pub(crate) fn check(resp: &Response, call: Call) -> Result<(), TrackerError> {
    if resp.is_success() {
        return Ok(());
    }
    let captcha = resp
        .header("X-Seraph-LoginReason")
        .is_some_and(|r| r.contains("AUTHENTICATION_DENIED"));
    let retry_after = resp
        .header("Retry-After")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.min(MAX_RETRY_AFTER_SECS));
    Err(match resp.status {
        401 | 403 if captcha => TrackerError::Captcha,
        401 => TrackerError::Auth("401 Unauthorized".into()),
        403 if call == Call::Identity => TrackerError::Auth("403 on /myself".into()),
        403 if call == Call::View => TrackerError::Forbidden("403 on this view's query".into()),
        // A refusal for permission says which, as a 4xx below does.
        403 => TrackerError::Forbidden(match rejection_detail(&resp.body) {
            Some(d) => format!("403: {d}"),
            None => "403".into(),
        }),
        404 => TrackerError::NotFound,
        429 => TrackerError::RateLimited {
            retry_after_secs: retry_after,
        },
        503 if retry_after.is_some() => TrackerError::RateLimited {
            retry_after_secs: retry_after,
        },
        300..=399 => TrackerError::Invalid(format!(
            "{} redirect (not followed){}",
            resp.status,
            resp.header("Location")
                .map(|l| format!(" to {}", crate::logging::redact(l)))
                .unwrap_or_default()
        )),
        // A 4xx says why (a required field, a bad value): keep its words,
        // or the rejection cannot be diagnosed.
        s @ 400..=499 => TrackerError::Invalid(match rejection_detail(&resp.body) {
            Some(d) => format!("HTTP {s}: {d}"),
            None => format!("HTTP {s}"),
        }),
        s => TrackerError::Invalid(format!("HTTP {s}")),
    })
}

/// `statusCategory.key` → fleet's category. `undefined` (C26) and anything
/// unknown count as todo: never claim work is under way or done on a guess.
pub fn map_status_category(key: Option<&str>) -> &'static str {
    match key {
        Some("indeterminate") => "in_progress",
        Some("done") => "done",
        _ => "todo",
    }
}

/// PURE: the id of the transition that moves issue `key` to a status of
/// `category` (CF-6), out of Jira's answer to `GET issue/{key}/transitions`:
/// the one leading to the status called `name` when there is one, else the
/// first leading to any status of that category, in the workflow's own
/// order. A workflow offers only the moves it allows from where the issue
/// is, so none at all is [`TrackerError::Unsupported`], said in words.
pub(crate) fn pick_transition(
    v: &Value,
    key: &str,
    category: &str,
    name: Option<&str>,
) -> Result<String, TrackerError> {
    let offered: Vec<(&str, &str, &str)> = v["transitions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["isAvailable"].as_bool() != Some(false))
        .filter_map(|t| {
            let id = t["id"].as_str()?;
            (!id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())).then_some(
                (
                    id,
                    t["to"]["name"].as_str().unwrap_or_default(),
                    map_status_category(t["to"]["statusCategory"]["key"].as_str()),
                ),
            )
        })
        .collect();
    let by_name = name.and_then(|n| {
        offered
            .iter()
            .find(|(_, to, _)| super::same_status_name(to, n))
    });
    // Done with no name (the board's plain Done lane): a workflow can offer
    // "Won't Do" or "Cancelled" ahead of "Done" in the same category, so a
    // completed-sounding target comes first (w39-4).
    let completed = (category == "done")
        .then(|| {
            offered
                .iter()
                .find(|(_, to, c)| *c == "done" && normalize_resolution(to) == "completed")
        })
        .flatten();
    match by_name
        .or(completed)
        .or_else(|| offered.iter().find(|(_, _, c)| *c == category))
    {
        Some((id, _, _)) => Ok(id.to_string()),
        None => {
            let mut reachable: Vec<&str> = offered
                .iter()
                .map(|(_, to, _)| *to)
                .filter(|to| !to.is_empty())
                .collect();
            reachable.dedup();
            let wanted = name.unwrap_or_else(|| super::category_label(category));
            Err(TrackerError::Unsupported(if reachable.is_empty() {
                format!("{key}'s workflow allows no move from its current status")
            } else {
                format!(
                    "{key}'s workflow has no move to {wanted} from its current status; it \
                     allows: {}",
                    reachable
                        .iter()
                        .take(8)
                        .map(|r| r.chars().take(60).collect::<String>())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }))
        }
    }
}

/// A resolution name → completed | not_planned | duplicate. Conservative:
/// only names that plainly say "not done" or "duplicate" are told apart;
/// everything else (Done, Fixed, a custom name) is `completed`.
pub fn normalize_resolution(name: &str) -> String {
    let n = name.trim().to_lowercase().replace('\u{2019}', "'");
    if n.contains("duplicate") {
        return "duplicate".into();
    }
    const NOT_PLANNED: &[&str] = &[
        "won't do",
        "wont do",
        "won't fix",
        "wont fix",
        "declined",
        "cancelled",
        "canceled",
        "rejected",
        "obsolete",
    ];
    if NOT_PLANNED.contains(&n.as_str()) {
        "not_planned".into()
    } else {
        "completed".into()
    }
}

/// The `fixVersions` field → the version names, in the tracker's order.
/// Cloud and Data Center send the same shape (`[{ id, name, released, … }]`).
pub(crate) fn fix_versions(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|vs| {
            vs.iter()
                .filter_map(|v| v["name"].as_str())
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The `duedate` field → the due date, `YYYY-MM-DD`. Cloud and Data Center
/// both send a bare date string (or null); anything not a calendar date is
/// dropped rather than stored as third-party text.
pub(crate) fn due_date(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|d| crate::store::parse_due_date(d).is_some())
        .map(str::to_string)
}

/// Jira's priority (`fields.priority`, `{ "name": "High", … }`) → fleet's
/// `urgent | high | medium | low`. The names of Jira's default schemes and
/// of the older Data Center one; a site's own names (`P1`) are `None`
/// rather than a guess.
pub(crate) fn priority(v: &Value) -> Option<String> {
    let name = v["name"].as_str()?.trim().to_ascii_lowercase();
    let p = match name.as_str() {
        "highest" | "blocker" | "critical" => "urgent",
        "high" | "major" => "high",
        "medium" => "medium",
        "low" | "lowest" | "minor" | "trivial" => "low",
        _ => return None,
    };
    Some(p.to_string())
}

/// `fields.labels` (an array of strings) → the label names, in order.
pub(crate) fn labels(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// The names a story-points field goes by: company-managed projects'
/// "Story Points", team-managed ones' "Story point estimate".
const STORY_POINTS_NAMES: [&str; 2] = ["story points", "story point estimate"];

/// The story-points custom field's id among `/field`'s answer: a number
/// field named as [`STORY_POINTS_NAMES`] (a `…:float` custom field, or
/// Jira Software's own `jsw-story-points`), the first name winning when a
/// site has both. `None` when the site has none.
pub(crate) fn story_points_field(fields: &Value) -> Option<String> {
    let fs = fields.as_array()?;
    STORY_POINTS_NAMES.iter().find_map(|want| {
        fs.iter()
            .find(|f| {
                let custom = f["schema"]["custom"].as_str().unwrap_or_default();
                let number = f["schema"]["type"] == "number" || custom.ends_with(":float");
                f["custom"] != false
                    && number
                    && f["name"]
                        .as_str()
                        .is_some_and(|n| n.trim().eq_ignore_ascii_case(want))
            })
            .and_then(|f| f["id"].as_str())
            .map(str::to_string)
    })
}

/// The estimate: the story points when the field has a number, else the
/// original time estimate (`timeoriginalestimate`, seconds) in hours.
/// `(None, None)` when neither is set.
pub(crate) fn estimate(
    points: &Value,
    original_secs: &Value,
) -> (Option<crate::store::Estimate>, Option<String>) {
    use crate::store::Estimate;
    if let Some(p) = points.as_f64().and_then(Estimate::new) {
        return (Some(p), Some("points".into()));
    }
    match original_secs
        .as_f64()
        .and_then(|s| Estimate::new(s / 3600.0))
    {
        Some(h) => (Some(h), Some("hours".into())),
        None => (None, None),
    }
}

/// The sprint field's value → (the current sprint's name, it is active). An
/// active sprint wins; else the newest future one; closed ones are history.
pub(crate) fn current_sprint(v: &Value) -> (Option<String>, bool) {
    let Some(list) = v.as_array() else {
        return (None, false);
    };
    // Cloud answers objects; Data Center's v2 often the legacy string
    // `com.atlassian.greenhopper.service.sprint.Sprint@1a2b[id=5,…,
    // state=ACTIVE,name=PLAT Sprint 3,…]`. Both become (state, name).
    let sprints: Vec<(String, Option<String>)> = list
        .iter()
        .map(|s| match s {
            Value::String(t) => (
                legacy_field(t, "state").unwrap_or_default().to_lowercase(),
                legacy_field(t, "name"),
            ),
            _ => (
                s["state"].as_str().unwrap_or_default().to_lowercase(),
                s["name"].as_str().map(str::to_string),
            ),
        })
        .collect();
    if let Some((_, n)) = sprints.iter().find(|(st, _)| st == "active") {
        return (n.clone(), true);
    }
    (
        sprints
            .iter()
            .rev()
            .find(|(st, _)| st == "future")
            .and_then(|(_, n)| n.clone()),
        false,
    )
}

/// `key=value` out of a legacy `Sprint@…[a=1,name=X,…]` string. A name may
/// hold a comma, so it runs to the next `,<word>=`.
fn legacy_field(t: &str, key: &str) -> Option<String> {
    let body = t.split_once('[')?.1.trim_end_matches(']');
    let start = body
        .match_indices(&format!("{key}="))
        .find(|(i, _)| *i == 0 || body.as_bytes()[i - 1] == b',')?
        .0
        + key.len()
        + 1;
    let rest = &body[start..];
    let end = rest
        .match_indices(',')
        .find(|(i, _)| {
            let after = &rest[i + 1..];
            after
                .split_once('=')
                .is_some_and(|(k, _)| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    let v = rest[..end].trim();
    (!v.is_empty() && v != "<null>").then(|| v.to_string())
}

/// Plain text out of an Atlassian Document Format value, at most
/// [`DESCRIPTION_MAX_CHARS`] characters, with the description's length at the
/// tracker before that cap. A plain string (API v2, or a renderer) is taken
/// as is.
///
/// **A COMPLETE description reports exactly the length of the text it
/// returns.** `mcp::guard::fence_ticket` writes its "there is more" notice
/// whenever the reported length exceeds what it shows, so a count even one
/// character above the excerpt claims a cut on a description nothing was cut
/// from — which the trailing block separator the normalisation below erases
/// used to do for every ADF document, and a trailing newline for every v2
/// string. So whenever the walk left nothing out and the normalised text
/// still fits the cap, the length reported is that text's own, counted
/// AFTER the same normalisation: the count and the string cannot drift.
///
/// Only a description that really was cut reports the walk's running total,
/// which may run a few block separators above the text it returns — that
/// number exists to say "there is more", and there genuinely is.
///
/// [`adf_walk`] stops *appending* to the excerpt once it reaches the cap (so
/// this stays cheap on a huge document), but keeps *counting* every node's
/// text regardless: the response is already downloaded and deserialised, so
/// walking the rest of an in-memory [`Value`] is not the expensive part, and
/// refusing to count would make the true length wrong for the common case of
/// a description spread across several blocks (a heading, paragraphs, a
/// list) that individually stay small but add up past the cap.
pub fn adf_excerpt(v: &Value) -> (Option<String>, Option<i64>) {
    match adf_capped(v, DESCRIPTION_MAX_CHARS) {
        Some((text, chars)) => (Some(text), Some(chars)),
        None => (None, None),
    }
}

/// [`adf_excerpt`]'s walk at any `cap`: the text (at most `cap` characters)
/// and the length to report for it, by the C1 rule above.
fn adf_capped(v: &Value, cap: usize) -> Option<(String, i64)> {
    let mut acc = Acc::default();
    match v {
        Value::String(s) => acc.take_string(s),
        Value::Object(_) => adf_walk(v, &mut acc, cap),
        _ => return None,
    }
    let text = normalized(&acc.out);
    if text.is_empty() {
        return None;
    }
    let shown = text.chars().count() as i64;
    if !acc.cut && shown <= cap as i64 {
        // Nothing was left out of the walk, and the cap below will take
        // nothing either: the whole description is what is returned.
        return Some((text, shown));
    }
    Some((text.chars().take(cap).collect(), acc.total.max(shown)))
}

/// One body's whitespace normalisation, shared by [`adf_excerpt`] and
/// [`adf_text`]: trailing spaces off every line, then the ends trimmed.
/// [`adf_excerpt`] counts a complete description AFTER this, so what it
/// reports and what it returns are normalised the same way.
fn normalized(out: &str) -> String {
    out.lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// What [`adf_walk`] accumulates: the excerpt, its length, the whole
/// description's length, and whether anything was left out.
#[derive(Default)]
struct Acc {
    /// The text so far, appended to only while it is at or under `cap`.
    out: String,
    /// `out`'s length in characters, TRACKED rather than recounted. The
    /// guard is evaluated once per node, and an `out.chars().count()` there
    /// made the walk O(nodes x cap) on tracker-controlled input.
    shown: usize,
    /// Every node's contribution, counted even after `out` stopped growing.
    total: i64,
    /// A node's text was left OUT because `out` was already at `cap`: the
    /// text returned is then genuinely short of the description, whatever
    /// the whitespace normalisation later does to its length.
    cut: bool,
}

impl Acc {
    /// A plain-string body (Jira API v2, or a renderer): taken whole, the
    /// caller's cap applied to the normalised text.
    fn take_string(&mut self, s: &str) {
        self.out.push_str(s);
        self.shown = s.chars().count();
        self.total = self.shown as i64;
    }

    /// One node's contributed text: always counted, appended while `out` has
    /// not yet passed `cap`.
    fn push(&mut self, s: &str, cap: usize) {
        if s.is_empty() {
            return;
        }
        let n = s.chars().count();
        self.total += n as i64;
        if self.shown <= cap {
            self.out.push_str(s);
            self.shown += n;
        } else {
            self.cut = true;
        }
    }

    /// A block's trailing separator: counted like any contribution, but a
    /// dropped one never counts as content cut — it is whitespace the
    /// normalisation may erase anyway (and when real text is missing, the
    /// text's own length is past the cap, which says so on its own).
    fn end_block(&mut self, cap: usize) {
        self.total += 1;
        if self.shown <= cap && !self.out.ends_with('\n') {
            self.out.push('\n');
            self.shown += 1;
        }
    }
}

/// `cap` is [`DESCRIPTION_MAX_CHARS`] for [`adf_excerpt`]'s 2k excerpt, and
/// [`super::DESCRIBE_MAX_CHARS`] for [`adf_text`]'s whole-description answer
/// — the same walk, stopped at a different ceiling. See [`Acc`] for what
/// each field of the accumulator promises.
fn adf_walk(node: &Value, acc: &mut Acc, cap: usize) {
    let attrs = &node["attrs"];
    let contribution: &str = match node["type"].as_str().unwrap_or_default() {
        "text" => node["text"].as_str().unwrap_or_default(),
        "hardBreak" => "\n",
        "mention" => attrs["text"].as_str().unwrap_or("@someone"),
        "emoji" => attrs["shortName"].as_str().unwrap_or_default(),
        "inlineCard" | "blockCard" => attrs["url"].as_str().unwrap_or_default(),
        "status" => attrs["text"].as_str().unwrap_or_default(),
        "listItem" => "- ",
        _ => "",
    };
    acc.push(contribution, cap);
    if let Some(children) = node["content"].as_array() {
        for c in children {
            adf_walk(c, acc, cap);
        }
    }
    if matches!(
        node["type"].as_str(),
        Some("paragraph" | "heading" | "codeBlock" | "blockquote" | "rule" | "listItem")
    ) {
        acc.end_block(cap);
    }
}

/// The WHOLE plain text of an ADF value, at most `cap` characters, with its
/// true length — the same walk and the same C1 counting as [`adf_excerpt`],
/// at `describe`'s much higher ceiling ([`super::DESCRIBE_MAX_CHARS`]). The
/// length is not decoration: a description past that ceiling is cut, and
/// `describe` must be able to say so ("shown N of M") instead of serving
/// the first 32,000 characters as the whole requirement.
pub fn adf_text(v: &Value, cap: usize) -> Option<super::FullDescription> {
    adf_capped(v, cap).map(|(text, chars)| super::FullDescription { text, chars })
}

/// The issue key a Jira URL path names.
pub(crate) fn key_in_path(path: &str) -> Option<String> {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let path = path.split('#').next().unwrap_or(path);
    if let Some(k) = path
        .strip_prefix("browse/")
        .map(|k| k.split('/').next().unwrap_or(k))
    {
        if is_key(k) {
            return Some(k.to_ascii_uppercase());
        }
    }
    query
        .split(['&', '#'])
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "selectedIssue")
        .map(|(_, v)| v)
        .filter(|v| is_key(v))
        .map(str::to_ascii_uppercase)
}

/// Longest project key. Cloud stops at 10; Data Center lets an admin raise
/// `jira.projectkey.maxlength`, so this is an upper bound on the shape, not
/// Cloud's limit. With the dash and up to 7 digits a key stays inside
/// [`KEY_MAX_CHARS`](super::sync::KEY_MAX_CHARS).
pub const KEY_PREFIX_MAX_CHARS: usize = 50;

/// `ABC-123`: a letter, then letters/digits/underscore (at most
/// [`KEY_PREFIX_MAX_CHARS`]), a dash, digits; the whole within
/// `KEY_MAX_CHARS`. Every Jira adapter's snapshot AND fetch go through this
/// one shape, so what the sync stores is what a lookup asks for.
pub(crate) fn is_key(s: &str) -> bool {
    let Some((p, n)) = s.split_once('-') else {
        return false;
    };
    s.len() <= super::sync::KEY_MAX_CHARS
        && p.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && (2..=KEY_PREFIX_MAX_CHARS).contains(&p.len())
        && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && (1..=7).contains(&n.len())
        && n.chars().all(|c| c.is_ascii_digit())
}

/// Keys with one of `prefixes` in free text, case-insensitive, bounded by
/// non-alphanumerics (C11), upper-cased, in order, without repeats.
pub fn keys_in_text(text: &str, prefixes: &[String]) -> Vec<String> {
    if prefixes.is_empty() {
        return Vec::new();
    }
    let alternation = prefixes
        .iter()
        .map(|p| regex::escape(p))
        .collect::<Vec<_>>()
        .join("|");
    // The regex crate has no lookaround; the boundary is checked by hand.
    let Ok(re) = regex::Regex::new(&format!(r"(?i)({alternation})-(\d{{1,7}})")) else {
        return Vec::new();
    };
    let bytes = text.as_bytes();
    let mut out: Vec<String> = Vec::new();
    for m in re.find_iter(text) {
        let before_ok = m.start() == 0 || !bytes[m.start() - 1].is_ascii_alphanumeric();
        let after_ok = m.end() == bytes.len() || !bytes[m.end()].is_ascii_alphanumeric();
        if before_ok && after_ok {
            let k = m.as_str().to_ascii_uppercase();
            if !out.contains(&k) {
                out.push(k);
            }
        }
    }
    out
}

/// [`keys_in_text`] over the words of `text` that are not URLs: a key in
/// another site's URL is not this tracker's. (Each adapter's `recognize`
/// reads its own site's URLs first, by host.)
pub fn keys_in_prose(text: &str, prefixes: &[String]) -> Vec<String> {
    // Words split on whitespace AND on the brackets and commas prose glues a
    // URL to a key with — `ABC-1(https://…/ABC-9)` — so dropping the
    // URL-bearing word keeps the key beside it.
    let prose: String = text
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ','))
        .filter(|w| !w.is_empty() && !w.contains("://"))
        .collect::<Vec<_>>()
        .join(" ");
    keys_in_text(&prose, prefixes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_after_is_bounded_for_jira_too() {
        let r = Response::new(429, "").with_header("Retry-After", "4000000000000000000");
        assert_eq!(
            check(&r, Call::Other),
            Err(TrackerError::RateLimited {
                retry_after_secs: Some(MAX_RETRY_AFTER_SECS)
            })
        );
        let r = Response::new(503, "").with_header("Retry-After", "7200");
        assert_eq!(
            check(&r, Call::View),
            Err(TrackerError::RateLimited {
                retry_after_secs: Some(MAX_RETRY_AFTER_SECS)
            })
        );
    }

    /// TASK-408: a 4xx keeps Jira's reason — `errorMessages` first, then
    /// `errors` by field — so a refused create can be diagnosed.
    #[test]
    fn a_4xx_keeps_jiras_reason_and_a_5xx_does_not_read_the_body() {
        let body = json!({
            "errorMessages": ["Some fields\nare wrong."],
            "errors": {
                "summary": "You must specify a summary of the issue.",
                "customfield_10010": "Team is required.",
            }
        });
        let r = Response::json(400, &body);
        assert_eq!(
            check(&r, Call::Other),
            Err(TrackerError::Invalid(
                "HTTP 400: Some fields are wrong.; customfield_10010: Team is required.; \
                 summary: You must specify a summary of the issue."
                    .into()
            ))
        );
        // Not JSON, or nothing in either list: the status alone.
        let r = Response::new(400, "<html>Bad Request</html>");
        assert_eq!(
            check(&r, Call::Other),
            Err(TrackerError::Invalid("HTTP 400".into()))
        );
        let r = Response::json(422, &json!({ "errorMessages": [], "errors": {} }));
        assert_eq!(
            check(&r, Call::Other),
            Err(TrackerError::Invalid("HTTP 422".into()))
        );
        let r = Response::json(500, &body);
        assert_eq!(
            check(&r, Call::Other),
            Err(TrackerError::Invalid("HTTP 500".into()))
        );
    }

    /// The detail is one line, bounded, and redacted before the bound.
    #[test]
    fn a_rejection_detail_is_bounded_and_redacted() {
        let token = format!("ATATT3xFfGF0{}", "a".repeat(40));
        let body = json!({
            "errorMessages": [format!("token {token} refused")],
            "errors": { "customfield_1": "x".repeat(2000) },
        });
        let d = rejection_detail(serde_json::to_vec(&body).unwrap().as_slice()).unwrap();
        assert!(!d.contains("ATATT"), "{d}");
        assert!(d.contains(crate::logging::REDACTED), "{d}");
        assert_eq!(d.chars().count(), REJECTION_MAX_CHARS);
        assert!(d.ends_with('…'));
        assert!(!d.chars().any(char::is_control));
        // A body past the read limit is not parsed at all.
        let huge = json!({ "errorMessages": ["x".repeat(REJECTION_BODY_MAX_BYTES)] });
        assert_eq!(
            rejection_detail(serde_json::to_vec(&huge).unwrap().as_slice()),
            None
        );
    }

    /// Only a required field with no default that the body leaves out is
    /// named; Cloud lists them as `fields`, Data Center as `values`.
    #[test]
    fn the_required_fields_fleet_leaves_out_are_named_never_filled() {
        let sent = create_issue_body("PD", "10002", "A task", Value::Null, None);
        let list = json!([
            { "fieldId": "project", "name": "Project", "required": true, "hasDefaultValue": false },
            { "fieldId": "summary", "name": "Summary", "required": true, "hasDefaultValue": false },
            { "fieldId": "reporter", "name": "Reporter", "required": true, "hasDefaultValue": true },
            { "fieldId": "labels", "name": "Labels", "required": false, "hasDefaultValue": false },
            { "fieldId": "customfield_10010", "name": "Team", "required": true, "hasDefaultValue": false },
            { "fieldId": "description", "name": "Description", "required": true, "hasDefaultValue": false },
        ]);
        let want = vec![
            "Team (customfield_10010)".to_string(),
            // Not sent: an empty description is left out of the body.
            "Description (description)".to_string(),
        ];
        assert_eq!(
            required_fields_unfilled(&json!({ "fields": list }), &sent),
            want
        );
        assert_eq!(
            required_fields_unfilled(&json!({ "values": list }), &sent),
            want
        );
        assert!(required_fields_unfilled(&json!({}), &sent).is_empty());
    }

    #[test]
    fn a_key_inside_a_url_is_not_prose() {
        let p = vec!["ABC".to_string()];
        assert_eq!(
            keys_in_prose(
                "ABC-1 then https://partner.atlassian.net/browse/ABC-9 and (https://x.example/b?selectedIssue=ABC-8) abc-2",
                &p
            ),
            vec!["ABC-1", "ABC-2"]
        );
    }

    /// A key glued to a URL by a bracket or a comma is still prose: only
    /// the URL-bearing word is dropped, not the key beside it.
    #[test]
    fn a_key_glued_to_a_url_by_a_bracket_or_comma_is_still_prose() {
        let p = vec!["ABC".to_string()];
        assert_eq!(
            keys_in_prose(
                "ABC-1(https://partner.atlassian.net/browse/ABC-9) then ABC-2,https://x.example/ABC-8, and (ABC-3)",
                &p
            ),
            vec!["ABC-1", "ABC-2", "ABC-3"]
        );
    }

    #[test]
    fn a_legacy_sprint_string_reads_like_an_object() {
        let v = json!([
            "com.atlassian.greenhopper.service.sprint.Sprint@1a2b[id=4,rapidViewId=1,state=CLOSED,name=PLAT Sprint 2,startDate=2026-08-01,endDate=<null>,sequence=4]",
            "com.atlassian.greenhopper.service.sprint.Sprint@3c4d[id=5,rapidViewId=1,state=ACTIVE,name=PLAT Sprint 3, the one,startDate=2026-09-15,endDate=<null>,sequence=5]"
        ]);
        assert_eq!(
            current_sprint(&v),
            (Some("PLAT Sprint 3, the one".into()), true)
        );
        let v = json!([{"state": "future", "name": "Next"}]);
        assert_eq!(current_sprint(&v), (Some("Next".into()), false));
        assert_eq!(current_sprint(&json!(["garbage"])), (None, false));
    }

    /// `adf_text` serves the WHOLE description, not the 2k excerpt: a body
    /// past [`DESCRIPTION_MAX_CHARS`] is not cut there, only at its own `cap`.
    #[test]
    fn adf_text_is_capped_at_its_own_ceiling_not_the_excerpts() {
        let long = json!({"type":"doc","content":[{"type":"paragraph","content":[
            {"type":"text","text": "x".repeat(DESCRIPTION_MAX_CHARS * 3)}]}]});
        let cap = DESCRIPTION_MAX_CHARS * 2;
        let d = adf_text(&long, cap).unwrap();
        assert_eq!(d.text.chars().count(), cap);
        // The cut is reported: the true length, not the capped one.
        assert!(
            d.chars >= (DESCRIPTION_MAX_CHARS * 3) as i64,
            "a cut description reports its true length, got {}",
            d.chars
        );
        // Under the cap: the whole thing, past DESCRIPTION_MAX_CHARS, and a
        // length equal to what is returned (no notice on an uncut body).
        let short_of_cap = json!({"type":"doc","content":[{"type":"paragraph","content":[
            {"type":"text","text": "x".repeat(DESCRIPTION_MAX_CHARS + 500)}]}]});
        let d = adf_text(&short_of_cap, cap).unwrap();
        assert_eq!(d.text.chars().count(), DESCRIPTION_MAX_CHARS + 500);
        assert_eq!(d.chars, (DESCRIPTION_MAX_CHARS + 500) as i64);
        assert_eq!(adf_text(&Value::Null, cap), None);
        assert_eq!(adf_text(&json!({"type":"doc","content":[]}), cap), None);
        let d = adf_text(&json!("plain string body"), cap).unwrap();
        assert_eq!(d.text, "plain string body");
        assert_eq!(d.chars, 17);
        // A plain (v2) string past the cap: cut, true length kept.
        let d = adf_text(&json!("y".repeat(cap + 7)), cap).unwrap();
        assert_eq!(d.text.chars().count(), cap);
        assert_eq!(d.chars, (cap + 7) as i64);
    }

    /// The C1 rule, at the unit the drift lived in: a description nothing was
    /// cut from reports EXACTLY the length of the text it returns, so
    /// `fence_ticket`'s `full > shown` comparison writes no notice. Both Jira
    /// shapes: an ADF document (Cloud), where the trailing block separator
    /// used to add one per block, and a plain v2 string (Data Center), where
    /// trailing whitespace used to add its own.
    #[test]
    fn a_complete_description_reports_the_length_it_returns() {
        for (what, body) in [
            (
                "one ADF paragraph",
                json!({"type":"doc","content":[{"type":"paragraph","content":[
                    {"type":"text","text":"hello"}]}]}),
            ),
            (
                "three ADF paragraphs",
                json!({"type":"doc","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"aaa"}]},
                    {"type":"paragraph","content":[{"type":"text","text":"bbb"}]},
                    {"type":"paragraph","content":[{"type":"text","text":"ccc"}]}]}),
            ),
            ("a plain v2 string", json!("hello")),
            (
                "a plain v2 string with trailing whitespace",
                json!("hello  \n\n"),
            ),
            (
                "an ADF list",
                json!({"type":"doc","content":[
                {"type":"bulletList","content":[
                    {"type":"listItem","content":[{"type":"paragraph","content":[
                        {"type":"text","text":"one"}]}]},
                    {"type":"listItem","content":[{"type":"paragraph","content":[
                        {"type":"text","text":"two"}]}]}]}]}),
            ),
        ] {
            let (excerpt, chars) = adf_excerpt(&body);
            let excerpt = excerpt.unwrap_or_else(|| panic!("{what}: a description"));
            assert_eq!(
                chars,
                Some(excerpt.chars().count() as i64),
                "{what}: a complete description must report its own length, \
                 else fence_ticket cries wolf (got {excerpt:?})"
            );
        }
        assert_eq!(
            adf_excerpt(&json!("hello")),
            (Some("hello".into()), Some(5))
        );
    }

    /// The other half: a description that really was cut still reports more
    /// than it shows, so the notice does fire. Exact figures, not a
    /// tolerance — the walk's count is deterministic.
    #[test]
    fn a_cut_description_reports_more_than_it_shows() {
        let long = "x".repeat(DESCRIPTION_MAX_CHARS + 500);
        // One ADF paragraph: its text, plus the one block separator.
        let (excerpt, chars) = adf_excerpt(
            &json!({"type":"doc","content":[{"type":"paragraph","content":[
                {"type":"text","text": long}]}]}),
        );
        assert_eq!(excerpt.unwrap().chars().count(), DESCRIPTION_MAX_CHARS);
        assert_eq!(chars, Some((DESCRIPTION_MAX_CHARS + 500 + 1) as i64));
        // A plain v2 string: its own length, nothing added.
        let (excerpt, chars) = adf_excerpt(&json!(long));
        assert_eq!(excerpt.unwrap().chars().count(), DESCRIPTION_MAX_CHARS);
        assert_eq!(chars, Some((DESCRIPTION_MAX_CHARS + 500) as i64));
    }

    /// Many small blocks: the append guard stops the excerpt at the cap while
    /// the walk keeps counting, so the reported length is the whole
    /// description's (40 paragraphs of 100 characters, plus one separator
    /// each), not the ~2000 the excerpt stopped at.
    #[test]
    fn many_small_blocks_are_all_counted() {
        let paragraphs: Vec<Value> = (0..40)
            .map(|_| json!({"type":"paragraph","content":[{"type":"text","text":"x".repeat(100)}]}))
            .collect();
        let (excerpt, chars) = adf_excerpt(&json!({"type":"doc","content": paragraphs}));
        assert_eq!(excerpt.unwrap().chars().count(), DESCRIPTION_MAX_CHARS);
        assert_eq!(chars, Some(40 * 100 + 40));
    }
}
