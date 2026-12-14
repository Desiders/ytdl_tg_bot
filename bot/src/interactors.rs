mod base;
#[cfg(test)]
mod download_tests;
#[cfg(test)]
mod menu_tests;
#[cfg(test)]
mod test_support;

pub mod audio;
pub mod auto;
pub mod chosen_inline;
pub mod config;
pub mod enqueue_download;
pub mod format;
pub mod inline_query;
pub mod lang;
pub mod menu;
pub mod photo;
pub mod post;
pub mod shazam;
pub mod start;
pub mod stats;
pub mod video;

pub(super) use base::Interactor;

use crate::services::messenger::SentMessage;

pub enum MediaDelivery {
    Chat(ChatMediaDelivery),
    Inline,
}

pub struct ChatMediaDelivery {
    pub message: SentMessage,
    pub single_video: Option<SingleVideo>,
}

pub struct SingleVideo {
    pub file_id: String,
    pub source_id: String,
    pub description: Option<String>,
}

impl From<SentMessage> for ChatMediaDelivery {
    fn from(message: SentMessage) -> Self {
        Self {
            message,
            single_video: None,
        }
    }
}
