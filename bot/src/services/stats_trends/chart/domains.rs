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

    let left = 22;
    let right = i32::try_from(drawing.dim_in_pixel().0)? - left;
    let max_count = domains.iter().map(|domain| domain.count).max().unwrap_or(1).max(1);
    let style = (FONT, 25).into_font().color(&RGBColor(70, 87, 105));
    let domain_style = style.clone().pos(Pos::new(HPos::Left, VPos::Center));
    let count_style = style.pos(Pos::new(HPos::Right, VPos::Center));
    for (index, domain) in domains.iter().enumerate() {
        let y = 106 + i32::try_from(index)? * 66;
        let mut chars = domain.domain.chars();
        let mut label: String = chars.by_ref().take(26).collect();
        if chars.next().is_some() {
            label.push('…');
        }
        drawing.draw_text(&label, &domain_style, (left, y))?;
        drawing.draw_text(&domain.count.to_string(), &count_style, (right, y))?;
        let width = i32::try_from(i128::from(right - left) * i128::from(domain.count) / i128::from(max_count))?.max(1);
        drawing.draw(&Rectangle::new([(left, y + 22), (right, y + 34)], GRID.filled()))?;
        drawing.draw(&Rectangle::new([(left, y + 22), (left + width, y + 34)], DOWNLOADS.filled()))?;
    }
    Ok(())
}
