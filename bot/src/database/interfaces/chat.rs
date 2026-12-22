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

    /// Counts chat records first created on each completed UTC day, grouped by saved chat type.
    async fn count_new_chats_by_day(&self, start: Option<Date>, today: Date) -> Result<Vec<DailyChatCount>, ErrorKind<Infallible>>;
}

#[async_trait]
pub trait ChatRepo: Send + Sync {
    async fn insert_or_update(&self, chat: Chat) -> Result<Chat, ErrorKind<Infallible>>;
}
