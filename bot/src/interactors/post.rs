use std::{sync::Arc, time::Duration};

use downloader_client::outcome::ExecutionOutcome;
use proto::downloader::{MediaInfoRequest, MediaInfoResponse, PostAlbum, PostEntry};
use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_expandable_blockquote, html_quote, html_text_link},
};
use tracing::{debug, error, instrument, warn};
use url::Url;

use crate::{
    entities::{DownloadJob, JobTarget, MediaInPlaylist},
    handlers_utils::progress,
    interactors::{Interactor, MediaDelivery, SingleVideo},
    services::{
        messenger::{EditCaptionRequest, EditTarget, EditTextRequest, MessengerPort, SendTextRequest, TextFormat},
        node_router::{get_media_info, NodeRouter},
        send_media::id::{SendPlaylist, SendPlaylistInput},
    },
    utils::{truncate_text, ErrorFormatter, BODY_UNITS, CAPTION_UNITS},
    value_objects::MediaType,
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
    pub media: Option<&'a MediaDelivery>,
}

impl DisplayInput<'_> {
    fn replacement_video(&self) -> Option<&SingleVideo> {
        let Some(MediaDelivery::Chat(delivery)) = self.media else {
            return None;
        };
        let job = self.job;
        if !matches!(job.target, JobTarget::Command { .. })
            || job.params.0.contains_key("items")
            || job.params.0.contains_key("crop")
            || job.media_options.start_timestamp.is_some()
        {
            return None;
        }
        delivery.single_video.as_ref()
    }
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

    #[instrument(skip_all, fields(job_id = %input.job.job_id, ?input.job.params))]
    async fn execute(self, input: DisplayInput<'_>) -> Result<Self::Output, Self::Err> {
        let job = input.job;
        let Some(url) = job.url.as_ref() else { return Ok(false) };
        let has_media = input.media.is_some();
        // TikTok video and slideshow metadata already include the caption.
        if has_media
            && url
                .domain()
                .is_some_and(|host| host == "tiktok.com" || host.ends_with(".tiktok.com"))
        {
            return Ok(false);
        }

        let video = input.replacement_video();
        let Some(response) = self.fetch_metadata(&input, url, video).await else {
            return Ok(false);
        };
        let link = job
            .link_is_visible
            .then(|| t!("download.link", locale = job.chat_cfg.locale().as_str()));
        let text = response
            .posts
            .iter()
            .any(|post| !post.text.trim().is_empty())
            .then(|| render(&response.posts, url, has_media, link.as_deref()));

        if let Some((video, album)) = video.zip(response.post_album) {
            if self.replace_video(&input, video, album, text.as_deref(), link.as_deref()).await {
                return Ok(true);
            }
        }

        let Some(text) = text else { return Ok(false) };
        if let Some(media) = input.media {
            return Ok(self.edit_caption(&input, media, &text).await);
        }
        self.deliver_post_text(&input, url, &text).await?;
        Ok(true)
    }
}

impl<Messenger: MessengerPort> Display<Messenger> {
    async fn fetch_metadata(&self, input: &DisplayInput<'_>, url: &Url, video: Option<&SingleVideo>) -> Option<MediaInfoResponse> {
        let request = MediaInfoRequest {
            url: url.to_string(),
            audio_language: input.job.params.0.get("lang").cloned().unwrap_or_default(),
            media_type: "post".to_owned(),
            max_file_size: self.node_router.max_file_size(),
            post_video_id: video.map(|video| video.source_id.clone()),
            ..Default::default()
        };
        match tokio::time::timeout(
            POST_INFO_TIMEOUT,
            get_media_info(&self.node_router, input.outcome, url.domain(), request),
        )
        .await
        {
            Ok(Ok(response)) => Some(response),
            Ok(Err(err)) => {
                debug!(err = %self.error_formatter.format(&err), "Post metadata is unavailable");
                None
            }
            Err(err) => {
                debug!(%err, "Post metadata timed out");
                None
            }
        }
    }

    async fn edit_caption(&self, input: &DisplayInput<'_>, media: &MediaDelivery, text: &str) -> bool {
        let target = match (&input.job.target, media) {
            (JobTarget::Command { chat_id, .. }, MediaDelivery::Chat(delivery)) => EditTarget::ChatMessage {
                chat_id: *chat_id,
                message_id: delivery.message.message_id,
            },
            (JobTarget::Inline { inline_message_id, .. }, MediaDelivery::Inline) => EditTarget::InlineMessage { inline_message_id },
            _ => return false,
        };
        if let Err(err) = self
            .messenger
            .edit_caption(EditCaptionRequest {
                outcome: Some(input.outcome),
                target,
                text,
                format: Some(TextFormat::Html),
                clear_inline_keyboard: true,
            })
            .await
        {
            error!(err = %self.error_formatter.format(&err), "Display post text error");
        }
        true
    }

    async fn deliver_post_text(&self, input: &DisplayInput<'_>, url: &Url, text: &str) -> Result<(), HandlerError> {
        let job = input.job;
        let outcome = Some(input.outcome);
        let format = Some(TextFormat::Html);
        let result = match &job.target {
            JobTarget::Command { chat_id, message_id } => self
                .messenger
                .send_text(SendTextRequest {
                    outcome,
                    chat_id: *chat_id,
                    reply_to_message_id: Some(*message_id),
                    text,
                    ephemeral: None,
                    format,
                    disable_link_preview: true,
                })
                .await
                .map(|_| ()),
            JobTarget::Inline { inline_message_id, .. } => {
                self.messenger
                    .edit_text(EditTextRequest {
                        outcome,
                        is_progress: false,
                        target: EditTarget::InlineMessage { inline_message_id },
                        text,
                        format,
                        disable_link_preview: true,
                        clear_inline_keyboard: true,
                    })
                    .await
            }
        };
        let Err(err) = result else { return Ok(()) };
        let formatted = self.error_formatter.format(&err);
        error!(err = %formatted, "Display post text error");
        if !job.quiet {
            let text = progress::ErrorMessage {
                reason: t!("download.error_send_message", locale = job.chat_cfg.locale().as_str()).into_owned(),
                details: formatted.to_string(),
            }
            .render(Some(url), None);
            match &job.target {
                JobTarget::Command { chat_id, message_id } => {
                    let text = progress::with_link(&text, url, format);
                    let _ = progress::new(self.messenger.as_ref(), outcome, &text, *chat_id, Some(*message_id), format).await;
                }
                JobTarget::Inline { inline_message_id, .. } => {
                    let _ =
                        progress::is_error_in_chosen_inline(self.messenger.as_ref(), outcome, inline_message_id, &text, url, format).await;
                }
            }
        }
        // A known post delivery failure must not fall back to media extraction.
        Err(HandlerError::from_display(formatted))
    }

    async fn replace_video(
        &self,
        input: &DisplayInput<'_>,
        video: &SingleVideo,
        album: PostAlbum,
        caption: Option<&str>,
        link_label: Option<&str>,
    ) -> bool {
        let job = input.job;
        let (JobTarget::Command { chat_id, message_id }, Some(MediaDelivery::Chat(delivery))) = (&job.target, input.media) else {
            return false;
        };
        let Some(mut items) = replacement_items(album, video) else {
            return false;
        };
        if caption.is_none() {
            items[0].description.clone_from(&video.description);
            items[0].webpage_url.clone_from(&job.url);
        }
        let sent = SendPlaylist::new(Arc::clone(&self.messenger))
            .execute(SendPlaylistInput {
                outcome: input.outcome,
                media_options: job.media_options,
                shared_caption: true,
                chat_id: *chat_id,
                reply_to_message_id: Some(*message_id),
                edit_message_id: None,
                playlist: &items,
                link_label: link_label.filter(|_| caption.is_none()),
                caption,
            })
            .await;
        match sent {
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(err) => {
                warn!(%err, "Replacement album was not confirmed");
                return false;
            }
        }

        if let Err(err) = progress::delete(self.messenger.as_ref(), input.outcome, *chat_id, delivery.message.message_id).await {
            warn!(%err, "Delete original video after album delivery failed");
        }
        true
    }
}

fn replacement_items(album: PostAlbum, video: &SingleVideo) -> Option<Vec<MediaInPlaylist>> {
    let video_index = usize::try_from(album.video_index).ok()?;
    let item_count = album.photo_urls.len() + 1;
    if !(2..=proto::MAX_MEDIA_GROUP).contains(&item_count) || video_index >= item_count {
        return None;
    }
    let mut photos = album.photo_urls.into_iter();
    (0..item_count)
        .map(|index| {
            let (media_type, file_id) = if index == video_index {
                (MediaType::Video, video.file_id.clone())
            } else {
                let photo = photos.next()?;
                if !Url::parse(&photo).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
                    return None;
                }
                (MediaType::Photo, photo)
            };
            Some(MediaInPlaylist {
                media_type,
                file_id,
                source_id: None,
                description: None,
                playlist_index: i16::try_from(index + 1).ok()?,
                webpage_url: None,
            })
        })
        .collect()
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
    let body_limit = limit - link.map_or(0, |label| label.encode_utf16().count() + 1);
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
    let mut text = parts.join("\n\n");
    if !footer.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&footer);
    }
    text
}

fn render_entry(post: &PostEntry, label: &str, limit: usize, link: Option<(&str, Url)>) -> Option<(String, usize)> {
    let text = post.text.trim_end();
    if text.is_empty() {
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
    let text = truncate_text(text, limit - overhead);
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
                    "{first}\n<a href=\"https://example.test/chain/first\">Link</a></blockquote>\n\n{second}\n\n{main}\n<a href=\"{url}\">Link</a>"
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
            text: "Hello <world> & friends\n\n".into(),
            author: Some("Author".into()),
            ..Default::default()
        };
        let link = "<a href=\"https://source.example.invalid/post?one=1&amp;two=2\">Link</a>";
        let footer = format!("\n{link}");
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
                html_expandable_blockquote(html_quote(format!("{}😀<…", "😀<&>".repeat(203))))
            )
        );
        long.text = "😀".repeat(3_000);
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"));
        assert_eq!(
            text,
            format!("{}{footer}", html_expandable_blockquote(format!("{}…", "😀".repeat(2_045))))
        );

        long.text = "Long text ".repeat(150);
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"));
        assert_eq!(text, format!("{}{footer}", html_expandable_blockquote(long.text.trim_end())));

        long.author = None;
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"));
        assert_eq!(text, format!("{}\n{link}", html_expandable_blockquote(long.text.trim_end())));
        assert_eq!(
            render(std::slice::from_ref(&long), &url, false, None),
            html_expandable_blockquote(long.text.trim_end())
        );
    }
}
