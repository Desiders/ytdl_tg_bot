use std::{collections::HashSet, str::FromStr as _, sync::Arc, time::Duration};

use proto::downloader::{ListMediaFormatsRequest, MediaFormatCatalog};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use telers::{errors::HandlerError, State};
use time::OffsetDateTime;
use tokio::{sync::Mutex, time::timeout};
use tonic::Code;
use tracing::{error, instrument};
use url::Url;
use uuid::Uuid;

use crate::{
    database::TxManager,
    entities::{language::Language, CachedMedia, CachedMediaFormat, ChatConfig, DownloadJob, JobTarget, Params},
    handlers_utils::progress,
    interactors::{menu::Fsm, Interactor},
    locale::Locale,
    services::{
        messenger::{
            format::render, AnswerCallbackRequest, EditRichMenuRequest, EditTarget, EditTextRequest, MessengerPort, RichBlock, TextFormat,
        },
        node_router::{list_media_formats, GetMediaInfoErrorKind, NodeRouter},
        queue::RedisJobQueue,
    },
    utils::ErrorFormatter,
    value_objects::{
        format::{Action, Choice, SelectFormat},
        MediaType, SelectedFormat, SelectedMedia,
    },
};

pub const FORMAT_FSM_DESTINY: &str = "format";
const SELECTION_KEY: &str = "selection";
const SELECTION_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, State)]
enum FormatState {
    Choosing,
}

#[derive(Serialize, Deserialize)]
struct FormatSelection {
    job: DownloadJob,
    media_id: Uuid,
    source_id: String,
    source_url: String,
    choice: Option<Choice>,
    expires_at: OffsetDateTime,
}

impl FormatSelection {
    async fn read(fsm: &Fsm) -> Result<Option<Self>, HandlerError> {
        fsm.get_value::<_, String>(SELECTION_KEY)
            .await?
            .map(|value| serde_json::from_str(&value).map_err(HandlerError::new))
            .transpose()
    }

    async fn save(&self, fsm: &Fsm) -> Result<(), HandlerError> {
        let value = serde_json::to_string(self).map_err(HandlerError::new)?;
        fsm.set_value(SELECTION_KEY, value).await?;
        Ok(())
    }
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

    async fn load_media(&self, url: &Url, language: &Language, overwrite: bool) -> Result<Option<CachedMedia>, String> {
        let max_file_size = i64::try_from(self.node_router.max_file_size()).unwrap_or(i64::MAX);
        let audio_language = language.language.as_deref().unwrap_or_default();
        if !overwrite {
            if let Some(media) = self
                .tx_manager
                .media_reader()
                .get_by_url(url.as_str(), audio_language, max_file_size)
                .await
                .map_err(|err| err.to_string())?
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
        .await
        .map_err(|err| err.to_string())?;
        let response = match response {
            Ok(response) => response,
            Err(GetMediaInfoErrorKind::Rpc(status)) if matches!(status.code(), Code::NotFound | Code::Unimplemented) => return Ok(None),
            Err(err) => return Err(self.error_formatter.format(&err).into_owned()),
        };
        let Some(media) = cached_media(response, url, audio_language, max_file_size) else {
            return Ok(None);
        };
        let tx = self.tx_manager.begin().await.map_err(|err| err.to_string())?;
        let result = tx.media_repo().replace(media).await;
        let media = match result {
            Ok(media) => media,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err.to_string());
            }
        };
        tx.commit().await.map_err(|err| err.to_string())?;
        Ok(Some(media))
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
        let media = match self
            .load_media(url, &language, input.force_refresh || input.params.get_bool("overwrite"))
            .await
        {
            Ok(Some(media)) => media,
            Ok(None) => {
                return edit_notice(
                    self.messenger.as_ref(),
                    input.chat_id,
                    message_id,
                    "format.unavailable",
                    url,
                    locale,
                )
                .await;
            }
            Err(err) => {
                error!(%err, "Get format options error");
                return edit_notice(self.messenger.as_ref(), input.chat_id, message_id, "format.error", url, locale).await;
            }
        };
        let now = OffsetDateTime::now_utc();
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
            choice: None,
            expires_at: now + SELECTION_TTL,
        };
        {
            let updates = self.updates.lock().await;
            if FormatSelection::read(input.fsm)
                .await?
                .is_some_and(|active| active.expires_at > now && active.job.progress_message_id.is_some_and(|id| id > message_id))
            {
                drop(updates);
                return edit_notice(self.messenger.as_ref(), input.chat_id, message_id, "format.expired", url, locale).await;
            }
            input.fsm.finish().await?;
            selection.save(input.fsm).await?;
            input.fsm.set_state(FormatState::Choosing).await?;
        }
        let blocks = render(&media, None, None, locale);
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
        let Some(mut selection) = FormatSelection::read(input.fsm)
            .await?
            .filter(|selection| selection.job.progress_message_id == Some(input.message_id))
        else {
            drop(updates);
            return self.answer(&input, Some("format.expired")).await;
        };
        if selection.expires_at <= OffsetDateTime::now_utc() {
            input.fsm.finish().await?;
            drop(updates);
            return self.answer(&input, Some("format.expired")).await;
        }
        if let Action::Confirm(choice) = input.data.action {
            if selection.choice != Some(choice) {
                drop(updates);
                return self.answer(&input, Some("format.choice_changed")).await;
            }
        }
        let locale = selection.job.chat_cfg.locale();
        if input.data.action == Action::Cancel {
            input.fsm.finish().await?;
            drop(updates);
            let _ = self.answer(&input, None).await;
            return self
                .edit(
                    &input,
                    &[RichBlock::Paragraph(t!("format.cancelled", locale = locale.as_str()).into_owned())],
                )
                .await;
        }

        let media = match self.tx_manager.media_reader().get(selection.media_id).await {
            Ok(Some(media)) if media.source_id == selection.source_id && media.source_url == selection.source_url => media,
            Ok(_) => {
                input.fsm.finish().await?;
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
        let (page, choice) = match input.data.action {
            Action::Choose(choice) => (None, resolve_choice(&media, choice).is_some().then_some(choice)),
            Action::Page(page) => (Some(page), None),
            Action::Confirm(choice) => {
                if let Some((media_type, format)) = resolve_choice(&media, choice) {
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
                    input.fsm.finish().await?;
                    drop(updates);
                    let _ = self.answer(&input, None).await;
                    if let Err(err) = self.queue.enqueue(&selection.job).await {
                        error!(%err, "Enqueue format download error");
                        if let Some(url) = &selection.job.url {
                            edit_notice(
                                self.messenger.as_ref(),
                                input.chat_id,
                                input.message_id,
                                "download.error_queue",
                                url,
                                locale,
                            )
                            .await?;
                        }
                    }
                    return Ok(());
                }
                (None, None)
            }
            Action::Cancel => return Ok(()),
        };
        selection.choice = choice;
        selection.save(input.fsm).await?;
        drop(updates);
        let _ = self.answer(&input, None).await;
        self.edit(&input, &render(&media, page, choice, locale)).await
    }
}

impl<Messenger> Select<Messenger>
where
    Messenger: MessengerPort,
{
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

async fn edit_notice(
    messenger: &impl MessengerPort,
    chat_id: i64,
    message_id: i64,
    key: &str,
    url: &Url,
    locale: Locale,
) -> Result<(), HandlerError> {
    let target = EditTarget::ChatMessage { chat_id, message_id };
    let text = progress::with_link(&t!(key, locale = locale.as_str()), url, Some(TextFormat::Html));
    messenger
        .edit_text(EditTextRequest {
            is_progress: false,
            target,
            text: &text,
            format: Some(TextFormat::Html),
            disable_link_preview: true,
            clear_inline_keyboard: false,
        })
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
