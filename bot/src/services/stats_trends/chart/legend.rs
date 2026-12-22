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

use super::{ChartError, FONT};
use crate::locale::Locale;

const MARGIN: i32 = 22;
const TEXT_INSET: i32 = 58;
const DETAIL: RGBColor = RGBColor(70, 87, 105);

pub(super) fn draw(
    drawing: &DrawingArea<SVGBackend<'_>, Shift>,
    locale: Locale,
    title_key: &str,
    subtitle: &str,
    keys: &[(RGBColor, &str)],
) -> Result<(), ChartError> {
    let (font, align) = match locale {
        Locale::Ar | Locale::Fa => ("Noto Sans Arabic", HPos::Right),
        Locale::Hi => (headless_fonts::DEVANAGARI, HPos::Left),
        _ => (FONT, HPos::Left),
    };
    let width = i32::try_from(drawing.dim_in_pixel().0)?;
    let mirror = |x| if matches!(align, HPos::Right) { width - x } else { x };
    let position = Pos::new(align, VPos::Center);
    let locale = locale.as_str();
    let title = t!(title_key, locale = locale);
    drawing.draw_text(&title, &(font, 30).into_font().color(&DETAIL).pos(position), (mirror(MARGIN), 28))?;
    drawing.draw_text(subtitle, &(font, 25).into_font().color(&DETAIL).pos(position), (mirror(MARGIN), 59))?;

    let column = width / i32::try_from(keys.len().max(1))?;
    for (index, &(color, key)) in keys.iter().enumerate() {
        let x = i32::try_from(index)? * column;
        let y = 93;
        drawing.draw(&PathElement::new(
            [(mirror(x + MARGIN), y), (mirror(x + 47), y)],
            color.stroke_width(4),
        ))?;
        drawing.draw_text(
            &t!(key, locale = locale),
            &(font, 23).into_font().color(&color).pos(position),
            (mirror(x + TEXT_INSET), y),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use plotters::{backend::SVGBackend, drawing::IntoDrawingArea as _};
    use resvg::usvg::Node;
    use rust_i18n::t;

    use super::{draw, MARGIN, TEXT_INSET};
    use crate::{
        locale::Locale,
        services::stats_trends::chart::{parse_svg, CHAT_SERIES, DOWNLOAD_SERIES, SIZE},
    };

    #[test]
    fn legend_renders_in_all_locales() {
        let downloads = DOWNLOAD_SERIES.map(|(_, color, key)| (color, key));
        let chats = CHAT_SERIES.map(|(_, color, key)| (color, key));
        for locale in Locale::ALL {
            let average = t!("stats.trends_average", locale = locale.as_str());
            let empty = t!("stats.trends_domains_empty", locale = locale.as_str());
            for (title, subtitle, keys) in [
                ("stats.trends_downloads_line", average.as_ref(), downloads.as_slice()),
                ("stats.trends_chats_line", average.as_ref(), chats.as_slice()),
                ("stats.trends_domains", empty.as_ref(), &[]),
            ] {
                let mut svg = String::new();
                {
                    let drawing = SVGBackend::with_string(&mut svg, SIZE).into_drawing_area();
                    draw(&drawing, locale, title, subtitle, keys).unwrap();
                    drawing.present().unwrap();
                }
                let tree = parse_svg(&svg).unwrap();
                let labels = tree.root().children().iter().filter_map(|node| match node {
                    Node::Text(label) => Some(label),
                    _ => None,
                });
                assert_eq!(
                    labels.clone().count(),
                    2 + keys.len(),
                    "Unexpected legend text for {locale:?}, {title}"
                );
                for (index, label) in labels.enumerate() {
                    let bounds = label.bounding_box();
                    let inset = f64::from(if index < 2 { MARGIN } else { TEXT_INSET }) - 1.0;
                    assert!(
                        f64::from(bounds.left()) >= inset && f64::from(bounds.right()) <= f64::from(SIZE.0) - inset,
                        "Legend text crosses its margins for {locale:?}, {title}: {bounds:?}"
                    );
                    if index >= 2 {
                        let column = SIZE.0 / u32::try_from(keys.len()).unwrap();
                        assert!(
                            f64::from(bounds.width()) <= f64::from(column) - inset,
                            "Legend label crosses its column for {locale:?}, {title}: {bounds:?}"
                        );
                    }
                    assert!(
                        !label.flattened().children().is_empty(),
                        "Missing glyph paths for {locale:?}, {title}"
                    );
                    assert!(
                        label
                            .layouted()
                            .iter()
                            .flat_map(|span| &span.positioned_glyphs)
                            .all(|glyph| glyph.id.0 != 0),
                        "Missing glyph for {locale:?}, {title}"
                    );
                }
            }
        }
    }
}
