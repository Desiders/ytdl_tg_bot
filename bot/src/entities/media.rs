#![allow(dead_code)]

use bytes::Bytes;
use futures_util::Stream;
use proto::downloader::{CatalogFormatEntry, MediaFormatEntry};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fmt,
    hash::{Hash, Hasher},
    io,
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use tokio::time::Instant;
use url::Url;

use crate::utils::{AspectKind, UrlCleaner};
use crate::value_objects::MediaType;

#[derive(Debug, Clone, Deserialize)]
pub struct ShortMedia {
    pub id: String,
    pub title: Option<String>,
    pub thumbnail: Option<Url>,
}

#[derive(Debug, Clone)]
pub struct MediaFormat {
    pub id: Option<i64>,
    pub format_id: String,
    pub format_note: Option<String>,
    pub ext: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<f64>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub abr: Option<f64>,
    pub aspect_ratio: Option<f32>,
    pub filesize_approx: Option<u64>,
}

impl MediaFormat {
    #[inline]
    pub fn aspect_ratio_kind(&self) -> Option<AspectKind> {
        self.aspect_ratio.map(AspectKind::new)
    }
}

impl PartialEq for MediaFormat {
    fn eq(&self, other: &Self) -> bool {
        self.format_id == other.format_id && self.ext == other.ext && self.width == other.width && self.height == other.height
    }
}

impl Eq for MediaFormat {}

impl Hash for MediaFormat {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.format_id.hash(state);
    }
}

impl fmt::Display for MediaFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} [{}]", self.format_id, self.ext)?;
        if let Some(note) = &self.format_note {
            write!(f, " - {note}")?;
        }
        if let (Some(w), Some(h)) = (self.width, self.height) {
            write!(f, " {w}x{h}")?;
        }
        let size_bytes = self.filesize_approx.unwrap_or(0);
        let whole_mb = size_bytes / (1024 * 1024);
        let fractional_mb = (size_bytes % (1024 * 1024)) * 100 / (1024 * 1024);
        write!(f, " (~{whole_mb}.{fractional_mb:02} MB)")?;
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Thumbnail {
    pub width: Option<i16>,
    pub height: Option<i16>,
    pub url: Url,
}

impl fmt::Display for Thumbnail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size_str = match (self.width, self.height) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            (Some(w), None) => format!("{w}x?"),
            (None, Some(h)) => format!("?x{h}"),
            (None, None) => "?x?".to_string(),
        };
        write!(f, "{} [{}]", self.url, size_str)
    }
}

#[derive(Debug, Clone)]
pub struct Media {
    pub id: String,
    pub scoped_cache_id: Option<String>,
    pub display_id: Option<String>,
    pub description: Option<MediaDescription>,
    pub webpage_url: Url,
    pub direct_url: Option<Url>,
    pub title: Option<String>,
    pub language: Option<String>,
    pub uploader: Option<String>,
    pub duration: Option<f32>,
    pub playlist_index: i16,
    pub thumbnail: Option<Url>,
    pub thumbnails: Vec<Thumbnail>,
}

#[derive(Debug, Clone)]
pub enum MediaDescription {
    Description(String),
    PostText(String),
}

impl MediaDescription {
    pub fn from_source(text: String, is_post_text: bool, domain: Option<&str>) -> Self {
        // TikTok post text accompanies the media as a caption.
        if is_post_text && !domain.is_some_and(is_tiktok_domain) {
            Self::PostText(text)
        } else {
            Self::Description(text)
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Description(text) | Self::PostText(text) => text,
        }
    }

    pub const fn is_post_text(&self) -> bool {
        matches!(self, Self::PostText(_))
    }

    pub fn into_text(self) -> String {
        match self {
            Self::Description(text) | Self::PostText(text) => text,
        }
    }
}

impl Media {
    pub const SCOPED_CACHE_ID_PREFIX: &'static str = "source:";

    pub fn display_title(&self) -> Option<&str> {
        display_media_title(
            self.title.as_deref(),
            self.description.as_ref().map(MediaDescription::as_str),
            self.webpage_url.domain(),
        )
    }

    pub fn cache_id(&self, media_format_id: Option<i64>) -> &str {
        if media_format_id.is_none() {
            if let Some(id) = &self.scoped_cache_id {
                return id;
            }
        }
        &self.id
    }

    pub fn photo_url<T>(&self, formats: &[(MediaFormat, T)]) -> Option<&Url> {
        match formats {
            [(format, _)] if format.format_id == proto::PHOTO_FORMAT_ID => self.direct_url.as_ref(),
            _ => None,
        }
    }

    pub fn clean_webpage_url(&mut self, cleaner: &UrlCleaner) {
        if let Some(cleaned) = cleaner.clean(&self.webpage_url) {
            self.webpage_url = cleaned;
        }
    }

    pub fn get_thumb_urls(&self, aspect_kind: Option<AspectKind>) -> Vec<Url> {
        let mut urls = match self.webpage_url.host_str() {
            Some(host) => {
                if host.contains("youtube") || host == "youtu.be" {
                    match aspect_kind {
                        Some(AspectKind::Vertical) => vec!["oardefault"],
                        Some(AspectKind::Sd) => vec!["sddefault", "0", "hqdefault"],
                        Some(AspectKind::Hd) => vec!["maxresdefault", "hq720", "maxres2"],
                        _ => vec![],
                    }
                    .into_iter()
                    .chain(Some("frame0"))
                    .map(|fragment| Url::parse(&format!("https://i.ytimg.com/vi/{}/{fragment}.jpg", self.id)).unwrap())
                    .collect()
                } else {
                    vec![]
                }
            }
            None => vec![],
        };
        if let Some(thumb_url) = &self.thumbnail {
            urls.push(thumb_url.clone());
        }
        for thumb in &self.thumbnails {
            urls.push(thumb.url.clone());
        }
        urls
    }

    fn get_thumb_url_jpg(&self) -> Option<&Url> {
        fn is_jpg_or_jpeg(url: &Url) -> bool {
            Path::new(url.path())
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg"))
        }

        if let Some(url) = &self.thumbnail {
            if is_jpg_or_jpeg(url) {
                return Some(url);
            }
        }
        self.thumbnails.iter().map(|val| &val.url).find(|url| is_jpg_or_jpeg(url))
    }
}

pub fn is_tiktok_domain(domain: &str) -> bool {
    domain == "tiktok.com" || domain.ends_with(".tiktok.com")
}

pub fn display_media_title<'a>(title: Option<&'a str>, description: Option<&str>, domain: Option<&str>) -> Option<&'a str> {
    let title = title.filter(|title| !title.trim().is_empty())?;
    if domain.is_some_and(is_tiktok_domain)
        && description.is_some_and(|text| {
            // yt-dlp takes the title from desc and truncates it to 69 characters plus "...".
            title.trim() == text.trim()
                || title
                    .strip_suffix("...")
                    .is_some_and(|prefix| prefix.chars().count() == 69 && text.starts_with(prefix) && text.chars().count() > 72)
        })
    {
        return None;
    }
    Some(title)
}

impl fmt::Display for Media {
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(title) = &self.title {
            write!(f, "{title}")?;
        } else {
            write!(f, "Media {}", self.id)?;
        }
        if let Some(display_id) = &self.display_id {
            write!(f, " ({display_id})")?;
        }
        if let Some(uploader) = &self.uploader {
            write!(f, " — {uploader}")?;
        }
        if let Some(duration) = self.duration {
            let mins = (duration / 60.0).floor() as u32;
            let secs = (duration % 60.0).round() as u32;
            write!(f, " [{mins}:{secs:02}]")?;
        }
        if let Some(lang) = &self.language {
            write!(f, " [{lang}]")?;
        }
        if self.playlist_index > 0 {
            write!(f, " (#{})", self.playlist_index)?;
        }

        Ok(())
    }
}

impl From<Media> for ShortMedia {
    fn from(media: Media) -> Self {
        let thumbnail = media.get_thumb_url_jpg().cloned();
        Self {
            id: media.id,
            title: media.title,
            thumbnail,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MediaWithFormat {
    pub id: String,
    pub display_id: Option<String>,
    pub description: Option<String>,
    pub webpage_url: Url,
    pub title: Option<String>,
    pub language: Option<String>,
    pub uploader: Option<String>,
    pub duration: Option<f32>,
    pub thumbnail: Option<Url>,
    #[serde(default)]
    pub thumbnails: Vec<Thumbnail>,

    pub format_id: String,
    pub format_note: Option<String>,
    pub ext: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<f64>,
    pub aspect_ratio: Option<f32>,
    pub filesize_approx: Option<u64>,
    pub playlist_index: Option<i16>,
}

pub type RawMediaWithFormat = String;

#[derive(Debug)]
pub struct Playlist {
    pub inner: Vec<(Media, Vec<(MediaFormat, RawMediaWithFormat)>)>,
}

impl Playlist {
    pub fn new(media_with_formats: Vec<(MediaWithFormat, RawMediaWithFormat)>) -> Self {
        use std::collections::btree_map::Entry::{Occupied, Vacant};

        let mut inner = BTreeMap::new();

        for (media_with_format, raw) in media_with_formats {
            match inner.entry(media_with_format.id.clone()) {
                Vacant(vacant_entry) => {
                    vacant_entry.insert(vec![(media_with_format, raw)]);
                }
                Occupied(mut occupied_entry) => {
                    occupied_entry.get_mut().push((media_with_format, raw));
                }
            }
        }

        let mut inner: Vec<(Media, Vec<(MediaFormat, RawMediaWithFormat)>)> = inner
            .into_values()
            .map(|mut media_with_formats| {
                let (first_format, raw) = media_with_formats.remove(0);
                let mut formats = vec![];
                if media_with_formats.is_empty() {
                    formats.push((first_format.clone().into(), raw));
                } else {
                    for (media_with_format, raw) in media_with_formats {
                        let format: MediaFormat = media_with_format.into();
                        if formats.contains(&(format.clone(), raw.clone())) {
                            continue;
                        }
                        formats.push((format, raw));
                    }
                }
                (first_format.into(), formats)
            })
            .collect();
        inner.sort_by_key(|(val, _)| val.playlist_index);

        Self { inner }
    }
}

#[derive(Clone, Debug)]
pub struct MediaInPlaylist {
    pub media_type: MediaType,
    pub source_id: Option<String>,
    /// Telegram file ID, or an HTTP URL for a photo sent directly in a media group.
    pub file_id: String,
    /// Title shown in the media caption.
    pub title: Option<String>,
    pub description: Option<MediaDescription>,
    pub playlist_index: i16,
    pub webpage_url: Option<Url>,
}

impl MediaInPlaylist {
    #[must_use]
    pub fn photo_url(&self) -> Option<&str> {
        (self.media_type == MediaType::Photo && (self.file_id.starts_with("https://") || self.file_id.starts_with("http://")))
            .then_some(self.file_id.as_str())
    }
}

pub struct MediaByteStream {
    inner: Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send + Sync + Unpin>,
}

impl MediaByteStream {
    pub fn new(stream: impl Stream<Item = Result<Bytes, io::Error>> + Send + Sync + Unpin + 'static) -> Self {
        Self { inner: Box::new(stream) }
    }

    pub fn into_inner(self) -> Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send + Sync + Unpin> {
        self.inner
    }
}

impl fmt::Debug for MediaByteStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MediaByteStream(<stream>)")
    }
}

#[derive(Debug)]
pub struct AudioForUpload {
    pub file: MediaForUpload,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub duration: Option<i64>,
}

#[derive(Debug)]
pub struct MediaForUpload {
    pub path: PathBuf,
    pub thumb_stream: Option<MediaByteStream>,
    pub temp_dir: TempDir,
    pub stream: MediaByteStream,
    pub deadline: Instant,
}

impl From<MediaWithFormat> for Media {
    fn from(
        MediaWithFormat {
            id,
            display_id,
            description,
            webpage_url,
            title,
            language,
            uploader,
            duration,
            playlist_index,
            thumbnail,
            thumbnails,
            ..
        }: MediaWithFormat,
    ) -> Self {
        Self {
            id,
            scoped_cache_id: None,
            display_id,
            description: description.map(MediaDescription::Description),
            webpage_url,
            direct_url: None,
            title,
            language,
            uploader,
            duration,
            playlist_index: playlist_index.unwrap_or(1),
            thumbnail,
            thumbnails,
        }
    }
}

impl From<MediaWithFormat> for MediaFormat {
    fn from(
        MediaWithFormat {
            format_id,
            format_note,
            ext,
            width,
            height,
            fps,
            aspect_ratio,
            filesize_approx,
            ..
        }: MediaWithFormat,
    ) -> Self {
        Self {
            id: None,
            format_id,
            format_note,
            ext,
            width,
            height,
            fps,
            vcodec: None,
            acodec: None,
            abr: None,
            aspect_ratio,
            filesize_approx,
        }
    }
}

impl From<MediaFormatEntry> for MediaFormat {
    fn from(format: MediaFormatEntry) -> Self {
        Self {
            id: None,
            format_id: format.format_id,
            format_note: None,
            ext: format.ext,
            width: format.width,
            height: format.height,
            fps: None,
            vcodec: None,
            acodec: None,
            abr: None,
            aspect_ratio: format.aspect_ratio,
            filesize_approx: format.filesize_approx,
        }
    }
}

impl From<CatalogFormatEntry> for MediaFormat {
    fn from(format: CatalogFormatEntry) -> Self {
        Self {
            id: None,
            format_id: format.format_id,
            format_note: None,
            ext: format.ext,
            width: format.width,
            height: format.height,
            fps: format.fps,
            vcodec: format.vcodec,
            acodec: format.acodec,
            abr: format.abr,
            aspect_ratio: None,
            filesize_approx: format.filesize_approx,
        }
    }
}
