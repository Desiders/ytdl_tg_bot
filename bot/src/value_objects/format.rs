use serde::{Deserialize, Serialize};
use telers::{CallbackData, CallbackDataError, CallbackDataValue};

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
