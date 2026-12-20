use std::{collections::BTreeMap, sync::Mutex};

use time::{Date, Duration, OffsetDateTime};

use super::DELIVERY_HISTORY_DAYS;

pub struct DeliveryStats {
    pub(super) first_full_day: Date,
    days: Mutex<BTreeMap<Date, i64>>,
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

    pub fn record(&self, delivered: i64) {
        self.record_on(OffsetDateTime::now_utc().date(), delivered);
    }

    fn record_on(&self, day: Date, delivered: i64) {
        if day < self.first_full_day {
            return;
        }
        let mut days = self.days.lock().unwrap();
        *days.entry(day).or_default() += delivered;
        let oldest = day - Duration::days(DELIVERY_HISTORY_DAYS);
        while days.first_key_value().is_some_and(|(date, _)| *date < oldest) {
            days.pop_first();
        }
    }

    pub(super) fn daily_counts(&self) -> BTreeMap<Date, i64> {
        self.days.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{DeliveryStats, DELIVERY_HISTORY_DAYS};
    use time::{Duration, OffsetDateTime};

    #[test]
    fn only_complete_tracking_days_contribute_to_recent_counts() {
        let started = OffsetDateTime::UNIX_EPOCH.date();
        let counters = DeliveryStats::new(started);
        let first = started + Duration::days(1);
        counters.record_on(started, 9);
        counters.record_on(first, 4);
        counters.record_on(first, 7);
        let counts = counters.daily_counts();
        assert!(!counts.contains_key(&started));
        assert_eq!(counts[&first], 11);
        let recent = first + Duration::days(DELIVERY_HISTORY_DAYS + 1);
        counters.record_on(recent, 3);
        assert_eq!(counters.daily_counts().keys().copied().collect::<Vec<_>>(), [recent]);
    }
}
