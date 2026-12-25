use std::{sync::Arc, time::Duration};

use downloader_client::outcome::ExecutionOutcome;
use proto::downloader::{MediaInfoRequest, MediaInfoResponse, PostAlbum, PostEntry};
use rust_i18n::t;
use telers::{
    errors::HandlerError,
    utils::text::{html_expandable_blockquote, html_quote, html_text_link},
};
use tracing::{debug, error, instrument};
use url::Url;

use crate::{
    entities::{title_matches_description, DownloadJob, JobTarget, MediaDescription, MediaInPlaylist, MediaOptions},
    handlers_utils::progress,
    interactors::{auto::is_slideshow, Interactor},
    services::{
        get_media::GetMediaByURLKind::{self, Playlist, SingleCached},
        messenger::{EditCaptionRequest, EditTarget, EditTextRequest, MessengerPort, SendTextRequest, TextFormat},
        node_router::{get_media_info, NodeRouter},
    },
    utils::{caption_title, truncate_text, ErrorFormatter, BODY_UNITS, CAPTION_UNITS},
    value_objects::MediaType,
};

const POST_INFO_TIMEOUT: Duration = Duration::from_secs(proto::POST_INFO_TIMEOUT_SECS);

pub struct Display<Messenger> {
    node_router: Arc<NodeRouter>,
    messenger: Arc<Messenger>,
    error_formatter: Arc<ErrorFormatter>,
}

pub struct DisplayInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub job: &'a DownloadJob,
}

pub struct MetadataInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub url: &'a Url,
    pub audio_language: Option<&'a str>,
    pub link_label: Option<&'a str>,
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
        let link = job
            .link_is_visible
            .then(|| t!("download.link", locale = job.chat_cfg.locale().as_str()));
        let metadata = MetadataInput {
            outcome: input.outcome,
            url,
            audio_language: job.params.0.get("lang").map(String::as_str),
            link_label: link.as_deref(),
        };
        let Some(mut response) = self.fetch_metadata(&metadata, None).await else {
            return Ok(false);
        };
        let Some(text) = post_text(&mut response.posts, &metadata, false, None) else {
            return Ok(false);
        };
        self.deliver_post_text(&input, url, &text).await?;
        Ok(true)
    }
}

impl<Messenger: MessengerPort> Display<Messenger> {
    pub async fn prepare_media(
        &self,
        input: MetadataInput<'_>,
        media: &mut GetMediaByURLKind,
        allow_album: bool,
        media_options: MediaOptions,
    ) -> Option<String> {
        if is_slideshow(media) && has_description(media) {
            return None;
        }
        let video_id = if allow_album { single_video_id(media) } else { None };
        let mut response = self.fetch_metadata(&input, video_id).await?;
        if video_id.is_some() {
            if let Some(album) = response.post_album {
                add_album_photos(media, album, input.url);
            }
        }
        if let Some(post) = response
            .posts
            .first()
            .filter(|post| MediaDescription::is_generated_text(&post.text))
        {
            hide_titles_from_generated_description(media, &post.text);
        }
        let title = if media_options.hide_title {
            None
        } else {
            first_media_title(media, response.posts.first().map(|post| post.text.as_str()))
        };
        if media_options.hide_caption {
            for post in response.posts.iter_mut().filter(|post| post.text_is_caption) {
                post.text.clear();
            }
        }
        post_text(&mut response.posts, &input, true, title)
    }

    async fn fetch_metadata(&self, input: &MetadataInput<'_>, video_id: Option<&str>) -> Option<MediaInfoResponse> {
        let request = MediaInfoRequest {
            url: input.url.to_string(),
            audio_language: input.audio_language.unwrap_or_default().to_owned(),
            media_type: "post".to_owned(),
            max_file_size: self.node_router.max_file_size(),
            post_video_id: video_id.map(ToOwned::to_owned),
            ..Default::default()
        };
        match tokio::time::timeout(
            POST_INFO_TIMEOUT,
            get_media_info(&self.node_router, input.outcome, input.url.domain(), request),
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

    pub async fn edit_caption(&self, outcome: &ExecutionOutcome, target: EditTarget<'_>, text: &str) {
        if let Err(err) = self
            .messenger
            .edit_caption(EditCaptionRequest {
                outcome: Some(outcome),
                target,
                text,
                format: Some(TextFormat::Html),
                clear_inline_keyboard: true,
            })
            .await
        {
            error!(err = %self.error_formatter.format(&err), "Display post text error");
        }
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
                    message_thread_id: None,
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
}

fn single_video_id(media: &GetMediaByURLKind) -> Option<&str> {
    match media {
        SingleCached { source_id, .. } => Some(source_id),
        Playlist { cached, uncached, skipped } if skipped.is_empty() => match (cached.as_slice(), uncached.as_slice()) {
            ([item], []) if item.media_type == MediaType::Video => item.source_id.as_deref(),
            ([], [(media, formats)]) if media.photo_url(formats).is_none() => Some(&media.id),
            _ => None,
        },
        _ => None,
    }
}

fn has_description(media: &GetMediaByURLKind) -> bool {
    let has_text = |description: Option<&MediaDescription>| description.is_some_and(|description| !description.text.trim().is_empty());
    match media {
        SingleCached { description, .. } => has_text(description.as_ref()),
        Playlist { cached, uncached, .. } => {
            cached.iter().any(|item| has_text(item.description.as_ref()))
                || uncached.iter().any(|(item, _)| has_text(item.description.as_ref()))
        }
        GetMediaByURLKind::Empty => false,
    }
}

fn hide_titles_from_generated_description(media: &mut GetMediaByURLKind, description: &str) {
    let matches_description = |title: &str| title_matches_description(title, description);
    let hide_title = |title: &mut Option<String>| {
        if title.as_deref().is_some_and(matches_description) {
            *title = None;
        }
    };
    match media {
        SingleCached { title, .. } => hide_title(title),
        Playlist { cached, uncached, .. } => {
            for item in cached {
                hide_title(&mut item.title);
            }
            for (item, _) in uncached {
                if item.title.as_deref().is_some_and(matches_description) {
                    item.generated_description = Some(description.to_owned());
                }
            }
        }
        GetMediaByURLKind::Empty => {}
    }
}

fn first_media_title<'a>(media: &'a GetMediaByURLKind, post_body: Option<&str>) -> Option<&'a str> {
    let is_distinct = |title: &&str| !title.trim().is_empty() && !post_body.is_some_and(|body| title_matches_description(title, body));
    match media {
        SingleCached { title, .. } => title.as_deref().filter(is_distinct),
        Playlist { cached, uncached, .. } => cached
            .iter()
            .filter_map(|item| {
                let title = item.title.as_deref().filter(is_distinct)?;
                Some((item.playlist_index, title))
            })
            .chain(uncached.iter().filter_map(|(item, _)| {
                let title = item.display_title().filter(is_distinct)?;
                Some((item.playlist_index, title))
            }))
            .min_by_key(|(index, _)| *index)
            .map(|(_, title)| title),
        GetMediaByURLKind::Empty => None,
    }
}

fn add_album_photos(media: &mut GetMediaByURLKind, album: PostAlbum, url: &Url) {
    let count = album.photo_urls.len() + 1;
    let Ok(video) = usize::try_from(album.video_index) else { return };
    if !(2..=proto::MAX_MEDIA_GROUP).contains(&count) || video >= count {
        return;
    }
    let Ok(video_position) = i16::try_from(video + 1) else { return };
    let photos = album
        .photo_urls
        .into_iter()
        .zip((1..=count).filter(|position| *position != video + 1))
        .map(|(photo, position)| {
            if !Url::parse(&photo).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
                return None;
            }
            Some(MediaInPlaylist {
                media_type: MediaType::Photo,
                source_id: None,
                file_id: photo,
                title: None,
                description: None,
                playlist_index: i16::try_from(position).ok()?,
                webpage_url: Some(url.clone()),
            })
        })
        .collect::<Option<Vec<_>>>();
    let Some(mut photos) = photos else { return };

    // The existing group sender accepts photo URLs alongside cached or freshly uploaded videos.
    match media {
        SingleCached {
            file_id,
            title,
            description,
            source_id,
        } => {
            photos.push(MediaInPlaylist {
                media_type: MediaType::Video,
                source_id: Some(std::mem::take(source_id)),
                file_id: std::mem::take(file_id),
                title: title.take(),
                description: description.take(),
                playlist_index: video_position,
                webpage_url: Some(url.clone()),
            });
            *media = Playlist {
                cached: photos,
                uncached: Vec::new(),
                skipped: Vec::new(),
            };
        }
        Playlist { cached, uncached, skipped } if skipped.is_empty() => {
            match (cached.as_mut_slice(), uncached.as_mut_slice()) {
                ([video], []) if video.media_type == MediaType::Video => {
                    video.playlist_index = video_position;
                }
                ([], [(video, formats)]) if video.photo_url(formats).is_none() => {
                    video.playlist_index = video_position;
                }
                _ => return,
            }
            cached.extend(photos);
        }
        _ => {}
    }
}

fn post_text(posts: &mut [PostEntry], input: &MetadataInput<'_>, has_media: bool, title: Option<&str>) -> Option<String> {
    for post in posts.iter_mut().filter(|post| MediaDescription::is_generated_text(&post.text)) {
        post.text.clear();
    }
    posts
        .iter()
        .any(|post| !post.text.trim().is_empty())
        .then(|| render(posts, input.url, has_media, input.link_label, title))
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

fn render(posts: &[PostEntry], fallback: &Url, has_media: bool, link: Option<&str>, title: Option<&str>) -> String {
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
    let (main, units) = render_entry(&posts[0], &main_author, body_limit, None, title).unwrap_or_default();
    let mut remaining = body_limit - units;
    let mut parts = Vec::new();
    for post in context {
        let separator = if main.is_empty() && parts.is_empty() { 0 } else { 2 };
        let url = link
            .map(|link| (link, source_url(post, fallback)))
            .filter(|(_, url)| url != fallback);
        let author = author_label(post);
        let Some((html, units)) = render_entry(post, &author, remaining.saturating_sub(separator), url, None) else {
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

fn render_entry(post: &PostEntry, label: &str, limit: usize, link: Option<(&str, Url)>, title: Option<&str>) -> Option<(String, usize)> {
    let text = post.text.trim_end();
    let text = (!text.is_empty()).then_some(text);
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
    let (title, title_units) = caption_title(title, text, limit - overhead);
    if title.is_empty() && text.is_none() {
        return None;
    }
    let text = text.map_or_else(String::new, |text| truncate_text(text, limit - overhead - title_units));
    let units = text.encode_utf16().count() + overhead + title_units;
    let html = html_expandable_blockquote(format!("{header}{title}{}{footer}", html_quote(&text)));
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
                render(&posts, &url, has_media, Some("Link"), None),
                format!(
                    "{first}\n<a href=\"https://example.test/chain/first\">Link</a></blockquote>\n\n{second}\n\n{main}\n<a href=\"{url}\">Link</a>"
                )
            );
            assert_eq!(
                render(&posts, &url, has_media, None, None),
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
        let text = render(std::slice::from_ref(&main), &url, true, Some("Link"), None);
        let short = "<blockquote expandable>Hello &lt;world&gt; &amp; friends</blockquote>";
        assert_eq!(text, format!("{short}{footer}"));
        let short_with_author = "<blockquote expandable><b>Author</b>\nHello &lt;world&gt; &amp; friends</blockquote>";

        let quote = PostEntry {
            text: "😀<&>".repeat(2_000),
            author: Some("Quoted".into()),
            author_handle: Some("quoted_handle".into()),
            webpage_url: "https://source.example.invalid/context?one=1&two=2".into(),
            ..Default::default()
        };
        let text = render(&[main.clone(), quote.clone()], &url, true, Some("Link"), None);
        assert!(text.starts_with("<blockquote expandable><b>Quoted (@quoted_handle)</b>"));
        assert!(text.contains("…\n<a href=\"https://source.example.invalid/context?one=1&amp;two=2\">Link</a></blockquote>"));
        assert!(text.ends_with(&format!("{short_with_author}{footer}")));
        let hidden = render(&[main.clone(), quote], &url, true, None, None);
        assert!(!hidden.contains("<a "));
        assert!(hidden.starts_with("<blockquote expandable><b>Quoted (@quoted_handle)</b>"));
        assert!(hidden.ends_with(short_with_author));

        let mut long = main;
        long.text = "😀<&>".repeat(2_000);
        let text = render(std::slice::from_ref(&long), &url, true, Some("Link"), None);
        assert_eq!(
            text,
            format!(
                "{}{footer}",
                html_expandable_blockquote(html_quote(format!("{}😀<…", "😀<&>".repeat(203))))
            )
        );
        long.text = "😀".repeat(3_000);
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"), None);
        assert_eq!(
            text,
            format!("{}{footer}", html_expandable_blockquote(format!("{}…", "😀".repeat(2_045))))
        );

        long.text = "Long text ".repeat(150);
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"), None);
        assert_eq!(text, format!("{}{footer}", html_expandable_blockquote(long.text.trim_end())));

        long.author = None;
        let text = render(std::slice::from_ref(&long), &url, false, Some("Link"), None);
        assert_eq!(text, format!("{}\n{link}", html_expandable_blockquote(long.text.trim_end())));
        assert_eq!(
            render(std::slice::from_ref(&long), &url, false, None, None),
            html_expandable_blockquote(long.text.trim_end())
        );
    }
}
