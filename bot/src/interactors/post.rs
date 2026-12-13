use std::{sync::Arc, time::Duration};

use downloader_client::outcome::ExecutionOutcome;
use proto::downloader::{MediaInfoRequest, PostEntry};
use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_expandable_blockquote, html_quote, html_text_link},
};
use tracing::{debug, error, instrument};
use url::Url;

use crate::{
    entities::{DownloadJob, JobTarget},
    handlers_utils::progress,
    interactors::Interactor,
    services::{
        messenger::{EditCaptionRequest, EditTarget, EditTextRequest, MessengerPort, SendTextRequest, SentMessage, TextFormat},
        node_router::{get_media_info, NodeRouter},
    },
    utils::{truncate_text, ErrorFormatter, BODY_UNITS, CAPTION_UNITS},
};

const POST_INFO_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Display<Messenger> {
    node_router: Arc<NodeRouter>,
    messenger: Arc<Messenger>,
    error_formatter: Arc<ErrorFormatter>,
}

pub struct DisplayInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub job: &'a DownloadJob,
    pub message: Option<&'a SentMessage>,
    pub has_media: bool,
}

impl<Messenger> Display<Messenger> {
    #[must_use]
    pub const fn new(node_router: Arc<NodeRouter>, messenger: Arc<Messenger>, error_formatter: Arc<ErrorFormatter>) -> Self {
        Self {
            node_router,
            messenger,
            error_formatter,
        }
    }
}

impl<Messenger> Interactor<DisplayInput<'_>> for &Display<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = bool;
    type Err = HandlerError;

    #[allow(clippy::too_many_lines)]
    #[instrument(skip_all, fields(job_id = %input.job.job_id, ?input.job.params))]
    async fn execute(self, input: DisplayInput<'_>) -> Result<Self::Output, Self::Err> {
        let job = input.job;
        let Some(url) = job.url.as_ref() else { return Ok(false) };
        // TikTok video and slideshow metadata already include the caption.
        if input.has_media
            && url
                .domain()
                .is_some_and(|host| host == "tiktok.com" || host.ends_with(".tiktok.com"))
        {
            return Ok(false);
        }
        let posts = match tokio::time::timeout(
            POST_INFO_TIMEOUT,
            get_media_info(
                &self.node_router,
                input.outcome,
                url.domain(),
                MediaInfoRequest {
                    url: url.to_string(),
                    audio_language: job.params.0.get("lang").cloned().unwrap_or_default(),
                    media_type: "post".to_owned(),
                    max_file_size: self.node_router.max_file_size(),
                    ..Default::default()
                },
            ),
        )
        .await
        {
            Ok(Ok(response)) if response.posts.iter().any(|post| !post.text.trim().is_empty()) => Some(response.posts),
            Ok(Err(err)) => {
                debug!(err = %self.error_formatter.format(&err), "Post metadata is unavailable");
                None
            }
            Err(err) => {
                debug!(%err, "Post metadata timed out");
                None
            }
            Ok(Ok(_)) => None,
        };
        let Some(posts) = posts else { return Ok(false) };
        let link = job
            .link_is_visible
            .then(|| t!("download.link", locale = job.chat_cfg.locale().as_str()));
        let text = render(&posts, url, input.has_media, link.as_deref());
        let delivered = match &job.target {
            JobTarget::Command { chat_id, message_id } => {
                if input.has_media {
                    let Some(message) = input.message else { return Ok(false) };
                    self.messenger
                        .edit_caption(EditCaptionRequest {
                            outcome: Some(input.outcome),
                            target: EditTarget::ChatMessage {
                                chat_id: *chat_id,
                                message_id: message.message_id,
                            },
                            text: &text,
                            format: Some(TextFormat::Html),
                            clear_inline_keyboard: true,
                        })
                        .await
                } else {
                    self.messenger
                        .send_text(SendTextRequest {
                            outcome: Some(input.outcome),
                            chat_id: *chat_id,
                            reply_to_message_id: Some(*message_id),
                            text: &text,
                            ephemeral: None,
                            format: Some(TextFormat::Html),
                            disable_link_preview: true,
                        })
                        .await
                        .map(|_| ())
                }
            }
            JobTarget::Inline { inline_message_id, .. } => {
                let target = EditTarget::InlineMessage { inline_message_id };
                if input.has_media {
                    self.messenger
                        .edit_caption(EditCaptionRequest {
                            outcome: Some(input.outcome),
                            target,
                            text: &text,
                            format: Some(TextFormat::Html),
                            clear_inline_keyboard: true,
                        })
                        .await
                } else {
                    self.messenger
                        .edit_text(EditTextRequest {
                            outcome: Some(input.outcome),
                            is_progress: false,
                            target,
                            text: &text,
                            format: Some(TextFormat::Html),
                            disable_link_preview: true,
                            clear_inline_keyboard: true,
                        })
                        .await
                }
            }
        };
        if let Err(err) = delivered {
            let formatted = self.error_formatter.format(&err);
            error!(err = %formatted, "Display post text error");
            if !input.has_media {
                if !job.quiet {
                    let text = progress::ErrorMessage {
                        reason: t!("download.error_send_message", locale = job.chat_cfg.locale().as_str()).into_owned(),
                        details: formatted.to_string(),
                    }
                    .render(Some(url), None);
                    match &job.target {
                        JobTarget::Command { chat_id, message_id } => {
                            let text = progress::with_link(&text, url, Some(TextFormat::Html));
                            let _ = progress::new(
                                self.messenger.as_ref(),
                                Some(input.outcome),
                                &text,
                                *chat_id,
                                Some(*message_id),
                                Some(TextFormat::Html),
                            )
                            .await;
                        }
                        JobTarget::Inline { inline_message_id, .. } => {
                            let _ = progress::is_error_in_chosen_inline(
                                self.messenger.as_ref(),
                                Some(input.outcome),
                                inline_message_id,
                                &text,
                                url,
                                Some(TextFormat::Html),
                            )
                            .await;
                        }
                    }
                }
                // A known post delivery failure must not fall back to media extraction.
                return Err(HandlerError::from_display(formatted));
            }
        }
        Ok(true)
    }
}

fn author_label(post: &PostEntry) -> String {
    let author = post.author.as_deref().unwrap_or_default();
    let handle = post.author_handle.as_deref().unwrap_or_default().trim_start_matches('@');
    let label = match (author.is_empty(), handle.is_empty()) {
        (false, false) => format!("{author} (@{handle})"),
        (false, true) => author.to_owned(),
        (true, false) => format!("@{handle}"),
        (true, true) => String::new(),
    };
    label.replace(['\n', '\r'], " ").chars().take(80).collect()
}

fn source_url(post: &PostEntry, fallback: &Url) -> Url {
    Url::parse(&post.webpage_url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .unwrap_or_else(|| fallback.clone())
}

fn render(posts: &[PostEntry], fallback: &Url, has_media: bool, link: Option<&str>) -> String {
    let limit = if has_media { CAPTION_UNITS } else { BODY_UNITS };
    let footer = if let Some(link) = link {
        html_text_link(link, html_quote(source_url(&posts[0], fallback).as_str()))
    } else {
        String::new()
    };
    let body_limit = limit
        - if let Some(link) = link {
            link.encode_utf16().count() + 2
        } else {
            0
        };
    let mut context = posts.iter().skip(1).filter(|post| !post.text.trim().is_empty()).peekable();
    let main_author = if context.peek().is_some() {
        author_label(&posts[0])
    } else {
        String::new()
    };
    let (main, units) = render_entry(&posts[0], &main_author, body_limit, None).unwrap_or_default();
    let mut remaining = body_limit - units;
    let mut parts = Vec::new();
    for post in context {
        let separator = if main.is_empty() && parts.is_empty() { 0 } else { 2 };
        let url = link
            .map(|link| (link, source_url(post, fallback)))
            .filter(|(_, url)| url != fallback);
        let author = author_label(post);
        let Some((html, units)) = render_entry(post, &author, remaining.saturating_sub(separator), url) else {
            break;
        };
        remaining -= units + separator;
        parts.push(html);
    }
    if !main.is_empty() {
        parts.push(main);
    }
    if !footer.is_empty() {
        parts.push(footer);
    }
    parts.join("\n\n")
}

fn render_entry(post: &PostEntry, label: &str, limit: usize, link: Option<(&str, Url)>) -> Option<(String, usize)> {
    if post.text.trim().is_empty() {
        return None;
    }
    let header = if label.is_empty() {
        String::new()
    } else {
        format!("<b>{}</b>\n", html_quote(label))
    };
    let footer = if let Some((link, url)) = &link {
        format!("\n{}", html_text_link(link, html_quote(url.as_str())))
    } else {
        String::new()
    };
    let overhead = if header.is_empty() { 0 } else { label.encode_utf16().count() + 1 }
        + link.map_or(0, |(label, _)| label.encode_utf16().count() + 1);
    if overhead >= limit {
        return None;
    }
    let text = truncate_text(&post.text, limit - overhead);
    let units = text.encode_utf16().count() + overhead;
    let html = html_expandable_blockquote(format!("{header}{}{footer}", html_quote(&text)));
    Some((html, units))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_and_context_have_independent_expandable_quotes() {
        let url = Url::parse("https://example.test/chain/post").unwrap();
        let posts = [
            PostEntry {
                text: "Main reply".into(),
                author_handle: Some("@main_handle".into()),
                ..Default::default()
            },
            PostEntry {
                author: Some("First & Co".into()),
                text: "First post".into(),
                webpage_url: "https://example.test/chain/first".into(),
                ..Default::default()
            },
            PostEntry::default(),
            PostEntry {
                author: Some("Second".into()),
                text: "Second post".into(),
                ..Default::default()
            },
        ];
        let first = "<blockquote expandable><b>First &amp; Co</b>\nFirst post";
        let second = "<blockquote expandable><b>Second</b>\nSecond post</blockquote>";
        let main = "<blockquote expandable><b>@main_handle</b>\nMain reply</blockquote>";
        for has_media in [true, false] {
            assert_eq!(
                render(&posts, &url, has_media, Some("Link")),
                format!(
                    "{first}\n<a href=\"https://example.test/chain/first\">Link</a></blockquote>\n\n{second}\n\n{main}\n\n<a href=\"{url}\">Link</a>"
                )
            );
            assert_eq!(
                render(&posts, &url, has_media, None),
                format!("{first}</blockquote>\n\n{second}\n\n{main}")
            );
        }
    }

    #[test]
    fn native_text_is_escaped_and_truncated_with_expandable_quotes_and_source_links() {
        let url = Url::parse("https://source.example.invalid/post?one=1&two=2").unwrap();
        let main = PostEntry {
            text: "Hello <world> & friends".into(),
            author: Some("Author".into()),
            ..Default::default()
        };
        let link = "<a href=\"https://source.example.invalid/post?one=1&amp;two=2\">Link</a>";
        let footer = format!("\n\n{link}");
        let text = render(std::slice::from_ref(&main), &url, true, Some("Link"));
        let short = "<blockquote expandable>Hello &lt;world&gt; &amp; friends</blockquote>";
        assert_eq!(text, format!("{short}{footer}"));
        let short_with_author = "<blockquote expandable><b>Author</b>\nHello &lt;world&gt; &amp; friends</blockquote>";

        let quote = PostEntry {
            text: "😀<&>".repeat(2_000),
            author: Some("Quoted".into()),
            author_handle: Some("quoted_handle".into()),
            webpage_url: "https://source.example.invalid/context?one=1&two=2".into(),
        };
        let text = render(&[main.clone(), quote.clone()], &url, true, Some("Link"));
        assert!(text.starts_with("<blockquote expandable><b>Quoted (@quoted_handle)</b>"));
        assert!(text.contains("…\n<a href=\"https://source.example.invalid/context?one=1&amp;two=2\">Link</a></blockquote>"));
        assert!(text.ends_with(&format!("{short_with_author}{footer}")));
        let hidden = render(&[main.clone(), quote], &url, true, None);
        assert!(!hidden.contains("<a "));
        assert!(hidden.starts_with("<blockquote expandable><b>Quoted (@quoted_handle)</b>"));
        assert!(hidden.ends_with(short_with_author));

        let mut long = main;
        long.text = "😀<&>".repeat(2_000);
        let text = render(std::slice::from_ref(&long), &url, true, Some("Link"));
        assert_eq!(
            text,
            format!(
                "{}{footer}",
                html_expandable_blockquote(html_quote(format!("{}😀…", "😀<&>".repeat(203))))
            )
        );
        long.text = "😀".repeat(3_000);
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"));
        assert_eq!(
            text,
            format!("{}{footer}", html_expandable_blockquote(format!("{}…", "😀".repeat(2_044))))
        );

        long.text = "Long text ".repeat(150);
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"));
        assert_eq!(text, format!("{}{footer}", html_expandable_blockquote(&long.text)));

        long.author = None;
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"));
        assert_eq!(text, format!("{}\n\n{link}", html_expandable_blockquote(&long.text)));
        assert_eq!(
            render(std::slice::from_ref(&long), &url, false, None),
            html_expandable_blockquote(&long.text)
        );
    }
}
