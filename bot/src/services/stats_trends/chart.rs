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
    coord::Shift,
    drawing::{DrawingArea, IntoDrawingArea as _},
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
use rust_i18n::t;

use super::{TrendDay, TrendsData, AVERAGE_DAYS};
use crate::{
    locale::Locale,
    value_objects::{ChatType, MediaType},
};

mod domains;
mod legend;

type ChartError = Box<dyn Error + Send + Sync>;

const SIZE: (u32, u32) = (800, 459);
const FONT: &str = headless_fonts::SANS;
const DOWNLOADS: RGBColor = RGBColor(22, 100, 171);
const DOWNLOAD_SERIES: [(Option<MediaType>, RGBColor, &str); 4] = [
    (None, DOWNLOADS, "stats.trends_total"),
    (Some(MediaType::Video), RGBColor(8, 115, 93), "format.video"),
    (Some(MediaType::Audio), RGBColor(121, 78, 162), "format.audio"),
    (Some(MediaType::Photo), RGBColor(166, 84, 24), "stats.trends_photo"),
];
const CHAT_SERIES: [(ChatType, RGBColor, &str); 3] = [
    (ChatType::Private, RGBColor(121, 78, 162), "stats.chat_type_private"),
    (ChatType::Group, RGBColor(166, 84, 24), "stats.chat_type_group"),
    (ChatType::Supergroup, RGBColor(8, 115, 93), "stats.chat_type_supergroup"),
];
const GRID: RGBColor = RGBColor(225, 233, 241);

pub fn render(data: &TrendsData, locale: Locale) -> Result<[Bytes; 3], ChartError> {
    let (visible, points) = series(data).ok_or_else(|| io::Error::other("Incomplete trends data"))?;
    let downloads = render_lines(
        visible,
        &points,
        |point| &point.downloads,
        DOWNLOAD_SERIES.map(|(_, color, key)| (color, key)),
        "stats.trends_downloads_line",
        locale,
    )?;
    let chats = render_lines(
        visible,
        &points,
        |point| &point.new_chats,
        CHAT_SERIES.map(|(_, color, key)| (color, key)),
        "stats.trends_chats_line",
        locale,
    )?;
    let dates = format!("{} – {} UTC", visible[0].date, visible[visible.len() - 1].date);
    let domains = render_png(|drawing| domains::draw(drawing, &data.top_domains, &dates, locale))?;
    Ok([downloads, chats, domains])
}

fn render_lines<const N: usize>(
    visible: &[TrendDay],
    points: &[TrendPoint],
    values: impl Fn(&TrendPoint) -> &[f64; N],
    keys: [(RGBColor, &str); N],
    title: &str,
    locale: Locale,
) -> Result<Bytes, ChartError> {
    let last = i32::try_from(visible.len() - 1)?;
    let intervals = last.min(3);
    let date_ticks = (0..=intervals).map(|tick| tick * last / intervals).collect();
    let peak = points
        .iter()
        .flat_map(|point| values(point).iter().copied())
        .fold(1.0_f64, f64::max)
        * 1.1;
    render_png(|drawing| {
        let average = t!("stats.trends_average", locale = locale.as_str());
        legend::draw(drawing, locale, title, &average, &keys)?;
        let mut chart = ChartBuilder::on(drawing)
            .margin(20)
            .margin_top(124)
            .margin_right(103)
            .set_label_area_size(LabelAreaPosition::Left, 83)
            .set_label_area_size(LabelAreaPosition::Bottom, 42)
            .build_cartesian_2d((0..last).with_key_points(date_ticks), 0.0..peak)?;
        chart
            .configure_mesh()
            .disable_x_mesh()
            .light_line_style(TRANSPARENT)
            .bold_line_style(GRID)
            .label_style((FONT, 30).into_font())
            .y_labels(5)
            .x_label_formatter(&|x| visible[usize::try_from(*x).unwrap_or_default()].date.to_string())
            .y_label_formatter(&|n| format!("{n:.1}"))
            .draw()?;
        // Keep the first legend series visible when multiple lines overlap.
        for (index, (color, _)) in keys.into_iter().enumerate().rev() {
            if points.iter().any(|point| values(point)[index] > 0.0) {
                chart.draw_series(LineSeries::new(
                    (0..).zip(points.iter().map(|point| values(point)[index])),
                    color.stroke_width(3),
                ))?;
            }
        }
        Ok(())
    })
}

fn render_png(draw: impl FnOnce(&DrawingArea<SVGBackend<'_>, Shift>) -> Result<(), ChartError>) -> Result<Bytes, ChartError> {
    let mut svg = String::new();
    {
        let drawing = SVGBackend::with_string(&mut svg, SIZE).into_drawing_area();
        drawing.fill(&WHITE)?;
        draw(&drawing)?;
        drawing.present()?;
    }
    let tree = parse_svg(&svg)?;
    let mut pixels = Pixmap::new(SIZE.0, SIZE.1).ok_or_else(|| io::Error::other("Invalid stats chart dimensions"))?;
    resvg::render(&tree, Transform::identity(), &mut pixels.as_mut());
    Ok(pixels.encode_png()?.into())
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

struct TrendPoint {
    downloads: [f64; DOWNLOAD_SERIES.len()],
    new_chats: [f64; CHAT_SERIES.len()],
}

fn series(data: &TrendsData) -> Option<(&[TrendDay], Vec<TrendPoint>)> {
    let start = data.warmup_days;
    let average = usize::from(AVERAGE_DAYS);
    let visible = data.days.get(start..).filter(|days| days.len() >= 2)?;
    let points = (start..data.days.len()).map(|index| {
        let end = index + 1;
        let window = &data.days[end.saturating_sub(average)..end];
        TrendPoint {
            downloads: DOWNLOAD_SERIES.map(|(kind, _, _)| {
                average_count(window, |day| {
                    kind.map_or_else(|| day.downloads.total(), |kind| day.downloads.get(kind))
                })
            }),
            new_chats: CHAT_SERIES.map(|(kind, _, _)| average_count(window, |day| day.new_chats.get(kind))),
        }
    });
    Some((visible, points.collect()))
}

#[allow(clippy::cast_precision_loss)]
fn average_count(window: &[TrendDay], count_for: impl Fn(&TrendDay) -> i64) -> f64 {
    let count = u8::try_from(window.len()).expect("Averages use up to seven days");
    window.iter().map(count_for).sum::<i64>() as f64 / f64::from(count)
}

#[cfg(test)]
mod tests {
    use super::{render, series, TrendDay, TrendsData, AVERAGE_DAYS};
    use crate::{
        entities::{DownloadedMediaByDomainCount, MediaCountsByType},
        locale::Locale,
        services::stats_trends::ChatCounts,
        value_objects::MediaType,
    };
    use time::{Duration, OffsetDateTime};

    fn downloads(video: i64, audio: i64, photo: i64) -> MediaCountsByType {
        let mut counts = MediaCountsByType::default();
        counts.set(MediaType::Video, video);
        counts.set(MediaType::Audio, audio);
        counts.set(MediaType::Photo, photo);
        counts
    }

    #[test]
    fn ranges_average_new_chats_with_warmup_and_zero_days() {
        let today = OffsetDateTime::UNIX_EPOCH.date() + Duration::days(20_000);
        for period in [30_u8, 60, 90] {
            let history_days = i64::from(period) + i64::from(AVERAGE_DAYS) - 1;
            let data = TrendsData {
                warmup_days: usize::from(AVERAGE_DAYS - 1),
                top_domains: Vec::new(),
                days: (-history_days..0)
                    .map(|offset| TrendDay {
                        date: today + Duration::days(offset),
                        downloads: if offset == -i64::from(period) - 1 {
                            downloads(7, 14, 21)
                        } else {
                            downloads(if offset >= -8 { 100 + offset } else { 0 }, 0, 0)
                        },
                        new_chats: if offset == -i64::from(period) - 1 {
                            ChatCounts([7, 14, 21])
                        } else {
                            ChatCounts::default()
                        },
                    })
                    .collect(),
            };
            let (days, points) = series(&data).unwrap();
            assert_eq!(days.len(), usize::from(period));
            assert_eq!(days[0].date, today - Duration::days(i64::from(period)));
            assert_eq!(points.len(), usize::from(period));
            let first_download = usize::from(period) - 8;
            for (actual, expected) in points[0].downloads.into_iter().zip([6.0, 1.0, 2.0, 3.0]) {
                assert!((actual - expected).abs() < f64::EPSILON);
            }
            assert!(points[first_download - 1].downloads[0].abs() < f64::EPSILON);
            assert!((points[first_download].downloads[0] - 92.0 / 7.0).abs() < f64::EPSILON);
            assert!((points[first_download + 7].downloads[0] - 96.0).abs() < f64::EPSILON);
            for (actual, expected) in points[0].new_chats.into_iter().zip([1.0, 2.0, 3.0]) {
                assert!((actual - expected).abs() < f64::EPSILON);
            }
            assert!(points[6].new_chats.iter().all(|count| count.abs() < f64::EPSILON));
            for slide in render(&data, Locale::En).unwrap() {
                assert!(slide.starts_with(b"\x89PNG\r\n\x1a\n"));
            }
        }
    }

    #[test]
    fn all_time_renders_the_full_range_and_averages_the_available_days() {
        let start = OffsetDateTime::UNIX_EPOCH.date() + Duration::days(20_000);
        let data = TrendsData {
            warmup_days: 0,
            top_domains: vec![DownloadedMediaByDomainCount {
                domain: "media.example.test".into(),
                count: 181,
            }],
            days: (0..730)
                .map(|offset| TrendDay {
                    date: start + Duration::days(offset),
                    downloads: downloads(offset * 2, 0, 0),
                    new_chats: ChatCounts([offset * 2, 0, 0]),
                })
                .collect(),
        };
        let (days, points) = series(&data).unwrap();
        assert_eq!(days.first().unwrap().date, start);
        assert_eq!(points.len(), 730);
        assert!(points[0].downloads[0].abs() < f64::EPSILON);
        assert!((points[1].downloads[0] - 1.0).abs() < f64::EPSILON);
        assert!((points[1].new_chats[0] - 1.0).abs() < f64::EPSILON);
        for slide in render(&data, Locale::En).unwrap() {
            assert!(slide.starts_with(b"\x89PNG\r\n\x1a\n"));
        }
    }
}
