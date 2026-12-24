//! A durable unit of download work pulled off the Redis queue by a worker.
//!
//! Carries everything a worker needs to rebuild the original interactor input without the source
//! `Update`: where to send the result ([`JobTarget`]), the URL, the parsed [`Params`] and the
//! chat's [`ChatConfig`].

use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

use crate::{
    entities::{
        chat_config::{DEFAULT_MEDIA_CAPTIONS_HIDDEN, DEFAULT_MEDIA_TITLES_VISIBLE},
        ChatConfig, Params,
    },
    value_objects::{video_preferences::VideoPreferences, MediaType, SelectedMedia},
};

/// Per-message presentation, independent of the downloaded file and its cache entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaOptions {
    pub has_spoiler: bool,
    pub start_timestamp: Option<i64>,
    pub hide_caption: bool,
    pub media_titles_visible: Option<bool>,
}

impl Default for MediaOptions {
    fn default() -> Self {
        Self {
            has_spoiler: false,
            start_timestamp: None,
            hide_caption: DEFAULT_MEDIA_CAPTIONS_HIDDEN,
            media_titles_visible: None,
        }
    }
}

impl MediaOptions {
    pub fn with_caption_preferences(mut self, chat_cfg: Option<&ChatConfig>) -> Self {
        self.hide_caption = chat_cfg.map_or(DEFAULT_MEDIA_CAPTIONS_HIDDEN, ChatConfig::hides_media_captions);
        self.media_titles_visible = chat_cfg.and_then(|cfg| cfg.media_titles_visible);
        self
    }

    pub fn shows_title(self) -> bool {
        self.media_titles_visible.unwrap_or(DEFAULT_MEDIA_TITLES_VISIBLE)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    pub job_id: Uuid,
    pub media_type: MediaType,
    /// Always `Some` for [`JobTarget::Command`]; may be `None` for inline (URL came via the result).
    pub url: Option<Url>,
    pub params: Params,
    pub chat_cfg: ChatConfig,
    pub link_is_visible: bool,
    #[serde(default)]
    pub media_options: MediaOptions,
    #[serde(default)]
    pub video_preferences: VideoPreferences,
    pub target: JobTarget,
    #[serde(default)]
    pub progress_message_id: Option<i64>,
    #[serde(default)]
    pub base_text: Option<String>,
    /// Auto jobs carry no committed media type: the worker classifies (video -> audio -> photo) and
    /// runs the auto download. `media_type` is an ignored placeholder for these.
    #[serde(default)]
    pub auto: bool,
    /// For auto jobs: run silently (no progress message). Set for group chats.
    #[serde(default)]
    pub quiet: bool,
    #[serde(default)]
    pub selected_media: Option<SelectedMedia>,
}

impl DownloadJob {
    /// Builds a fresh job with a new `job_id` for the given target.
    #[must_use]
    pub fn new(
        media_type: MediaType,
        url: Option<Url>,
        params: Params,
        chat_cfg: ChatConfig,
        link_is_visible: bool,
        target: JobTarget,
    ) -> Self {
        Self {
            job_id: Uuid::now_v7(),
            media_type,
            url,
            params,
            chat_cfg,
            link_is_visible,
            media_options: MediaOptions::default(),
            video_preferences: VideoPreferences::default(),
            target,
            progress_message_id: None,
            base_text: None,
            auto: false,
            quiet: false,
            selected_media: None,
        }
    }

    #[must_use]
    pub fn with_auto(mut self, quiet: bool) -> Self {
        self.auto = true;
        self.quiet = quiet;
        self
    }

    #[must_use]
    pub fn with_progress_reuse(mut self, progress_message_id: i64, base_text: Option<String>) -> Self {
        self.progress_message_id = Some(progress_message_id);
        self.base_text = base_text;
        self
    }
}

/// Where the worker delivers the result and which interactor it routes to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum JobTarget {
    Command { chat_id: i64, message_id: i64 },
    Inline { inline_message_id: String, result_id: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_attempt_metadata_does_not_prevent_delivery() {
        let job = DownloadJob::new(
            MediaType::Video,
            Some(Url::parse("https://example.com/media").unwrap()),
            Params::default(),
            ChatConfig::new(1, false, "en".into()),
            true,
            JobTarget::Command { chat_id: 1, message_id: 2 },
        );
        let mut payload = serde_json::to_value(&job).unwrap();
        payload["attempts"] = 2.into();
        payload.as_object_mut().unwrap().remove("selected_media");
        payload.as_object_mut().unwrap().remove("media_options");
        payload["chat_cfg"].as_object_mut().unwrap().remove("media_titles_visible");

        let mut saved_preference = payload.clone();
        saved_preference["media_options"] = serde_json::json!({ "hide_caption": false });
        saved_preference["chat_cfg"]["media_captions_hidden"] = false.into();
        let saved: DownloadJob = serde_json::from_value(saved_preference).unwrap();
        assert!(!saved.media_options.hide_caption);
        assert!(!saved.chat_cfg.hides_media_captions());

        let mut null_preference = payload.clone();
        null_preference["chat_cfg"]["media_captions_hidden"] = serde_json::Value::Null;
        let decoded: DownloadJob = serde_json::from_value(null_preference).unwrap();
        assert!(decoded.chat_cfg.hides_media_captions());

        payload["chat_cfg"].as_object_mut().unwrap().remove("media_captions_hidden");
        let decoded: DownloadJob = serde_json::from_value(payload).unwrap();
        assert_eq!(decoded.job_id, job.job_id);
        assert!(decoded.selected_media.is_none());
        assert_eq!(decoded.media_options, MediaOptions::default());
        assert!(decoded.media_options.hide_caption);
        assert!(decoded.chat_cfg.hides_media_captions());
        assert!(decoded.media_options.shows_title());
        assert_eq!(decoded.url, job.url);
        assert!(serde_json::to_value(decoded).unwrap().get("attempts").is_none());
    }
}
