use async_trait::async_trait;
use std::{collections::BTreeMap, convert::Infallible};
use time::Date;

use crate::{
    entities::{
        download_request_cache::{CachedDownload, CachedRequestMedia, DownloadRequestKey},
        DownloadedMedia, DownloadedMediaStats,
    },
    errors::ErrorKind,
    value_objects::MediaType,
};

#[async_trait]
pub trait DownloadedMediaReader: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn get(
        &self,
        id: &str,
        domain: Option<&str>,
        audio_language: Option<&str>,
        media_type: MediaType,
        crop_start_time: Option<i32>,
        crop_end_time: Option<i32>,
        media_format_id: Option<i64>,
    ) -> Result<Option<DownloadedMedia>, ErrorKind<Infallible>>;
    async fn get_request(&self, key: &DownloadRequestKey) -> Result<Option<CachedRequestMedia>, ErrorKind<Infallible>>;
    async fn get_random(
        &self,
        limit: u64,
        media_type: MediaType,
        domains: &[String],
    ) -> Result<Vec<DownloadedMedia>, ErrorKind<Infallible>>;
    async fn get_domains(&self) -> Result<Vec<String>, ErrorKind<Infallible>>;
    async fn get_stats(&self, top_domains_limit: u64) -> Result<DownloadedMediaStats, ErrorKind<Infallible>>;

    /// Counts cached media entries per completed UTC day, starting at `start` when provided.
    async fn count_by_day(&self, start: Option<Date>, today: Date) -> Result<BTreeMap<Date, i64>, ErrorKind<Infallible>>;
}

#[async_trait]
pub trait DownloadedMediaRepo: Send + Sync {
    async fn insert_or_ignore(&self, media: DownloadedMedia) -> Result<(), ErrorKind<Infallible>>;
    async fn insert_or_replace(&self, media: DownloadedMedia) -> Result<(), ErrorKind<Infallible>>;
    async fn remember_request(&self, media: CachedDownload<'_>) -> Result<(), ErrorKind<Infallible>>;
    async fn forget_request(&self, key: &DownloadRequestKey) -> Result<(), ErrorKind<Infallible>>;
}
