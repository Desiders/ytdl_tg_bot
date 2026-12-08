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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Choose(Choice),
    Confirm(Choice),
    Page(u16),
    Cancel,
}

impl CallbackDataValue for Action {
    fn encode(&self) -> Result<String, CallbackDataError> {
        Ok(match self {
            Self::Choose(choice) => format!("s.{}", choice.encode()),
            Self::Confirm(choice) => format!("d.{}", choice.encode()),
            Self::Page(page) => format!("p.{page}"),
            Self::Cancel => "cancel".to_owned(),
        })
    }

    fn decode(value: &str, field: &'static str) -> Result<Self, CallbackDataError> {
        if value == "cancel" {
            return Ok(Self::Cancel);
        }
        let invalid = || CallbackDataError::InvalidValue {
            field,
            value: value.into(),
        };
        let (action, argument) = value.split_once('.').ok_or_else(invalid)?;
        match action {
            "s" => Choice::decode(argument).map(Self::Choose).ok_or_else(invalid),
            "d" => Choice::decode(argument).map(Self::Confirm).ok_or_else(invalid),
            "p" => argument.parse().map(Self::Page).map_err(|_| invalid()),
            _ => Err(invalid()),
        }
    }
}

#[derive(Debug, Clone, CallbackData)]
#[callback_data(prefix = "format")]
pub struct SelectFormat {
    pub action: Action,
}
