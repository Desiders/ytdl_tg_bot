use std::{cmp::Reverse, fmt::Write as _};

use rust_i18n::t;
use telers::callback_data::CallbackData as _;

use crate::{
    entities::{CachedMedia, CachedMediaFormat},
    locale::Locale,
    services::messenger::{Button, ButtonAction, ButtonStyle, MenuMessage, RichBlock},
    value_objects::{
        format::{Action, Choice, SelectFormat, SetVideoPreference, VideoPreferenceAction, View, VIDEO_HEIGHTS},
        menu::{OpenScreen, Screen},
        video_preferences::{VideoCodec, VideoContainer, VideoPreferences},
        MediaType,
    },
};

// Leave room for navigation arrows and keep labels readable on narrow clients.
const RESOLUTIONS_PER_ROW: usize = 3;
// Limit the number of options per page to fit Telegram's rich message limits.
const VIDEO_PAGE_SIZE: usize = 16;
const AUDIO_PAGE_SIZE: usize = 8;
const FORMAT_LABEL_LEN: usize = 96;

const VIDEO_TAB: View = View::Video {
    resolution: None,
    page: 0,
    collapsed: false,
};
const AUDIO_TAB: View = View::Audio { page: 0 };

type Resolution = (i64, i64);

pub fn render_preferences(preferences: VideoPreferences, locale: Locale, back_to: Screen) -> Vec<RichBlock> {
    let locale = locale.as_str();
    let automatic = t!("format.preferences.automatic", locale = locale);
    let mut blocks = vec![
        RichBlock::Heading(t!("format.preferences.title", locale = locale).into_owned()),
        RichBlock::Paragraph(t!("format.preferences.description", locale = locale).into_owned()),
        RichBlock::Paragraph(t!("format.preferences.resolution", locale = locale).into_owned()),
    ];
    blocks.extend(preference_rows(
        &t!("format.preferences.automatic_resolution", locale = locale),
        &VIDEO_HEIGHTS.map(|height| (height, format!("{height}p"))),
        preferences.max_height,
        VideoPreferenceAction::MaxHeight,
    ));
    blocks.push(RichBlock::Paragraph(t!("format.preferences.codec", locale = locale).into_owned()));
    blocks.extend(preference_rows(
        automatic.as_ref(),
        &[
            (VideoCodec::H264, "H.264"),
            (VideoCodec::Vp9, "VP9"),
            (VideoCodec::Av1, "AV1"),
            (VideoCodec::Hevc, "H.265"),
        ],
        preferences.codec,
        VideoPreferenceAction::Codec,
    ));
    blocks.push(RichBlock::Paragraph(
        t!("format.preferences.container", locale = locale).into_owned(),
    ));
    blocks.extend(preference_rows(
        automatic.as_ref(),
        &[
            (VideoContainer::Mp4, "MP4"),
            (VideoContainer::Webm, "WebM"),
            (VideoContainer::Mov, "MOV"),
            (VideoContainer::Mkv, "MKV"),
        ],
        preferences.container,
        VideoPreferenceAction::Container,
    ));
    blocks.push(RichBlock::StyledButtons(vec![(
        preference_button(
            t!("format.preferences.reset", locale = locale).into_owned(),
            VideoPreferenceAction::Reset,
        ),
        ButtonStyle::Danger,
    )]));
    blocks.push(RichBlock::Buttons(vec![Button {
        text: t!("menu.btn_back", locale = locale).into_owned(),
        action: ButtonAction::Callback(OpenScreen { screen: back_to }.pack().expect("Menu callback data fits the limit")),
    }]));
    blocks
}

fn preference_rows<T: Copy + PartialEq, L: AsRef<str>>(
    automatic: &str,
    choices: &[(T, L)],
    selected: Option<T>,
    action: impl Fn(Option<T>) -> VideoPreferenceAction,
) -> Vec<RichBlock> {
    let button = |value: Option<T>, label: &str| {
        let mut text = label.to_owned();
        if value == selected {
            text.insert_str(0, "▸ ");
        }
        let style = if value.is_none() {
            ButtonStyle::Success
        } else {
            ButtonStyle::Default
        };
        (preference_button(text, action(value)), style)
    };
    let mut rows = choices
        .chunks(2)
        .map(|row| {
            let buttons = row.iter().map(|(value, label)| button(Some(*value), label.as_ref())).collect();
            RichBlock::StyledButtons(buttons)
        })
        .collect::<Vec<_>>();
    rows.push(RichBlock::StyledButtons(vec![button(None, automatic)]));
    rows
}

fn preference_button(text: String, action: VideoPreferenceAction) -> Button {
    Button {
        text,
        action: ButtonAction::Callback(SetVideoPreference { action }.pack().unwrap()),
    }
}

pub fn render(media: &CachedMedia, view: View, selected: Option<Choice>, target: MenuMessage, locale: Locale) -> Vec<RichBlock> {
    let page = FormatPage::new(media, view);
    let selected = selected.filter(|choice| page.is_choice_visible(*choice));
    let locale = locale.as_str();
    let title = media.title.as_ref().map(|title| title.chars().take(512).collect::<String>());
    let mut blocks = vec![];
    if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
        blocks.push(RichBlock::Heading(title));
    }
    let prompt = match target {
        MenuMessage::ChatMessage { .. } => "format.choose_format",
        MenuMessage::EphemeralMessage { .. } => "format.group_choose_format",
    };
    blocks.push(RichBlock::Paragraph(t!(prompt, locale = locale).into_owned()));

    let tabs = page.tabs(view, locale);
    if !tabs.is_empty() {
        blocks.push(RichBlock::Buttons(tabs));
    }
    let best = t!("format.best", locale = locale).into_owned();
    match page.view {
        View::Video {
            resolution: Some(resolution),
            ..
        } => {
            blocks.push(choice(best, Choice::BestVideo, selected));
            if page.resolutions.len() > 1 || resolution != (0, 0) {
                blocks.push(RichBlock::Buttons(resolution_buttons(&page.resolutions, resolution, view)));
            }
        }
        View::Audio { .. } if page.has_audio => {
            blocks.push(RichBlock::Paragraph(t!("format.audio_output", locale = locale).into_owned()));
            blocks.push(choice(best, Choice::BestAudio, selected));
        }
        _ => {}
    }
    blocks.extend(format_choices(page.formats.iter().copied(), selected, locale));
    blocks.extend(controls(page.view, page.last_page, selected, locale));
    blocks
}

pub fn is_choice_visible(media: &CachedMedia, view: View, choice: Choice) -> bool {
    FormatPage::new(media, view).is_choice_visible(choice)
}

struct FormatPage<'a> {
    view: View,
    resolutions: Vec<Resolution>,
    has_audio: bool,
    formats: Vec<&'a CachedMediaFormat>,
    last_page: u16,
}

impl<'a> FormatPage<'a> {
    fn new(media: &'a CachedMedia, view: View) -> Self {
        let mut resolutions = media.formats.iter().filter_map(video_resolution).collect::<Vec<_>>();
        resolutions.sort_unstable_by_key(|&(width, height)| Reverse((width.saturating_mul(height), width, height)));
        resolutions.dedup();
        let has_audio = media.formats.iter().any(|entry| entry.media_type == MediaType::Audio);
        let view = match (view, resolutions.first().copied()) {
            (View::Audio { .. }, _) if has_audio => view,
            (
                View::Video {
                    resolution,
                    page,
                    collapsed,
                },
                Some(highest),
            ) => match resolution {
                Some(resolution) if resolutions.contains(&resolution) => view,
                _ => View::Video {
                    resolution: Some(highest),
                    page: if resolution.is_some() { 0 } else { page },
                    collapsed,
                },
            },
            (_, Some(resolution)) => View::Video {
                resolution: Some(resolution),
                page: 0,
                collapsed: false,
            },
            (_, None) => AUDIO_TAB,
        };
        let (formats, page, page_size) = match view {
            View::Video { collapsed: true, .. } => (vec![], 0, VIDEO_PAGE_SIZE),
            View::Video { resolution, page, .. } => (
                media
                    .formats
                    .iter()
                    .filter(|entry| video_resolution(entry) == resolution)
                    .collect::<Vec<_>>(),
                page,
                VIDEO_PAGE_SIZE,
            ),
            View::Audio { page } => (
                media
                    .formats
                    .iter()
                    .filter(|entry| entry.media_type == MediaType::Audio)
                    .collect::<Vec<_>>(),
                page,
                AUDIO_PAGE_SIZE,
            ),
        };
        let last_page = u16::try_from(formats.len().saturating_sub(1) / page_size).unwrap_or(u16::MAX);
        let page = page.min(last_page);
        let formats = formats.into_iter().skip(usize::from(page) * page_size).take(page_size).collect();
        Self {
            view: with_page(view, page),
            resolutions,
            has_audio,
            formats,
            last_page,
        }
    }

    fn is_choice_visible(&self, choice: Choice) -> bool {
        match choice {
            Choice::BestVideo => matches!(self.view, View::Video { .. }) && !self.resolutions.is_empty(),
            Choice::BestAudio => matches!(self.view, View::Audio { .. }) && self.has_audio,
            Choice::Format(id) => self.formats.iter().any(|entry| entry.id == id),
        }
    }

    fn tabs(&self, view: View, locale: &str) -> Vec<Button> {
        let video_active = matches!(self.view, View::Video { .. });
        let mut tabs = vec![];
        if !self.resolutions.is_empty() {
            let video_view = if video_active { view } else { VIDEO_TAB };
            let label = t!("format.video", locale = locale).into_owned();
            tabs.push(browse_button(label, video_active, video_view));
        }
        if self.has_audio {
            let audio_view = if video_active { AUDIO_TAB } else { view };
            let label = t!("format.audio", locale = locale).into_owned();
            tabs.push(browse_button(label, !video_active, audio_view));
        }
        tabs
    }
}

fn video_resolution(entry: &CachedMediaFormat) -> Option<Resolution> {
    if entry.media_type != MediaType::Video {
        return None;
    }
    // Keep streams with missing dimensions together in the chooser, after known resolutions.
    Some((entry.format.width.unwrap_or_default(), entry.format.height.unwrap_or_default()))
}

fn resolution_buttons(resolutions: &[Resolution], selected: Resolution, view: View) -> Vec<Button> {
    let index = resolutions.iter().position(|resolution| *resolution == selected).unwrap();
    let start = index / RESOLUTIONS_PER_ROW * RESOLUTIONS_PER_ROW;
    let end = (start + RESOLUTIONS_PER_ROW).min(resolutions.len());
    let target = |resolution| View::Video {
        resolution: Some(resolution),
        page: 0,
        collapsed: false,
    };
    let (active_marker, toggle) = match view {
        View::Video {
            resolution,
            page,
            collapsed,
        } => (
            if collapsed { "▸" } else { "▾" },
            View::Video {
                resolution: resolution.map(|_| selected),
                page: if resolution.is_none_or(|resolution| resolution == selected) {
                    page
                } else {
                    0
                },
                collapsed: !collapsed,
            },
        ),
        View::Audio { .. } => (
            "▾",
            View::Video {
                resolution: Some(selected),
                page: 0,
                collapsed: true,
            },
        ),
    };
    let mut buttons = vec![];
    if start > 0 {
        buttons.push(button("‹".to_owned(), Action::Browse(target(resolutions[start - 1]))));
    }
    for &resolution in &resolutions[start..end] {
        let label = match resolution {
            (0, 0) => "?".to_owned(),
            (width, 0) => format!("{width}×?"),
            (0, height) => format!("?×{height}"),
            (width, height) => format!("{width}×{height}"),
        };
        if resolution == selected {
            buttons.push(button(format!("{active_marker} {label}"), Action::Browse(toggle)));
        } else {
            buttons.push(button(label, Action::Browse(target(resolution))));
        }
    }
    if end < resolutions.len() {
        buttons.push(button("›".to_owned(), Action::Browse(target(resolutions[end]))));
    }
    buttons
}

fn browse_button(label: String, active: bool, view: View) -> Button {
    let text = if active { format!("▸ {label}") } else { label };
    button(text, Action::Browse(view))
}

fn with_page(view: View, page: u16) -> View {
    match view {
        View::Video { resolution, collapsed, .. } => View::Video {
            resolution,
            page,
            collapsed,
        },
        View::Audio { .. } => View::Audio { page },
    }
}

fn controls(view: View, last_page: u16, selected: Option<Choice>, locale: &str) -> Vec<RichBlock> {
    let (View::Video { page, .. } | View::Audio { page }) = view;
    let mut pages = vec![];
    if page > 0 {
        pages.push(button(
            t!("format.previous", locale = locale).into_owned(),
            Action::Browse(with_page(view, page - 1)),
        ));
    }
    if page < last_page {
        pages.push(button(
            t!("format.next", locale = locale).into_owned(),
            Action::Browse(with_page(view, page + 1)),
        ));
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

fn format_choices<'a>(entries: impl Iterator<Item = &'a CachedMediaFormat>, selected: Option<Choice>, locale: &str) -> Vec<RichBlock> {
    let labels = entries.map(|entry| (entry, format_label(entry, locale))).collect::<Vec<_>>();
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

fn format_label(entry: &CachedMediaFormat, locale: &str) -> String {
    let format = &entry.format;
    let mut label = format.ext.to_uppercase();
    match entry.media_type {
        MediaType::Video => {
            if let Some(codec) = &format.vcodec {
                let _ = write!(label, " · {codec}");
                if let Some(codec) = format.acodec.as_deref().filter(|codec| *codec != "none") {
                    let _ = write!(label, " + {codec}");
                }
            }
            if let Some(fps) = format.fps {
                let _ = write!(label, " · {fps} {}", t!("units.fps", locale = locale));
            }
        }
        MediaType::Audio => {
            if let Some(codec) = &format.acodec {
                let _ = write!(label, " · {codec}");
            }
            if let Some(abr) = format.abr {
                let _ = write!(label, " · {abr:.0} {}", t!("units.kbps", locale = locale));
            }
        }
        MediaType::Photo => {}
    }
    if let Some(size) = format.filesize_approx {
        let _ = write!(label, " · ≈{} {}", size.div_ceil(1_000_000), t!("units.mb", locale = locale));
    }
    label.chars().take(FORMAT_LABEL_LEN).collect()
}

fn choice(text: String, choice: Choice, selected: Option<Choice>) -> RichBlock {
    RichBlock::Choice {
        button: button(text, Action::Choose(choice)),
        selected: selected == Some(choice),
        is_best: matches!(choice, Choice::BestVideo | Choice::BestAudio),
    }
}

fn button(text: String, action: Action) -> Button {
    Button {
        text,
        action: ButtonAction::Callback(SelectFormat { action }.pack().unwrap()),
    }
}
