use telers::{CallbackData, CallbackDataError, CallbackDataValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    pub session: String,
    pub action: Action,
}

#[cfg(test)]
mod tests {
    use super::*;
    use telers::callback_data::CallbackData as _;

    #[test]
    fn format_buttons_round_trip_and_fit_telegram_callback_data() {
        for action in [
            Action::Choose(Choice::Format(i64::MAX)),
            Action::Confirm(Choice::BestVideo),
            Action::Confirm(Choice::BestAudio),
            Action::Confirm(Choice::Format(i64::MAX)),
            Action::Page(u16::MAX),
            Action::Cancel,
        ] {
            let data = SelectFormat {
                session: uuid::Uuid::now_v7().simple().to_string(),
                action,
            };
            let packed = data.pack().unwrap();
            assert!(packed.len() <= 64);
            let unpacked = SelectFormat::unpack(&packed).unwrap();
            assert_eq!(unpacked.session, data.session);
            assert_eq!(unpacked.action, action);
        }
    }
}
