use plotters::{
    backend::SVGBackend,
    coord::Shift,
    drawing::DrawingArea,
    element::PathElement,
    style::{
        text_anchor::{HPos, Pos, VPos},
        Color as _, IntoFont as _, RGBColor,
    },
};
use rust_i18n::t;

use super::{ChartError, CHAT_SERIES, DOWNLOADS, FONT};
use crate::locale::Locale;

const TEXT_INSET: i32 = 58;
const DETAIL: RGBColor = RGBColor(70, 87, 105);

pub(super) fn draw(drawing: &DrawingArea<SVGBackend<'_>, Shift>, locale: Locale) -> Result<(), ChartError> {
    let (font, align) = match locale {
        Locale::Ar | Locale::Fa => ("Noto Sans Arabic", HPos::Right),
        Locale::Hi => (headless_fonts::DEVANAGARI, HPos::Left),
        _ => (FONT, HPos::Left),
    };
    let width = i32::try_from(drawing.dim_in_pixel().0)?;
    let mirror = |x| if matches!(align, HPos::Right) { width - x } else { x };
    let position = Pos::new(align, VPos::Center);
    let locale = locale.as_str();
    let draw_key = |label: &str, x, y, size, color: RGBColor| {
        drawing.draw(&PathElement::new([(mirror(x + 22), y), (mirror(x + 47), y)], color.stroke_width(4)))?;
        drawing.draw_text(
            label,
            &(font, size).into_font().color(&color).pos(position),
            (mirror(x + TEXT_INSET), y),
        )
    };
    draw_key(&t!("stats.trends_downloads_line", locale = locale), 0, 28, 30, DOWNLOADS)?;
    let detail = t!("stats.trends_average", locale = locale);
    let heading = t!("stats.trends_chats_line", locale = locale);
    drawing.draw_text(
        &detail,
        &(font, 25).into_font().color(&DETAIL).pos(position),
        (mirror(TEXT_INSET), 58),
    )?;
    drawing.draw_text(&heading, &(font, 26).into_font().color(&DETAIL).pos(position), (mirror(22), 90))?;
    let column = width / 3;
    for (row, entries) in CHAT_SERIES.chunks(3).enumerate() {
        let y = 124 + i32::try_from(row)? * 33;
        for (x, &(_, color, key)) in [0, column, 2 * column].into_iter().zip(entries) {
            draw_key(&t!(key, locale = locale), x, y, 23, color)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use plotters::{backend::SVGBackend, drawing::IntoDrawingArea as _};
    use resvg::usvg::Node;

    use super::{draw, CHAT_SERIES, TEXT_INSET};
    use crate::{
        locale::Locale,
        services::stats_trends::chart::{parse_svg, SIZE},
    };

    #[test]
    fn legend_renders_in_all_locales() {
        for locale in Locale::ALL {
            let mut svg = String::new();
            {
                let drawing = SVGBackend::with_string(&mut svg, SIZE).into_drawing_area();
                draw(&drawing, locale).unwrap();
                drawing.present().unwrap();
            }
            let tree = parse_svg(&svg).unwrap();
            let labels = tree.root().children().iter().filter_map(|node| match node {
                Node::Text(label) => Some(label),
                _ => None,
            });
            assert_eq!(
                labels.clone().count(),
                3 + CHAT_SERIES.len(),
                "Unexpected legend text for {locale:?}"
            );
            for (index, label) in labels.enumerate() {
                let bounds = label.bounding_box();
                let inset = if index == 2 { 21.0 } else { f64::from(TEXT_INSET) - 1.0 };
                assert!(
                    f64::from(bounds.left()) >= inset && f64::from(bounds.right()) <= f64::from(SIZE.0) - inset,
                    "Legend text crosses its margins for {locale:?}: {bounds:?}"
                );
                if index >= 3 {
                    assert!(
                        f64::from(bounds.width()) <= f64::from(SIZE.0 / 3) - inset,
                        "Chat label crosses its column for {locale:?}: {bounds:?}"
                    );
                }
                assert!(!label.flattened().children().is_empty(), "Missing glyph paths for {locale:?}");
                assert!(
                    label
                        .layouted()
                        .iter()
                        .flat_map(|span| &span.positioned_glyphs)
                        .all(|glyph| glyph.id.0 != 0),
                    "Missing glyph for {locale:?}"
                );
            }
        }
    }
}
