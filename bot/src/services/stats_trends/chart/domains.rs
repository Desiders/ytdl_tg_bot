use plotters::{
    backend::SVGBackend,
    coord::Shift,
    drawing::DrawingArea,
    element::Rectangle,
    style::{
        text_anchor::{HPos, Pos, VPos},
        Color as _, IntoFont as _, RGBColor,
    },
};
use rust_i18n::t;

use super::{legend, ChartError, DOWNLOADS, FONT, GRID};
use crate::{entities::DownloadedMediaByDomainCount, locale::Locale};

const ROWS_PER_COLUMN: usize = 10;
const MARGIN: i32 = 22;
const COLUMN_GAP: i32 = 24;

pub(super) fn draw(
    drawing: &DrawingArea<SVGBackend<'_>, Shift>,
    domains: &[DownloadedMediaByDomainCount],
    dates: &str,
    locale: Locale,
) -> Result<(), ChartError> {
    if domains.is_empty() {
        let empty = t!("stats.trends_domains_empty", locale = locale.as_str());
        return legend::draw(drawing, locale, "stats.trends_domains", &empty, &[]);
    }
    legend::draw(drawing, locale, "stats.trends_domains", dates, &[])?;

    let columns = i32::try_from(domains.len().div_ceil(ROWS_PER_COLUMN))?;
    let rows = i32::try_from(domains.len().min(ROWS_PER_COLUMN))?;
    let width = i32::try_from(drawing.dim_in_pixel().0)?;
    let column_width = (width - 2 * MARGIN - (columns - 1) * COLUMN_GAP) / columns;
    let row_height = (330 / rows).min(66);
    let max_count = domains.iter().map(|domain| domain.count).max().unwrap_or(1).max(1);
    let style = (FONT, 23).into_font().color(&RGBColor(70, 87, 105));
    let domain_style = style.clone().pos(Pos::new(HPos::Left, VPos::Center));
    let count_style = style.pos(Pos::new(HPos::Right, VPos::Center));
    for (index, domain) in domains.iter().enumerate() {
        let column = i32::try_from(index / ROWS_PER_COLUMN)?;
        let row = i32::try_from(index % ROWS_PER_COLUMN)?;
        let left = MARGIN + column * (column_width + COLUMN_GAP);
        let right = left + column_width;
        let y = 101 + row * row_height;
        let count = domain.count.to_string();
        let count_width = drawing.estimate_text_size(&count, &count_style)?.0;
        let label_width = u32::try_from(column_width)?.saturating_sub(count_width + 16);
        let mut label = format!("{}. {}", index + 1, domain.domain);
        if drawing.estimate_text_size(&label, &domain_style)?.0 > label_width {
            let ellipsis_width = drawing.estimate_text_size("…", &domain_style)?.0;
            let prefix_width = label_width.saturating_sub(ellipsis_width);
            while drawing.estimate_text_size(&label, &domain_style)?.0 > prefix_width {
                let _ = label.pop();
            }
            label.push('…');
        }
        drawing.draw_text(&label, &domain_style, (left, y))?;
        drawing.draw_text(&count, &count_style, (right, y))?;
        let bar_width = i32::try_from(i128::from(column_width) * i128::from(domain.count) / i128::from(max_count))?.max(1);
        drawing.draw(&Rectangle::new([(left, y + 14), (right, y + 22)], GRID.filled()))?;
        drawing.draw(&Rectangle::new([(left, y + 14), (left + bar_width, y + 22)], DOWNLOADS.filled()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use plotters::{backend::SVGBackend, drawing::IntoDrawingArea as _};
    use resvg::usvg::Node;

    use super::{draw, DownloadedMediaByDomainCount, Locale};
    use crate::services::stats_trends::chart::{parse_svg, SIZE};

    #[test]
    fn twenty_domains_fit_in_two_ranked_columns() {
        let domains: Vec<_> = (1..=20)
            .map(|rank| DownloadedMediaByDomainCount {
                domain: format!("domain-{rank}.long-subdomain.example.test"),
                count: 100_000 - (rank * 10),
            })
            .collect();
        let mut svg = String::new();
        {
            let drawing = SVGBackend::with_string(&mut svg, SIZE).into_drawing_area();
            draw(&drawing, &domains, "2026-01-01 – 2026-01-30 UTC", Locale::En).unwrap();
            drawing.present().unwrap();
        }
        let tree = parse_svg(&svg).unwrap();
        let labels: Vec<_> = tree
            .root()
            .children()
            .iter()
            .filter_map(|node| match node {
                Node::Text(label) => Some(label.bounding_box()),
                _ => None,
            })
            .skip(2)
            .collect();
        assert_eq!(labels.len(), 40);
        assert!(labels[20].left() > labels[19].right());
        for pair in labels.chunks_exact(2) {
            assert!(pair[0].right() < pair[1].left());
            assert!(f64::from(pair[0].bottom()) < f64::from(SIZE.1));
        }
    }
}
