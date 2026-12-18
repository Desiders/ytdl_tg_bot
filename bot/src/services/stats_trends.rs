use std::{error::Error, sync::Arc, time::Duration};

use sea_orm::DatabaseConnection;
use time::{Date, OffsetDateTime};
use tokio::time::timeout;

use crate::{database::chat_trends::known_chat_days, value_objects::menu::TREND_PERIODS};

pub mod chart;
mod deliveries;

pub use deliveries::DeliveryStats;

const AVERAGE_DAYS: u8 = 7;
const DELIVERY_HISTORY_DAYS: i64 = TREND_PERIODS[2] as i64 + AVERAGE_DAYS as i64 - 1;
const LOAD_TIMEOUT: Duration = Duration::from_secs(5);
type TrendsError = Box<dyn Error + Send + Sync>;

pub struct TrendsData {
    pub today: Date,
    pub tracked_from: Date,
    pub days: Vec<TrendDay>,
}

pub struct TrendDay {
    pub date: Date,
    pub delivered: i64,
    pub chats: i64,
}

pub struct Trends {
    conn: Arc<DatabaseConnection>,
    deliveries: Arc<DeliveryStats>,
}

impl Trends {
    pub fn new(conn: Arc<DatabaseConnection>, deliveries: Arc<DeliveryStats>) -> Self {
        Self { conn, deliveries }
    }

    pub async fn load(&self, period: u8) -> Result<TrendsData, TrendsError> {
        let history_days = i64::from(period) + i64::from(AVERAGE_DAYS) - 1;
        let today = OffsetDateTime::now_utc().date();
        let start = today - time::Duration::days(history_days);
        let mut chat_days = timeout(LOAD_TIMEOUT, known_chat_days(&self.conn, start, today))
            .await??
            .into_iter()
            .peekable();
        let deliveries = self.deliveries.daily_counts();
        let mut chats = 0;
        let days = (0..history_days)
            .map(|offset| {
                let date = start + time::Duration::days(offset);
                while let Some(row) = chat_days.next_if(|row| row.day <= date) {
                    chats += row.count;
                }
                let delivered = deliveries.get(&date).copied().unwrap_or_default();
                TrendDay { date, delivered, chats }
            })
            .collect();
        Ok(TrendsData {
            today,
            tracked_from: self.deliveries.first_full_day,
            days,
        })
    }
}
