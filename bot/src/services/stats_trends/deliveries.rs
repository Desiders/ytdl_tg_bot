use std::{collections::BTreeMap, sync::Mutex};

use time::{Date, Duration, OffsetDateTime};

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
    }

    pub(super) fn daily_counts(&self) -> BTreeMap<Date, i64> {
        self.days.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::DeliveryStats;
    use time::{Duration, OffsetDateTime};

    #[test]
    fn keeps_complete_tracking_days_across_the_bot_run() {
        let started = OffsetDateTime::UNIX_EPOCH.date();
        let counters = DeliveryStats::new(started);
        let first = started + Duration::days(1);
        counters.record_on(started, 9);
        counters.record_on(first, 4);
        counters.record_on(first, 7);
        let counts = counters.daily_counts();
        assert!(!counts.contains_key(&started));
        assert_eq!(counts[&first], 11);
        let recent = first + Duration::days(365);
        counters.record_on(recent, 3);
        assert_eq!(counters.daily_counts().into_iter().collect::<Vec<_>>(), [(first, 11), (recent, 3)]);
    }
}
