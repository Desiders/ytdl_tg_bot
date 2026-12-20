use std::{error::Error, sync::Arc, time::Duration};

use time::{Date, Duration as DateDuration, OffsetDateTime};
use tokio::time::timeout;

use crate::database::TxManager;

pub mod chart;
mod deliveries;

pub use deliveries::DeliveryStats;

const AVERAGE_DAYS: u8 = 7;
const LOAD_TIMEOUT: Duration = Duration::from_secs(5);
type TrendsError = Box<dyn Error + Send + Sync>;

pub struct TrendsData {
    pub today: Date,
    pub tracked_from: Date,
    pub warmup_days: usize,
    pub days: Vec<TrendDay>,
}

pub struct TrendDay {
    pub date: Date,
    pub delivered: i64,
    pub chats: i64,
}

pub struct Trends {
    tx_manager: Arc<Box<dyn TxManager>>,
    deliveries: Arc<DeliveryStats>,
}

impl Trends {
    pub fn new(tx_manager: Arc<Box<dyn TxManager>>, deliveries: Arc<DeliveryStats>) -> Self {
        Self { tx_manager, deliveries }
    }

    pub async fn load(&self, period: Option<u8>) -> Result<TrendsData, TrendsError> {
        let today = OffsetDateTime::now_utc().date();
        let warmup_days = AVERAGE_DAYS - 1;
        let start = period.map(|days| today - DateDuration::days(i64::from(days) + i64::from(warmup_days)));
        let tracked_from = self.deliveries.first_full_day;
        let chat_reader = self.tx_manager.chat_reader();
        let mut chat_days = timeout(LOAD_TIMEOUT, chat_reader.count_known_chats_by_day(start, today))
            .await??
            .into_iter()
            .peekable();
        let chart_start = start.unwrap_or_else(|| {
            let first_chat = chat_days.peek().map_or(tracked_from, |row| row.day);
            first_chat.min(tracked_from).min(today - DateDuration::days(2))
        });
        let deliveries = self.deliveries.daily_counts();
        let mut chats = 0;
        let days = (0..(today - chart_start).whole_days())
            .map(|offset| {
                let date = chart_start + DateDuration::days(offset);
                while let Some(row) = chat_days.next_if(|row| row.day <= date) {
                    chats += row.count;
                }
                let delivered = deliveries.get(&date).copied().unwrap_or_default();
                TrendDay { date, delivered, chats }
            })
            .collect();
        Ok(TrendsData {
            today,
            tracked_from,
            warmup_days: period.map_or(0, |_| usize::from(warmup_days)),
            days,
        })
    }
}
