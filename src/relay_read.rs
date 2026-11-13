//! The read and edit side of the GitLab relay driver: object reads with their notes, patches, note edits and
//! deletions, the marker search and the maintainer lookup (the rest of the `RouterForge` trait).
//!
//! Typed endpoints only. A status is kept as [`Error::Http`]; exactly 404 and 410 turn into `None`/`true`, nothing
//! else does. System notes (label, state and assignee changes GitLab writes itself) are not comments and are skipped.

use crate::relay::{api, api_status, Error, GitlabRelay, Path, Result};
use cfrg::relay::{
    forge::parse_rfc3339,
    merge::Patch,
    model::{Actor, CommentState, IssueState, ObjectState, Snap},
};
use gitlab::api::projects::issues::IssueStateEvent;
use gitlab::api::{self, projects, users, AsyncQuery, Pagination};
use serde::Deserialize;

/// Notes read per object; more than this is an error, never a silent cut.
pub const MAX_NOTES: usize = 1000;
/// Issues (newest first) the marker search looks at.
pub const MARKER_SEARCH_ISSUES: usize = 200;
/// The access level of a Maintainer; Owner is 50.
const MAINTAINER_LEVEL: u64 = 40;

#[derive(Deserialize)]
struct RawUser {
    id: u64,
    username: String,
}
#[derive(Deserialize)]
struct RawIssue {
    iid: u64,
    web_url: String,
    author: RawUser,
    title: String,
    description: Option<String>,
    state: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignees: Vec<RawUser>,
    updated_at: String,
    #[serde(default)]
    confidential: bool,
}
#[derive(Deserialize)]
struct RawNote {
    id: u64,
    body: String,
    author: RawUser,
    created_at: String,
    #[serde(default)]
    system: bool,
}
#[derive(Deserialize)]
struct RawProject {
    id: u64,
}
#[derive(Deserialize)]
struct RawMember {
    access_level: u64,
}
#[derive(Deserialize)]
struct Ignored {}

fn object_of(raw: RawIssue, notes: Vec<CommentState>) -> ObjectState {
    ObjectState {
        number: raw.iid,
        url: raw.web_url.clone(),
        author: Actor {
            id: raw.author.id.to_string(),
            login: raw.author.username.clone(),
        },
        snap: Snap {
            title: raw.title.clone(),
            body: raw.description.clone().unwrap_or_default(),
            state: Some(if raw.state == "closed" {
                IssueState::Closed
            } else {
                IssueState::Open
            }),
            labels: raw.labels.iter().cloned().collect(),
            assignees: raw.assignees.iter().map(|u| u.username.clone()).collect(),
        },
        confidential: raw.confidential,
        comments: notes,
        updated_at: parse_rfc3339(&raw.updated_at),
    }
}

fn gone(e: &Error) -> bool {
    matches!(e.status(), Some(404 | 410))
}

impl GitlabRelay {
    async fn issue_raw(&self, project: &Path, number: u64) -> Result<Option<RawIssue>> {
        let ep = projects::issues::Issue::builder()
            .project(project.as_str())
            .issue(number)
            .build()
            .map_err(api)?;
        match ep.query_async(&self.client).await.map_err(api_status) {
            Ok(raw) => Ok(Some(raw)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// One issue with its notes in creation order; `None` only on a definitive 404/410.
    pub async fn issue_read(&self, project: &Path, number: u64) -> Result<Option<ObjectState>> {
        let Some(raw) = self.issue_raw(project, number).await? else {
            return Ok(None);
        };
        let ep = projects::issues::notes::IssueNotes::builder()
            .project(project.as_str())
            .issue(number)
            .order_by(projects::issues::notes::NoteOrderBy::CreatedAt)
            .sort(api::common::SortOrder::Ascending)
            .build()
            .map_err(api)?;
        let notes: Vec<RawNote> = match api::paged(ep, Pagination::Limit(MAX_NOTES + 1))
            .query_async(&self.client)
            .await
            .map_err(api_status)
        {
            Ok(n) => n,
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        if notes.len() > MAX_NOTES {
            return Err(Error::Api(format!(
                "issue #{number} has more than {MAX_NOTES} notes"
            )));
        }
        let comments = notes
            .into_iter()
            .filter(|n| !n.system)
            .map(|n| CommentState {
                id: n.id,
                url: format!("{}#note_{}", raw.web_url, n.id),
                body: n.body,
                author: Actor {
                    id: n.author.id.to_string(),
                    login: n.author.username,
                },
                created_at: parse_rfc3339(&n.created_at),
            })
            .collect();
        Ok(Some(object_of(raw, comments)))
    }

    /// The newest issues (open and closed, no notes), for the marker search.
    pub async fn issues_recent(&self, project: &Path) -> Result<Vec<ObjectState>> {
        let ep = projects::issues::Issues::builder()
            .project(project.as_str())
            .order_by(projects::issues::IssueOrderBy::CreatedAt)
            .sort(api::common::SortOrder::Descending)
            .build()
            .map_err(api)?;
        let raw: Vec<RawIssue> = api::paged(ep, Pagination::Limit(MARKER_SEARCH_ISSUES))
            .query_async(&self.client)
            .await
            .map_err(api_status)?;
        Ok(raw.into_iter().map(|i| object_of(i, Vec::new())).collect())
    }

    async fn user_id(&self, username: &str) -> Result<Option<u64>> {
        #[derive(Deserialize)]
        struct U {
            id: u64,
            username: String,
        }
        let ep = users::Users::builder()
            .username(username)
            .build()
            .map_err(api)?;
        let found: Vec<U> = ep.query_async(&self.client).await.map_err(api_status)?;
        Ok(found
            .into_iter()
            .find(|u| u.username.eq_ignore_ascii_case(username))
            .map(|u| u.id))
    }

    /// Applies a patch in one `PUT`: title, description, state, label changes and the new assignee set.
    pub async fn issue_edit(&self, project: &Path, number: u64, patch: &Patch) -> Result<()> {
        let mut assignees: Option<Vec<u64>> = None;
        if !patch.assignees_add.is_empty() || !patch.assignees_remove.is_empty() {
            let Some(current) = self.issue_raw(project, number).await? else {
                return Err(Error::Http {
                    status: 404,
                    message: format!("issue #{number} is gone"),
                });
            };
            let mut ids: Vec<u64> = Vec::new();
            for u in &current.assignees {
                if !patch
                    .assignees_remove
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(&u.username))
                {
                    ids.push(u.id);
                }
            }
            for name in &patch.assignees_add {
                match self.user_id(name).await? {
                    Some(id) if !ids.contains(&id) => ids.push(id),
                    Some(_) => {}
                    None => {
                        return Err(Error::Http {
                            status: 422,
                            message: format!("no GitLab user `{name}`"),
                        })
                    }
                }
            }
            assignees = Some(ids);
        }
        let mut b = projects::issues::EditIssue::builder();
        b.project(project.as_str()).issue(number);
        if let Some(t) = &patch.title {
            b.title(t.as_str());
        }
        if let Some(d) = &patch.body {
            b.description(d.as_str());
        }
        if let Some(s) = patch.state {
            b.state_event(match s {
                IssueState::Open => IssueStateEvent::Reopen,
                IssueState::Closed => IssueStateEvent::Close,
            });
        }
        if !patch.labels_add.is_empty() {
            for l in &patch.labels_add {
                b.add_label(l.as_str());
            }
        }
        if !patch.labels_remove.is_empty() {
            for l in &patch.labels_remove {
                b.remove_label(l.as_str());
            }
        }
        match assignees {
            Some(ids) if ids.is_empty() => {
                b.unassign();
            }
            Some(ids) => {
                b.assignee_ids(ids.into_iter());
            }
            None => {}
        }
        let ep = b.build().map_err(api)?;
        let _: Ignored = ep.query_async(&self.client).await.map_err(api_status)?;
        Ok(())
    }

    pub async fn note_edit(&self, project: &Path, issue: u64, note: u64, body: &str) -> Result<()> {
        let ep = projects::issues::notes::EditIssueNote::builder()
            .project(project.as_str())
            .issue(issue)
            .note(note)
            .body(body)
            .build()
            .map_err(api)?;
        let _: Ignored = ep.query_async(&self.client).await.map_err(api_status)?;
        Ok(())
    }

    /// `true` when the note is deleted or was already gone (404/410).
    pub async fn note_delete(&self, project: &Path, issue: u64, note: u64) -> Result<bool> {
        let ep = projects::issues::notes::DeleteIssueNote::builder()
            .project(project.as_str())
            .issue(issue)
            .note(note)
            .build()
            .map_err(api)?;
        match api::ignore(ep)
            .query_async(&self.client)
            .await
            .map_err(api_status)
        {
            Ok(()) => Ok(true),
            Err(e) if gone(&e) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// `true` when the issue is deleted or was already gone (404/410). Needs the Owner role on the project.
    pub async fn issue_delete(&self, project: &Path, number: u64) -> Result<bool> {
        let ep = projects::issues::DeleteIssue::builder()
            .project(project.as_str())
            .issue(number)
            .build()
            .map_err(api)?;
        match api::ignore(ep)
            .query_async(&self.client)
            .await
            .map_err(api_status)
        {
            Ok(()) => Ok(true),
            Err(e) if gone(&e) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// Is the user (by id, inherited membership included) a Maintainer or Owner? A 404 is `false`.
    pub async fn is_maintainer(&self, project: &Path, user_id: u64) -> Result<bool> {
        let ep = projects::members::AllProjectMember::builder()
            .project(project.as_str())
            .user(user_id)
            .build()
            .map_err(api)?;
        match ep.query_async(&self.client).await.map_err(api_status) {
            Ok(RawMember { access_level }) => Ok(access_level >= MAINTAINER_LEVEL),
            Err(e) if gone(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The immutable project id of a path, `None` on a definitive 404/410.
    pub async fn project_id(&self, project: &Path) -> Result<Option<u64>> {
        let ep = projects::Project::builder()
            .project(project.as_str())
            .build()
            .map_err(api)?;
        match ep.query_async(&self.client).await.map_err(api_status) {
            Ok(RawProject { id }) => Ok(Some(id)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// A merge request as the pull-request-head flow needs it (Bridge design 3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRequestInfo {
    pub iid: u64,
    pub web_url: String,
    /// `opened`, `closed`, `merged` or `locked`.
    pub state: String,
    pub merged: bool,
    /// The head commit of the source branch, when GitLab reports one.
    pub head_sha: Option<String>,
    pub source_project_id: u64,
    pub source_branch: String,
    pub target_branch: String,
}

#[derive(Deserialize)]
struct RawMr {
    iid: u64,
    web_url: String,
    state: String,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    source_project_id: u64,
    #[serde(default)]
    source_branch: String,
    #[serde(default)]
    target_branch: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    author: Option<RawUser>,
    #[serde(default)]
    updated_at: String,
}

fn mr_of(raw: RawMr) -> MergeRequestInfo {
    MergeRequestInfo {
        iid: raw.iid,
        web_url: raw.web_url,
        merged: raw.state == "merged",
        state: raw.state,
        head_sha: raw.sha.filter(|s| !s.is_empty()),
        source_project_id: raw.source_project_id,
        source_branch: raw.source_branch,
        target_branch: raw.target_branch,
    }
}

/// A project as the fork flow needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: u64,
    /// `none` or `finished` once a fork import is done.
    pub import_status: Option<String>,
}

impl GitlabRelay {
    /// Does the group exist? A definitive 404/410 is `false`.
    pub async fn group_exists(&self, group: &Path) -> Result<bool> {
        let ep = api::groups::Group::builder()
            .group(group.as_str())
            .build()
            .map_err(api)?;
        match api::ignore(ep)
            .query_async(&self.client)
            .await
            .map_err(api_status)
        {
            Ok(()) => Ok(true),
            Err(e) if gone(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The id and fork-import state of a project; `None` on a definitive 404/410.
    pub async fn project_info(&self, project: &Path) -> Result<Option<ProjectInfo>> {
        #[derive(Deserialize)]
        struct P {
            id: u64,
            import_status: Option<String>,
        }
        let ep = projects::Project::builder()
            .project(project.as_str())
            .build()
            .map_err(api)?;
        match ep.query_async(&self.client).await.map_err(api_status) {
            Ok(P { id, import_status }) => Ok(Some(ProjectInfo { id, import_status })),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The commit a branch points at; `None` on a definitive 404/410.
    pub async fn branch_tip(&self, project: &Path, branch: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct C {
            id: String,
        }
        #[derive(Deserialize)]
        struct B {
            commit: C,
        }
        let ep = projects::repository::branches::Branch::builder()
            .project(project.as_str())
            .branch(branch)
            .build()
            .map_err(api)?;
        match ep.query_async(&self.client).await.map_err(api_status) {
            Ok(B { commit }) => Ok(Some(commit.id)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `true` when the branch is deleted or was already gone (404/410).
    pub async fn branch_delete(&self, project: &Path, branch: &str) -> Result<bool> {
        let ep = projects::repository::branches::DeleteBranch::builder()
            .project(project.as_str())
            // The client crate does not escape the branch in this endpoint (it does in `Branch`).
            .branch(path_escaped(branch))
            .build()
            .map_err(api)?;
        match api::ignore(ep)
            .query_async(&self.client)
            .await
            .map_err(api_status)
        {
            Ok(()) => Ok(true),
            Err(e) if gone(&e) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// One merge request: state, merged flag and head sha; `None` on a definitive 404/410.
    pub async fn merge_request_read(
        &self,
        project: &Path,
        iid: u64,
    ) -> Result<Option<MergeRequestInfo>> {
        let ep = projects::merge_requests::MergeRequest::builder()
            .project(project.as_str())
            .merge_request(iid)
            .build()
            .map_err(api)?;
        match ep.query_async(&self.client).await.map_err(api_status) {
            Ok(raw) => Ok(Some(mr_of(raw))),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// One merge request as the contribution flow reads it: the request itself and its notes in creation order
    /// (system notes skipped), as an object state (title, description, author, comments). `None` only on 404/410.
    pub async fn merge_request_object(
        &self,
        project: &Path,
        iid: u64,
    ) -> Result<Option<(MergeRequestInfo, ObjectState)>> {
        let ep = projects::merge_requests::MergeRequest::builder()
            .project(project.as_str())
            .merge_request(iid)
            .build()
            .map_err(api)?;
        let raw: RawMr = match ep.query_async(&self.client).await.map_err(api_status) {
            Ok(raw) => raw,
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let ep = projects::merge_requests::notes::MergeRequestNotes::builder()
            .project(project.as_str())
            .merge_request(iid)
            .order_by(projects::issues::notes::NoteOrderBy::CreatedAt)
            .sort(api::common::SortOrder::Ascending)
            .build()
            .map_err(api)?;
        let notes: Vec<RawNote> = match api::paged(ep, Pagination::Limit(MAX_NOTES + 1))
            .query_async(&self.client)
            .await
            .map_err(api_status)
        {
            Ok(n) => n,
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        if notes.len() > MAX_NOTES {
            return Err(Error::Api(format!(
                "merge request !{iid} has more than {MAX_NOTES} notes"
            )));
        }
        let author = raw.author.as_ref().map_or_else(
            || Actor {
                id: String::new(),
                login: String::new(),
            },
            |u| Actor {
                id: u.id.to_string(),
                login: u.username.clone(),
            },
        );
        let comments = notes
            .into_iter()
            .filter(|n| !n.system)
            .map(|n| CommentState {
                id: n.id,
                url: format!("{}#note_{}", raw.web_url, n.id),
                body: n.body,
                author: Actor {
                    id: n.author.id.to_string(),
                    login: n.author.username,
                },
                created_at: parse_rfc3339(&n.created_at),
            })
            .collect();
        let state = ObjectState {
            number: raw.iid,
            url: raw.web_url.clone(),
            author,
            snap: Snap {
                title: raw.title.clone(),
                body: raw.description.clone().unwrap_or_default(),
                state: Some(if raw.state == "opened" {
                    IssueState::Open
                } else {
                    IssueState::Closed
                }),
                ..Snap::default()
            },
            confidential: false,
            comments,
            updated_at: parse_rfc3339(&raw.updated_at),
        };
        Ok(Some((mr_of(raw), state)))
    }

    /// The newest merge requests of a project from one source branch (any state).
    pub async fn merge_requests_from_branch(
        &self,
        project: &Path,
        source_branch: &str,
    ) -> Result<Vec<MergeRequestInfo>> {
        let ep = projects::merge_requests::MergeRequests::builder()
            .project(project.as_str())
            .source_branch(source_branch)
            .order_by(projects::merge_requests::MergeRequestOrderBy::CreatedAt)
            .sort(api::common::SortOrder::Descending)
            .build()
            .map_err(api)?;
        let raw: Vec<RawMr> = api::paged(ep, Pagination::Limit(20))
            .query_async(&self.client)
            .await
            .map_err(api_status)?;
        Ok(raw.into_iter().map(mr_of).collect())
    }

    /// Opens a merge request FROM `source` (a relay fork) INTO the project `target_project_id`.
    pub async fn merge_request_open_from_fork(
        &self,
        source: &Path,
        target_project_id: u64,
        source_branch: &str,
        target_branch: &str,
        title: &str,
        description: &str,
    ) -> Result<MergeRequestInfo> {
        let ep = projects::merge_requests::CreateMergeRequest::builder()
            .project(source.as_str())
            .source_branch(source_branch)
            .target_branch(target_branch)
            .target_project_id(target_project_id)
            .title(title)
            .description(description)
            .build()
            .map_err(api)?;
        let raw: RawMr = ep.query_async(&self.client).await.map_err(api_status)?;
        Ok(mr_of(raw))
    }
}

fn path_escaped(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
