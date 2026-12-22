use std::{error::Error, sync::Arc, time::Duration};

use time::{Date, Duration as DateDuration, OffsetDateTime};
use tokio::time::timeout;

use crate::{
    database::TxManager,
    entities::{DownloadedMediaByDomainCount, MediaCountsByType},
    value_objects::ChatType,
};

pub mod chart;

const AVERAGE_DAYS: u8 = 7;
const LOAD_TIMEOUT: Duration = Duration::from_secs(5);
const TOP_DOMAINS_LIMIT: u64 = 5;
type TrendsError = Box<dyn Error + Send + Sync>;

pub struct TrendsData {
    pub warmup_days: usize,
    pub days: Vec<TrendDay>,
    pub top_domains: Vec<DownloadedMediaByDomainCount>,
}

pub struct TrendDay {
    pub date: Date,
    pub downloads: MediaCountsByType,
    pub new_chats: ChatCounts,
}

#[derive(Default)]
pub struct ChatCounts([i64; 3]);

impl ChatCounts {
    fn index(kind: ChatType) -> Option<usize> {
        match kind {
            ChatType::Private => Some(0),
            ChatType::Group => Some(1),
            ChatType::Supergroup => Some(2),
            ChatType::Channel => None,
        }
    }

    fn get(&self, kind: ChatType) -> i64 {
        Self::index(kind).map_or(0, |index| self.0[index])
    }
}

pub struct Trends {
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl Trends {
    pub fn new(tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { tx_manager }
    }

    pub async fn load(&self, period: Option<u8>) -> Result<TrendsData, TrendsError> {
        let today = OffsetDateTime::now_utc().date();
        let warmup_days = AVERAGE_DAYS - 1;
        let period_start = period.map(|days| today - DateDuration::days(i64::from(days)));
        let start = period_start.map(|day| day - DateDuration::days(i64::from(warmup_days)));
        let chat_reader = self.tx_manager.chat_reader();
        let media_reader = self.tx_manager.downloaded_media_reader();
        let (chat_days, downloads, top_domains) = timeout(LOAD_TIMEOUT, async {
            tokio::try_join!(
                chat_reader.count_new_chats_by_day(start, today),
                media_reader.count_by_day(start, today),
                media_reader.top_domains(
                    period_start.map(|day| day.midnight().assume_utc()),
                    Some(today.midnight().assume_utc()),
                    TOP_DOMAINS_LIMIT,
                ),
            )
        })
        .await??;
        let mut chat_days = chat_days.into_iter().peekable();
        let chart_start = start.unwrap_or_else(|| {
            let latest_start = today - DateDuration::days(2);
            let first_chat = chat_days.peek().map_or(latest_start, |row| row.day);
            let first_download = downloads.first_key_value().map_or(latest_start, |(&day, _)| day);
            latest_start.min(first_chat).min(first_download)
        });
        let days = (0..(today - chart_start).whole_days())
            .map(|offset| {
                let date = chart_start + DateDuration::days(offset);
                let mut new_chats = ChatCounts::default();
                while let Some(row) = chat_days.next_if(|row| row.day == date) {
                    if let Some(index) = ChatCounts::index(row.kind) {
                        new_chats.0[index] = row.count;
                    }
                }
                let downloads = downloads.get(&date).copied().unwrap_or_default();
                TrendDay {
                    date,
                    downloads,
                    new_chats,
                }
            })
            .collect();
        Ok(TrendsData {
            warmup_days: period.map_or(0, |_| usize::from(warmup_days)),
            days,
            top_domains,
        })
    }
}
