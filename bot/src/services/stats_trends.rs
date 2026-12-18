use std::{
    collections::VecDeque,
    error::Error,
    sync::{Arc, Mutex},
    time::Duration,
};

use sea_orm::DatabaseConnection;
use time::{Date, OffsetDateTime};
use tokio::time::{timeout, Instant};
use uuid::Uuid;

use crate::{database::chat_trends::known_chat_days, value_objects::menu::TREND_PERIODS};

pub mod chart;
mod deliveries;

pub use deliveries::DeliveryStats;

const AVERAGE_DAYS: u8 = 7;
const SNAPSHOT_DAYS: i64 = TREND_PERIODS[2] as i64 + AVERAGE_DAYS as i64 - 1;
const SNAPSHOT_TTL: Duration = Duration::from_secs(900);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SNAPSHOTS: usize = 256;
type SnapshotError = Box<dyn Error + Send + Sync>;

pub struct TrendsSnapshot {
    pub today: Date,
    pub tracked_from: Date,
    pub days: Vec<TrendDay>,
}

pub struct TrendDay {
    pub date: Date,
    pub delivered: i64,
    pub cached: i64,
    pub chats: i64,
}

struct SavedSnapshot {
    id: Uuid,
    chat_id: i64,
    created: Instant,
    data: Arc<TrendsSnapshot>,
}

pub struct TrendSnapshots {
    conn: Arc<DatabaseConnection>,
    deliveries: Arc<DeliveryStats>,
    saved: Mutex<VecDeque<SavedSnapshot>>,
}

impl TrendSnapshots {
    pub fn new(conn: Arc<DatabaseConnection>, deliveries: Arc<DeliveryStats>) -> Self {
        Self {
            conn,
            deliveries,
            saved: Mutex::new(VecDeque::new()),
        }
    }

    pub async fn open(&self, chat_id: i64) -> Result<(Uuid, Arc<TrendsSnapshot>), SnapshotError> {
        let today = OffsetDateTime::now_utc().date();
        let start = today - time::Duration::days(SNAPSHOT_DAYS);
        let mut chat_days = timeout(SNAPSHOT_TIMEOUT, known_chat_days(&self.conn, start, today))
            .await??
            .into_iter()
            .peekable();
        let deliveries = self.deliveries.snapshot();
        let mut chats = 0;
        let days = (0..SNAPSHOT_DAYS)
            .map(|offset| {
                let date = start + time::Duration::days(offset);
                while let Some(row) = chat_days.next_if(|row| row.day <= date) {
                    chats += row.count;
                }
                let counts = deliveries.get(&date).copied().unwrap_or_default();
                TrendDay {
                    date,
                    delivered: counts.delivered,
                    cached: counts.cached,
                    chats,
                }
            })
            .collect();
        let snapshot = Arc::new(TrendsSnapshot {
            today,
            tracked_from: self.deliveries.first_full_day,
            days,
        });
        let id = Uuid::now_v7();
        let mut saved = self.saved.lock().unwrap();
        while saved
            .front()
            .is_some_and(|entry| entry.created.elapsed() >= SNAPSHOT_TTL || saved.len() >= MAX_SNAPSHOTS)
        {
            saved.pop_front();
        }
        saved.push_back(SavedSnapshot {
            id,
            chat_id,
            created: Instant::now(),
            data: snapshot.clone(),
        });
        Ok((id, snapshot))
    }

    pub fn get(&self, chat_id: i64, id: Uuid) -> Option<Arc<TrendsSnapshot>> {
        self.saved
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.id == id && entry.chat_id == chat_id && entry.created.elapsed() < SNAPSHOT_TTL)
            .map(|entry| entry.data.clone())
    }
}
