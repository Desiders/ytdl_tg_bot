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

use super::{ChartError, CHATS, DELIVERIES, FONT};
use crate::locale::Locale;

const TEXT_INSET: i32 = 58;
const DETAIL: RGBColor = RGBColor(70, 87, 105);

pub(super) fn draw(drawing: &DrawingArea<SVGBackend<'_>, Shift>, locale: Locale, shows_deliveries: bool) -> Result<(), ChartError> {
    let (font, align) = match locale {
        Locale::Ar | Locale::Fa => ("Noto Sans Arabic", HPos::Right),
        Locale::Hi => (headless_fonts::DEVANAGARI, HPos::Left),
        _ => (FONT, HPos::Left),
    };
    let width = i32::try_from(drawing.dim_in_pixel().0)?;
    let mirror = |x| if matches!(align, HPos::Right) { width - x } else { x };
    let position = Pos::new(align, VPos::Center);
    let x = mirror(TEXT_INSET);
    let locale = locale.as_str();
    let chats_y = if shows_deliveries { 92 } else { 60 };
    for (label, y, color) in [
        (t!("stats.trends_downloads_line", locale = locale), 28, DELIVERIES),
        (t!("stats.trends_chats_line", locale = locale), chats_y, CHATS),
    ] {
        drawing.draw(&PathElement::new([(mirror(22), y), (mirror(47), y)], color.stroke_width(4)))?;
        drawing.draw_text(&label, &(font, 30).into_font().color(&color).pos(position), (x, y))?;
    }
    if shows_deliveries {
        let detail = t!("stats.trends_downloads_average", locale = locale);
        drawing.draw_text(&detail, &(font, 25).into_font().color(&DETAIL).pos(position), (x, 58))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use plotters::{backend::SVGBackend, drawing::IntoDrawingArea as _};
    use resvg::usvg::Node;

    use super::{draw, TEXT_INSET};
    use crate::{
        locale::Locale,
        services::stats_trends::chart::{parse_svg, SIZE},
    };

    #[test]
    fn both_legend_states_render_in_all_locales() {
        for locale in Locale::ALL {
            for shows_deliveries in [true, false] {
                let mut svg = String::new();
                {
                    let drawing = SVGBackend::with_string(&mut svg, SIZE).into_drawing_area();
                    draw(&drawing, locale, shows_deliveries).unwrap();
                    drawing.present().unwrap();
                }
                let tree = parse_svg(&svg).unwrap();
                let labels = tree.root().children().iter().filter_map(|node| match node {
                    Node::Text(label) => Some(label),
                    _ => None,
                });
                let expected_labels = if shows_deliveries { 3 } else { 2 };
                assert_eq!(labels.clone().count(), expected_labels, "Unexpected legend text for {locale:?}");
                for label in labels {
                    let bounds = label.bounding_box();
                    let inset = f64::from(TEXT_INSET) - 1.0;
                    assert!(
                        f64::from(bounds.left()) >= inset && f64::from(bounds.right()) <= f64::from(SIZE.0) - inset,
                        "Legend text crosses its margins for {locale:?}: {bounds:?}"
                    );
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
}
