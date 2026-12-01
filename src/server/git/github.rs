//! Read-only GitHub lists for a repository: pull requests, issues and Actions
//! runs. Everything goes through the daemon host's `gh` like the PR summary,
//! so authentication, Enterprise hosts and proxies follow the user's `gh`.
use super::pull_request::{
    api_args, check_graphql, gh, git_text, graphql, invalid, remote_repository, text_field,
    upstream_repository,
};
use super::*;
use crate::server::protocol::{
    GitHubIssueItem, GitHubLabel, GitHubListQuery, GitHubListResponse, GitHubPullRequestItem,
    GitHubRunItem,
};
use serde_json::Value;

/// Rows per page for every list.
const PAGE_SIZE: u64 = 20;
/// Actions paging stops here (GitHub caps offset paging at 1,000 runs).
const RUN_PAGE_LIMIT: u64 = 50;
const LABEL_LIMIT: usize = 5;
const TITLE_LIMIT: usize = 512;
const SHORT_TEXT_LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListState {
    Open,
    Closed,
    All,
}

fn list_state(value: Option<&str>) -> Result<ListState> {
    match value.unwrap_or("open") {
        "open" => Ok(ListState::Open),
        "closed" => Ok(ListState::Closed),
        "all" => Ok(ListState::All),
        _ => Err(invalid("state must be open, closed, or all")),
    }
}

/// GraphQL cursors are opaque base64-like strings.
fn graphql_cursor(value: Option<&str>) -> Result<Option<String>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if value.len() > 256
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-:".contains(&b))
    {
        return Err(invalid("Invalid list cursor"));
    }
    Ok(Some(value.to_owned()))
}

fn run_page(value: Option<&str>) -> Result<u64> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(1);
    };
    value
        .parse::<u64>()
        .ok()
        .filter(|page| (1..=RUN_PAGE_LIMIT).contains(page))
        .ok_or_else(|| invalid("Invalid list cursor"))
}

/// The repository behind the current branch's upstream, else behind `origin`.
async fn repository(cwd: &Path) -> Result<(String, String)> {
    if let Ok((host, repository, _)) = upstream_repository(cwd).await {
        return Ok((host, repository));
    }
    let url = git_text(cwd, &["remote", "get-url", "--", "origin"])
        .await
        .map_err(|_| {
            invalid("No GitHub remote: the current branch has no upstream and there is no origin")
        })?;
    remote_repository(&url)
        .map_err(|_| invalid("The remote is not a GitHub HTTPS or SSH repository URL"))
}

/// Keeps a GitHub URL only when it points into this repository.
fn repository_url(value: &Value, pointer: &str, host: &str, repository: &str) -> String {
    let url = text_field(value, pointer);
    let prefix = format!("https://{host}/{repository}/");
    if url.len() > prefix.len()
        && url.len() <= 2048
        && url[..prefix.len()].eq_ignore_ascii_case(&prefix)
        && !url.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        url.to_owned()
    } else {
        String::new()
    }
}

fn short(value: &Value, pointer: &str) -> String {
    truncate_text(text_field(value, pointer), SHORT_TEXT_LIMIT).to_owned()
}

fn lower(value: &Value, pointer: &str) -> Option<String> {
    let text = text_field(value, pointer);
    (!text.is_empty())
        .then(|| truncate_text(&text.to_ascii_lowercase(), SHORT_TEXT_LIMIT).to_owned())
}

fn labels(value: &Value) -> Vec<GitHubLabel> {
    value
        .pointer("/labels/nodes")
        .and_then(Value::as_array)
        .map(|nodes| {
            nodes
                .iter()
                .take(LABEL_LIMIT)
                .map(|node| {
                    let color = text_field(node, "/color");
                    GitHubLabel {
                        name: short(node, "/name"),
                        color: if color.len() == 6 && color.bytes().all(|b| b.is_ascii_hexdigit()) {
                            color.to_ascii_lowercase()
                        } else {
                            String::new()
                        },
                    }
                })
                .filter(|label| !label.name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn count(value: &Value, pointer: &str) -> u64 {
    value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

fn next_graphql_cursor(connection: &Value) -> Option<String> {
    if connection
        .pointer("/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return None;
    }
    graphql_cursor(Some(text_field(connection, "/pageInfo/endCursor")))
        .ok()
        .flatten()
}

/// Shared prelude: validates the workspace, returns `None` for a non-repository.
async fn open_repository(roots: &[PathBuf], workspace: &Path) -> Result<(PathBuf, Option<String>)> {
    let roots = canonical_workspace_roots(roots);
    let workspace = validate_workspace_directory(&roots, workspace)?;
    if !workspace::is_exact_repository(&roots, &workspace).await? {
        return Ok((workspace, None));
    }
    validate_repository_metadata(&roots, &workspace).await?;
    let branch = git_text(&workspace, &["branch", "--show-current"]).await?;
    Ok((workspace, Some(branch.trim().to_owned())))
}

/// Runs one list under the shared read capacity and time limit.
async fn bounded<T, F>(label: &str, future: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    let _permit = timeout(GIT_SCAN_QUEUE_TIMEOUT, GIT_SCAN_SEMAPHORE.acquire())
        .await
        .map_err(|_| AppError::Conflict("Git read capacity is busy".to_owned()))?
        .map_err(|_| AppError::Conflict("Git read capacity is closed".to_owned()))?;
    timeout(GIT_SCAN_TIMEOUT, future)
        .await
        .map_err(|_| AppError::GitCommandTimedOut(label.to_owned()))?
}

async fn list<T, L, LFut>(
    roots: &[PathBuf],
    workspace: &Path,
    label: &str,
    load: L,
) -> Result<GitHubListResponse<T>>
where
    L: FnOnce(PathBuf, String, String) -> LFut,
    LFut: std::future::Future<Output = Result<(Vec<T>, Option<String>)>>,
{
    bounded(label, async {
        let (workspace, branch) = open_repository(roots, workspace).await?;
        let mut response = GitHubListResponse {
            repository_path: workspace.display().to_string(),
            initialized: false,
            repository: String::new(),
            branch: String::new(),
            items: Vec::new(),
            next_cursor: None,
        };
        let Some(branch) = branch else {
            return Ok(response);
        };
        response.initialized = true;
        response.branch = branch;
        let (host, repository) = repository(&workspace).await?;
        response.repository = format!("{host}/{repository}");
        let (items, next) = load(workspace, host, repository).await?;
        response.items = items;
        response.next_cursor = next;
        Ok(response)
    })
    .await
}

/// `gh` bound to the repository directory.
fn gh_in(
    cwd: PathBuf,
) -> impl FnMut(Vec<String>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>>
{
    move |args| {
        let cwd = cwd.clone();
        Box::pin(async move { gh(&cwd, &args).await })
    }
}

const PR_QUERY: &str = "query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){pullRequests(states:STATES,first:FIRST,after:$after,orderBy:{field:UPDATED_AT,direction:DESC}){pageInfo{hasNextPage endCursor}nodes{number title url state isDraft author{login} headRefName baseRefName updatedAt reviewDecision comments{totalCount} labels(first:5){nodes{name color}} commits(last:1){nodes{commit{statusCheckRollup{state}}}}}}}}";

const ISSUE_QUERY: &str = "query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){issues(states:STATES,first:FIRST,after:$after,orderBy:{field:UPDATED_AT,direction:DESC}){pageInfo{hasNextPage endCursor}nodes{number title url state stateReason author{login} updatedAt comments{totalCount} labels(first:5){nodes{name color}}}}}}";

fn graphql_list_args(
    host: &str,
    repository: &str,
    template: &str,
    states: &str,
    cursor: Option<&str>,
) -> Vec<String> {
    let query = template
        .replace("STATES", states)
        .replace("FIRST", &PAGE_SIZE.to_string());
    let (owner, name) = repository.split_once('/').unwrap_or_default();
    let mut variables = vec![("owner", owner.to_owned()), ("name", name.to_owned())];
    if let Some(cursor) = cursor {
        variables.push(("after", cursor.to_owned()));
    }
    graphql(host, &query, &variables)
}

async fn pull_requests_with<F, Fut>(
    host: &str,
    repository: &str,
    state: ListState,
    cursor: Option<&str>,
    mut execute: F,
) -> Result<(Vec<GitHubPullRequestItem>, Option<String>)>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let states = match state {
        ListState::Open => "[OPEN]",
        ListState::Closed => "[CLOSED,MERGED]",
        ListState::All => "[OPEN,CLOSED,MERGED]",
    };
    let value = execute(graphql_list_args(
        host, repository, PR_QUERY, states, cursor,
    ))
    .await?;
    check_graphql(&value)?;
    let connection = value
        .pointer("/data/repository/pullRequests")
        .ok_or_else(|| invalid("GitHub returned invalid PR list"))?;
    let items = connection
        .get("nodes")
        .and_then(Value::as_array)
        .map(|nodes| {
            nodes
                .iter()
                .filter_map(|node| {
                    Some(GitHubPullRequestItem {
                        number: node.get("number").and_then(Value::as_u64)?,
                        title: truncate_text(text_field(node, "/title"), TITLE_LIMIT).to_owned(),
                        url: repository_url(node, "/url", host, repository),
                        state: lower(node, "/state").unwrap_or_else(|| "open".to_owned()),
                        draft: node
                            .get("isDraft")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        author: short(node, "/author/login"),
                        head_ref: short(node, "/headRefName"),
                        base_ref: short(node, "/baseRefName"),
                        updated_at: short(node, "/updatedAt"),
                        comments: count(node, "/comments/totalCount"),
                        labels: labels(node),
                        review_decision: lower(node, "/reviewDecision"),
                        checks: lower(node, "/commits/nodes/0/commit/statusCheckRollup/state"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((items, next_graphql_cursor(connection)))
}

async fn issues_with<F, Fut>(
    host: &str,
    repository: &str,
    state: ListState,
    cursor: Option<&str>,
    mut execute: F,
) -> Result<(Vec<GitHubIssueItem>, Option<String>)>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let states = match state {
        ListState::Open => "[OPEN]",
        ListState::Closed => "[CLOSED]",
        ListState::All => "[OPEN,CLOSED]",
    };
    let value = execute(graphql_list_args(
        host,
        repository,
        ISSUE_QUERY,
        states,
        cursor,
    ))
    .await?;
    check_graphql(&value)?;
    let connection = value
        .pointer("/data/repository/issues")
        .ok_or_else(|| invalid("GitHub returned invalid issue list"))?;
    let items = connection
        .get("nodes")
        .and_then(Value::as_array)
        .map(|nodes| {
            nodes
                .iter()
                .filter_map(|node| {
                    Some(GitHubIssueItem {
                        number: node.get("number").and_then(Value::as_u64)?,
                        title: truncate_text(text_field(node, "/title"), TITLE_LIMIT).to_owned(),
                        url: repository_url(node, "/url", host, repository),
                        state: lower(node, "/state").unwrap_or_else(|| "open".to_owned()),
                        state_reason: lower(node, "/stateReason"),
                        author: short(node, "/author/login"),
                        updated_at: short(node, "/updatedAt"),
                        comments: count(node, "/comments/totalCount"),
                        labels: labels(node),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((items, next_graphql_cursor(connection)))
}

fn valid_branch_filter(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.starts_with('-')
        && !value.chars().any(|c| c.is_control() || c == ' ')
}

async fn runs_with<F, Fut>(
    host: &str,
    repository: &str,
    branch: Option<&str>,
    head_sha: Option<&str>,
    page: u64,
    mut execute: F,
) -> Result<(Vec<GitHubRunItem>, Option<String>)>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let mut args = api_args(host, &format!("repos/{repository}/actions/runs"), "GET");
    args.extend(git_args(&[
        "--raw-field",
        &format!("per_page={PAGE_SIZE}"),
        "--raw-field",
        &format!("page={page}"),
    ]));
    if let Some(branch) = branch {
        args.extend(git_args(&["--raw-field", &format!("branch={branch}")]));
    }
    if let Some(sha) = head_sha {
        args.extend(git_args(&["--raw-field", &format!("head_sha={sha}")]));
    }
    let value = execute(args).await?;
    let runs = value
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("GitHub returned invalid workflow run list"))?;
    let items: Vec<_> = runs
        .iter()
        .filter_map(|run| {
            Some(GitHubRunItem {
                id: run.get("id").and_then(Value::as_u64)?,
                run_number: count(run, "/run_number"),
                workflow: short(run, "/name"),
                title: truncate_text(text_field(run, "/display_title"), TITLE_LIMIT).to_owned(),
                event: short(run, "/event"),
                branch: short(run, "/head_branch"),
                head_sha: short(run, "/head_sha"),
                status: short(run, "/status"),
                conclusion: lower(run, "/conclusion"),
                url: repository_url(run, "/html_url", host, repository),
                created_at: short(run, "/created_at"),
                updated_at: short(run, "/updated_at"),
                started_at: (!text_field(run, "/run_started_at").is_empty())
                    .then(|| short(run, "/run_started_at")),
            })
        })
        .collect();
    let total = count(&value, "/total_count");
    let next = (page < RUN_PAGE_LIMIT && page * PAGE_SIZE < total && !runs.is_empty())
        .then(|| (page + 1).to_string());
    Ok((items, next))
}

pub(crate) async fn pull_requests(
    roots: &[PathBuf],
    workspace: &Path,
    query: &GitHubListQuery,
) -> Result<GitHubListResponse<GitHubPullRequestItem>> {
    let state = list_state(query.state.as_deref())?;
    let cursor = graphql_cursor(query.cursor.as_deref())?;
    list(
        roots,
        workspace,
        "GitHub pull request list",
        |cwd, host, repository| async move {
            pull_requests_with(&host, &repository, state, cursor.as_deref(), gh_in(cwd)).await
        },
    )
    .await
}

pub(crate) async fn issues(
    roots: &[PathBuf],
    workspace: &Path,
    query: &GitHubListQuery,
) -> Result<GitHubListResponse<GitHubIssueItem>> {
    let state = list_state(query.state.as_deref())?;
    let cursor = graphql_cursor(query.cursor.as_deref())?;
    list(
        roots,
        workspace,
        "GitHub issue list",
        |cwd, host, repository| async move {
            issues_with(&host, &repository, state, cursor.as_deref(), gh_in(cwd)).await
        },
    )
    .await
}

pub(crate) async fn runs(
    roots: &[PathBuf],
    workspace: &Path,
    query: &GitHubListQuery,
) -> Result<GitHubListResponse<GitHubRunItem>> {
    let page = run_page(query.cursor.as_deref())?;
    let branch = query.branch.as_deref().filter(|value| !value.is_empty());
    if branch.is_some_and(|value| !valid_branch_filter(value)) {
        return Err(invalid("Invalid branch filter"));
    }
    let head_sha = query.head_sha.as_deref().filter(|value| !value.is_empty());
    if head_sha.is_some_and(|sha| {
        !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(invalid("Invalid head commit filter"));
    }
    list(
        roots,
        workspace,
        "GitHub workflow run list",
        |cwd, host, repository| async move {
            runs_with(&host, &repository, branch, head_sha, page, gh_in(cwd)).await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    type Calls = std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>>;

    fn scripted(
        replies: Vec<Result<Value>>,
    ) -> (
        impl FnMut(Vec<String>) -> std::future::Ready<Result<Value>>,
        Calls,
    ) {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = calls.clone();
        let mut replies = VecDeque::from(replies);
        (
            move |args| {
                seen.borrow_mut().push(args);
                std::future::ready(replies.pop_front().expect("Unexpected GitHub request"))
            },
            calls,
        )
    }

    #[test]
    fn validates_query_parameters() {
        assert_eq!(list_state(None).unwrap(), ListState::Open);
        assert_eq!(list_state(Some("all")).unwrap(), ListState::All);
        assert!(list_state(Some("merged")).is_err());
        assert_eq!(
            graphql_cursor(Some("Y3Vyc29yOnYy=")).unwrap().as_deref(),
            Some("Y3Vyc29yOnYy=")
        );
        assert!(graphql_cursor(Some("a b")).is_err());
        assert!(graphql_cursor(Some("$(x)")).is_err());
        assert_eq!(run_page(None).unwrap(), 1);
        assert_eq!(run_page(Some("3")).unwrap(), 3);
        for bad in ["0", "51", "-1", "x"] {
            assert!(run_page(Some(bad)).is_err());
        }
        assert!(valid_branch_filter("feature/x"));
        assert!(!valid_branch_filter("--evil"));
        assert!(!valid_branch_filter("a b"));
    }

    #[test]
    fn keeps_only_urls_inside_the_repository() {
        let check = |url: &str| {
            repository_url(
                &serde_json::json!({ "url": url }),
                "/url",
                "github.com",
                "owner/repo",
            )
        };
        assert_eq!(
            check("https://github.com/Owner/Repo/pull/1"),
            "https://github.com/Owner/Repo/pull/1"
        );
        assert_eq!(check("https://github.com/owner/repo/"), "");
        assert_eq!(check("https://evil.com/owner/repo/pull/1"), "");
        assert_eq!(check("javascript:alert(1)"), "");
        assert_eq!(check("https://github.com/owner/repo/x y"), "");
    }

    #[tokio::test]
    async fn lists_pull_requests_with_rollups() {
        let (execute, calls) = scripted(vec![Ok(
            serde_json::json!({"data":{"repository":{"pullRequests":{
                "pageInfo": {"hasNextPage": true, "endCursor": "Y3Vyc29y"},
                "nodes": [{
                    "number": 7, "title": "Add feature", "url": "https://github.com/owner/repo/pull/7",
                    "state": "MERGED", "isDraft": false, "author": {"login": "octo"},
                    "headRefName": "feature", "baseRefName": "main", "updatedAt": "2026-12-01T00:00:00Z",
                    "reviewDecision": "APPROVED", "comments": {"totalCount": 3},
                    "labels": {"nodes": [{"name": "bug", "color": "D73A4A"}, {"name": "x", "color": "zzz"}]},
                    "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]}
                }, {"title": "no number"}]
            }}}}),
        )]);
        let (items, next) = pull_requests_with(
            "github.com",
            "owner/repo",
            ListState::Closed,
            Some("abc"),
            execute,
        )
        .await
        .unwrap();
        assert_eq!(next.as_deref(), Some("Y3Vyc29y"));
        assert_eq!(items.len(), 1);
        let pr = &items[0];
        assert_eq!(
            (pr.number, pr.state.as_str(), pr.comments),
            (7, "merged", 3)
        );
        assert_eq!(pr.review_decision.as_deref(), Some("approved"));
        assert_eq!(pr.checks.as_deref(), Some("failure"));
        assert_eq!(
            pr.labels,
            vec![
                GitHubLabel {
                    name: "bug".into(),
                    color: "d73a4a".into()
                },
                GitHubLabel {
                    name: "x".into(),
                    color: String::new()
                },
            ]
        );
        let args = calls.borrow()[0].clone();
        assert!(args
            .iter()
            .any(|arg| arg.contains("states:[CLOSED,MERGED]") && arg.contains("first:20")));
        assert!(args.contains(&"owner=owner".to_owned()) && args.contains(&"name=repo".to_owned()));
        assert!(args.contains(&"after=abc".to_owned()));
    }

    #[tokio::test]
    async fn lists_issues_and_surfaces_graphql_errors() {
        let (execute, calls) = scripted(vec![Ok(
            serde_json::json!({"data":{"repository":{"issues":{
                "pageInfo": {"hasNextPage": false, "endCursor": "c"},
                "nodes": [{"number": 3, "title": "Broken", "url": "https://github.com/owner/repo/issues/3",
                    "state": "CLOSED", "stateReason": "NOT_PLANNED", "author": null, "comments": {"totalCount": 0}}]
            }}}}),
        )]);
        let (items, next) = issues_with("github.com", "owner/repo", ListState::Open, None, execute)
            .await
            .unwrap();
        assert!(next.is_none());
        assert_eq!(items[0].state_reason.as_deref(), Some("not_planned"));
        assert_eq!(items[0].author, "");
        let args = calls.borrow()[0].clone();
        assert!(args.iter().any(|arg| arg.contains("issues(states:[OPEN]")));
        assert!(!args.iter().any(|arg| arg.starts_with("after=")));

        let (execute, _) = scripted(vec![Ok(
            serde_json::json!({"errors":[{"message":"Could not resolve to a Repository"}]}),
        )]);
        let error = issues_with("github.com", "owner/repo", ListState::All, None, execute)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Could not resolve"));
    }

    #[tokio::test]
    async fn lists_runs_with_filters_and_page_cursor() {
        let (execute, calls) = scripted(vec![Ok(serde_json::json!({
            "total_count": 45,
            "workflow_runs": [{
                "id": 99, "run_number": 12, "name": "CI", "display_title": "fix: thing", "event": "push",
                "head_branch": "main", "head_sha": "abc1234", "status": "completed", "conclusion": "failure",
                "html_url": "https://github.com/owner/repo/actions/runs/99",
                "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:05:00Z", "run_started_at": null
            }]
        }))]);
        let (items, next) = runs_with(
            "github.com",
            "owner/repo",
            Some("main"),
            Some("abc1234"),
            2,
            execute,
        )
        .await
        .unwrap();
        assert_eq!(next.as_deref(), Some("3"));
        assert_eq!(items[0].conclusion.as_deref(), Some("failure"));
        assert!(items[0].started_at.is_none());
        let args = calls.borrow()[0].clone();
        assert!(args.windows(2).any(|pair| pair == ["--method", "GET"]));
        for field in ["per_page=20", "page=2", "branch=main", "head_sha=abc1234"] {
            assert!(args.contains(&field.to_owned()), "missing {field}");
        }

        let (execute, _) = scripted(vec![Ok(
            serde_json::json!({"total_count": 60, "workflow_runs": [{"id": 1}]}),
        )]);
        let (_, next) = runs_with("github.com", "owner/repo", None, None, 3, execute)
            .await
            .unwrap();
        assert!(next.is_none(), "60 runs end on page 3");
    }

    #[tokio::test]
    async fn resolves_repository_from_upstream_then_origin() {
        let path = std::env::temp_dir().join(format!("todex-gh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        git_text(&path, &["init", "--initial-branch=main", "--template="])
            .await
            .unwrap();
        assert!(repository(&path)
            .await
            .unwrap_err()
            .to_string()
            .contains("No GitHub remote"));
        git_text(
            &path,
            &["remote", "add", "origin", "git@github.com:Owner/Repo.git"],
        )
        .await
        .unwrap();
        assert_eq!(
            repository(&path).await.unwrap(),
            ("github.com".into(), "Owner/Repo".into())
        );
        git_text(
            &path,
            &["remote", "set-url", "origin", "https://gitlab.com"],
        )
        .await
        .unwrap();
        assert!(repository(&path)
            .await
            .unwrap_err()
            .to_string()
            .contains("not a GitHub"));
        std::fs::remove_dir_all(&path).ok();
    }
}
