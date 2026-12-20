use async_trait::async_trait;
use std::convert::Infallible;
use time::Date;

use crate::{
    entities::{Chat, ChatStats, DailyChatCount},
    errors::ErrorKind,
};

#[async_trait]
pub trait ChatReader: Send + Sync {
    async fn get_stats(&self) -> Result<ChatStats, ErrorKind<Infallible>>;

    /// Counts known groups and channels per UTC day, folding earlier rows into the day before `start`.
    async fn count_known_chats_by_day(&self, start: Date, today: Date) -> Result<Vec<DailyChatCount>, ErrorKind<Infallible>>;
}

#[async_trait]
pub trait ChatRepo: Send + Sync {
    async fn insert_or_update(&self, chat: Chat) -> Result<Chat, ErrorKind<Infallible>>;
}
