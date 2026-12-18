use std::{error::Error, io, sync::OnceLock};

use bytes::Bytes;
use plotters::prelude::*;

use super::{TrendDay, TrendsSnapshot, AVERAGE_DAYS};

type ChartError = Box<dyn Error + Send + Sync>;

const SIZE: (u32, u32) = (800, 355);
const FONT: &str = "Open Sans";
const DELIVERIES: RGBColor = RGBColor(22, 100, 171);
const CACHE: RGBColor = RGBColor(10, 123, 94);
const CHATS: RGBColor = RGBColor(121, 78, 162);
const GRID: RGBColor = RGBColor(225, 233, 241);

pub struct TrendChart {
    pub png: Bytes,
    pub chats: i64,
    pub shows_deliveries: bool,
}

pub fn render(snapshot: &TrendsSnapshot, days: u8) -> Result<TrendChart, ChartError> {
    static FONT_READY: OnceLock<bool> = OnceLock::new();
    if !*FONT_READY.get_or_init(|| {
        plotters::style::register_font(
            FONT,
            FontStyle::Normal,
            include_bytes!("../../../assets/stats/open-sans-numerals.ttf"),
        )
        .is_ok()
    }) {
        return Err(io::Error::other("Invalid stats chart font").into());
    }
    let (visible, deliveries) = series(snapshot, days).ok_or_else(|| io::Error::other("Incomplete stats snapshot"))?;
    let last = i32::from(days) - 1;
    let left_max = deliveries.iter().map(|(_, total, _)| *total).fold(5.0_f64, f64::max) * 1.1;
    let chats = visible.last().map_or(0, |row| row.chats);
    let low_chats = visible.first().map_or(0, |row| row.chats);
    let right_min = low_chats.saturating_sub(1).max(0);
    let right_max = chats.saturating_add(((chats - low_chats) / 10).max(2));
    let mut buffer = vec![255; (SIZE.0 * SIZE.1 * 3) as usize];
    {
        let drawing = BitMapBackend::with_buffer(&mut buffer, SIZE).into_drawing_area();
        drawing.fill(&WHITE)?;
        let mut chart = ChartBuilder::on(&drawing)
            .margin(20)
            .set_label_area_size(LabelAreaPosition::Left, 83)
            .set_label_area_size(LabelAreaPosition::Right, 83)
            .set_label_area_size(LabelAreaPosition::Bottom, 42)
            .build_cartesian_2d(0..last, 0.0..left_max)?
            .set_secondary_coord(0..last, right_min..right_max);
        chart
            .configure_mesh()
            .disable_x_mesh()
            .light_line_style(TRANSPARENT)
            .bold_line_style(GRID)
            .label_style((FONT, 25).into_font())
            .x_labels(4)
            .y_labels(5)
            .x_label_formatter(&|x| visible[usize::try_from(*x).unwrap_or_default()].date.to_string())
            .y_label_formatter(&|n| format!("{n:.1}"))
            .draw()?;
        chart
            .configure_secondary_axes()
            .y_labels(5)
            .label_style((FONT, 25).into_font().color(&CHATS))
            .draw()?;
        chart.draw_secondary_series(LineSeries::new(
            (0..=last).zip(visible.iter().map(|row| row.chats)),
            CHATS.stroke_width(3),
        ))?;
        let total = deliveries.iter().map(|(x, total, _)| (*x, *total));
        let cache = deliveries.iter().map(|(x, _, hits)| (*x, *hits));
        if deliveries.len() == 1 {
            chart.draw_series(total.map(|point| Circle::new(point, 4, DELIVERIES.filled())))?;
            chart.draw_series(cache.map(|point| Circle::new(point, 4, CACHE.filled())))?;
        } else {
            chart.draw_series(LineSeries::new(total, DELIVERIES.stroke_width(3)))?;
            chart.draw_series(DashedLineSeries::new(cache, 8, 5, CACHE.stroke_width(3)))?;
        }
        drawing.present()?;
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, SIZE.0, SIZE.1);
        encoder.set_color(png::ColorType::Rgb);
        encoder.write_header()?.write_image_data(&buffer)?;
    }
    Ok(TrendChart {
        png: png.into(),
        chats,
        shows_deliveries: !deliveries.is_empty(),
    })
}

type DeliveryPoint = (i32, f64, f64);

fn series(snapshot: &TrendsSnapshot, days: u8) -> Option<(&[TrendDay], Vec<DeliveryPoint>)> {
    let days = usize::from(days);
    let start = snapshot.days.len().checked_sub(days)?;
    let average = usize::from(AVERAGE_DAYS);
    if start < average - 1 || days < 2 {
        return None;
    }
    let visible = &snapshot.days[start..];
    let points = (0..).zip(visible).filter_map(|(x, day)| {
        if day.date < snapshot.tracked_from {
            return None;
        }
        let end = start + usize::try_from(x).ok()? + 1;
        let window = &snapshot.days[end - average..end];
        let observed_start = window.partition_point(|day| day.date < snapshot.tracked_from);
        let observed = &window[observed_start..];
        Some((
            x,
            average_count(observed, |day| day.delivered),
            average_count(observed, |day| day.cached),
        ))
    });
    Some((visible, points.collect()))
}

#[allow(clippy::cast_precision_loss)]
fn average_count(window: &[TrendDay], get_count: impl Fn(&TrendDay) -> i64) -> f64 {
    let count = u8::try_from(window.len()).expect("Averages use up to seven days");
    window.iter().map(get_count).sum::<i64>() as f64 / f64::from(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::{Duration, OffsetDateTime};

    #[test]
    fn ranges_render_averages_from_complete_tracked_days() {
        let today = OffsetDateTime::UNIX_EPOCH.date() + Duration::days(20_000);
        let snapshot = TrendsSnapshot {
            today,
            tracked_from: today - Duration::days(8),
            days: (0..96)
                .map(|offset| TrendDay {
                    date: today - Duration::days(96 - offset),
                    delivered: offset,
                    cached: offset / 2,
                    chats: 120 + offset,
                })
                .collect(),
        };
        for period in [30, 60, 90] {
            let (days, points) = series(&snapshot, period).unwrap();
            assert_eq!(days.len(), usize::from(period));
            assert_eq!(days[0].date, today - Duration::days(i64::from(period)));
            assert_eq!(points.len(), 8);
            assert_eq!(points[0].0, i32::from(period) - 8);
            assert!((points[0].1 - 88.0).abs() < f64::EPSILON);
            assert!((points[7].1 - 92.0).abs() < f64::EPSILON);
            let chart = render(&snapshot, period).unwrap();
            assert!(chart.shows_deliveries);
            assert!(chart.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        }
        let history = TrendsSnapshot {
            tracked_from: today,
            ..snapshot
        };
        assert!(!render(&history, 30).unwrap().shows_deliveries);
    }
}
