use std::io;

use ab_glyph::{point, Font, FontRef, GlyphId};
use plotters::{coord::Shift, prelude::*};
use rust_i18n::t;
use rustybuzz::{Face, UnicodeBuffer};

use super::{ChartError, CHATS, DELIVERIES, OPEN_SANS, SIZE};
use crate::locale::Locale;

const ARABIC: &[u8] = include_bytes!("../../../../assets/stats/noto-sans-arabic-chart.ttf");
const DEVANAGARI: &[u8] = include_bytes!("../../../../assets/stats/noto-sans-devanagari-chart.ttf");
const TEXT_INSET: i32 = 58;
const DETAIL: RGBColor = RGBColor(70, 87, 105);

pub(super) fn draw(drawing: &DrawingArea<BitMapBackend<'_>, Shift>, locale: Locale, shows_deliveries: bool) -> Result<(), ChartError> {
    let rtl = matches!(locale, Locale::Ar | Locale::Fa);
    let font_data = match locale {
        Locale::Ar | Locale::Fa => ARABIC,
        Locale::Hi => DEVANAGARI,
        _ => OPEN_SANS,
    };
    let font = LegendFont {
        face: Face::from_slice(font_data, 0).ok_or_else(|| io::Error::other("Invalid chart legend font"))?,
        outlines: FontRef::try_from_slice(font_data)?,
    };
    let width = i32::try_from(SIZE.0)?;
    let mirror = |x| if rtl { width - x } else { x };
    let x = mirror(TEXT_INSET);
    let locale = locale.as_str();
    let detail = if shows_deliveries {
        t!("stats.trends_downloads_average", locale = locale)
    } else {
        t!("stats.trends_pending", locale = locale)
    };
    for (label, y, color) in [
        (t!("stats.trends_downloads_line", locale = locale), 36, DELIVERIES),
        (t!("stats.trends_chats_line", locale = locale), 100, CHATS),
    ] {
        drawing.draw(&PathElement::new([(mirror(22), y - 9), (mirror(47), y - 9)], color.stroke_width(4)))?;
        font.draw_label(drawing, &label, (x, y), 25.0, color)?;
    }
    font.draw_label(drawing, &detail, (x, 65), 23.0, DETAIL)
}

struct LegendFont<'a> {
    face: Face<'a>,
    outlines: FontRef<'a>,
}

impl LegendFont<'_> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_precision_loss)]
    fn draw_label(
        &self,
        drawing: &DrawingArea<BitMapBackend<'_>, Shift>,
        label: &str,
        (x, baseline): (i32, i32),
        size: f32,
        color: RGBColor,
    ) -> Result<(), ChartError> {
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(label);
        buffer.guess_segment_properties();
        let rtl = buffer.direction() == rustybuzz::Direction::RightToLeft;
        let shaped = rustybuzz::shape(&self.face, &[], buffer);
        let positions = shaped.glyph_positions();
        let advance = positions.iter().map(|position| position.x_advance).sum::<i32>() as f32;
        let available = SIZE.0 as f32 - 2.0 * TEXT_INSET as f32;
        let scale = (size / self.face.units_per_em() as f32).min(available / advance.max(1.0));
        let height = (self.outlines.ascent_unscaled() - self.outlines.descent_unscaled()) * scale;
        let mut cursor = if rtl { x as f32 - advance * scale } else { x as f32 };
        for (glyph, position) in shaped.glyph_infos().iter().zip(positions) {
            if glyph.glyph_id == 0 {
                return Err(io::Error::other("Missing chart legend glyph").into());
            }
            let origin = point(
                cursor + position.x_offset as f32 * scale,
                baseline as f32 - position.y_offset as f32 * scale,
            );
            let glyph = GlyphId(glyph.glyph_id as u16).with_scale_and_position(height, origin);
            if let Some(outline) = self.outlines.outline_glyph(glyph) {
                let min = outline.px_bounds().min;
                let mut result = Ok(());
                outline.draw(|x, y, alpha| {
                    if result.is_ok() {
                        result = drawing.draw_pixel((min.x as i32 + x as i32, min.y as i32 + y as i32), &color.mix(f64::from(alpha)));
                    }
                });
                result?;
            }
            cursor += position.x_advance as f32 * scale;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_legend_states_render_in_all_locales() {
        let mut pixels = vec![255; (SIZE.0 * SIZE.1 * 3) as usize];
        let drawing = BitMapBackend::with_buffer(&mut pixels, SIZE).into_drawing_area();
        for locale in Locale::ALL {
            for shows_deliveries in [true, false] {
                drawing.fill(&WHITE).unwrap();
                draw(&drawing, locale, shows_deliveries).unwrap_or_else(|error| panic!("Legend for {locale:?}: {error}"));
            }
        }
    }
}
