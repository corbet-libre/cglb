//! Recorded-fixture tests for the read and edit side of the GitLab relay driver (GitLab's documented response
//! shapes; no live call was made).

use cfrg::relay::{merge::Patch, model::IssueState};
use cglb::relay::{GitlabRelay, Path, Token};
use wiremock::matchers::{body_string_contains, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "glpat-FIXTURETOKEN000000";

fn fx(name: &str) -> serde_json::Value {
    let p = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn ok(code: u16, f: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(fx(f))
}

async fn server() -> (MockServer, GitlabRelay, Path) {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v4/user"))
        .and(header("PRIVATE-TOKEN", TOKEN))
        .respond_with(ok(200, "user.json"))
        .mount(&s)
        .await;
    let host = s.uri().trim_start_matches("http://").to_string();
    let r = GitlabRelay::new(&host, &Token::new(TOKEN), true)
        .await
        .unwrap();
    (s, r, Path::parse("grp/demo").unwrap())
}

const ISSUE: &str = "/api/v4/projects/grp%2Fdemo/issues/7";

#[tokio::test]
async fn read_returns_the_object_and_skips_system_notes() {
    let (s, r, p) = server().await;
    Mock::given(method("GET"))
        .and(path(ISSUE))
        .respond_with(ok(200, "issue_get.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{ISSUE}/notes")))
        .and(query_param("sort", "asc"))
        .respond_with(ok(200, "issue_notes.json"))
        .mount(&s)
        .await;
    let o = r.issue_read(&p, 7).await.unwrap().expect("found");
    assert_eq!(
        (o.number, o.author.id.as_str(), o.author.login.as_str()),
        (7, "2001", "tanuki")
    );
    assert_eq!(o.snap.state, Some(IssueState::Closed));
    assert!(o.confidential);
    assert!(o.snap.assignees.contains("hubot"));
    assert_eq!(o.updated_at, 1_794_562_200);
    assert_eq!(
        o.comments.iter().map(|c| c.id).collect::<Vec<_>>(),
        [601, 603]
    );
    assert_eq!(o.comments[1].author.id, "44416965");
}

#[tokio::test]
async fn only_a_definitive_404_or_410_is_gone() {
    for (code, gone) in [
        (404, true),
        (410, true),
        (403, false),
        (500, false),
        (429, false),
    ] {
        let (s, r, p) = server().await;
        Mock::given(method("GET"))
            .and(path(ISSUE))
            .respond_with(
                ResponseTemplate::new(code).set_body_json(serde_json::json!({"message": "x"})),
            )
            .mount(&s)
            .await;
        let got = r.issue_read(&p, 7).await;
        if gone {
            assert!(matches!(got, Ok(None)), "{code}");
        } else {
            assert_eq!(
                got.unwrap_err().status(),
                Some(code),
                "{code} must stay an error"
            );
        }
    }
}

#[tokio::test]
async fn edit_sends_state_labels_and_the_new_assignee_set() {
    let (s, r, p) = server().await;
    Mock::given(method("GET"))
        .and(path(ISSUE))
        .respond_with(ok(200, "issue_get.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/users"))
        .and(query_param("username", "newbie"))
        .respond_with(ok(200, "users_lookup.json"))
        .mount(&s)
        .await;
    Mock::given(method("PUT"))
        .and(path(ISSUE))
        .and(body_string_contains("state_event=reopen"))
        .and(body_string_contains("title=New"))
        .and(body_string_contains("add_labels=bug"))
        .and(body_string_contains("remove_labels=old"))
        .and(body_string_contains("assignee_ids%5B%5D=2003"))
        .respond_with(ok(200, "issue_edited.json"))
        .expect(1)
        .mount(&s)
        .await;
    let patch = Patch {
        title: Some("New".into()),
        state: Some(IssueState::Open),
        labels_add: ["bug".to_string()].into(),
        labels_remove: ["old".to_string()].into(),
        assignees_add: ["newbie".to_string()].into(),
        assignees_remove: ["hubot".to_string()].into(),
        ..Default::default()
    };
    r.issue_edit(&p, 7, &patch).await.unwrap();
}

#[tokio::test]
async fn note_edit_and_delete() {
    let (s, r, p) = server().await;
    Mock::given(method("PUT"))
        .and(path(format!("{ISSUE}/notes/601")))
        .and(body_string_contains("body=edited"))
        .respond_with(ok(200, "note_edited.json"))
        .expect(1)
        .mount(&s)
        .await;
    r.note_edit(&p, 7, 601, "edited").await.unwrap();
    Mock::given(method("DELETE"))
        .and(path(format!("{ISSUE}/notes/601")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("{ISSUE}/notes/602")))
        .respond_with(ok(404, "error_404.json"))
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("{ISSUE}/notes/603")))
        .respond_with(ok(403, "error_403.json"))
        .mount(&s)
        .await;
    assert!(r.note_delete(&p, 7, 601).await.unwrap());
    assert!(
        r.note_delete(&p, 7, 602).await.unwrap(),
        "already gone counts as deleted"
    );
    assert_eq!(
        r.note_delete(&p, 7, 603).await.unwrap_err().status(),
        Some(403)
    );
}

#[tokio::test]
async fn issue_delete_treats_404_as_deleted() {
    let (s, r, p) = server().await;
    Mock::given(method("DELETE"))
        .and(path(ISSUE))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v4/projects/grp%2Fdemo/issues/8"))
        .respond_with(ok(404, "error_404.json"))
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v4/projects/grp%2Fdemo/issues/9"))
        .respond_with(ok(403, "error_403.json"))
        .mount(&s)
        .await;
    assert!(r.issue_delete(&p, 7).await.unwrap());
    assert!(r.issue_delete(&p, 8).await.unwrap());
    assert_eq!(r.issue_delete(&p, 9).await.unwrap_err().status(), Some(403));
}

#[tokio::test]
async fn recent_issues_for_the_marker_search() {
    let (s, r, p) = server().await;
    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo/issues"))
        .and(query_param("order_by", "created_at"))
        .and(query_param("sort", "desc"))
        .respond_with(ok(200, "issues_recent.json"))
        .mount(&s)
        .await;
    let found = r.issues_recent(&p).await.unwrap();
    assert_eq!(
        (found[0].number, found[0].author.id.as_str()),
        (9, "44416965")
    );
    assert!(cfrg::relay::forge::has_marker_line(
        &found[0].snap.body,
        "<!-- cforge:marker -->"
    ));
}

#[tokio::test]
async fn maintainer_lookup_and_project_id() {
    let (s, r, p) = server().await;
    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo/members/all/2001"))
        .respond_with(ok(200, "member_maintainer.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo/members/all/2002"))
        .respond_with(ok(200, "member_developer.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo/members/all/2999"))
        .respond_with(ok(404, "error_404.json"))
        .mount(&s)
        .await;
    assert!(r.is_maintainer(&p, 2001).await.unwrap());
    assert!(!r.is_maintainer(&p, 2002).await.unwrap());
    assert!(!r.is_maintainer(&p, 2999).await.unwrap());
    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo"))
        .respond_with(ok(200, "project_get.json"))
        .mount(&s)
        .await;
    assert_eq!(r.project_id(&p).await.unwrap(), Some(55));
    let ghost = Path::parse("grp/ghost").unwrap();
    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fghost"))
        .respond_with(ok(404, "error_404.json"))
        .mount(&s)
        .await;
    assert_eq!(r.project_id(&ghost).await.unwrap(), None);
}

#[tokio::test]
async fn errors_never_show_the_token() {
    let (s, r, p) = server().await;
    Mock::given(method("GET"))
        .and(path(ISSUE))
        .respond_with(ok(403, "error_403.json"))
        .mount(&s)
        .await;
    let e = r.issue_read(&p, 7).await.unwrap_err();
    let shown = format!("{e} {e:?} {r:?}");
    assert!(!shown.contains(TOKEN));
}

#[tokio::test]
async fn heads_flow_reads_and_the_cross_fork_merge_request() {
    let (s, r, p) = server().await;
    let fork = Path::parse("grp/cforge/demo").unwrap();
    Mock::given(method("GET"))
        .and(path("/api/v4/groups/grp%2Fcforge"))
        .respond_with(ok(200, "group_cforge.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/groups/grp%2Fnone"))
        .respond_with(ok(404, "error_404.json"))
        .mount(&s)
        .await;
    assert!(r
        .group_exists(&Path::parse("grp/cforge").unwrap())
        .await
        .unwrap());
    assert!(!r
        .group_exists(&Path::parse("grp/none").unwrap())
        .await
        .unwrap());

    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fcforge%2Fdemo"))
        .respond_with(ok(200, "project_fork.json"))
        .mount(&s)
        .await;
    let info = r.project_info(&fork).await.unwrap().expect("found");
    assert_eq!(
        (info.id, info.import_status.as_deref()),
        (55, Some("finished"))
    );

    Mock::given(method("GET"))
        .and(path(
            "/api/v4/projects/grp%2Fcforge%2Fdemo/repository/branches/cforge%2Fgl-7",
        ))
        .respond_with(ok(200, "branch_get.json"))
        .mount(&s)
        .await;
    assert_eq!(
        r.branch_tip(&fork, "cforge/gl-7").await.unwrap().as_deref(),
        Some("aa218f56b14c9653891f9e74264a383fa43fefbd")
    );
    assert_eq!(r.branch_tip(&fork, "absent").await.unwrap(), None);

    Mock::given(method("DELETE"))
        .and(path(
            "/api/v4/projects/grp%2Fcforge%2Fdemo/repository/branches/cforge%2Fgl-7",
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&s)
        .await;
    assert!(r.branch_delete(&fork, "cforge/gl-7").await.unwrap());
    assert!(
        r.branch_delete(&fork, "absent").await.unwrap(),
        "already gone counts as deleted"
    );

    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo/merge_requests/3"))
        .respond_with(ok(200, "mr_get.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo/merge_requests/8"))
        .respond_with(ok(404, "error_404.json"))
        .mount(&s)
        .await;
    let mr = r.merge_request_read(&p, 3).await.unwrap().expect("found");
    assert!(
        mr.merged
            && mr.state == "merged"
            && mr.head_sha.as_deref() == Some("bb218f56b14c9653891f9e74264a383fa43fefbd")
    );
    assert!(r.merge_request_read(&p, 8).await.unwrap().is_none());

    Mock::given(method("GET"))
        .and(path("/api/v4/projects/grp%2Fdemo/merge_requests"))
        .and(query_param("source_branch", "cforge/gl-7"))
        .respond_with(ok(200, "mr_list.json"))
        .mount(&s)
        .await;
    let list = r
        .merge_requests_from_branch(&p, "cforge/gl-7")
        .await
        .unwrap();
    assert_eq!(
        list.iter()
            .map(|m| (m.iid, m.source_project_id))
            .collect::<Vec<_>>(),
        [(4, 99), (3, 98)]
    );

    Mock::given(method("POST"))
        .and(path("/api/v4/projects/grp%2Fcforge%2Fdemo/merge_requests"))
        .and(body_string_contains("target_project_id=55"))
        .and(body_string_contains("source_branch=cforge%2Fgl-7"))
        .respond_with(ok(201, "mr_created.json"))
        .expect(1)
        .mount(&s)
        .await;
    let made = r
        .merge_request_open_from_fork(&fork, 55, "cforge/gl-7", "main", "T", "D")
        .await
        .unwrap();
    assert_eq!(
        (made.iid, made.state.as_str(), made.source_project_id),
        (5, "opened", 99)
    );
}
