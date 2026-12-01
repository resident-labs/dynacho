use crate::outside::{OutsideOrigin, wrap_outside};
use crate::types::{
    CiFinished, CiRun, GitHubAction, GitHubItem, IssueChange, IssueChanged, PrCI, PrChangeKind,
    PrChanged, PrComment,
};

fn pr_change_word(kind: PrChangeKind) -> &'static str {
    match kind {
        PrChangeKind::CiFailed => "CI failed",
        PrChangeKind::CiCancelled => "CI cancelled",
        PrChangeKind::CiPassed => "CI passed",
        PrChangeKind::ChangesRequested => "changes requested",
        PrChangeKind::Approved => "approved",
        PrChangeKind::Conflict => "conflicts with its base",
        PrChangeKind::Merged => "merged",
        PrChangeKind::Closed => "closed without merging",
        PrChangeKind::Comment => "new comments",
        PrChangeKind::Pushed => "pushed",
        PrChangeKind::Metadata | PrChangeKind::Draft | PrChangeKind::Ready | PrChangeKind::Opened => {
            ""
        }
    }
}

fn issue_change_word(kind: PrChangeKind) -> &'static str {
    match kind {
        PrChangeKind::Closed => "closed",
        PrChangeKind::Comment => "new comments",
        _ => "",
    }
}

fn by(actor: &str) -> String {
    if actor.is_empty() {
        String::new()
    } else {
        format!(" by @{actor}")
    }
}

pub fn render_github_item(item: &GitHubItem) -> String {
    let (said, wrapped) = action_parts(std::slice::from_ref(item), None);
    let mut lines = vec![format!(
        "{} {}#{}: {}. {}",
        item.kind,
        item.repo,
        item.number,
        said.join("; "),
        item.url
    )];
    lines.extend(wrapped);
    if !item.text.is_empty() {
        let origin = if item.outside {
            OutsideOrigin::GitHub(item.actor.clone())
        } else {
            OutsideOrigin::Trusted
        };
        lines.push(wrap_outside(&origin, &item.text));
    }
    lines.join("\n")
}

fn action_words(item: &GitHubItem) -> (String, String) {
    match item.action {
        GitHubAction::Labeled => {
            let s = format!("labels +{}", item.detail);
            (s.clone(), s)
        }
        GitHubAction::Unlabeled => {
            let s = format!("labels -{}", item.detail);
            (s.clone(), s)
        }
        GitHubAction::Milestoned => {
            let s = format!("milestone {}", item.detail);
            (s.clone(), s)
        }
        GitHubAction::Renamed => {
            let s = format!("title {}", item.detail);
            (s.clone(), s)
        }
        GitHubAction::Demilestoned => ("milestone removed".to_string(), String::new()),
        GitHubAction::Assigned => (format!("assigned @{}", item.detail), String::new()),
        GitHubAction::Unassigned => (format!("unassigned @{}", item.detail), String::new()),
        GitHubAction::ReviewRequested => (
            format!("review requested from @{}", item.detail),
            String::new(),
        ),
        GitHubAction::ReviewRequestRemoved => (
            format!("review request removed for @{}", item.detail),
            String::new(),
        ),
        GitHubAction::Edited => ("body edited".to_string(), String::new()),
        GitHubAction::Reopened => ("reopened".to_string(), String::new()),
        GitHubAction::ConvertedToDraft => ("now a draft".to_string(), String::new()),
        GitHubAction::ReadyForReview => ("ready for review".to_string(), String::new()),
        other => (other.as_str().to_string(), String::new()),
    }
}

type WordLookup = fn(PrChangeKind) -> &'static str;

fn action_parts(actions: &[GitHubItem], words: Option<WordLookup>) -> (Vec<String>, Vec<String>) {
    let mut said = Vec::new();
    let mut wrapped = Vec::new();
    let mut start = 0;
    while start < actions.len() {
        let actor = &actions[start].actor;
        let mut parts = Vec::new();
        let mut text = Vec::new();
        let mut end = start;
        while end < actions.len() && actions[end].actor == *actor {
            let item = &actions[end];
            let (mut word, free) = action_words(item);
            if let Some(lookup) = words
                && let Some(kind) = item.action.to_change_kind()
            {
                let told = lookup(kind);
                if !told.is_empty() {
                    word = told.to_string();
                }
            }
            if !free.is_empty() && item.outside {
                let prefix = free.split_once(' ').map_or(free.as_str(), |(p, _)| p);
                word = format!("{prefix} changed");
                text.push(free);
            }
            if !parts.contains(&word) {
                parts.push(word);
            }
            end += 1;
        }
        said.push(format!("{}{}", parts.join(", "), by(actor)));
        if !text.is_empty() {
            wrapped.push(wrap_outside(
                &OutsideOrigin::GitHub(actor.clone()),
                &text.join("\n"),
            ));
        }
        start = end;
    }
    (said, wrapped)
}

struct HeadTarget<'a> {
    noun: &'a str,
    repo: &'a str,
    number: i64,
    url: &'a str,
    words: WordLookup,
}

fn change_head(
    target: HeadTarget<'_>,
    kinds: &[PrChangeKind],
    actions: &[GitHubItem],
) -> Vec<String> {
    let mut said = Vec::with_capacity(kinds.len());
    for &kind in kinds {
        let acted = actions
            .iter()
            .any(|item| item.action.as_str() == kind.as_str());
        if kind != PrChangeKind::Metadata && !acted {
            said.push((target.words)(kind).to_string());
        }
    }
    let mut parts = Vec::new();
    if !said.is_empty() {
        parts.push(said.join(", "));
    }
    let (acts, text) = action_parts(actions, Some(target.words));
    parts.extend(acts);
    let mut out = vec![format!(
        "{} {}#{}: {}. {}",
        target.noun,
        target.repo,
        target.number,
        parts.join("; "),
        target.url
    )];
    out.extend(text);
    out
}

fn comment_lines(comments: &[PrComment], more: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for comment in comments {
        let origin = if comment.outside {
            OutsideOrigin::GitHub(comment.author.clone())
        } else {
            OutsideOrigin::Trusted
        };
        lines.push(format!(
            "Comment by @{}, {}:\n{}",
            comment.author,
            comment.url,
            wrap_outside(&origin, &comment.body)
        ));
    }
    if more > 0 {
        lines.push(format!("{more} more comments on GitHub."));
    }
    lines
}

pub fn render_pr_changed(body: &PrChanged) -> String {
    let mut blocks = Vec::new();
    for change in &body.changes {
        if change.kinds.is_empty() {
            continue;
        }
        let mut lines = change_head(
            HeadTarget {
                noun: "PR",
                repo: &change.pr.repo,
                number: change.pr.number,
                url: &change.pr.url,
                words: pr_change_word,
            },
            &change.kinds,
            &change.actions,
        );
        let has_ci = change.kinds.iter().any(|k| {
            matches!(
                k,
                PrChangeKind::CiCancelled | PrChangeKind::CiFailed | PrChangeKind::CiPassed
            )
        });
        if !change.pr.head.is_empty() && has_ci {
            lines.push(format!("The checks ran on {}.", change.pr.head));
        }
        let origin = if change.outside {
            OutsideOrigin::GitHub(change.pr.author.clone())
        } else {
            OutsideOrigin::Trusted
        };
        if !change.pr.cancelled_checks.is_empty() {
            lines.push(format!(
                "CI cancelled: {}",
                wrap_outside(&origin, &change.pr.cancelled_checks.join(", "))
            ));
        }
        if !change.failed_checks.is_empty() {
            lines.push(format!(
                "Failed checks: {}",
                wrap_outside(&origin, &change.failed_checks.join(", "))
            ));
        }
        if let Some(push) = &change.push {
            lines.push(format!("Head moved {} -> {}.", push.before, push.after));
        }
        lines.extend(comment_lines(&change.comments, change.more_comments));
        blocks.push(lines.join("\n"));
    }
    blocks.extend(issue_blocks(&body.issues));
    blocks.join("\n\n")
}

pub fn render_issue_changed(body: &IssueChanged) -> String {
    issue_blocks(&body.changes).join("\n\n")
}

fn issue_blocks(changes: &[IssueChange]) -> Vec<String> {
    let mut blocks = Vec::new();
    for change in changes {
        if change.kinds.is_empty() {
            continue;
        }
        let mut lines = change_head(
            HeadTarget {
                noun: "Issue",
                repo: &change.issue.repo,
                number: change.issue.number,
                url: &change.issue.url,
                words: issue_change_word,
            },
            &change.kinds,
            &change.actions,
        );
        lines.extend(comment_lines(&change.comments, change.more_comments));
        blocks.push(lines.join("\n"));
    }
    blocks
}

pub fn render_pr_opened(item: &GitHubItem) -> String {
    if item.actor.is_empty() {
        format!("PR opened: {}", item.url)
    } else {
        render_github_item(item)
    }
}

pub fn render_pr_merged(repo: &str, number: i64, actor: &str, url: &str) -> String {
    format!("PR {repo}#{number} merged{}. {url}", by(actor))
}

pub fn render_pr_closed(repo: &str, number: i64, actor: &str, url: &str) -> String {
    format!(
        "PR {repo}#{number} closed without merging{}. {url}",
        by(actor)
    )
}

pub fn render_issue_closed(repo: &str, number: i64, actor: &str, url: &str) -> String {
    format!("Issue {repo}#{number} closed{}. {url}", by(actor))
}

pub fn render_ci_finished(event: &CiFinished) -> String {
    format!(
        "CI on PR {}#{} finished: {}. {}",
        event.repo, event.number, event.result, event.url
    )
}

pub fn render_git_main_updated(repo: &str, head: &str) -> String {
    format!("The default branch of {repo} moved to {head}.")
}

pub fn render_git_main_ci_finished(
    repo: &str,
    branch: &str,
    sha: &str,
    result: PrCI,
    runs: &[CiRun],
) -> String {
    let mut text = format!("CI on {repo} {branch} at {sha} finished: {result}.");
    for run in runs {
        text.push_str(&format!("\n{}: {} {}", run.name, run.conclusion, run.url));
    }
    text
}
