pub mod preferences;

use std::{collections::HashSet, convert::Infallible, str::FromStr as _, sync::Arc, time::Duration};

use proto::downloader::{ListMediaFormatsRequest, MediaFormatCatalog};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use telers::{
    errors::HandlerError,
    utils::text::{html_expandable_blockquote, html_quote},
};
use tokio::{
    sync::Mutex,
    time::{error::Elapsed, timeout},
};
use tonic::Code;
use tracing::{error, instrument};
use url::Url;
use uuid::Uuid;

use crate::{
    database::TxManager,
    entities::{language::Language, CachedMedia, CachedMediaFormat, ChatConfig, DownloadJob, JobTarget, Params},
    errors::ErrorKind,
    handlers_utils::progress,
    interactors::{menu::Fsm, Interactor},
    locale::Locale,
    services::{
        messenger::{
            format::{is_choice_visible, render},
            AnswerCallbackRequest, EditRichMenuRequest, MessengerPort, RichBlock, TextFormat,
        },
        node_router::{list_media_formats, GetMediaInfoErrorKind, NodeRouter},
        queue::RedisJobQueue,
    },
    utils::ErrorFormatter,
    value_objects::{
        format::{Action, Choice, SelectFormat, View},
        MediaType, SelectedFormat, SelectedMedia,
    },
};

pub const FORMAT_FSM_DESTINY: &str = "format";
const SELECTION_KEY: &str = "selection";

#[derive(Serialize, Deserialize, deser::Serialize, deser::Deserialize)]
#[deser(as = deser_serde::Serde)]
struct FormatSelection {
    job: DownloadJob,
    media_id: Uuid,
    source_id: String,
    source_url: String,
    #[serde(default)]
    view: View,
    choice: Option<Choice>,
}

#[derive(Debug, thiserror::Error)]
enum LoadMediaError {
    #[error(transparent)]
    Database(#[from] ErrorKind<Infallible>),
    #[error(transparent)]
    Node(#[from] GetMediaInfoErrorKind),
    #[error(transparent)]
    Timeout(#[from] Elapsed),
}

pub struct Open<Messenger> {
    messenger: Arc<Messenger>,
    node_router: Arc<NodeRouter>,
    updates: Arc<Mutex<()>>,
    tx_manager: Arc<Box<dyn TxManager>>,
    error_formatter: Arc<ErrorFormatter>,
}

impl<Messenger> Open<Messenger> {
    #[must_use]
    pub const fn new(
        messenger: Arc<Messenger>,
        node_router: Arc<NodeRouter>,
        updates: Arc<Mutex<()>>,
        tx_manager: Arc<Box<dyn TxManager>>,
        error_formatter: Arc<ErrorFormatter>,
    ) -> Self {
        Self {
            messenger,
            node_router,
            updates,
            tx_manager,
            error_formatter,
        }
    }

    async fn load_media(&self, url: &Url, language: &Language, overwrite: bool) -> Result<Option<CachedMedia>, LoadMediaError> {
        let max_file_size = i64::try_from(self.node_router.max_file_size()).unwrap_or(i64::MAX);
        let audio_language = language.language.as_deref().unwrap_or_default();
        if !overwrite {
            if let Some(media) = self
                .tx_manager
                .media_reader()
                .get_by_url(url.as_str(), audio_language, max_file_size)
                .await?
            {
                return Ok(Some(media));
            }
        }
        let response = timeout(
            Duration::from_secs(180),
            list_media_formats(
                &self.node_router,
                url.domain(),
                ListMediaFormatsRequest {
                    url: url.to_string(),
                    audio_language: audio_language.to_owned(),
                    max_file_size: self.node_router.max_file_size(),
                },
            ),
        )
        .await?;
        let response = match response {
            Ok(response) => response,
            Err(GetMediaInfoErrorKind::Rpc(status)) if matches!(status.code(), Code::NotFound | Code::Unimplemented) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let Some(media) = cached_media(response, url, audio_language, max_file_size) else {
            return Ok(None);
        };
        let tx = self.tx_manager.begin().await.map_err(ErrorKind::from)?;
        let result = tx.media_repo().replace(media).await;
        let media = match result {
            Ok(media) => media,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err.into());
            }
        };
        tx.commit().await.map_err(ErrorKind::from)?;
        Ok(Some(media))
    }

    fn load_error_text(&self, err: LoadMediaError, url: &Url, locale: Locale) -> String {
        let title = t!("format.error", locale = locale.as_str());
        let details = match err {
            LoadMediaError::Database(err) => {
                error!(%err, "Load format catalog from database error");
                return title.into_owned();
            }
            LoadMediaError::Node(err) => self.error_formatter.format(&err).into_owned(),
            LoadMediaError::Timeout(err) => err.to_string(),
        };
        error!(err = %details, "Get format options error");

        // Reserve room for the title, link, line breaks and ellipsis in Telegram's text limit.
        let limit = 4096_usize.saturating_sub(title.len() + url.as_str().len() + 6);
        let details = details.trim();
        let start = details.len().saturating_sub(limit);
        let Some((start, _)) = details.char_indices().find(|&(index, _)| index >= start) else {
            return title.into_owned();
        };
        let ellipsis = if start > 0 { "…" } else { "" };
        let quote = html_expandable_blockquote(html_quote(format!("{ellipsis}{}", &details[start..])));
        format!("{title}\n{quote}")
    }
}

pub struct OpenInput<'a> {
    pub chat_id: i64,
    pub message_id: i64,
    pub is_private: bool,
    pub progress_message_id: Option<i64>,
    pub force_refresh: bool,
    pub url: Option<&'a Url>,
    pub params: &'a Params,
    pub chat_cfg: &'a ChatConfig,
    pub fsm: &'a Fsm,
}

impl<Messenger> Interactor<OpenInput<'_>> for &Open<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    #[instrument(skip_all)]
    async fn execute(self, input: OpenInput<'_>) -> Result<(), HandlerError> {
        let locale = input.chat_cfg.locale();
        let url = match input.url {
            Some(url) if input.is_private && !input.params.0.contains_key("items") => url,
            _ => {
                let key = if !input.is_private {
                    "format.private_only"
                } else if input.url.is_none() {
                    "format.usage"
                } else {
                    "format.single_item"
                };
                progress::new(
                    self.messenger.as_ref(),
                    &t!(key, locale = locale.as_str()),
                    input.chat_id,
                    Some(input.message_id),
                    None,
                )
                .await
                .map_err(HandlerError::new)?;
                return Ok(());
            }
        };
        let message_id = if let Some(message_id) = input.progress_message_id {
            message_id
        } else {
            progress::new(
                self.messenger.as_ref(),
                &t!("download.preparing", locale = locale.as_str()),
                input.chat_id,
                Some(input.message_id),
                None,
            )
            .await
            .map_err(HandlerError::new)?
            .message_id
        };
        let language = input
            .params
            .0
            .get("lang")
            .map_or_else(Language::default, |lang| Language::from_str(lang).unwrap());
        let media = self
            .load_media(url, &language, input.force_refresh || input.params.get_bool("overwrite"))
            .await;
        let Ok(Some(media)) = media else {
            let text = if let Err(err) = media {
                self.load_error_text(err, url, locale)
            } else {
                t!("format.unavailable", locale = locale.as_str()).into_owned()
            };
            return edit_notice(self.messenger.as_ref(), input.chat_id, message_id, &text, url).await;
        };
        let view = View::default();
        let selection = FormatSelection {
            job: DownloadJob::new(
                MediaType::Video,
                Some(url.clone()),
                input.params.clone(),
                input.chat_cfg.clone(),
                input.chat_cfg.link_is_visible,
                JobTarget::Command {
                    chat_id: input.chat_id,
                    message_id: input.message_id,
                },
            )
            .with_progress_reuse(message_id, None),
            media_id: media.id,
            source_id: media.source_id.clone(),
            source_url: media.source_url.clone(),
            view,
            choice: None,
        };
        {
            let updates = self.updates.lock().await;
            if input
                .fsm
                .get_value::<_, FormatSelection>(SELECTION_KEY)
                .await?
                .is_some_and(|active| active.job.progress_message_id.is_some_and(|id| id > message_id))
            {
                drop(updates);
                let text = t!("format.expired", locale = locale.as_str());
                return edit_notice(self.messenger.as_ref(), input.chat_id, message_id, &text, url).await;
            }
            input.fsm.set_value(SELECTION_KEY, selection).await?;
        }
        let blocks = render(&media, view, None, locale);
        self.messenger
            .edit_rich_menu(EditRichMenuRequest {
                chat_id: input.chat_id,
                message_id,
                blocks: &blocks,
            })
            .await
            .map_err(HandlerError::new)
    }
}

pub struct Select<Messenger> {
    messenger: Arc<Messenger>,
    tx_manager: Arc<Box<dyn TxManager>>,
    open: Arc<Open<Messenger>>,
    queue: Arc<RedisJobQueue>,
}

impl<Messenger> Select<Messenger> {
    #[must_use]
    pub const fn new(
        messenger: Arc<Messenger>,
        tx_manager: Arc<Box<dyn TxManager>>,
        open: Arc<Open<Messenger>>,
        queue: Arc<RedisJobQueue>,
    ) -> Self {
        Self {
            messenger,
            tx_manager,
            open,
            queue,
        }
    }
}

pub struct SelectInput<'a> {
    pub chat_id: i64,
    pub user_id: i64,
    pub message_id: i64,
    pub callback_id: &'a str,
    pub data: &'a SelectFormat,
    pub locale: Locale,
    pub fsm: &'a Fsm,
}

impl<Messenger> Interactor<SelectInput<'_>> for &Select<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = HandlerError;

    #[instrument(skip_all)]
    async fn execute(self, input: SelectInput<'_>) -> Result<(), HandlerError> {
        if input.chat_id != input.user_id {
            return Ok(());
        }
        // Telers handles each update in a separate task. Keep the FSM read and transition together.
        let updates = self.open.updates.lock().await;
        let Some(mut selection) = input
            .fsm
            .get_value::<_, FormatSelection>(SELECTION_KEY)
            .await?
            .filter(|selection| selection.job.progress_message_id == Some(input.message_id))
        else {
            drop(updates);
            return self.answer(&input, Some("format.expired")).await;
        };
        if let Action::Confirm(choice) = input.data.action {
            if selection.choice != Some(choice) {
                drop(updates);
                return self.answer(&input, Some("format.choice_changed")).await;
            }
        }
        let locale = selection.job.chat_cfg.locale();

        let media = match self.tx_manager.media_reader().get(selection.media_id).await {
            Ok(Some(media)) if media.source_id == selection.source_id && media.source_url == selection.source_url => media,
            Ok(_) => {
                input.fsm.remove_data().await?;
                drop(updates);
                let _ = self.answer(&input, None).await;
                let JobTarget::Command { message_id, .. } = selection.job.target else {
                    return Ok(());
                };
                return self
                    .open
                    .execute(OpenInput {
                        chat_id: input.chat_id,
                        message_id,
                        is_private: true,
                        progress_message_id: Some(input.message_id),
                        force_refresh: true,
                        url: selection.job.url.as_ref(),
                        params: &selection.job.params,
                        chat_cfg: &selection.job.chat_cfg,
                        fsm: input.fsm,
                    })
                    .await;
            }
            Err(err) => {
                error!(%err, "Read cached media error");
                drop(updates);
                return self.answer(&input, Some("format.error")).await;
            }
        };
        match input.data.action {
            Action::Choose(choice) => {
                if is_choice_visible(&media, selection.view, choice) && resolve_choice(&media, choice).is_some() {
                    selection.choice = Some(choice);
                }
            }
            Action::Browse(view) => {
                if selection.view != view {
                    selection.view = view;
                    selection.choice = selection.choice.filter(|choice| is_choice_visible(&media, view, *choice));
                }
            }
            Action::Confirm(choice) => {
                if let Some((media_type, format)) =
                    resolve_choice(&media, choice).filter(|_| is_choice_visible(&media, selection.view, choice))
                {
                    selection.job.media_type = media_type;
                    selection.job.selected_media = if let Some((id, format)) = format {
                        Some(SelectedMedia {
                            media_format_id: id,
                            source_id: media.source_id,
                            source_url: Url::parse(&media.source_url).map_err(HandlerError::new)?,
                            title: media.title,
                            description: media.description,
                            uploader: media.uploader,
                            format,
                        })
                    } else {
                        None
                    };
                    input.fsm.remove_data().await?;
                    drop(updates);
                    let _ = self.answer(&input, None).await;
                    let blocks = [RichBlock::Paragraph(
                        t!("download.preparing", locale = locale.as_str()).into_owned(),
                    )];
                    let _ = self.edit(&input, &blocks).await;
                    return self.enqueue(&input, &selection.job).await;
                }
                selection.choice = None;
            }
        }
        let blocks = render(&media, selection.view, selection.choice, locale);
        input.fsm.set_value(SELECTION_KEY, selection).await?;
        let _ = self.answer(&input, None).await;
        let result = self.edit(&input, &blocks).await;
        drop(updates);
        result
    }
}

impl<Messenger> Select<Messenger>
where
    Messenger: MessengerPort,
{
    async fn enqueue(&self, input: &SelectInput<'_>, job: &DownloadJob) -> Result<(), HandlerError> {
        if let Err(err) = self.queue.enqueue(job).await {
            error!(%err, "Enqueue format download error");
            if let Some(url) = &job.url {
                edit_notice(
                    self.messenger.as_ref(),
                    input.chat_id,
                    input.message_id,
                    &t!("download.error_queue", locale = job.chat_cfg.locale().as_str()),
                    url,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn answer(&self, input: &SelectInput<'_>, key: Option<&str>) -> Result<(), HandlerError> {
        let text = key.map(|key| t!(key, locale = input.locale.as_str()));
        self.messenger
            .answer_callback(AnswerCallbackRequest {
                callback_id: input.callback_id,
                text: text.as_deref(),
            })
            .await
            .map_err(HandlerError::new)
    }

    async fn edit(&self, input: &SelectInput<'_>, blocks: &[RichBlock]) -> Result<(), HandlerError> {
        self.messenger
            .edit_rich_menu(EditRichMenuRequest {
                chat_id: input.chat_id,
                message_id: input.message_id,
                blocks,
            })
            .await
            .map_err(HandlerError::new)
    }
}

fn resolve_choice(media: &CachedMedia, choice: Choice) -> Option<(MediaType, Option<(i64, SelectedFormat)>)> {
    match choice {
        Choice::Format(id) => {
            let entry = media.formats.iter().find(|entry| entry.id == id)?;
            let selected_format = SelectedFormat::new(&entry.format, entry.media_type)?;
            Some((entry.media_type, Some((entry.id, selected_format))))
        }
        Choice::BestVideo if media.formats.iter().any(|entry| entry.media_type == MediaType::Video) => Some((MediaType::Video, None)),
        Choice::BestAudio if media.formats.iter().any(|entry| entry.media_type == MediaType::Audio) => Some((MediaType::Audio, None)),
        _ => None,
    }
}

async fn edit_notice(messenger: &impl MessengerPort, chat_id: i64, message_id: i64, text: &str, url: &Url) -> Result<(), HandlerError> {
    progress::is_error_in_progress(messenger, chat_id, message_id, text, Some(url), Some(TextFormat::Html))
        .await
        .map_err(HandlerError::new)
}

fn cached_media(catalog: MediaFormatCatalog, url: &Url, audio_language: &str, max_file_size: i64) -> Option<CachedMedia> {
    if catalog.id.trim().is_empty() {
        return None;
    }
    let mut ids = HashSet::new();
    let mut formats = vec![];
    for (media_type, entries) in [(MediaType::Video, catalog.video_formats), (MediaType::Audio, catalog.audio_formats)] {
        for format in entries {
            let entry = CachedMediaFormat {
                id: 0,
                media_type,
                format: format.into(),
            };
            if SelectedFormat::new(&entry.format, media_type).is_some() && ids.insert((media_type, entry.format.format_id.clone())) {
                formats.push(entry);
            }
        }
    }
    if formats.is_empty() {
        return None;
    }
    let source_url = Url::parse(&catalog.webpage_url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"));
    Some(CachedMedia {
        id: Uuid::now_v7(),
        url: url.to_string(),
        source_id: catalog.id,
        source_url: source_url.as_ref().unwrap_or(url).to_string(),
        audio_language: audio_language.to_owned(),
        max_file_size,
        title: catalog.title,
        description: catalog.description,
        uploader: catalog.uploader,
        formats,
    })
}
