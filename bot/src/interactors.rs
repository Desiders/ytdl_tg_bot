use crate::services::messenger::SentMessage;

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

pub enum DownloadResult {
    Sent(Option<SentMessage>),
    FormatUnavailable,
}

impl DownloadResult {
    pub fn sent_message(self) -> Option<SentMessage> {
        match self {
            Self::Sent(message) => message,
            Self::FormatUnavailable => None,
        }
    }
}
