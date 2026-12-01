use serde_json::json;

use crate::compare::{CompareContext, compare_pr};
use crate::excerpt::{MAX_COMMENT_TEXT, shorten};
use crate::feeds::parse_comments_with_action;
use crate::time::ymd_ms;
use crate::types::{
    GitHubAction, Observed, PrCI, PrMerge, PrState, PrSummary, Review, TrackedPr,
};

fn check_coderabbit_fixture(name: &str, body: &str) {
    let got = shorten(body);
    if name == "comment" {
        assert!(got.contains("This refactor moves attachment storage"));
        assert!(got.starts_with("### Walkthrough\n\nThe pull request adds horizon-mod-runtime"));
    } else {
        assert!(got.contains("**Actionable comments posted: 3**"));
        assert!(got.contains("Prompt to fix all issues"));
    }
    assert!(!got.contains("<!--"));
    assert!(!got.contains("<picture>"));
    assert!(!got.contains("<summary>"));
    assert_eq!(got.chars().count(), MAX_COMMENT_TEXT + 1);
    assert!(got.ends_with('…'));
    for action in [GitHubAction::Commented, GitHubAction::ReviewCommented] {
        let data = serde_json::to_vec(&json!([{
            "id": 1,
            "body": body,
            "html_url": "https://github.com/arismoko/horizon/pull/1624#comment",
            "issue_url": "https://api.github.com/repos/arismoko/horizon/issues/1624",
            "user": { "login": "coderabbitai[bot]" }
        }]))
        .unwrap();
        let entries =
            parse_comments_with_action(action, "comments", &data, "arismoko/horizon", "viewer")
                .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].item.as_ref().unwrap().text, got);
    }
    assert_coderabbit_review_compare(body, &got);
}

fn assert_coderabbit_review_compare(body: &str, got: &str) {
    let seen = Observed {
        number: 1,
        state: PrState::Open,
        head: "a".to_string(),
        head_repo: "owner/repo".to_string(),
        ci: PrCI::None,
        merge: PrMerge::Clean,
        reviews: vec![Review {
            id: 1,
            author: "coderabbitai[bot]".to_string(),
            body: body.to_string(),
            url: String::new(),
        }],
        ..Observed::default()
    };
    let row = TrackedPr {
        pr: PrSummary {
            repo: "owner/repo".to_string(),
            number: 1,
            url: "u".to_string(),
            title: "t".to_string(),
            author: "me".to_string(),
            state: PrState::Open,
            head: "a".to_string(),
            ci: PrCI::None,
            merge: PrMerge::Clean,
            ..PrSummary::default()
        },
        head_repo: "owner/repo".to_string(),
        ..TrackedPr::default()
    };
    let (update, _) = compare_pr(
        &row,
        &[],
        None,
        Some(&seen),
        CompareContext {
            viewer: "viewer",
            now_ms: ymd_ms(2026, 11, 1, 12, 0),
        },
    );
    let change = update.change.unwrap();
    assert_eq!(change.comments.len(), 1);
    assert_eq!(change.comments[0].body, got);
    assert_eq!(seen.reviews[0].body, body);
}

#[test]
fn test_coderabbit_excerpts() {
    check_coderabbit_fixture(
        "comment",
        include_str!("../../testdata/coderabbit-comment.md"),
    );
    check_coderabbit_fixture(
        "review",
        include_str!("../../testdata/coderabbit-review.md"),
    );
}

#[test]
fn test_shorten_preserves_markdown() {
    let preserved = [
        "### Heading\n\n**bold** and [link](https://example.com/a?q=1&b=2)",
        "Use `a < b && c > d`, `Vec<T>`, and ``<img src=\"x\">``.",
        "```html\n<!-- example -->\n<img src=\"example\">\n```",
        "~~~html\n<p>example</p>\n~~~",
        "    <p>indented code</p>\n\t<!-- also code -->",
        "Compare a < b and c > d; <https://example.com> and <dev@example.com>.",
        "  indented text\nnext line\n\n- list\n  continuation",
    ];
    for text in preserved {
        assert_eq!(shorten(text), text);
    }
    assert_eq!(
        shorten("\n<!-- hidden\ncomment -->\n\n<a href=\"x>y\"><picture><img src='x'></picture></a>\n\n### Heading\n \t\n\n\nText\n\n"),
        "### Heading\n\nText"
    );
    let padded = format!("{}Useful", "<!-- padding -->\n\n".repeat(200));
    assert_eq!(shorten(&padded), "Useful");
    let wide = "界".repeat(MAX_COMMENT_TEXT + 1);
    assert_eq!(shorten(&wide), format!("{}…", "界".repeat(MAX_COMMENT_TEXT)));
}

#[test]
fn test_indented_html_does_not_spend_excerpt_budget() {
    let text = format!(
        "<picture>\n    <img src=\"{}\">\n</picture>\nUseful review",
        "x".repeat(2100)
    );
    assert_eq!(shorten(&text), "Useful review");
}

#[test]
fn test_markdown_code_delimiters() {
    let cases = [
        "```html\nconst text = \"```\";\n<div>example</div>\n```",
        "``a ``` ` <b>x</b>``",
        "```html\n<div>unclosed fence example</div>",
        "````html\n```\n<p>longer fence</p>\n````",
        "~~~html\n<p>unclosed tilde fence</p>",
        "```html\n``` not a closing fence\n<p>still code</p>\n```",
        "```html\n    ```\n<p>indented delimiter is not a closing fence</p>\n```",
        "> ```html\n> <p>quoted code</p>\n> ```",
        "- ```html\n  <p>list code</p>\n  ```",
    ];
    for text in cases {
        assert_eq!(shorten(text), text);
    }
}

#[test]
fn test_multiline_html_in_markdown_containers() {
    let input = "> text <a\n> href=\"x\">link</a>";
    assert!(!shorten(input).contains("href="));
    let long_input = format!("> <img\n> src=\"{}\">\n> Useful review", "x".repeat(2100));
    assert!(shorten(&long_input).contains("Useful review"));
    let cases = [
        ("> text <a\n> href=\"x\">link</a>", "> text \n> link"),
        ("> <img\n> src=\"x\">\n> Useful review", "> \n> \n> Useful review"),
        ("> > text <a\n> > href=\"x\">link</a>", "> > text \n> > link"),
        ("- text <a\n  href=\"x\">link</a>", "- text \n  link"),
        ("> <!-- hidden\n> comment -->\n> Useful review", "> \n> \n> Useful review"),
        (
            "> <picture>\n>     <img\n>       src=\"x\">\n> </picture>\n> Useful review",
            "> \n>     \n> \n> \n> Useful review",
        ),
    ];
    for (src, want) in cases {
        assert_eq!(shorten(src), want);
    }
}
