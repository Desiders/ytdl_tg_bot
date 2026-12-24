use crate::{
    database::models::{chat_config_exclude_domains, chat_configs},
    locale::Locale,
    value_objects::video_preferences::{VideoCodec, VideoContainer, VideoPreferences},
};

use serde::{Deserialize, Deserializer, Serialize};
use time::OffsetDateTime;

pub const DEFAULT_MEDIA_CAPTIONS_HIDDEN: bool = true;
pub const DEFAULT_MEDIA_TITLES_VISIBLE: bool = true;

const fn default_media_captions_hidden() -> bool {
    DEFAULT_MEDIA_CAPTIONS_HIDDEN
}

fn deserialize_media_captions_hidden<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Option::<bool>::deserialize(deserializer).map(|value| value.unwrap_or(DEFAULT_MEDIA_CAPTIONS_HIDDEN))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatConfig {
    pub tg_id: i64,
    pub cmd_random_enabled: bool,
    pub link_is_visible: bool,
    #[serde(default = "default_media_captions_hidden", deserialize_with = "deserialize_media_captions_hidden")]
    pub media_captions_hidden: bool,
    #[serde(default)]
    pub media_titles_visible: Option<bool>,
    pub language: String,
    #[serde(default)]
    pub video_preferences: VideoPreferences,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct OwnChatConfig(pub Option<ChatConfig>);

impl ChatConfig {
    pub fn new(tg_id: i64, cmd_random_enabled: bool, language: String) -> Self {
        Self {
            tg_id,
            cmd_random_enabled,
            link_is_visible: false,
            media_captions_hidden: DEFAULT_MEDIA_CAPTIONS_HIDDEN,
            media_titles_visible: None,
            language,
            video_preferences: VideoPreferences::default(),
            updated_at: OffsetDateTime::now_utc(),
        }
    }

    pub fn locale(&self) -> Locale {
        Locale::from(self.language.as_str())
    }

    pub const fn hides_media_captions(&self) -> bool {
        self.media_captions_hidden
    }

    pub fn shows_media_titles(&self) -> bool {
        self.media_titles_visible.unwrap_or(DEFAULT_MEDIA_TITLES_VISIBLE)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum MediaVisibilitySetting {
    Link,
    Titles,
    Captions,
}

#[derive(Debug, Clone)]
pub struct ChatConfigUpdate {
    pub tg_id: i64,
    pub cmd_random_enabled: Option<bool>,
    pub link_is_visible: Option<bool>,
    pub media_captions_hidden: Option<bool>,
    pub media_titles_visible: Option<bool>,
    pub language: Option<String>,
    // The outer option distinguishes leaving a preference unchanged from clearing it.
    #[allow(clippy::option_option)]
    pub video_max_height: Option<Option<u32>>,
    #[allow(clippy::option_option)]
    pub video_codec: Option<Option<VideoCodec>>,
    #[allow(clippy::option_option)]
    pub video_container: Option<Option<VideoContainer>>,
    pub updated_at: OffsetDateTime,
}

impl ChatConfigUpdate {
    pub fn new(tg_id: i64) -> Self {
        Self {
            tg_id,
            cmd_random_enabled: None,
            link_is_visible: None,
            media_captions_hidden: None,
            media_titles_visible: None,
            language: None,
            video_max_height: None,
            video_codec: None,
            video_container: None,
            updated_at: OffsetDateTime::now_utc(),
        }
    }

    #[allow(dead_code)]
    pub fn with_cmd_random_enabled(mut self, cmd_random_enabled: bool) -> Self {
        self.cmd_random_enabled = Some(cmd_random_enabled);
        self
    }

    pub fn with_link_is_visible(mut self, link_is_visible: bool) -> Self {
        self.link_is_visible = Some(link_is_visible);
        self
    }

    pub fn with_media_captions_hidden(mut self, hidden: bool) -> Self {
        self.media_captions_hidden = Some(hidden);
        self
    }

    pub fn with_media_titles_visible(mut self, visible: bool) -> Self {
        self.media_titles_visible = Some(visible);
        self
    }

    pub fn with_language(mut self, language: String) -> Self {
        self.language = Some(language);
        self
    }

    pub fn with_video_max_height(mut self, max_height: Option<u32>) -> Self {
        self.video_max_height = Some(max_height);
        self
    }

    pub fn with_video_codec(mut self, codec: Option<VideoCodec>) -> Self {
        self.video_codec = Some(codec);
        self
    }

    pub fn with_video_container(mut self, container: Option<VideoContainer>) -> Self {
        self.video_container = Some(container);
        self
    }
}

#[derive(Debug, Clone)]
pub struct ChatConfigExcludeDomain {
    pub tg_id: i64,
    pub domain: String,
}

impl ChatConfigExcludeDomain {
    pub fn new(tg_id: i64, domain: String) -> Self {
        Self { tg_id, domain }
    }
}

#[derive(Debug, Clone)]
pub struct ChatConfigExcludeDomains(pub Vec<String>);

impl From<chat_configs::Model> for ChatConfig {
    fn from(
        chat_configs::Model {
            tg_id,
            cmd_random_enabled,
            updated_at,
            link_is_visible,
            media_captions_hidden,
            media_titles_visible,
            language,
            video_max_height,
            video_codec,
            video_container,
        }: chat_configs::Model,
    ) -> Self {
        Self {
            tg_id,
            cmd_random_enabled,
            link_is_visible,
            media_captions_hidden,
            media_titles_visible,
            language,
            video_preferences: VideoPreferences {
                max_height: video_max_height.and_then(|height| u32::try_from(height).ok()),
                codec: video_codec.as_deref().and_then(VideoCodec::from_name),
                container: video_container.as_deref().and_then(VideoContainer::from_name),
            },
            updated_at,
        }
    }
}

impl From<chat_config_exclude_domains::Model> for ChatConfigExcludeDomain {
    fn from(chat_config_exclude_domains::Model { tg_id, domain }: chat_config_exclude_domains::Model) -> Self {
        Self { tg_id, domain }
    }
}
