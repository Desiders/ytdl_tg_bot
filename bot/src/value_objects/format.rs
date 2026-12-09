use serde::{Deserialize, Serialize};
use telers::{CallbackData, CallbackDataError, CallbackDataValue};

use crate::value_objects::video_preferences::{VideoCodec, VideoContainer};

pub const OPEN_VIDEO_PREFERENCES: &str = "open_video_preferences";
pub const VIDEO_HEIGHTS: [u32; 6] = [360, 480, 720, 1080, 1440, 2160];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Choice {
    BestVideo,
    BestAudio,
    Format(i64),
}

impl Choice {
    fn encode(self) -> String {
        match self {
            Self::BestVideo => "video".to_owned(),
            Self::BestAudio => "audio".to_owned(),
            Self::Format(id) => id.to_string(),
        }
    }

    fn decode(value: &str) -> Option<Self> {
        match value {
            "video" => Some(Self::BestVideo),
            "audio" => Some(Self::BestAudio),
            _ => value.parse().ok().map(Self::Format),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum View {
    Video {
        resolution: Option<(i64, i64)>,
        page: u16,
        #[serde(default)]
        collapsed: bool,
    },
    Audio {
        page: u16,
    },
}

impl Default for View {
    fn default() -> Self {
        Self::Video {
            resolution: None,
            page: 0,
            collapsed: false,
        }
    }
}

impl View {
    fn decode_video(value: &str, collapsed: bool) -> Option<Self> {
        let (page, resolution) = match value.split_once('.') {
            Some((page, resolution)) => {
                let (width, height) = resolution.split_once('.')?;
                (page, Some((width.parse().ok()?, height.parse().ok()?)))
            }
            None => (value, None),
        };
        Some(Self::Video {
            resolution,
            page: page.parse().ok()?,
            collapsed,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Choose(Choice),
    Confirm(Choice),
    Browse(View),
}

impl CallbackDataValue for Action {
    fn encode(&self) -> Result<String, CallbackDataError> {
        Ok(match self {
            Self::Choose(choice) => format!("s.{}", choice.encode()),
            Self::Confirm(choice) => format!("d.{}", choice.encode()),
            Self::Browse(View::Video {
                resolution,
                page,
                collapsed,
            }) => {
                let action = if *collapsed { "c" } else { "v" };
                match resolution {
                    Some((width, height)) => format!("{action}.{page}.{width}.{height}"),
                    None => format!("{action}.{page}"),
                }
            }
            Self::Browse(View::Audio { page }) => format!("a.{page}"),
        })
    }

    fn decode(value: &str, field: &'static str) -> Result<Self, CallbackDataError> {
        let invalid = || CallbackDataError::InvalidValue {
            field,
            value: value.into(),
        };
        let (action, argument) = value.split_once('.').ok_or_else(invalid)?;
        match action {
            "s" => Choice::decode(argument).map(Self::Choose).ok_or_else(invalid),
            "d" => Choice::decode(argument).map(Self::Confirm).ok_or_else(invalid),
            "v" | "c" => View::decode_video(argument, action == "c").map(Self::Browse).ok_or_else(invalid),
            "a" => argument
                .parse()
                .map(|page| Self::Browse(View::Audio { page }))
                .map_err(|_| invalid()),
            _ => Err(invalid()),
        }
    }
}

#[derive(Debug, Clone, CallbackData)]
#[callback_data(prefix = "format")]
pub struct SelectFormat {
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPreferenceAction {
    MaxHeight(Option<u32>),
    Codec(Option<VideoCodec>),
    Container(Option<VideoContainer>),
    Reset,
}

impl CallbackDataValue for VideoPreferenceAction {
    fn encode(&self) -> Result<String, CallbackDataError> {
        Ok(match self {
            Self::MaxHeight(Some(height)) => format!("height.{height}"),
            Self::MaxHeight(None) => "height.auto".to_owned(),
            Self::Codec(codec) => format!("codec.{}", codec.map_or("auto", VideoCodec::as_str)),
            Self::Container(container) => format!("container.{}", container.map_or("auto", VideoContainer::as_str)),
            Self::Reset => "reset".to_owned(),
        })
    }

    fn decode(value: &str, field: &'static str) -> Result<Self, CallbackDataError> {
        let invalid = || CallbackDataError::InvalidValue {
            field,
            value: value.into(),
        };
        if value == "reset" {
            return Ok(Self::Reset);
        }
        let (preference, argument) = value.split_once('.').ok_or_else(invalid)?;
        match (preference, argument) {
            ("height", "auto") => Ok(Self::MaxHeight(None)),
            ("codec", "auto") => Ok(Self::Codec(None)),
            ("container", "auto") => Ok(Self::Container(None)),
            ("height", value) => value
                .parse()
                .ok()
                .filter(|height| VIDEO_HEIGHTS.contains(height))
                .map(|height| Self::MaxHeight(Some(height)))
                .ok_or_else(invalid),
            ("codec", value) => VideoCodec::from_name(value)
                .map(|codec| Self::Codec(Some(codec)))
                .ok_or_else(invalid),
            ("container", value) => VideoContainer::from_name(value)
                .map(|container| Self::Container(Some(container)))
                .ok_or_else(invalid),
            _ => Err(invalid()),
        }
    }
}

#[derive(Debug, Clone, CallbackData)]
#[callback_data(prefix = "video_preference")]
pub struct SetVideoPreference {
    pub action: VideoPreferenceAction,
}
