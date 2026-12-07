use std::{cmp::Reverse, fmt::Write as _};

use rust_i18n::t;
use telers::callback_data::CallbackData as _;

use crate::{
    entities::{CachedMedia, CachedMediaFormat},
    locale::Locale,
    services::messenger::{Button, ButtonAction, RichBlock, RichChoice},
    value_objects::{
        format::{Action, Choice, SelectFormat},
        MediaType,
    },
};

// Each option adds a list item and a paragraph. Video can also add a details block and a list
// for every resolution. Keep both sections within Telegram's rich message size limits.
const VIDEO_PAGE_SIZE: usize = 16;
const AUDIO_PAGE_SIZE: usize = 8;

pub(super) fn render(media: &CachedMedia, session: &str, page: Option<u16>, checked: Option<Choice>, locale: Locale) -> Vec<RichBlock> {
    let mut video = media
        .formats
        .iter()
        .filter_map(|entry| match (entry.media_type, entry.format.width, entry.format.height) {
            (MediaType::Video, Some(width), Some(height)) => Some(((width, height), entry)),
            _ => None,
        })
        .collect::<Vec<_>>();
    video.sort_by_key(|&((width, height), _)| Reverse((width.saturating_mul(height), width, height)));
    let audio = media
        .formats
        .iter()
        .filter(|entry| entry.media_type == MediaType::Audio)
        .collect::<Vec<_>>();

    let last_page = video
        .len()
        .div_ceil(VIDEO_PAGE_SIZE)
        .max(audio.len().div_ceil(AUDIO_PAGE_SIZE))
        .saturating_sub(1);
    let last_page = u16::try_from(last_page).unwrap_or(u16::MAX);
    let chosen_page = if let Some(Choice::Format(id)) = checked {
        video
            .iter()
            .position(|(_, entry)| entry.id == id)
            .map(|index| index / VIDEO_PAGE_SIZE)
            .or_else(|| audio.iter().position(|entry| entry.id == id).map(|index| index / AUDIO_PAGE_SIZE))
    } else {
        None
    };
    let page = page
        .or_else(|| chosen_page.and_then(|index| u16::try_from(index).ok()))
        .unwrap_or_default()
        .min(last_page);
    let video_page = video.chunks(VIDEO_PAGE_SIZE).nth(usize::from(page)).unwrap_or_default();
    let audio_page = audio.chunks(AUDIO_PAGE_SIZE).nth(usize::from(page)).unwrap_or_default();
    let checked = checked.filter(|choice| match *choice {
        Choice::BestVideo => !video.is_empty(),
        Choice::BestAudio => !audio.is_empty(),
        Choice::Format(id) => video_page.iter().any(|(_, entry)| entry.id == id) || audio_page.iter().any(|entry| entry.id == id),
    });

    let locale = locale.as_str();
    let title: String = media.title.chars().take(512).collect();
    let mut blocks = vec![];
    if !title.trim().is_empty() {
        blocks.push(RichBlock::Heading(title));
    }
    blocks.push(RichBlock::Paragraph(t!("format.choose_format", locale = locale).into_owned()));

    let best = t!("format.best", locale = locale);
    if !video.is_empty() {
        blocks.push(RichBlock::Heading(t!("format.video", locale = locale).into_owned()));
        blocks.push(RichBlock::Choices(vec![choice(
            best.to_string(),
            session,
            Choice::BestVideo,
            checked,
        )]));
        for group in video_page.chunk_by(|(first, _), (second, _)| first == second) {
            let ((width, height), _) = group[0];
            let variants = group
                .iter()
                .map(|(_, entry)| format_choice(entry, session, checked))
                .collect::<Vec<_>>();
            blocks.push(RichBlock::Details {
                summary: format!("{width}×{height}"),
                is_open: variants.iter().any(|variant| variant.checked),
                blocks: vec![RichBlock::Choices(variants)],
            });
        }
    }
    if !audio.is_empty() {
        blocks.push(RichBlock::Heading(t!("format.audio", locale = locale).into_owned()));
        blocks.push(RichBlock::Paragraph(t!("format.audio_output", locale = locale).into_owned()));
        let mut variants = vec![choice(best.into_owned(), session, Choice::BestAudio, checked)];
        variants.extend(audio_page.iter().map(|entry| format_choice(entry, session, checked)));
        blocks.push(RichBlock::Choices(variants));
    }

    blocks.extend(controls(session, page, last_page, checked, locale));
    blocks
}

fn controls(session: &str, page: u16, last_page: u16, checked: Option<Choice>, locale: &str) -> Vec<RichBlock> {
    let mut pages = vec![];
    if page > 0 {
        pages.push(button(
            t!("format.previous", locale = locale).into_owned(),
            session,
            Action::Page(page - 1),
        ));
    }
    if page < last_page {
        pages.push(button(
            t!("format.next", locale = locale).into_owned(),
            session,
            Action::Page(page + 1),
        ));
    }
    let mut blocks = vec![];
    if !pages.is_empty() {
        blocks.push(RichBlock::Buttons(pages));
    }
    let mut actions = vec![];
    if let Some(choice) = checked {
        actions.push(button(
            t!("format.confirm", locale = locale).into_owned(),
            session,
            Action::Confirm(choice),
        ));
    }
    actions.push(button(t!("format.cancel", locale = locale).into_owned(), session, Action::Cancel));
    blocks.push(RichBlock::Buttons(actions));
    blocks
}

fn format_choice(entry: &CachedMediaFormat, session: &str, checked: Option<Choice>) -> RichChoice {
    let format = &entry.format;
    let mut label = format.ext.to_uppercase();
    match entry.media_type {
        MediaType::Video => {
            if let Some(codec) = &format.vcodec {
                let _ = write!(label, " · {codec}");
            }
            if let Some(codec) = format.acodec.as_deref().filter(|codec| *codec != "none") {
                let _ = write!(label, " + {codec}");
            }
            if let Some(fps) = format.fps {
                let _ = write!(label, " · {fps} fps");
            }
        }
        MediaType::Audio => {
            if let Some(codec) = &format.acodec {
                let _ = write!(label, " · {codec}");
            }
            if let Some(abr) = format.abr {
                let _ = write!(label, " · {abr:.0} kbps");
            }
        }
        MediaType::Photo => {}
    }
    if let Some(size) = format.filesize_approx {
        let _ = write!(label, " · ≈{} MB", size.div_ceil(1024 * 1024));
    }
    choice(label.chars().take(96).collect(), session, Choice::Format(entry.id), checked)
}

fn choice(text: String, session: &str, choice: Choice, checked: Option<Choice>) -> RichChoice {
    RichChoice {
        button: button(text, session, Action::Choose(choice)),
        checked: checked == Some(choice),
    }
}

fn button(text: String, session: &str, action: Action) -> Button {
    Button {
        text,
        action: ButtonAction::Callback(
            SelectFormat {
                session: session.to_owned(),
                action,
            }
            .pack()
            .unwrap(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;
    use uuid::Uuid;

    use crate::entities::MediaFormat;

    use super::*;

    #[test]
    fn selecting_a_later_format_opens_its_resolution_and_confirms_that_choice() {
        let last_id = i64::try_from(VIDEO_PAGE_SIZE + 1).unwrap();
        let mut formats = (1..=last_id)
            .map(|id| CachedMediaFormat {
                id,
                media_type: MediaType::Video,
                format: MediaFormat {
                    format_id: id.to_string(),
                    format_note: None,
                    ext: "mp4".to_owned(),
                    width: Some(1920),
                    height: Some(1080),
                    fps: Some(24.0),
                    vcodec: Some("h264".to_owned()),
                    acodec: Some("aac".to_owned()),
                    abr: None,
                    aspect_ratio: None,
                    filesize_approx: None,
                },
            })
            .collect::<Vec<_>>();
        formats.push(CachedMediaFormat {
            id: last_id + 1,
            media_type: MediaType::Audio,
            format: MediaFormat {
                format_id: "audio".to_owned(),
                format_note: None,
                ext: "m4a".to_owned(),
                width: None,
                height: None,
                fps: None,
                vcodec: None,
                acodec: Some("aac".to_owned()),
                abr: Some(128.0),
                aspect_ratio: None,
                filesize_approx: None,
            },
        });
        let media = CachedMedia {
            id: Uuid::nil(),
            url: "https://source.example".to_owned(),
            audio_language: String::new(),
            max_file_size: 1_000_000,
            title: "Synthetic media".to_owned(),
            description: None,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            formats,
        };
        let session = "synthetic-session";
        let first = render(&media, session, None, None, Locale::En);
        assert_eq!(footer_actions(&first), [Action::Page(1), Action::Cancel]);
        assert!(first
            .iter()
            .any(|block| matches!(block, RichBlock::Heading(heading) if heading == "Audio")));
        assert!(first.iter().any(|block| matches!(block, RichBlock::Details { is_open: false, .. })));

        let chosen = Choice::Format(last_id);
        let selected = render(&media, session, None, Some(chosen), Locale::En);
        assert_eq!(
            footer_actions(&selected),
            [Action::Page(0), Action::Confirm(chosen), Action::Cancel]
        );
        let details = selected.iter().find_map(|block| match block {
            RichBlock::Details { blocks, is_open: true, .. } => Some(blocks),
            _ => None,
        });
        let Some([RichBlock::Choices(choices)]) = details.map(Vec::as_slice) else {
            panic!("Selected resolution has no choices");
        };
        assert_eq!(choices.len(), 1);
        assert!(choices[0].checked);
        assert_eq!(button_action(&choices[0].button), Action::Choose(chosen));
    }

    fn footer_actions(blocks: &[RichBlock]) -> Vec<Action> {
        blocks
            .iter()
            .filter_map(|block| match block {
                RichBlock::Buttons(buttons) => Some(buttons),
                _ => None,
            })
            .flatten()
            .map(button_action)
            .collect()
    }

    fn button_action(button: &Button) -> Action {
        let ButtonAction::Callback(data) = &button.action else {
            panic!("Expected a callback button");
        };
        SelectFormat::unpack(data).unwrap().action
    }
}
