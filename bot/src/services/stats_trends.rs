use std::{error::Error, sync::Arc, time::Duration};

use time::{Date, Duration as DateDuration, OffsetDateTime};
use tokio::time::timeout;

use crate::database::TxManager;

pub mod chart;

const AVERAGE_DAYS: u8 = 7;
const LOAD_TIMEOUT: Duration = Duration::from_secs(5);
type TrendsError = Box<dyn Error + Send + Sync>;

pub struct TrendsData {
    pub today: Date,
    pub warmup_days: usize,
    pub days: Vec<TrendDay>,
}

pub struct TrendDay {
    pub date: Date,
    pub downloads: i64,
    pub chats: i64,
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
        let start = period.map(|days| today - DateDuration::days(i64::from(days) + i64::from(warmup_days)));
        let chat_reader = self.tx_manager.chat_reader();
        let media_reader = self.tx_manager.downloaded_media_reader();
        let (chat_days, downloads) = timeout(LOAD_TIMEOUT, async {
            tokio::try_join!(
                chat_reader.count_known_chats_by_day(start, today),
                media_reader.count_by_day(start, today),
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
        let mut chats = 0;
        let days = (0..(today - chart_start).whole_days())
            .map(|offset| {
                let date = chart_start + DateDuration::days(offset);
                while let Some(row) = chat_days.next_if(|row| row.day <= date) {
                    chats += row.count;
                }
                let downloads = downloads.get(&date).copied().unwrap_or_default();
                TrendDay { date, downloads, chats }
            })
            .collect();
        Ok(TrendsData {
            today,
            warmup_days: period.map_or(0, |_| usize::from(warmup_days)),
            days,
        })
    }
}
