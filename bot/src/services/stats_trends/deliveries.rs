use std::{collections::BTreeMap, sync::Mutex};

use time::{Date, Duration, OffsetDateTime};

use super::SNAPSHOT_DAYS;

#[derive(Clone, Copy, Default)]
pub(super) struct DeliveryDay {
    pub delivered: i64,
    pub cached: i64,
}

pub struct DeliveryStats {
    pub(super) first_full_day: Date,
    days: Mutex<BTreeMap<Date, DeliveryDay>>,
}

impl Default for DeliveryStats {
    fn default() -> Self {
        Self::new(OffsetDateTime::now_utc().date())
    }
}

impl DeliveryStats {
    fn new(started: Date) -> Self {
        Self {
            first_full_day: started + Duration::days(1),
            days: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn record(&self, day: Date, delivered: i64, cached: i64) {
        if day < self.first_full_day {
            return;
        }
        let mut days = self.days.lock().unwrap();
        let current = days.entry(day).or_default();
        current.delivered += delivered;
        current.cached += cached;
        let oldest = day - Duration::days(SNAPSHOT_DAYS);
        while days.first_key_value().is_some_and(|(date, _)| *date < oldest) {
            days.pop_first();
        }
    }

    pub(super) fn snapshot(&self) -> BTreeMap<Date, DeliveryDay> {
        self.days.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_tracking_days_contribute_to_recent_counts() {
        let started = OffsetDateTime::UNIX_EPOCH.date();
        let counters = DeliveryStats::new(started);
        let first = started + Duration::days(1);
        counters.record(started, 9, 8);
        counters.record(first, 4, 2);
        counters.record(first, 7, 3);
        let snapshot = counters.snapshot();
        assert!(!snapshot.contains_key(&started));
        assert_eq!((snapshot[&first].delivered, snapshot[&first].cached), (11, 5));
        let recent = first + Duration::days(SNAPSHOT_DAYS + 1);
        counters.record(recent, 3, 1);
        assert_eq!(counters.snapshot().keys().copied().collect::<Vec<_>>(), [recent]);
    }
}
