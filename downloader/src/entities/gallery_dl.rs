use proto::PHOTO_FORMAT_ID;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{ffi::OsStr, path::Path};
use url::Url;

use crate::entities::MediaWithFormat;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawPhotoInfo {
    pub id: String,
    pub display_id: Option<String>,
    pub webpage_url: Url,
    pub direct_url: Url,
    pub title: Option<String>,
    pub description: Option<String>,
    pub uploader: Option<String>,
    pub ext: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub filesize_approx: Option<u64>,
    pub playlist_index: i16,
}

impl RawPhotoInfo {
    pub fn into_playlist_entry(self) -> Result<(MediaWithFormat, String), serde_json::Error> {
        let raw = serde_json::to_string(&self)?;
        Ok((self.into(), raw))
    }
}

impl From<RawPhotoInfo> for MediaWithFormat {
    fn from(raw_info: RawPhotoInfo) -> Self {
        MediaWithFormat {
            description: raw_info.description,
            id: raw_info.id,
            display_id: raw_info.display_id,
            webpage_url: raw_info.webpage_url,
            direct_url: Some(raw_info.direct_url),
            title: raw_info.title,
            language: None,
            uploader: raw_info.uploader,
            duration: None,
            thumbnail: None,
            thumbnails: vec![],
            live_status: None,
            is_live: false,
            format_id: PHOTO_FORMAT_ID.to_owned(),
            format_note: Some(PHOTO_FORMAT_ID.to_owned()),
            ext: raw_info.ext,
            width: raw_info.width,
            height: raw_info.height,
            fps: None,
            aspect_ratio: None,
            filesize: None,
            filesize_approx: raw_info.filesize_approx,
            playlist_index: Some(raw_info.playlist_index),
            protocol: None,
            vcodec: None,
            acodec: None,
            abr: None,
            loop_video: false,
            direct_fetch: false,
            slideshow_images: vec![],
        }
    }
}

#[derive(Debug)]
pub struct GalleryDlEntry {
    pub file_url: Url,
    pub metadata: Option<Value>,
}

impl GalleryDlEntry {
    pub fn extract_id(&self) -> Option<String> {
        self.extract_string(&["id", "tweet_id", "post_id"])
            .or_else(|| self.extract_u64(&["id", "tweet_id", "post_id"]).map(|v| v.to_string()))
    }

    pub fn extract_post_id(&self) -> Option<String> {
        self.extract_string(&["rest_id"]).or_else(|| self.extract_id())
    }

    pub fn extract_author(&self) -> Option<String> {
        if let Some(author) = self.extract_string(&["author", "uploader"]) {
            return Some(author);
        }
        let user = self.metadata.as_ref()?.get("user")?;
        user.get("name")
            .or_else(|| user.get("nick"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    }

    pub fn extract_text(&self) -> Option<(String, bool)> {
        let metadata = self.metadata.as_ref()?;
        ["content", "description", "caption", "text", "desc"]
            .into_iter()
            .find_map(|key| {
                let text = metadata.get(key)?.as_str()?;
                (!text.trim().is_empty()).then(|| (text.to_owned(), matches!(key, "caption" | "desc")))
            })
            .or_else(|| {
                let details = metadata.get("details")?;
                let text = details.get("full_text")?.as_str()?;
                let range = details.get("display_text_range").and_then(|range| {
                    let [start, end] = range.as_array()?.as_slice() else { return None };
                    let start = usize::try_from(start.as_u64()?).ok()?;
                    let end = usize::try_from(end.as_u64()?).ok()?;
                    (start <= end && end <= text.chars().count()).then_some(start..end)
                });
                let text = range.map_or_else(
                    || text.to_owned(),
                    |range| text.chars().skip(range.start).take(range.len()).collect(),
                );
                (!text.trim().is_empty()).then_some((text, false))
            })
    }

    pub fn extract_author_display_name(&self) -> Option<String> {
        if let Some(author) = self.extract_string(&["author"]).filter(|value| !value.trim().is_empty()) {
            return Some(author);
        }
        let metadata = self.metadata.as_ref()?;
        for key in ["author", "user"] {
            if let Some(author) = metadata.get(key) {
                for name in ["nick", "display_name", "name"] {
                    if let Some(value) = author.get(name).and_then(Value::as_str).filter(|value| !value.trim().is_empty()) {
                        return Some(value.to_owned());
                    }
                }
            }
        }
        ["fullname", "full_name", "display_name"]
            .iter()
            .find_map(|key| self.extract_string(&[*key]).filter(|value| !value.trim().is_empty()))
            .or_else(|| self.extract_author().filter(|value| !value.trim().is_empty()))
    }

    pub fn extract_author_handle(&self) -> Option<String> {
        let metadata = self.metadata.as_ref()?;
        for key in ["author", "user"] {
            if let Some(author) = metadata.get(key) {
                for name in ["handle", "username", "name"] {
                    if let Some(value) = author.get(name).and_then(Value::as_str).filter(|value| !value.trim().is_empty()) {
                        return Some(value.to_owned());
                    }
                }
            }
        }
        ["username", "handle"]
            .iter()
            .find_map(|key| self.extract_string(&[*key]).filter(|value| !value.trim().is_empty()))
    }

    pub fn extract_dimensions(&self) -> Option<(u32, u32)> {
        let width = self.extract_u64(&["width", "image_width", "imageWidth"])?;
        let height = self.extract_u64(&["height", "image_height", "imageHeight"])?;
        Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
    }

    pub fn to_raw_photo_info(&self, request_url: &Url) -> Result<RawPhotoInfo, DroppedNonPhotoEntry> {
        let direct_url = self.file_url.clone();
        let ext = self.extract_extension().unwrap_or_else(|| "jpg".to_owned());
        if !is_photo_extension(&ext) {
            return Err(DroppedNonPhotoEntry { url: direct_url, ext });
        }

        let display_id = self.extract_display_id();
        let id = self
            .extract_id()
            .or_else(|| display_id.clone())
            .unwrap_or_else(|| direct_url.as_str().to_owned());
        let (width, height) = self
            .extract_dimensions()
            .map_or((None, None), |(width, height)| (Some(i64::from(width)), Some(i64::from(height))));

        Ok(RawPhotoInfo {
            id,
            display_id,
            webpage_url: self.extract_webpage_url().unwrap_or_else(|| request_url.clone()),
            direct_url,
            title: self.extract_title(),
            description: self.extract_text().map(|(text, _)| text),
            uploader: self.extract_author(),
            ext,
            width,
            height,
            filesize_approx: self.extract_filesize(),
            playlist_index: 0,
        })
    }

    fn extract_string(&self, keys: &[&str]) -> Option<String> {
        let meta = self.metadata.as_ref()?;
        keys.iter()
            .find_map(|key| meta.get(*key).and_then(Value::as_str))
            .map(ToOwned::to_owned)
    }

    fn extract_u64(&self, keys: &[&str]) -> Option<u64> {
        let meta = self.metadata.as_ref()?;
        keys.iter().find_map(|key| meta.get(*key).and_then(Value::as_u64))
    }

    fn extract_display_id(&self) -> Option<String> {
        self.extract_string(&["display_id", "filename", "name", "slug"])
    }

    pub fn extract_extension(&self) -> Option<String> {
        self.extract_string(&["extension", "ext"])
            .or_else(|| {
                Path::new(self.file_url.path())
                    .extension()
                    .and_then(OsStr::to_str)
                    .map(ToOwned::to_owned)
            })
            .map(|ext| ext.to_ascii_lowercase())
    }

    pub fn extract_title(&self) -> Option<String> {
        self.extract_string(&["title"]).filter(|title| !title.trim().is_empty())
    }

    fn extract_filesize(&self) -> Option<u64> {
        self.extract_u64(&["filesize", "file_size", "size"])
    }

    pub fn extract_webpage_url(&self) -> Option<Url> {
        let meta = self.metadata.as_ref()?;
        ["webpage_url", "page_url", "source_url", "post_url"]
            .iter()
            .find_map(|key| meta.get(*key).and_then(Value::as_str).and_then(|raw| Url::parse(raw).ok()))
    }
}

pub(crate) fn is_photo_extension(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "jfif" | "png" | "webp" | "gif" | "heic" | "heif" | "avif" | "bmp" | "tiff" | "tif" | "jxl" | "svg"
    )
}

pub(crate) fn is_audio_extension(ext: &str) -> bool {
    matches!(ext, "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "wav")
}

#[derive(Debug, thiserror::Error)]
#[error("Non-photo extension `{ext}`: {url}")]
pub struct DroppedNonPhotoEntry {
    pub url: Url,
    pub ext: String,
}
