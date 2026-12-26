use crate::{
    config::GalleryDlConfig,
    entities::{is_audio_extension, is_photo_extension, GalleryDlEntry, MediaWithFormat, Playlist, Range, RawPhotoInfo},
    utils::{process_exit_error, ProcessGroup},
};

use proto::{downloader::PostAlbum, SLIDESHOW_FORMAT_PREFIX};
use serde_json::{Map, Value};
use std::{
    collections::HashSet,
    io,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::time;
use tracing::{debug, error, instrument, trace, warn};
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum ParseJsonErrorKind {
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Gallery-dl JSON root must be an array of events")]
    UnexpectedRoot,
    #[error("{0}")]
    Extraction(String),
}

#[derive(Debug, thiserror::Error)]
pub enum GetInfoErrorKind {
    #[error(transparent)]
    GalleryDlJson(#[from] ParseJsonErrorKind),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    /// An error gallery-dl logged to stderr while still exiting successfully (e.g. "Requested post
    /// not available"). Carries the logged message.
    #[error("{0}")]
    Extraction(String),
    #[error("Gallery-dl output did not contain downloadable photos")]
    EmptyEntries,
}

#[derive(Debug)]
pub struct GalleryDlPost {
    pub id: Option<String>,
    pub text: String,
    pub text_is_caption: bool,
    pub author: Option<String>,
    pub author_handle: Option<String>,
    pub webpage_url: Url,
    pub media: Vec<GalleryDlEntry>,
    is_twitter: bool,
}

pub struct PostMetadata {
    pub posts: Vec<GalleryDlPost>,
    pub album: Option<PostAlbum>,
}

#[instrument(skip_all)]
pub async fn get_posts(
    search: &str,
    gallery_dl_cfg: &GalleryDlConfig,
    timeout: u64,
    cookie_path: Option<&Path>,
    video_id: Option<&str>,
) -> Result<PostMetadata, GetInfoErrorKind> {
    let deadline = time::Instant::now() + Duration::from_secs(timeout);
    let request_url = Url::parse(search).map_err(io::Error::other)?;
    let options = [
        "-o",
        "text-tweets=true",
        "-o",
        "quoted=true",
        "-o",
        "conversations=false",
        "--post-range",
        "1-10",
    ];
    let GalleryDlOutput { stdout, logged_error } =
        run_gallery_dl_json(search, gallery_dl_cfg, timeout, cookie_path, true, &options).await?;
    let events = stdout.as_deref().map(parse_post_events).transpose()?.unwrap_or_default();
    let mut posts = posts_from_events(&events, &request_url)?;
    let album = video_id
        .filter(|_| logged_error.is_none())
        .and_then(|id| album_for_video(&request_url, &events, &posts, id));
    if posts.is_empty() {
        if let Some(message) = logged_error {
            return Err(GetInfoErrorKind::Extraction(message));
        }
    }
    let remaining = deadline.saturating_duration_since(time::Instant::now()).as_secs();
    if remaining > 0
        && posts
            .iter()
            .any(|post| post.is_twitter && post.id.is_some() && post.text.trim().is_empty())
    {
        // gallery-dl's Twitter transform can drop text when X sends it in details.full_text.
        let mut raw_options = options.to_vec();
        raw_options.extend(["-o", "extractor.twitter.transform=false"]);
        if let Ok(GalleryDlOutput { stdout: Some(stdout), .. }) =
            run_gallery_dl_json(search, gallery_dl_cfg, remaining, cookie_path, true, &raw_options).await
        {
            if let Ok(raw_posts) = parse_gallery_dl_posts(&stdout, &request_url) {
                for post in posts
                    .iter_mut()
                    .filter(|post| post.is_twitter && post.id.is_some() && post.text.trim().is_empty())
                {
                    if let Some(raw) = raw_posts.iter().find(|raw| raw.id == post.id && !raw.text.trim().is_empty()) {
                        post.text.clone_from(&raw.text);
                        post.text_is_caption = raw.text_is_caption;
                    }
                }
            }
        }
    }
    let remaining = deadline.saturating_duration_since(time::Instant::now()).as_secs();
    if remaining > 0 && posts.len() < 10 && posts.first().is_some_and(|post| post.id.is_some()) {
        let options = [
            "-o",
            "text-tweets=true",
            "-o",
            "quoted=true",
            "-o",
            "conversations=true",
            "--post-range",
            "1-10",
        ];
        if let Ok(GalleryDlOutput { stdout: Some(stdout), .. }) =
            run_gallery_dl_json(search, gallery_dl_cfg, remaining, cookie_path, true, &options).await
        {
            if let Ok(context) = parse_gallery_dl_posts(&stdout, &request_url) {
                append_post_context(&mut posts, context);
            }
        }
    }
    let mut first = true;
    posts.retain(|post| {
        let keep = first || !post.text.trim().is_empty() || !post.media.is_empty();
        first = false;
        keep
    });
    Ok(PostMetadata { posts, album })
}

fn append_post_context(posts: &mut Vec<GalleryDlPost>, context: Vec<GalleryDlPost>) {
    let Some(root_id) = posts.first().and_then(|post| post.id.as_ref()) else {
        return;
    };
    let Some(root_index) = context.iter().position(|post| post.id.as_ref() == Some(root_id)) else {
        return;
    };
    for post in context.into_iter().take(root_index) {
        if posts.len() == 10 {
            break;
        }
        let duplicate = post
            .id
            .as_ref()
            .is_some_and(|id| posts.iter().any(|existing| existing.id.as_ref() == Some(id)));
        if !duplicate && (!post.text.trim().is_empty() || !post.media.is_empty()) {
            posts.push(post);
        }
    }
}

fn post_from_metadata(metadata: Option<Value>, request_url: &Url) -> GalleryDlPost {
    let entry = GalleryDlEntry {
        file_url: request_url.clone(),
        metadata,
    };
    let (text, text_is_caption) = entry.extract_text().unwrap_or_default();
    GalleryDlPost {
        id: entry.extract_post_id(),
        text,
        text_is_caption,
        author: entry.extract_author_display_name(),
        author_handle: entry.extract_author_handle(),
        webpage_url: entry
            .extract_webpage_url()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .unwrap_or_else(|| request_url.clone()),
        media: vec![],
        is_twitter: entry
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("category"))
            .and_then(Value::as_str)
            == Some("twitter"),
    }
}

fn backfill_post_from_file(post: &mut GalleryDlPost, entry: &GalleryDlEntry, directory_metadata: Option<&Value>, request_url: &Url) {
    if post.id.is_none() {
        post.id = entry.extract_post_id();
    }
    if post.text.trim().is_empty() {
        (post.text, post.text_is_caption) = entry.extract_text().unwrap_or_default();
    }
    if post.author.is_none() {
        post.author = entry.extract_author_display_name();
    }
    if post.author_handle.is_none() {
        post.author_handle = entry.extract_author_handle();
    }
    let directory_has_url = directory_metadata.is_some_and(|metadata| {
        GalleryDlEntry {
            file_url: request_url.clone(),
            metadata: Some(metadata.clone()),
        }
        .extract_webpage_url()
        .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
    });
    if !directory_has_url && post.webpage_url == *request_url {
        if let Some(url) = entry.extract_webpage_url().filter(|url| matches!(url.scheme(), "http" | "https")) {
            post.webpage_url = url;
        }
    }
}

fn parse_gallery_dl_posts(input: &[u8], request_url: &Url) -> Result<Vec<GalleryDlPost>, ParseJsonErrorKind> {
    posts_from_events(&parse_post_events(input)?, request_url)
}

fn parse_post_events(input: &[u8]) -> Result<Vec<Value>, ParseJsonErrorKind> {
    let Value::Array(events) = serde_json::from_slice(input)? else {
        return Err(ParseJsonErrorKind::UnexpectedRoot);
    };
    Ok(events)
}

fn posts_from_events(events: &[Value], request_url: &Url) -> Result<Vec<GalleryDlPost>, ParseJsonErrorKind> {
    let mut posts: Vec<GalleryDlPost> = vec![];
    let mut current_metadata = None;
    for event in events {
        let Some(event) = event.as_array() else {
            continue;
        };
        match event.first().and_then(Value::as_i64) {
            Some(2) => {
                current_metadata = event.get(1).cloned();
                posts.push(post_from_metadata(current_metadata.clone(), request_url));
            }
            Some(3) => {
                if let Some(entry) = parse_file_event(event, current_metadata.as_ref()) {
                    if posts.is_empty() {
                        posts.push(post_from_metadata(entry.metadata.clone(), request_url));
                    }
                    if let Some(post) = posts.last_mut() {
                        backfill_post_from_file(post, &entry, current_metadata.as_ref(), request_url);
                        post.media.push(entry);
                    }
                }
            }
            Some(type_id) if type_id < 0 && posts.iter().all(|post| post.text.trim().is_empty() && post.media.is_empty()) => {
                let message = event
                    .get(1)
                    .and_then(|details| {
                        details
                            .get("message")
                            .and_then(Value::as_str)
                            .or_else(|| details.get("error").and_then(Value::as_str))
                    })
                    .unwrap_or("Gallery-dl aborted extraction")
                    .to_owned();
                return Err(ParseJsonErrorKind::Extraction(message));
            }
            _ => {}
        }
    }
    if posts
        .iter()
        .any(|post| !post.text.trim().is_empty() || !post.media.is_empty() || post.is_twitter && post.id.is_some())
    {
        let mut first = true;
        posts.retain(|post| {
            let keep = first || post.id.is_some() || !post.text.trim().is_empty() || !post.media.is_empty();
            first = false;
            keep
        });
    } else {
        posts.clear();
    }
    posts.truncate(10);
    Ok(posts)
}

fn parse_file_event(event: &[Value], metadata: Option<&Value>) -> Option<GalleryDlEntry> {
    let raw_url = event.get(1)?.as_str()?;
    let Ok(file_url) = Url::parse(raw_url) else {
        trace!(raw_url, "Skipping file event with unparseable URL");
        return None;
    };
    Some(GalleryDlEntry {
        file_url,
        metadata: merge_metadata(metadata, event.get(2).cloned().unwrap_or_default()),
    })
}

/// Parses gallery-dl's `--dump-json` / `--resolve-json` output: a `DataJob` array of message
/// tuples whose first element is the identifier. In gallery-dl 1.32 a `DataJob` only emits:
/// - `[2, metadata]` — Directory: post-level metadata for the files that follow.
/// - `[3, url, metadata]` — Url: a downloadable file and its metadata.
/// - `[6, url, metadata]` — Queue: an external URL for another extractor; the `--resolve-json` pass
///   follows these and re-emits Url/Directory messages, so we don't act on them here.
/// - `[-1, {error, message}]` — a `DataJob` error record (written when extraction raises), not a
///   real message type; we surface its message.
fn parse_gallery_dl_json(input: &[u8]) -> Result<Vec<GalleryDlEntry>, ParseJsonErrorKind> {
    let Value::Array(events) = serde_json::from_slice(input)? else {
        return Err(ParseJsonErrorKind::UnexpectedRoot);
    };

    let mut results = Vec::with_capacity(1);
    let mut current_metadata = None;

    for event in events {
        let Some(event) = event.as_array() else {
            continue;
        };
        match event.first().and_then(Value::as_i64) {
            Some(2) => {
                current_metadata = event.get(1).cloned();
            }
            Some(3) => {
                if let Some(entry) = parse_file_event(event, current_metadata.as_ref()) {
                    results.push(entry);
                }
            }
            // Queue (6): an external URL for another extractor. The `--dump-json` pass emits these
            // unresolved; the `--resolve-json` pass follows them, so we only note it here.
            Some(6) => {
                if let Some(queued) = event.get(1).and_then(Value::as_str) {
                    trace!(url = queued, "Gallery-dl queued URL (resolved by the --resolve-json pass)");
                }
            }
            // gallery-dl reports extraction failures as a negative-type event carrying the error,
            // e.g. `[-1, {"error": "AbortExtraction", "message": "HTTP redirect to login page (…)"}]`.
            // Only surface it when nothing was parsed, so a late error can't discard already-found
            // files.
            Some(type_id) if type_id < 0 && results.is_empty() => {
                let message = event
                    .get(1)
                    .and_then(|details| {
                        details
                            .get("message")
                            .and_then(Value::as_str)
                            .or_else(|| details.get("error").and_then(Value::as_str))
                    })
                    .unwrap_or("Gallery-dl aborted extraction")
                    .to_owned();
                return Err(ParseJsonErrorKind::Extraction(message));
            }
            _ => {}
        }
    }

    Ok(results)
}

fn merge_metadata(base: Option<&Value>, item: Value) -> Option<Value> {
    match (base, item) {
        (Some(Value::Object(base)), Value::Object(item)) => {
            let mut merged = Map::with_capacity(base.len() + item.len());
            merged.extend(base.clone());
            merged.extend(item);
            Some(Value::Object(merged))
        }
        (_, Value::Object(item)) if item.is_empty() => base.cloned(),
        (_, Value::Null) => base.cloned(),
        (_, item) => Some(item),
    }
}

fn is_selected_by_range(index: i16, range: &Range) -> bool {
    index >= range.start && index <= range.count && (index - range.start) % range.step.abs() == 0
}

// A photo post is one video candidate. The photo playlist range must not truncate its slides.
#[instrument(skip_all)]
pub async fn get_fallback(
    url: &Url,
    gallery_dl_cfg: &GalleryDlConfig,
    timeout: u64,
    cookie_path: Option<&Path>,
    video_height: Option<i64>,
    allow_mixed_album: bool,
) -> Result<Option<(Vec<MediaWithFormat>, bool)>, GetInfoErrorKind> {
    // Request a second post to distinguish a collection from a single post, including short links.
    // Instagram omits audio by default. "merged" requests a direct URL even when DASH is available.
    let mut options = vec![
        "--post-range",
        "1-2",
        "--child-range",
        "1-2",
        "-o",
        "extractor.instagram.audio=merged",
    ];
    if allow_mixed_album {
        options.extend(["-o", "extractor.instagram.videos=merged"]);
    }
    let GalleryDlOutput { stdout, logged_error } =
        run_gallery_dl_json(url.as_str(), gallery_dl_cfg, timeout, cookie_path, true, &options).await?;
    if let Some(message) = logged_error {
        return Err(GetInfoErrorKind::Extraction(message));
    }
    let Some(stdout) = stdout else { return Ok(None) };
    let Some(post) = single_post(url, serde_json::from_slice(&stdout)?) else {
        return Ok(None);
    };
    let description_is_post_text = !post.text_is_caption && !post.text.trim().is_empty();
    if allow_mixed_album {
        if let Some(items) = mixed_album(url, &post) {
            return Ok(Some((items, description_is_post_text)));
        }
    }
    Ok(slideshow_media(url, post, video_height).map(|media| (vec![media], description_is_post_text)))
}

pub fn playlist_from_post(items: Vec<MediaWithFormat>, description_is_post_text: bool) -> Result<Playlist, serde_json::Error> {
    let mut playlist = Playlist::try_from(items)?;
    for (media, _) in &mut playlist.inner {
        media.description_is_post_text = description_is_post_text && media.description.is_some();
    }
    Ok(playlist)
}

fn single_post(url: &Url, events: Value) -> Option<GalleryDlPost> {
    let Value::Array(events) = events else { return None };
    let [post]: [_; 1] = posts_from_events(&events, url).ok()?.try_into().ok()?;
    is_complete_post(&events, &post).then_some(post)
}

fn is_complete_post(events: &[Value], post: &GalleryDlPost) -> bool {
    // Reject collections, unresolved children and partial results, even after valid files.
    let Some((directory, files)) = events.split_first() else {
        return false;
    };
    if directory[0] != 2 || post.media.len() != files.len() || files.iter().any(|file| file[0] != 3) {
        return false;
    }
    let metadata = &directory[1];
    metadata["count"].as_u64().is_none_or(|count| count == files.len() as u64)
        && !["post_id", "story_id", "tweet_id"].iter().any(|key| {
            !metadata[*key].is_null()
                && files
                    .iter()
                    .any(|file| file[2].get(*key).is_some_and(|value| *value != metadata[*key]))
        })
}

fn album_for_video(url: &Url, events: &[Value], posts: &[GalleryDlPost], video_id: &str) -> Option<PostAlbum> {
    let [post] = posts else { return None };
    // Replacement requires the extractor to confirm how many attachments belong to this post.
    if events.first()?[1]["count"].as_u64().is_none() || !is_complete_post(events, post) {
        return None;
    }
    if video_id.is_empty() || post.id.as_deref() == Some(video_id) {
        return None;
    }

    let items = mixed_album(url, post)?;
    let mut video_index = None;
    let mut photo_urls = vec![];
    for (index, (item, entry)) in items.into_iter().zip(&post.media).enumerate() {
        let direct_url = item.direct_url?;
        if item.format_id == proto::PHOTO_FORMAT_ID {
            photo_urls.push(direct_url.to_string());
        } else {
            if video_index.is_some() || !matches_video_id(entry.metadata.as_ref()?, &direct_url, video_id) {
                return None;
            }
            video_index = Some(u32::try_from(index).ok()?);
        }
    }
    Some(PostAlbum {
        video_index: video_index?,
        photo_urls,
    })
}

fn matches_video_id(metadata: &Value, direct_url: &Url, video_id: &str) -> bool {
    let numeric_id = video_id.parse::<u64>().ok();
    if ["media_id", "id"].iter().any(|key| {
        let id = &metadata[*key];
        id.as_str() == Some(video_id) || id.as_u64().is_some_and(|id| numeric_id == Some(id))
    }) {
        return true;
    }
    // When the file metadata omits the video ID, a full numeric path segment can still identify it.
    video_id.len() >= 10
        && video_id.bytes().all(|byte| byte.is_ascii_digit())
        && direct_url
            .path_segments()
            .is_some_and(|mut segments| segments.any(|segment| segment == video_id))
}

fn mixed_album(url: &Url, post: &GalleryDlPost) -> Option<Vec<MediaWithFormat>> {
    let count = post.media.len();
    if !(2..=proto::MAX_MEDIA_GROUP).contains(&count) {
        return None;
    }
    let id = post.id.as_deref()?;
    // Some extractors report the whole post for a deeper link to one attachment.
    if url.path_segments().is_some_and(|segments| {
        segments
            .filter(|segment| !segment.is_empty())
            .skip_while(|segment| *segment != id)
            .nth(1)
            .is_some()
    }) {
        return None;
    }
    let first = post.media.first()?.metadata.as_ref()?;
    let mut items = Vec::with_capacity(count);
    let mut urls = HashSet::new();
    let mut media_ids = HashSet::new();
    let mut photos = 0;
    for (offset, entry) in post.media.iter().enumerate() {
        let index = i16::try_from(offset + 1).ok()?;
        let meta = entry.metadata.as_ref()?;
        if ["category", "story_id", "post_id", "tweet_id"]
            .iter()
            .any(|key| meta[*key] != first[*key])
            || (meta["story_id"].is_null() && meta["post_id"].is_null() && entry.extract_post_id().as_deref() != Some(id))
            || (!meta["count"].is_null() && meta["count"].as_u64() != Some(count as u64))
            || (!meta["num"].is_null() && meta["num"].as_i64() != Some(i64::from(index)))
            || meta["num"].is_null() != first["num"].is_null()
            || !matches!(entry.file_url.scheme(), "http" | "https")
            || !urls.insert(&entry.file_url)
            || (!meta["media_id"].is_null() && !media_ids.insert(&meta["media_id"]))
            || matches!(meta["type"].as_str(), Some("cover" | "thumbnail" | "preview" | "audio"))
        {
            return None;
        }
        let name = format!("{id}_album_{index}");
        let ext = entry.extract_extension()?;
        let mut item = if is_photo_extension(&ext) {
            if !meta["video_url"].is_null() || meta["type"] == "video" || meta["post_type"] == "video" {
                return None;
            }
            photos += 1;
            let mut raw = entry.to_raw_photo_info(url).ok()?;
            raw.id = name;
            raw.display_id = None;
            raw.playlist_index = index;
            raw.webpage_url = url.clone();
            MediaWithFormat::from(raw)
        } else if matches!(ext.as_str(), "mp4" | "mov" | "webm" | "m4v") {
            if !meta["video_url"].is_null() && meta["video_url"] != entry.file_url.as_str() {
                return None;
            }
            let mut video = MediaWithFormat::direct(name, url, entry.file_url.clone(), &ext);
            video.playlist_index = Some(index);
            video.title = entry.extract_title();
            video
        } else {
            return None;
        };
        item.description = (!post.text.trim().is_empty()).then(|| post.text.clone());
        items.push(item);
    }
    (photos > 0 && photos < count).then_some(items)
}

fn slideshow_media(url: &Url, post: GalleryDlPost, video_height: Option<i64>) -> Option<MediaWithFormat> {
    let id = post.id?;
    let (images, audio) = slideshow_files(&id, &post.media)?;
    let metadata = audio.metadata.as_ref()?;
    let duration = [
        metadata.pointer("/music/preciseDuration/preciseDuration"),
        metadata.get("audio_duration"),
        metadata.get("duration"),
        metadata.pointer("/music/duration"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|value| serde_json::from_value::<f32>(value.clone()).ok())
    .find(|duration| duration.is_finite() && *duration > 0.0);
    let ext = if video_height.is_some() { "mp4" } else { "m4a" };
    let mut media = MediaWithFormat::direct(id, url, audio.file_url.clone(), ext);
    media.description = (!post.text.trim().is_empty())
        .then_some(post.text)
        .or_else(|| metadata["desc"].as_str().filter(|s| !s.trim().is_empty()).map(ToOwned::to_owned));
    media.title = metadata["title"]
        .as_str()
        .or_else(|| metadata["audio_title"].as_str())
        .map(ToOwned::to_owned);
    media.uploader = metadata["user"]
        .as_str()
        .map(ToOwned::to_owned)
        .or(post.author_handle)
        .or(post.author);
    media.duration = duration;
    if let Some(height) = video_height {
        media.format_id = format!("{SLIDESHOW_FORMAT_PREFIX}{height}");
        media.vcodec = Some("h264".to_owned());
        media.acodec = Some("aac".to_owned());
        media.height = Some(height);
        // Round the 9:16 canvas width to an even number of pixels for yuv420p.
        media.width = Some((height * 9 + 16) / 32 * 2);
        media.slideshow_images = images;
    } else {
        media.vcodec = Some("none".to_owned());
    }
    Some(media)
}

fn slideshow_files<'a>(id: &str, files: &'a [GalleryDlEntry]) -> Option<(Vec<Url>, &'a GalleryDlEntry)> {
    let first = files.first()?.metadata.as_ref()?;
    if first["count"].as_u64().is_some_and(|count| count != files.len() as u64) {
        return None;
    }

    let mut images = vec![];
    let mut audio = None;
    for entry in files {
        let metadata = entry.metadata.as_ref()?;
        // File ids can change within one post, in particular when the extractor reaches its soundtrack.
        if ["category", "story_id", "post_id"].iter().any(|key| metadata[*key] != first[*key]) {
            return None;
        }
        if metadata["story_id"].is_null() && metadata["post_id"].is_null() && entry.extract_post_id().as_deref() != Some(id) {
            return None;
        }
        if entry.file_url.scheme() == "text" {
            continue;
        }
        if !matches!(entry.file_url.scheme(), "http" | "https")
            || !metadata["video_url"].is_null()
            || matches!(metadata["type"].as_str(), Some("video" | "cover" | "thumbnail"))
            || metadata["post_type"] == "video"
        {
            return None;
        }
        // A track can have a cover, and subsequent images can inherit the track's type and URL.
        let ext = entry.extract_extension();
        let is_audio = if let Some(audio_url) = metadata["audio_url"].as_str() {
            audio_url == entry.file_url.as_str()
        } else {
            metadata["type"] == "audio" || ext.as_deref().is_some_and(is_audio_extension)
        };
        if is_audio {
            if audio.replace(entry).is_some() {
                return None;
            }
        } else if matches!(metadata["type"].as_str(), Some("image" | "photo"))
            || metadata["display_url"] == entry.file_url.as_str()
            || ext.as_deref().is_some_and(is_photo_extension)
        {
            images.push(entry.file_url.clone());
        } else {
            return None;
        }
    }

    if images.is_empty()
        || first
            .pointer("/imagePost/images")
            .and_then(Value::as_array)
            .is_some_and(|all| all.len() != images.len())
    {
        return None;
    }
    Some((images, audio?))
}

#[instrument(skip_all)]
pub async fn get_media_info(
    search: &str,
    gallery_dl_cfg: &GalleryDlConfig,
    playlist_range: &Range,
    timeout: u64,
    cookie_path: Option<&Path>,
    allow_mixed_album: bool,
) -> Result<Playlist, GetInfoErrorKind> {
    let request_url = Url::parse(search).map_err(io::Error::other)?;

    for resolve_urls in [false, true] {
        let playlist = get_playlist_entries(
            &request_url,
            allow_mixed_album,
            gallery_dl_cfg,
            playlist_range,
            timeout,
            cookie_path,
            resolve_urls,
        )
        .await?;
        if !playlist.inner.is_empty() {
            return Ok(playlist);
        }
        debug!(url = %search, resolve_urls, "Gallery-dl produced no photo entries");
    }

    Err(GetInfoErrorKind::EmptyEntries)
}

async fn get_playlist_entries(
    request_url: &Url,
    allow_mixed_album: bool,
    gallery_dl_cfg: &GalleryDlConfig,
    playlist_range: &Range,
    timeout: u64,
    cookie_path: Option<&Path>,
    resolve_urls: bool,
) -> Result<Playlist, GetInfoErrorKind> {
    let options: &[&str] = if allow_mixed_album {
        &["-o", "extractor.instagram.videos=merged"]
    } else {
        &[]
    };
    let GalleryDlOutput { stdout, logged_error } =
        run_gallery_dl_json(request_url.as_str(), gallery_dl_cfg, timeout, cookie_path, resolve_urls, options).await?;
    let Some(stdout) = stdout else {
        // No output at all: surface a logged error if gallery-dl reported one.
        return logged_error.map_or(Ok(Playlist::new(vec![])), |message| Err(GetInfoErrorKind::Extraction(message)));
    };

    if allow_mixed_album && logged_error.is_none() {
        if let Some((items, description_is_post_text)) = single_post(request_url, serde_json::from_slice(&stdout)?)
            .and_then(|post| mixed_album(request_url, &post).map(|items| (items, !post.text_is_caption)))
        {
            return Ok(playlist_from_post(items, description_is_post_text)?);
        }
    }
    let entries = parse_gallery_dl_json(&stdout)?
        .into_iter()
        .filter_map(|entry| match entry.to_raw_photo_info(request_url) {
            Ok(raw) => Some(raw),
            Err(reason) => {
                debug!(%reason, "Dropping gallery-dl entry");
                None
            }
        })
        .enumerate()
        .filter_map(|(idx, raw)| {
            let photo_index = i16::try_from(idx + 1).ok()?;
            if !is_selected_by_range(photo_index, playlist_range) {
                return None;
            }
            Some(RawPhotoInfo {
                id: format!("{}_{photo_index}", raw.id),
                playlist_index: photo_index,
                ..raw
            })
        })
        .map(RawPhotoInfo::into_playlist_entry)
        .collect::<Result<Vec<_>, _>>()
        .map_err(GetInfoErrorKind::from)?;

    // gallery-dl can log an extraction error yet exit 0 with no usable photos; prefer that message
    // over a generic "no photos" when we found nothing.
    if entries.is_empty() {
        if let Some(message) = logged_error {
            return Err(GetInfoErrorKind::Extraction(message));
        }
    }

    Ok(Playlist::new(entries))
}

/// Output of a gallery-dl run: the raw JSON (`None` when empty) plus any error gallery-dl logged to
/// stderr while still exiting `0` (so the caller can surface it instead of a generic "no photos").
struct GalleryDlOutput {
    stdout: Option<Vec<u8>>,
    logged_error: Option<String>,
}

/// Extracts a gallery-dl `[category][error] <message>` line from stderr, returning the message.
/// gallery-dl logs extraction failures this way even when it exits `0` with empty output.
fn extract_logged_error(stderr: &str) -> Option<String> {
    stderr.lines().rev().find_map(|line| {
        let message = line.split_once("[error]")?.1.trim();
        (!message.is_empty()).then(|| message.to_owned())
    })
}

async fn run_gallery_dl_json(
    search: &str,
    gallery_dl_cfg: &GalleryDlConfig,
    timeout: u64,
    cookie_path: Option<&Path>,
    resolve_urls: bool,
    extra_args: &[&str],
) -> Result<GalleryDlOutput, GetInfoErrorKind> {
    let json_flag = if resolve_urls { "--resolve-json" } else { "--dump-json" };
    let mut args = vec![json_flag, "--simulate", "--no-input", "--config-ignore", "--no-colors"];
    args.extend_from_slice(extra_args);

    let cookie_path = cookie_path.map(|path| path.to_string_lossy());
    if let Some(cookie_path) = cookie_path.as_deref() {
        args.push("--cookies");
        args.push(cookie_path);
    }

    args.push("--");
    args.push(search);

    trace!(?args, resolve_urls, "Gallery-dl args");

    let child = create_gallery_dl_command(gallery_dl_cfg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()?;
    let _process_group = ProcessGroup::new(&child);

    match time::timeout(Duration::from_secs(timeout), child.wait_with_output()).await {
        Ok(Ok(Output { status, stdout, stderr })) => {
            let stderr = String::from_utf8_lossy(&stderr);
            if !status.success() {
                error!("{stderr}");
                return Err(process_exit_error("Gallery-dl", status, &stderr).into());
            }

            if !stderr.trim().is_empty() {
                warn!("{stderr}");
            }
            let stdout = (!stdout.iter().all(u8::is_ascii_whitespace)).then_some(stdout);

            Ok(GalleryDlOutput {
                stdout,
                logged_error: extract_logged_error(&stderr),
            })
        }
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "Gallery-dl timed out").into()),
    }
}

fn create_gallery_dl_command(gallery_dl_cfg: &GalleryDlConfig) -> tokio::process::Command {
    let (program, base_args) = gallery_dl_cfg.command_parts();
    let mut command = tokio::process::Command::new(program);
    command.args(base_args);
    command
}

#[cfg(test)]
mod tests {
    use super::parse_gallery_dl_json;
    use serde_json::Value;
    use url::Url;

    #[test]
    fn replacement_album_requires_a_complete_post_and_the_sent_video() {
        use serde_json::json;

        let url = Url::parse("https://example.test/entry").unwrap();
        let events = [
            json!([2, {"post_id": "entry", "count": 3}]),
            json!([3, "https://cdn.example.test/first.jpg", {"num": 1}]),
            json!([3, "https://cdn.example.test/video/123456789012/clip.mp4", {"num": 2}]),
            json!([3, "https://cdn.example.test/last.jpg", {"num": 3}]),
        ];
        let extract = |url: &Url, events: &[Value], video_id| {
            let posts = super::posts_from_events(events, url).unwrap();
            super::album_for_video(url, events, &posts, video_id)
        };
        let album = extract(&url, &events, "123456789012").unwrap();
        assert_eq!(album.video_index, 1);
        assert_eq!(
            album.photo_urls,
            ["https://cdn.example.test/first.jpg", "https://cdn.example.test/last.jpg"]
        );
        assert!(extract(&url, &events, "123456789013").is_none());
        assert!(extract(&url, &events[..3], "123456789012").is_none());
        let mut unknown_count = events.clone();
        unknown_count[0][1] = json!({"post_id": "entry"});
        assert!(extract(&url, &unknown_count, "123456789012").is_none());

        let selected = Url::parse("https://example.test/entry/video/2").unwrap();
        assert!(extract(&selected, &events, "123456789012").is_none());
        let mut explicit = events.clone();
        explicit[2][2]["media_id"] = json!("synthetic-video-id");
        assert!(extract(&url, &explicit, "synthetic-video-id").is_some());
        explicit[3] = json!([3, "https://cdn.example.test/other.mp4", {"num": 3}]);
        assert!(extract(&url, &explicit, "synthetic-video-id").is_none());
    }

    #[test]
    fn mixed_album_requires_one_complete_ordered_post() {
        use serde_json::json;
        let url = Url::parse("https://example.test/entry").unwrap();
        let post = json!([2, {"post_id":"entry", "count":2, "description":"Caption", "title":"Native title"}]);
        let video = json!([3,"https://cdn.example.test/video.mp4",{"num":1,"id":"clip"}]);
        let photo = json!([3,"https://cdn.example.test/photo.jpg",{"num":2,"id":"photo"}]);
        let extract = |events| super::single_post(&url, events).and_then(|post| super::mixed_album(&url, &post));
        let items = extract(json!([post, video, photo])).unwrap();
        assert!(items.iter().all(|item| item.title.as_deref() == Some("Native title")));
        assert!(items.iter().all(|item| item.description.as_deref() == Some("Caption")));
        assert_eq!(items[0].id, "entry_album_1");
        assert!(items[0].direct_fetch);
        assert_eq!(items[1].format_id, proto::PHOTO_FORMAT_ID);
        assert_eq!(items[1].playlist_index, Some(2));
        for events in [
            json!([post, photo, video]),
            json!([post,[3,video[1],{"media_id":1}],[3,photo[1],{"media_id":1}]]),
            json!([post,[3,video[1],{"post_id":"other"}],[3,photo[1],{"post_id":"other"}]]),
            json!([post, video, photo, post]),
            json!([post, video, photo, [6, "child"]]),
            json!([[2,{"post_id":"entry","count":3}],video,photo]),
            json!([post,video,[3,photo[1],{"num":2,"post_id":"other"}]]),
            json!([post,video,[3,photo[1],{"num":2,"video_url":video[1]}]]),
            json!([post,video,[3,photo[1],{"num":2,"type":"preview"}]]),
            json!([post,video,[3,photo[1],{"num":1}]]),
            json!([post,video,[3,"text:photo.jpg",{"num":2}]]),
        ] {
            assert!(extract(events.clone()).is_none(), "{events}");
        }
    }

    #[test]
    fn distinguishes_the_soundtrack_from_its_cover_and_later_photos() {
        use serde_json::json;

        let url = Url::parse("https://example.test/entry").unwrap();
        let first = "https://cdn.example.test/b.jpg";
        let second = "https://cdn.example.test/a.jpg";
        let track = "https://cdn.example.test/track.mp3";
        let instagram = json!([
            [2, {"category":"instagram", "type":"post", "post_id":"post", "description":"Caption", "audio_duration":9}],
            [3, first, {"display_url":first}],
            [3, second, {"display_url":second}],
            [3, track, {"audio_url":track, "display_url":"https://cdn.example.test/cover.jpg"}],
        ]);
        let pin = json!([
            [2, {"category":"pinterest", "id":"post", "description":"Caption"}],
            [3, first, {"story_id":"story", "extension":"jpg"}],
            [3, track, {"story_id":"story", "id":"track", "audio_url":track, "duration":9}],
            [3, second, {"story_id":"story", "id":"track", "type":"audio", "audio_url":track, "extension":"jpg"}],
        ]);
        for events in [instagram, pin] {
            let media = super::single_post(&url, events)
                .and_then(|post| super::slideshow_media(&url, post, Some(720)))
                .unwrap();
            assert_eq!(media.id, "post");
            assert_eq!(media.direct_url.unwrap().as_str(), track);
            assert_eq!(media.slideshow_images, [Url::parse(first).unwrap(), Url::parse(second).unwrap()]);
            assert_eq!(media.description.as_deref(), Some("Caption"));
        }
    }

    #[test]
    fn does_not_combine_mixed_or_incomplete_carousels_into_a_slideshow() {
        use serde_json::json;

        let url = Url::parse("https://example.test/p/post").unwrap();
        let image = json!([3, "https://cdn.example.test/photo.jpg", {}]);
        let audio = json!([3, "https://cdn.example.test/track.mp3", {}]);
        let video = json!([3, "https://cdn.example.test/clip.mp4", {}]);
        let post = json!([2, {"post_id":"post"}]);
        for events in [
            json!([post, image]),
            json!([post, image, video, audio]),
            json!([post, image, audio, audio]),
            json!([post, [3, image[1], {"type":"cover"}], audio]),
            json!([post, image, [3, audio[1], {"post_id":"other"}]]),
            json!([post, image, [3, "invalid", {}], audio]),
            json!([post, image, audio, [-1, {"error":"Incomplete"}]]),
            json!([post, image, audio, post, image]),
            json!([[2, {"post_id":"post", "count":3}], image, audio]),
        ] {
            assert!(super::single_post(&url, events)
                .and_then(|post| super::slideshow_media(&url, post, Some(720)))
                .is_none());
        }
    }

    #[test]
    fn uses_populated_native_text_after_empty_content() {
        let request_url = Url::parse("https://example.invalid/post/requested").unwrap();
        let input = br#"[
            [2, {"content": "", "description": "Description text"}],
            [2, {"content": "   ", "caption": "Caption text"}],
            [2, {"content": "", "description": "", "caption": "", "text": "Text field"}],
            [2, {"id": "opaque-id", "rest_id": "42", "details": {
                "full_text": "\ud83e\uddea example https://t.co/attachment", "display_text_range": [0, 9]
            }}]
        ]"#;

        let posts = super::parse_gallery_dl_posts(input, &request_url).unwrap();
        assert_eq!(
            posts.iter().map(|post| post.text.as_str()).collect::<Vec<_>>(),
            ["Description text", "Caption text", "Text field", "🧪 example"]
        );
        assert_eq!(posts[3].id.as_deref(), Some("42"));
    }

    #[test]
    fn backfills_missing_post_metadata_from_url_event_without_replacing_directory_values() {
        let request_url = Url::parse("https://example.invalid/post/requested").unwrap();
        let input = br#"[
            [2, {"content": "", "author": "Directory Author", "post_url": "https://example.invalid/post/directory"}],
            [3, "https://cdn.example.invalid/photo.jpg", {"id": "native-id", "description": "File description", "author": "File Author", "username": "file_handle", "page_url": "https://example.invalid/post/file"}],
            [2, {"id": "second"}],
            [3, "https://cdn.example.invalid/second.jpg", {"caption": "Second file caption", "fullname": "Second Author", "handle": "second_handle", "page_url": "https://example.invalid/post/second"}]
        ]"#;

        let posts = super::parse_gallery_dl_posts(input, &request_url).unwrap();
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].id.as_deref(), Some("native-id"));
        assert_eq!(posts[0].text, "File description");
        assert_eq!(posts[0].author.as_deref(), Some("Directory Author"));
        assert_eq!(posts[0].author_handle.as_deref(), Some("file_handle"));
        assert_eq!(posts[0].webpage_url.as_str(), "https://example.invalid/post/directory");
        assert_eq!(posts[1].text, "Second file caption");
        assert_eq!(posts[1].author.as_deref(), Some("Second Author"));
        assert_eq!(posts[1].author_handle.as_deref(), Some("second_handle"));
        assert_eq!(posts[1].webpage_url.as_str(), "https://example.invalid/post/second");
    }

    #[test]
    fn preserves_text_only_posts_and_groups_mixed_media_and_quotes() {
        let input = br#"[
            [2, {"content": "Text only <unchanged>", "author": "Synthetic Author", "user": {"name": "root_handle", "nick": "Root Author"}}],
            [2, {"content": "Mixed media", "author": {"nick": "Display Name", "name": "synthetic_handle"}, "post_url": "javascript:invalid"}],
            [3, "https://cdn.example.invalid/photo.jpg", {"type": "photo", "width": 640}],
            [3, "https://cdn.example.invalid/video.mp4", {"type": "video", "content": "File metadata override"}],
            [2, {"description": "Quoted text only", "page_url": "https://example.invalid/post/quoted", "user": {"display_name": "Quote Author", "username": "quote_handle"}, "fullname": "Unused Top-level Name", "username": "unused_top_level_handle"}],
            [2, {"description": "Native top-level author", "fullname": "Top-level Author", "username": "top_level_handle"}],
            [2, {"description": "Native author aliases", "user": {"display_name": " ", "username": " "}, "fullname": " ", "full_name": "Alias Author", "username": " ", "handle": "alias_handle"}],
            [2, {}]
        ]"#;
        let request_url = Url::parse("https://example.invalid/post/requested").unwrap();
        let posts = super::parse_gallery_dl_posts(input, &request_url).unwrap();

        assert_eq!(posts.len(), 5);
        assert_eq!(posts[0].text, "Text only <unchanged>");
        assert_eq!(posts[0].author.as_deref(), Some("Synthetic Author"));
        assert!(posts[0].media.is_empty());
        assert_eq!(posts[1].text, "Mixed media");
        assert_eq!(posts[1].author.as_deref(), Some("Display Name"));
        assert_eq!(posts[1].author_handle.as_deref(), Some("synthetic_handle"));
        assert_eq!(posts[1].webpage_url, request_url);
        assert_eq!(posts[1].media.len(), 2);
        assert_eq!(posts[1].media[0].file_url.as_str(), "https://cdn.example.invalid/photo.jpg");
        assert_eq!(posts[1].media[0].extract_text(), Some(("Mixed media".to_owned(), false)));
        assert_eq!(posts[1].media[1].file_url.as_str(), "https://cdn.example.invalid/video.mp4");
        assert_eq!(posts[1].media[1].extract_text(), Some(("File metadata override".to_owned(), false)));
        assert_eq!(posts[2].text, "Quoted text only");
        assert_eq!(posts[2].webpage_url.as_str(), "https://example.invalid/post/quoted");
        assert_eq!(posts[2].author.as_deref(), Some("Quote Author"));
        assert_eq!(posts[2].author_handle.as_deref(), Some("quote_handle"));
        assert!(posts[2].media.is_empty());
        assert_eq!(posts[3].text, "Native top-level author");
        assert_eq!(posts[3].author.as_deref(), Some("Top-level Author"));
        assert_eq!(posts[3].author_handle.as_deref(), Some("top_level_handle"));
        assert_eq!(posts[4].author.as_deref(), Some("Alias Author"));
        assert_eq!(posts[4].author_handle.as_deref(), Some("alias_handle"));

        let primary = br#"[
            [2, {"id": "synthetic-root"}],
            [2, {"id": "synthetic-quote", "content": "Primary quoted text"}]
        ]"#;
        let mut posts = super::parse_gallery_dl_posts(primary, &request_url).unwrap();
        assert!(posts[0].text.is_empty());
        let context = br#"[
            [2, {"id": "synthetic-parent", "content": "Preceding context"}],
            [2, {"id": "synthetic-quote", "content": "Duplicate context"}],
            [2, {"id": "synthetic-root"}],
            [2, {"id": "synthetic-unrelated", "content": "Following context"}]
        ]"#;
        let context = super::parse_gallery_dl_posts(context, &request_url).unwrap();
        assert_eq!(context[2].id.as_deref(), Some("synthetic-root"));
        assert!(context[2].text.is_empty());
        super::append_post_context(&mut posts, context);
        assert_eq!(
            posts.iter().map(|post| post.id.as_deref()).collect::<Vec<_>>(),
            [Some("synthetic-root"), Some("synthetic-quote"), Some("synthetic-parent")]
        );
        assert!(posts[0].text.is_empty());
        assert_eq!(posts[1].text, "Primary quoted text");
        assert_eq!(posts[2].text, "Preceding context");
        let unrelated = br#"[[2, {"id": "synthetic-other", "content": "Unmatched context"}]]"#;
        super::append_post_context(&mut posts, super::parse_gallery_dl_posts(unrelated, &request_url).unwrap());
        assert_eq!(posts.len(), 3);
        let empty = br#"[[2, {"id": "synthetic-root"}], [2, {}]]"#;
        assert!(super::parse_gallery_dl_posts(empty, &request_url).unwrap().is_empty());
    }

    #[test]
    fn parses_gallery_dl_event_array() {
        let input = br#"[
            [2, {"id": 42, "title": "Post"}],
            [3, "https://cdn.example/a.jpg", {"width": 640, "height": 480}],
            [3, "https://cdn.example/b.jpg", {}]
        ]"#;

        let entries = parse_gallery_dl_json(input).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].file_url.as_str(), "https://cdn.example/a.jpg");
        assert_eq!(
            entries[0].metadata.as_ref().and_then(|metadata| metadata.get("title")),
            Some(&Value::String("Post".to_owned()))
        );
        assert_eq!(
            entries[0].metadata.as_ref().and_then(|metadata| metadata.get("width")),
            Some(&Value::Number(640.into()))
        );
        assert_eq!(entries[1].file_url.as_str(), "https://cdn.example/b.jpg");
        assert_eq!(
            entries[1].metadata.as_ref().and_then(|metadata| metadata.get("title")),
            Some(&Value::String("Post".to_owned()))
        );
    }

    #[test]
    fn keeps_the_post_caption_in_photo_metadata() {
        use serde_json::json;

        let url = Url::parse("https://www.tiktok.com/@synthetic/photo/post").unwrap();
        let events = json!([
            [2, {"id": "synthetic-post", "desc": "Synthetic photo caption"}],
            [3, "https://cdn.example.test/photo.jpg", {}]
        ]);
        let entry = parse_gallery_dl_json(events.to_string().as_bytes()).unwrap().pop().unwrap();
        let (media, _) = entry.to_raw_photo_info(&url).unwrap().into_playlist_entry().unwrap();
        assert_eq!(media.description.as_deref(), Some("Synthetic photo caption"));
    }

    #[test]
    fn surfaces_extraction_error_event() {
        let input = br#"[
            [-1, {"error": "AbortExtraction", "message": "HTTP redirect to login page (https://www.instagram.com/accounts/login/)"}]
        ]"#;

        let err = parse_gallery_dl_json(input).unwrap_err();

        match err {
            super::ParseJsonErrorKind::Extraction(message) => {
                assert!(message.contains("login page"), "unexpected message: {message}");
            }
            other => panic!("expected Extraction error, got {other:?}"),
        }
    }

    #[test]
    fn ignores_queue_message_without_files() {
        let input = br#"[
            [6, "https://www.tiktok.com/@user/video/123", {"category": "tiktok", "subcategory": "vmpost"}]
        ]"#;

        let entries = parse_gallery_dl_json(input).unwrap();

        assert!(entries.is_empty(), "queue messages should yield no direct entries");
    }

    #[test]
    fn extracts_logged_error_from_stderr() {
        let stderr = "[tiktok][error] https://www.tiktok.com/@u/video/1: Requested post not available";

        assert_eq!(
            super::extract_logged_error(stderr).as_deref(),
            Some("https://www.tiktok.com/@u/video/1: Requested post not available")
        );
    }

    #[test]
    fn ignores_non_error_stderr_lines() {
        assert!(super::extract_logged_error("[tiktok][warning] rate limited").is_none());
        assert!(super::extract_logged_error("").is_none());
    }

    #[test]
    fn ignores_metadata_only_event_array() {
        let input = br#"[
            [2, {"id": 42, "title": "Post", "url": "https://cdn.example/a.jpg"}]
        ]"#;

        let entries = parse_gallery_dl_json(input).unwrap();

        assert!(entries.is_empty());
    }

    #[test]
    fn rejects_root_metadata_object() {
        let input = br#"{
            "id": 42,
            "title": "Post",
            "media": [{"url": "https://cdn.example/a.jpg"}]
        }"#;

        let err = parse_gallery_dl_json(input).unwrap_err();

        assert!(matches!(err, super::ParseJsonErrorKind::UnexpectedRoot));
    }

    #[test]
    fn drops_video_file_events() {
        let input = br#"[
            [3, "https://cdn.example/video.mp4", {"extension": "mp4"}],
            [3, "https://cdn.example/song.mp3", {"extension": "mp3"}]
        ]"#;
        let request_url = Url::parse("https://www.tiktok.com/@user/photo/post").unwrap();

        let photos: Vec<_> = parse_gallery_dl_json(input)
            .unwrap()
            .into_iter()
            .filter_map(|entry| entry.to_raw_photo_info(&request_url).ok())
            .collect();

        assert!(photos.is_empty());
    }

    #[test]
    fn defaults_to_jpg_when_extension_is_missing() {
        let input = br#"[
            [3, "https://cdn.example/photo/abc123", {"id": "abc"}]
        ]"#;
        let request_url = Url::parse("https://example.com/post/1").unwrap();

        let raw = parse_gallery_dl_json(input)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .to_raw_photo_info(&request_url)
            .unwrap();

        assert_eq!(raw.ext, "jpg");
    }

    #[test]
    fn accepts_modern_image_formats() {
        for ext in ["heic", "avif", "gif", "webp", "jxl"] {
            let raw_url = format!("https://cdn.example/photo.{ext}");
            let input = format!(r#"[[3, "{raw_url}", {{"extension": "{ext}"}}]]"#);
            let request_url = Url::parse("https://example.com/post/1").unwrap();

            let raw = parse_gallery_dl_json(input.as_bytes())
                .unwrap()
                .into_iter()
                .next()
                .unwrap()
                .to_raw_photo_info(&request_url)
                .unwrap();

            assert_eq!(raw.ext, ext);
        }
    }

    #[test]
    fn parses_vk_file_event_into_photo_info() {
        let input = br#"[
            [2, {"category": "vk", "wall": {"id": "218483"}}],
            [3, "https://sun9-86.userapi.com/s/v1/ig2/image.jpg?quality=95&cs=720x0", {
                "category": "vk",
                "extension": "jpg",
                "filename": "image",
                "height": 907,
                "id": "457284331",
                "url": "https://sun9-86.userapi.com/s/v1/ig2/image.jpg?quality=95&cs=720x0",
                "width": 720
            }]
        ]"#;
        let request_url = Url::parse("https://vk.com/wall90880680_218483").unwrap();

        let entries = parse_gallery_dl_json(input).unwrap();
        let raw = entries.into_iter().next().unwrap().to_raw_photo_info(&request_url).unwrap();

        assert_eq!(raw.id, "457284331");
        assert_eq!(raw.display_id.as_deref(), Some("image"));
        assert_eq!(raw.ext, "jpg");
        assert_eq!(raw.width, Some(720));
        assert_eq!(raw.height, Some(907));
        assert_eq!(
            raw.direct_url.as_str(),
            "https://sun9-86.userapi.com/s/v1/ig2/image.jpg?quality=95&cs=720x0"
        );
    }
}
