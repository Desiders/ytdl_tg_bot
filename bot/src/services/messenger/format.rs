use std::{cmp::Reverse, fmt::Write as _};

use rust_i18n::t;
use telers::callback_data::CallbackData as _;

use crate::{
    entities::{CachedMedia, CachedMediaFormat},
    locale::Locale,
    services::messenger::{Button, ButtonAction, RichBlock},
    value_objects::{
        format::{Action, Choice, SelectFormat},
        MediaType,
    },
};

// Limit the number of options in a page so both sections fit Telegram's rich message limits.
const VIDEO_PAGE_SIZE: usize = 16;
const AUDIO_PAGE_SIZE: usize = 8;
const FORMAT_LABEL_LEN: usize = 96;

pub fn render(media: &CachedMedia, page: Option<u16>, selected: Option<Choice>, locale: Locale) -> Vec<RichBlock> {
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
    let chosen_page = if let Some(Choice::Format(id)) = selected {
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
    let selected = selected.filter(|choice| match *choice {
        Choice::BestVideo => !video.is_empty(),
        Choice::BestAudio => !audio.is_empty(),
        Choice::Format(id) => video_page.iter().any(|(_, entry)| entry.id == id) || audio_page.iter().any(|entry| entry.id == id),
    });

    let locale = locale.as_str();
    let title = media.title.as_ref().map(|title| title.chars().take(512).collect::<String>());
    let mut blocks = vec![];
    if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
        blocks.push(RichBlock::Heading(title));
    }
    blocks.push(RichBlock::Paragraph(t!("format.choose_format", locale = locale).into_owned()));

    let best = t!("format.best", locale = locale);
    if !video.is_empty() {
        blocks.push(RichBlock::Heading(t!("format.video", locale = locale).into_owned()));
        blocks.push(choice(best.to_string(), Choice::BestVideo, selected));
        for group in video_page.chunk_by(|(first, _), (second, _)| first == second) {
            let ((width, height), _) = group[0];
            blocks.push(RichBlock::Details {
                summary: format!("{width}×{height}"),
                is_open: group.iter().any(|(_, entry)| selected == Some(Choice::Format(entry.id))),
                blocks: format_choices(group.iter().map(|(_, entry)| *entry), selected),
            });
        }
    }
    if !audio.is_empty() {
        blocks.push(RichBlock::Heading(t!("format.audio", locale = locale).into_owned()));
        blocks.push(RichBlock::Paragraph(t!("format.audio_output", locale = locale).into_owned()));
        blocks.push(choice(best.into_owned(), Choice::BestAudio, selected));
        blocks.extend(format_choices(audio_page.iter().copied(), selected));
    }

    blocks.extend(controls(page, last_page, selected, locale));
    blocks
}

fn controls(page: u16, last_page: u16, selected: Option<Choice>, locale: &str) -> Vec<RichBlock> {
    let mut pages = vec![];
    if page > 0 {
        pages.push(button(t!("format.previous", locale = locale).into_owned(), Action::Page(page - 1)));
    }
    if page < last_page {
        pages.push(button(t!("format.next", locale = locale).into_owned(), Action::Page(page + 1)));
    }
    let mut blocks = vec![];
    if !pages.is_empty() {
        blocks.push(RichBlock::Buttons(pages));
    }
    if let Some(choice) = selected {
        blocks.push(RichBlock::Buttons(vec![button(
            t!("format.confirm", locale = locale).into_owned(),
            Action::Confirm(choice),
        )]));
    }
    blocks
}

fn format_choices<'a>(entries: impl Iterator<Item = &'a CachedMediaFormat>, selected: Option<Choice>) -> Vec<RichBlock> {
    let labels = entries.map(|entry| (entry, format_label(entry))).collect::<Vec<_>>();
    labels
        .iter()
        .map(|(entry, label)| {
            let text = if labels
                .iter()
                .any(|(other, other_label)| other.id != entry.id && other_label == label)
            {
                let id = &entry.format.format_id;
                let suffix = if id.chars().count() <= FORMAT_LABEL_LEN / 2 {
                    format!(" · #{id}")
                } else {
                    format!(" · №{}", entry.id)
                };
                let prefix: String = label.chars().take(FORMAT_LABEL_LEN - suffix.chars().count()).collect();
                format!("{prefix}{suffix}")
            } else {
                label.clone()
            };
            choice(text, Choice::Format(entry.id), selected)
        })
        .collect()
}

fn format_label(entry: &CachedMediaFormat) -> String {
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
    label.chars().take(FORMAT_LABEL_LEN).collect()
}

fn choice(text: String, choice: Choice, selected: Option<Choice>) -> RichBlock {
    RichBlock::Choice {
        button: button(text, Action::Choose(choice)),
        selected: selected == Some(choice),
    }
}

fn button(text: String, action: Action) -> Button {
    Button {
        text,
        action: ButtonAction::Callback(SelectFormat { action }.pack().unwrap()),
    }
}
