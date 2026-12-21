use std::{
    error::Error,
    io,
    sync::{Arc, LazyLock},
};

use bytes::Bytes;
use plotters::{
    backend::SVGBackend,
    chart::{ChartBuilder, LabelAreaPosition},
    coord::combinators::BindKeyPoints as _,
    drawing::IntoDrawingArea as _,
    element::Circle,
    series::LineSeries,
    style::{Color as _, IntoFont as _, RGBColor, TRANSPARENT, WHITE},
};
use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg::{
        fontdb::{Database, Source},
        FontdbResolver, Options, Resolvers, Tree,
    },
};

use super::{TrendDay, TrendsData, AVERAGE_DAYS};
use crate::locale::Locale;

mod legend;

type ChartError = Box<dyn Error + Send + Sync>;

const SIZE: (u32, u32) = (800, 459);
const FONT: &str = headless_fonts::SANS;
const DELIVERIES: RGBColor = RGBColor(22, 100, 171);
const CHATS: RGBColor = RGBColor(121, 78, 162);
const GRID: RGBColor = RGBColor(225, 233, 241);

pub struct TrendChart {
    pub png: Bytes,
    pub chats: i64,
}

pub fn render(data: &TrendsData, locale: Locale) -> Result<TrendChart, ChartError> {
    let (visible, deliveries) = series(data).ok_or_else(|| io::Error::other("Incomplete trends data"))?;
    let shows_deliveries = !deliveries.is_empty();
    let last = i32::try_from(visible.len() - 1)?;
    let intervals = last.min(3);
    let date_ticks = (0..=intervals).map(|tick| tick * last / intervals).collect();
    let left_max = deliveries.iter().map(|(_, total)| *total).fold(5.0_f64, f64::max) * 1.1;
    let chats = visible.last().map_or(0, |row| row.chats);
    let low_chats = visible.first().map_or(0, |row| row.chats);
    let right_min = low_chats.saturating_sub(1).max(0);
    let right_max = chats.saturating_add(((chats - low_chats) / 10).max(2));
    let mut svg = String::new();
    {
        let drawing = SVGBackend::with_string(&mut svg, SIZE).into_drawing_area();
        drawing.fill(&WHITE)?;
        legend::draw(&drawing, locale, shows_deliveries)?;
        let mut chart = ChartBuilder::on(&drawing)
            .margin(20)
            .margin_top(if shows_deliveries { 124 } else { 92 })
            .set_label_area_size(LabelAreaPosition::Left, 83)
            .set_label_area_size(LabelAreaPosition::Right, 83)
            .set_label_area_size(LabelAreaPosition::Bottom, 42)
            .build_cartesian_2d((0..last).with_key_points(date_ticks), 0.0..left_max)?
            .set_secondary_coord(0..last, right_min..right_max);
        chart
            .configure_mesh()
            .disable_x_mesh()
            .light_line_style(TRANSPARENT)
            .bold_line_style(GRID)
            .label_style((FONT, 30).into_font())
            .y_label_style((FONT, 30).into_font().color(&DELIVERIES))
            .y_labels(5)
            .x_label_formatter(&|x| visible[usize::try_from(*x).unwrap_or_default()].date.to_string())
            .y_label_formatter(&|n| format!("{n:.1}"))
            .draw()?;
        chart
            .configure_secondary_axes()
            .y_labels(5)
            .label_style((FONT, 30).into_font().color(&CHATS))
            .draw()?;
        chart.draw_secondary_series(LineSeries::new(
            (0..=last).zip(visible.iter().map(|row| row.chats)),
            CHATS.stroke_width(3),
        ))?;
        if let [point] = deliveries.as_slice() {
            chart.draw_series(std::iter::once(Circle::new(*point, 4, DELIVERIES.filled())))?;
        } else {
            chart.draw_series(LineSeries::new(deliveries.iter().copied(), DELIVERIES.stroke_width(3)))?;
        }
        drawing.present()?;
    }
    let tree = parse_svg(&svg)?;
    let mut pixels = Pixmap::new(SIZE.0, SIZE.1).ok_or_else(|| io::Error::other("Invalid stats chart dimensions"))?;
    resvg::render(&tree, Transform::identity(), &mut pixels.as_mut());
    Ok(TrendChart {
        png: pixels.encode_png()?.into(),
        chats,
    })
}

fn parse_svg(svg: &str) -> Result<Tree, resvg::usvg::Error> {
    static FONTS: LazyLock<FontdbResolver> = LazyLock::new(|| {
        FontdbResolver::new(|| {
            let mut fonts = Database::new();
            let regular_faces = headless_fonts::FACES
                .iter()
                .filter(|face| matches!(face.family, FONT | headless_fonts::DEVANAGARI) && face.weight == 400 && !face.italic)
                .map(|face| face.data);
            for data in regular_faces.chain([rwml_fonts::noto_sans_arabic_subset()]) {
                fonts.load_font_source(Source::Binary(Arc::new(data)));
            }
            fonts
        })
    });
    Tree::from_str(
        svg,
        &Options::default(),
        &Resolvers {
            font: &*FONTS,
            ..Resolvers::default()
        },
    )
}

type DeliveryPoint = (i32, f64);

fn series(data: &TrendsData) -> Option<(&[TrendDay], Vec<DeliveryPoint>)> {
    let start = data.warmup_days;
    let average = usize::from(AVERAGE_DAYS);
    let visible = data.days.get(start..).filter(|days| days.len() >= 2)?;
    let points = (0..).zip(visible).filter_map(|(x, day)| {
        if day.date < data.tracked_from {
            return None;
        }
        let end = start + usize::try_from(x).ok()? + 1;
        let window = &data.days[end.saturating_sub(average)..end];
        let observed_start = window.partition_point(|day| day.date < data.tracked_from);
        let observed = &window[observed_start..];
        Some((x, average_delivered(observed)))
    });
    Some((visible, points.collect()))
}

#[allow(clippy::cast_precision_loss)]
fn average_delivered(window: &[TrendDay]) -> f64 {
    let count = u8::try_from(window.len()).expect("Averages use up to seven days");
    window.iter().map(|day| day.delivered).sum::<i64>() as f64 / f64::from(count)
}

#[cfg(test)]
mod tests {
    use super::{render, series, TrendDay, TrendsData, AVERAGE_DAYS};
    use crate::locale::Locale;
    use time::{Duration, OffsetDateTime};

    #[test]
    fn ranges_render_averages_from_complete_tracked_days() {
        let today = OffsetDateTime::UNIX_EPOCH.date() + Duration::days(20_000);
        for period in [30_u8, 60, 90] {
            let history_days = i64::from(period) + i64::from(AVERAGE_DAYS) - 1;
            let data = TrendsData {
                today,
                tracked_from: today - Duration::days(8),
                warmup_days: usize::from(AVERAGE_DAYS - 1),
                days: (-history_days..0)
                    .map(|offset| TrendDay {
                        date: today + Duration::days(offset),
                        delivered: 100 + offset,
                        chats: 200 + offset,
                    })
                    .collect(),
            };
            let (days, points) = series(&data).unwrap();
            assert_eq!(days.len(), usize::from(period));
            assert_eq!(days[0].date, today - Duration::days(i64::from(period)));
            assert_eq!(points.len(), 8);
            assert_eq!(points[0].0, i32::from(period) - 8);
            assert!((points[0].1 - 92.0).abs() < f64::EPSILON);
            assert!((points[7].1 - 96.0).abs() < f64::EPSILON);
            let chart = render(&data, Locale::En).unwrap();
            assert!(chart.png.starts_with(b"\x89PNG\r\n\x1a\n"));
            let history = TrendsData {
                tracked_from: today,
                ..data
            };
            assert!(series(&history).unwrap().1.is_empty());
            assert_ne!(render(&history, Locale::En).unwrap().png, chart.png);
        }
    }

    #[test]
    fn all_time_renders_the_full_range_and_starts_averaging_at_the_first_tracked_day() {
        let start = OffsetDateTime::UNIX_EPOCH.date() + Duration::days(20_000);
        let data = TrendsData {
            today: start + Duration::days(730),
            tracked_from: start + Duration::days(2),
            warmup_days: 0,
            days: (0..730)
                .map(|offset| TrendDay {
                    date: start + Duration::days(offset),
                    delivered: offset * 2,
                    chats: offset + 1,
                })
                .collect(),
        };
        let (days, points) = series(&data).unwrap();
        assert_eq!(days.first().unwrap().date, start);
        assert_eq!(points.len(), 728);
        assert_eq!(points[0].0, 2);
        assert!((points[0].1 - 4.0).abs() < f64::EPSILON);
        assert_eq!(points.last().unwrap().0, 729);
        let chart = render(&data, Locale::En).unwrap();
        assert_eq!(chart.chats, 730);
        assert!(chart.png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
