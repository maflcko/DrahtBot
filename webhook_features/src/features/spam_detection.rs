use super::{Feature, FeatureMeta};
use crate::errors::{DrahtBotError, Result};
use crate::Context;
use crate::GitHubEvent;
use async_trait::async_trait;
use octocrab::models::repos::DiffEntryStatus;
use octocrab::models::AuthorAssociation::{FirstTimeContributor, FirstTimer, Mannequin, None};

pub struct SpamDetectionFeature {
    meta: FeatureMeta,
}

impl SpamDetectionFeature {
    pub fn new() -> Self {
        Self {
            meta: FeatureMeta::new(
                "Spam Detection",
                "Automatically detect and close spam-like threads based on simple heuristics, if enabled in the yaml config.",
                vec![GitHubEvent::PullRequest, GitHubEvent::Issues],
            ),
        }
    }
}

#[async_trait]
impl Feature for SpamDetectionFeature {
    fn meta(&self) -> &FeatureMeta {
        &self.meta
    }

    async fn handle(
        &self,
        ctx: &Context,
        event: &GitHubEvent,
        payload: &serde_json::Value,
    ) -> Result<()> {
        let action = payload["action"]
            .as_str()
            .ok_or(DrahtBotError::KeyNotFound)?;

        let repo_user = payload["repository"]["owner"]["login"]
            .as_str()
            .ok_or(DrahtBotError::KeyNotFound)?;

        let repo_name = payload["repository"]["name"]
            .as_str()
            .ok_or(DrahtBotError::KeyNotFound)?;

        println!(
            "Handling: {repo_user}/{repo_name} {event}::{action} ({feature_name})",
            feature_name = self.meta().name()
        );
        if !ctx
            .config
            .repositories
            .iter()
            .find(|r| r.repo_slug == format!("{}/{}", repo_user, repo_name))
            .is_some_and(|c| c.spam_detection)
        {
            return Ok(());
        }
        let issues_api = ctx.octocrab.issues(repo_user, repo_name);
        let pulls_api = ctx.octocrab.pulls(repo_user, repo_name);
        match event {
            GitHubEvent::PullRequest => {
                // https://docs.github.com/en/webhooks/webhook-events-and-payloads?actionType=opened#pull_request
                let pr_number = payload["number"]
                    .as_u64()
                    .ok_or(DrahtBotError::KeyNotFound)?;
                let is_unvouched_author = matches!(
                    payload["pull_request"]["author_association"]
                        .as_str()
                        .ok_or(DrahtBotError::KeyNotFound)?,
                    "FIRST_TIMER" | "FIRST_TIME_CONTRIBUTOR" | "MANNEQUIN" | "NONE"
                );
                let title = payload["pull_request"]["title"]
                    .as_str()
                    .ok_or(DrahtBotError::KeyNotFound)?;
                if action == "opened" || action == "edited" {
                    spam_follow_up(&issues_api, title, pr_number, ctx.dry_run).await?;
                }
                if action == "opened" {
                    spam_pr_heuristic(
                        &ctx.octocrab,
                        &issues_api,
                        &pulls_api,
                        pr_number,
                        is_unvouched_author,
                        ctx.dry_run,
                    )
                    .await?;
                }
                if action == "opened" {
                    let body = payload["pull_request"]["body"]
                        .as_str()
                        .unwrap_or("[the pull request body is empty]"); // Missing body is an empty string
                    spam_llm(
                        &issues_api,
                        title,
                        body,
                        pr_number,
                        &ctx.llm_token,
                        ctx.dry_run,
                    )
                    .await?;
                }
            }
            GitHubEvent::Issues => {
                // https://docs.github.com/en/webhooks/webhook-events-and-payloads?actionType=edited#issues
                let issue_number = payload["issue"]["number"]
                    .as_u64()
                    .ok_or(DrahtBotError::KeyNotFound)?;
                let title = payload["issue"]["title"]
                    .as_str()
                    .ok_or(DrahtBotError::KeyNotFound)?;
                if action == "opened" || action == "edited" {
                    spam_follow_up(&issues_api, title, issue_number, ctx.dry_run).await?;
                }
                if action == "opened" {
                    let body = payload["issue"]["body"]
                        .as_str()
                        .unwrap_or("[the issue body is empty]"); // Missing body is an empty string
                    spam_llm(
                        &issues_api,
                        title,
                        body,
                        issue_number,
                        &ctx.llm_token,
                        ctx.dry_run,
                    )
                    .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

async fn spam_llm(
    issues_api: &octocrab::issues::IssueHandler<'_>,
    title: &str,
    body: &str,
    issue_number: u64,
    llm_token: &str,
    dry_run: bool,
) -> Result<()> {
    let llm_res = get_llm_result(title, body, llm_token)
        .await
        .unwrap_or("NORMAL".to_string());
    if llm_res.starts_with("SPAM") {
        println!(
            "{} detected as likely spam with title={title}",
            issue_number
        );
        let issue = issues_api.get(issue_number).await?;
        if [FirstTimer, FirstTimeContributor, Mannequin, None]
            .contains(&issue.author_association.unwrap())
        {
            let reason = format!(
                r#"
LLM spam detection (✨ experimental): {llm_res}

♻️ Automatically wiping, closing, and locking for now based on heuristics.
Generally, please focus on creating high-quality, original content that demonstrates a clear
understanding of the project's requirements and goals.
"#
            );
            if !dry_run {
                issues_api.create_comment(issue_number, reason).await?;
                issues_api
                    .update(issue_number)
                    .title(".")
                    .body(".")
                    .state(octocrab::models::IssueState::Closed)
                    // Avoid IssueStateReason, because it does not work on pull requests
                    //.state_reason(octocrab::models::issues::IssueStateReason::NotPlanned)
                    .labels(&[])
                    .send()
                    .await?;
                issues_api
                    .lock(issue_number, octocrab::params::LockReason::Spam)
                    .await?;
            }
        }
    }
    Ok(())
}

async fn get_llm_result(title: &str, body: &str, llm_token: &str) -> Result<String> {
    let client = reqwest::Client::new();
    println!(" ... Run LLM check for spam detection.");
    let question = format!(
        r#"
title: {title}
body: {body}
"#
    );
    let payload = serde_json::json!({
      "model": "gpt-6-luna",
      "messages": [
        {
          "role": "developer",
          "content": [
            {
              "type": "text",
              "text":
r#"
Detect whether the provided GitHub issue or pull request is SPAM or NORMAL based on its content.
Start your reply with either SPAM or NORMAL. If you claim SPAM, you must include an explanation in English.
Do not include any direct or verbatim references to the spam content (Promotional names, websites, services, ...)

- Analyze the title and body to determine if it is legitimate discussion or unwanted/irrelevant promotional content.

**Output Format:**
Start with either:
SPAM
or
NORMAL

**Examples:**

Example 1
Input:
title: Bug: Crash on startup
body: My bitcoin node crashes every time I launch version 0.23. Please advise.

Output:
NORMAL

Example 2
Input:
title: Update ci.yml
body: <!-- *** Please remove the following help text before submitting -->

Output:
SPAM. The submission contains only boilerplate contributor guidance and no actual description of the proposed change, rationale, tests, or implementation details. The title is generic and there is no substantive content to review, suggesting a placeholder/empty or irrelevant submission rather than a legitimate contribution.

Example 3
Input:
title: AE917B4 COIN
body: Please describe the feature you'd like to see added. AE917B4.COIN.LOGO.png (view on web)

Output:
SPAM. This issue references a cryptocurrency which is unrelated to Bitcoin. It appears to be a placeholder or generic template with no real context or content, lacking any meaningful description, problem statement, or feature request related to the Bitcoin project.

**Objective Reminder:** Classify GitHub issues and pull requests as either SPAM or NORMAL.
"#
    }
          ]
        },
        {
          "role": "user",
          "content": [
            {
              "type": "text",
              "text": question
              }
          ]
        }
      ],
      "response_format": {
        "type": "text"
      },
      "verbosity": "low",
      "reasoning_effort": "medium",
      "service_tier": "default",
      "store": true
    });
    let response = client
        .post("https://api.openai.com/v1/chat/completions")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", llm_token))
        .json(&payload)
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    let text = response["choices"][0]["message"]["content"]
        .as_str()
        .ok_or(DrahtBotError::KeyNotFound)?
        .to_string();
    Ok(text)
}

async fn spam_follow_up(
    issues_api: &octocrab::issues::IssueHandler<'_>,
    title: &str,
    issue_number: u64,
    dry_run: bool,
) -> Result<()> {
    if title.trim() == "." {
        println!(
            "{} detected as spam to close and lock with title={title}",
            issue_number
        );
        if !dry_run {
            issues_api
                .update(issue_number)
                .title(".")
                .body(".")
                .state(octocrab::models::IssueState::Closed)
                // Avoid IssueStateReason, because it does not work on pull requests
                //.state_reason(octocrab::models::issues::IssueStateReason::NotPlanned)
                .labels(&[])
                .send()
                .await?;
            issues_api
                .lock(issue_number, octocrab::params::LockReason::Spam)
                .await?;
        }
    }
    Ok(())
}

async fn spam_pr_heuristic(
    github: &octocrab::Octocrab,
    issues_api: &octocrab::issues::IssueHandler<'_>,
    pulls_api: &octocrab::pulls::PullRequestHandler<'_>,
    pr_number: u64,
    is_unvouched_author: bool,
    dry_run: bool,
) -> Result<()> {
    let all_files = github
        .all_pages(pulls_api.list_files(pr_number).await?)
        .await?;
    if all_files
        .iter()
        .any(|f| f.filename.starts_with("doc/release-notes/release-notes-") && f.deletions > 0)
    {
        let text = "📁 Archived release notes are archived and should not be modified.";
        if !dry_run {
            issues_api.create_comment(pr_number, text).await?;
        }
    }
    if is_unvouched_author {
        if all_files.iter().any(|f| {
            let sw = |p| f.filename.starts_with(p);
            let ct = |p| f.filename.contains(p);
            sw("README.md")
                || sw("INSTALL.md")
                || ct("CONTRIBUTING")
                || ct("LICENSE")
                || ct(".devcontainer/devcontainer.json")
                || ct("SECURITY")
                || ct("FUNDING")
                // Must include trailing slash,
                // also re-triggers on the above "archived check":
                || sw("doc/release-notes/")
        }) || all_files.is_empty()
            || all_files
                .iter()
                .all(|f| f.status == DiffEntryStatus::Removed)
            || all_files.iter().all(|f| f.status == DiffEntryStatus::Added)
            || all_files
                .iter()
                .any(|f| f.filename.starts_with(".github") && f.status == DiffEntryStatus::Added)
        {
            let reason = r#"
♻️ Automatically closing for now based on heuristics. Please leave a comment, if this was erroneous.
Generally, please focus on creating high-quality, original content that demonstrates a clear
understanding of the project's requirements and goals.

📝 Moderators: If this is spam, please replace the title with `.`, so that the thread does not appear in
search results.
"#;
            if !dry_run {
                issues_api.create_comment(pr_number, reason).await?;
                issues_api
                    .update(pr_number)
                    .state(octocrab::models::IssueState::Closed)
                    .send()
                    .await?;
            }
        } else {
            let reason = r#"
🌊 Thanks, but closing for now. Due to a general flood of pull requests, review may take a long time.
To have this pull request considered for reopening, please read [CONTRIBUTING.md](https://github.com/bitcoin/bitcoin/blob/master/CONTRIBUTING.md),
including the code review section, and the [AI policy](https://github.com/bitcoin/bitcoin/blob/master/doc/AI_POLICY.md).

Then leave a comment confirming you understand and followed them.

Please explain what motivated this PR (for example, a bug you encountered or an open issue), how you
reviewed the code yourself, and your personal understanding of the change.

Please also explain the practical impact: under what realistic circumstances would users encounter
this problem, and why is the proposed change worth the maintenance and review effort? AI tools can
suggest plausible bugs and fixes without considering this project's requirements, goals and review
resources.

If reviewers find this change worthwhile, they will reply here and reopen this pull request within
the next few days.

Generally, please focus on creating high-quality, original content that demonstrates a clear
understanding of the project's requirements and goals.
"#;
            if !dry_run {
                issues_api.create_comment(pr_number, reason).await?;
                issues_api
                    .update(pr_number)
                    .state(octocrab::models::IssueState::Closed)
                    .send()
                    .await?;
            }
        }
    }
    if all_files
        .iter()
        .any(|f| f.filename.starts_with("src/qt/locale/bitcoin_"))
    {
        if is_unvouched_author {
            let reason = r#"
🌐 Thanks for the translation change. However, translations should not be submitted as pull
requests. Please see Translation Process for more information on helping with translations:

https://github.com/bitcoin/bitcoin/blob/master/doc/translation_process.md
"#;
            if !dry_run {
                issues_api.create_comment(pr_number, reason).await?;
                issues_api
                    .update(pr_number)
                    .state(octocrab::models::IssueState::Closed)
                    .send()
                    .await?;
            }
        }
    }
    Ok(())
}
