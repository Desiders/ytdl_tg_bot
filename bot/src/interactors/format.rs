pub mod preferences;

use std::{collections::HashSet, convert::Infallible, str::FromStr as _, sync::Arc, time::Duration};

use downloader_client::outcome::ExecutionOutcome;
use proto::downloader::{ListMediaFormatsRequest, MediaFormatCatalog};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use telers::errors::HandlerError;
use tokio::time::{error::Elapsed, timeout};
use tonic::Code;
use tracing::{error, instrument};
use url::Url;
use uuid::Uuid;

use crate::{
    database::TxManager,
    entities::{language::Language, CachedMedia, CachedMediaFormat, ChatConfig, DownloadJob, JobTarget, MediaOptions, Params},
    errors::ErrorKind,
    handlers_utils::progress,
    interactors::{menu::Fsm, Interactor},
    locale::Locale,
    services::{
        menu_access::MenuAccessInput,
        messenger::{
            format::{is_choice_visible, render},
            AnswerCallbackRequest, DeleteMessageRequest, EditMenuRequest, EditRichMenuRequest, EphemeralMessage, Keyboard, MenuMessage,
            MessengerError, MessengerPort, RichBlock, SendRichMenuRequest, TextFormat,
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
    target: MenuMessage,
    job: DownloadJob,
    media_id: Uuid,
    source_id: String,
    source_url: String,
    #[serde(default)]
    view: View,
    choice: Option<Choice>,
}

impl FormatSelection {
    fn into_job(
        self,
        chat_cfg: &ChatConfig,
        media: CachedMedia,
        media_type: MediaType,
        format: Option<(i64, SelectedFormat)>,
    ) -> Result<DownloadJob, HandlerError> {
        let Self { mut job, target, .. } = self;
        job.media_type = media_type;
        job.chat_cfg.clone_from(chat_cfg);
        job.link_is_visible = chat_cfg.link_is_visible;
        job.media_options = job.media_options.with_caption_preferences(Some(chat_cfg));
        job.selected_media = if let Some((id, format)) = format {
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
        if let MenuMessage::ChatMessage { message_id, .. } = target {
            job.progress_message_id = Some(message_id);
        }
        Ok(job)
    }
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
    tx_manager: Arc<Box<dyn TxManager>>,
    error_formatter: Arc<ErrorFormatter>,
}

impl<Messenger> Open<Messenger> {
    #[must_use]
    pub const fn new(
        messenger: Arc<Messenger>,
        node_router: Arc<NodeRouter>,
        tx_manager: Arc<Box<dyn TxManager>>,
        error_formatter: Arc<ErrorFormatter>,
    ) -> Self {
        Self {
            messenger,
            node_router,
            tx_manager,
            error_formatter,
        }
    }

    async fn load_media(
        &self,
        outcome: &ExecutionOutcome,
        url: &Url,
        language: &Language,
        overwrite: bool,
    ) -> Result<Option<CachedMedia>, LoadMediaError> {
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
                outcome,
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
            Err(GetMediaInfoErrorKind::Rpc(status)) if status.code() == Code::NotFound => return Ok(None),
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
        let reason = match &err {
            LoadMediaError::Database(err) => {
                error!(%err, "Load format catalog from database error");
                return title.into_owned();
            }
            LoadMediaError::Node(err) => progress::info_reason(err, self.node_router.max_file_size(), locale.as_str()),
            LoadMediaError::Timeout(_) => Some(t!("download.timeout", locale = locale.as_str()).into_owned()),
        };
        let details = match err {
            LoadMediaError::Node(err) => self.error_formatter.format(&err).into_owned(),
            _ => err.to_string(),
        };
        error!(err = %details, "Get format options error");
        progress::ErrorMessage {
            reason: reason.unwrap_or_else(|| title.into_owned()),
            details,
        }
        .render(Some(url), None)
    }
}

fn rich_target(access: &MenuAccessInput<'_>, chat_cfg: &ChatConfig, message_id: Option<i64>) -> Option<MenuMessage> {
    let message_id = message_id?;
    if !access.is_owner(chat_cfg.tg_id) {
        return None;
    }
    let chat_id = access.chat_id;
    match access.ephemeral_message_id {
        Some(ephemeral_message_id) => Some(MenuMessage::EphemeralMessage {
            chat_id,
            receiver_user_id: chat_cfg.tg_id,
            ephemeral_message_id,
        }),
        None if message_id > 0 => Some(MenuMessage::ChatMessage { chat_id, message_id }),
        None => None,
    }
}

async fn send_rich_menu(
    messenger: &impl MessengerPort,
    outcome: Option<&ExecutionOutcome>,
    chat_id: i64,
    chat_cfg: &ChatConfig,
    reply_to_message_id: Option<i64>,
    reply_to_ephemeral_message_id: Option<i64>,
    blocks: &[RichBlock],
) -> Result<Option<MenuMessage>, HandlerError> {
    let ephemeral = (chat_id != chat_cfg.tg_id).then_some(EphemeralMessage {
        receiver_user_id: chat_cfg.tg_id,
        reply_to_ephemeral_message_id,
    });
    match messenger
        .send_rich_menu(SendRichMenuRequest {
            outcome,
            chat_id,
            ephemeral,
            reply_to_message_id,
            blocks,
        })
        .await
    {
        Ok(target) => Ok(Some(target)),
        Err(MessengerError::AdministratorRequired(_)) if ephemeral.is_some() => {
            progress::new(
                messenger,
                outcome,
                &t!("menu.bot_admin_required", locale = chat_cfg.locale().as_str()),
                chat_id,
                reply_to_message_id,
                None,
            )
            .await?;
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

async fn send_command_menu(
    messenger: &impl MessengerPort,
    access: &MenuAccessInput<'_>,
    chat_cfg: &ChatConfig,
    message_id: Option<i64>,
    blocks: &[RichBlock],
) -> Result<Option<MenuMessage>, HandlerError> {
    let message_id = message_id.filter(|&id| id > 0);
    let target = send_rich_menu(
        messenger,
        None,
        access.chat_id,
        chat_cfg,
        message_id,
        access.ephemeral_message_id,
        blocks,
    )
    .await?;
    if let (Some(MenuMessage::EphemeralMessage { chat_id, .. }), Some(message_id), None) = (target, message_id, access.ephemeral_message_id)
    {
        let _ = messenger
            .delete_message(DeleteMessageRequest {
                outcome: None,
                chat_id,
                message_id,
            })
            .await;
    }
    Ok(target)
}

pub struct OpenInput<'a> {
    pub access: MenuAccessInput<'a>,
    pub message_id: i64,
    pub media_options: MediaOptions,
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
        if !input.access.is_owner(input.chat_cfg.tg_id) {
            return Ok(());
        }
        let chat_id = input.access.chat_id;
        let (url, key) = match input.url {
            None => (None, "format.usage"),
            Some(_) if input.params.0.contains_key("items") => (None, "format.single_item"),
            Some(url) => (Some(url), "download.preparing"),
        };
        let blocks = [RichBlock::Paragraph(
            t!(key, locale = input.chat_cfg.locale().as_str()).into_owned(),
        )];
        let Some(target) = send_command_menu(
            self.messenger.as_ref(),
            &input.access,
            input.chat_cfg,
            Some(input.message_id),
            &blocks,
        )
        .await?
        else {
            return Ok(());
        };
        let Some(url) = url else {
            return Ok(());
        };
        let mut job = DownloadJob::new(
            MediaType::Video,
            Some(url.clone()),
            input.params.clone(),
            input.chat_cfg.clone(),
            input.chat_cfg.link_is_visible,
            JobTarget::Command {
                chat_id,
                message_id: input.message_id,
            },
        );
        job.media_options = input.media_options;
        self.show(
            &ExecutionOutcome::default(),
            job,
            target,
            input.fsm,
            input.params.get_bool("overwrite"),
        )
        .await
    }
}

impl<Messenger> Open<Messenger>
where
    Messenger: MessengerPort,
{
    pub async fn refresh(&self, job: &DownloadJob, fsm: &Fsm, outcome: &ExecutionOutcome) -> Result<(), HandlerError> {
        let JobTarget::Command { chat_id, message_id } = job.target else {
            return Ok(());
        };
        let target = if let Some(message_id) = job.progress_message_id {
            MenuMessage::ChatMessage { chat_id, message_id }
        } else {
            let blocks = [RichBlock::Paragraph(
                t!("download.preparing", locale = job.chat_cfg.locale().as_str()).into_owned(),
            )];
            let Some(target) = send_rich_menu(
                self.messenger.as_ref(),
                Some(outcome),
                chat_id,
                &job.chat_cfg,
                (message_id > 0).then_some(message_id),
                None,
                &blocks,
            )
            .await?
            else {
                return Ok(());
            };
            target
        };
        let mut refreshed = DownloadJob::new(
            MediaType::Video,
            job.url.clone(),
            job.params.clone(),
            job.chat_cfg.clone(),
            job.link_is_visible,
            job.target.clone(),
        );
        refreshed.media_options = job.media_options;
        self.show(outcome, refreshed, target, fsm, true).await
    }

    async fn show(
        &self,
        outcome: &ExecutionOutcome,
        job: DownloadJob,
        target: MenuMessage,
        fsm: &Fsm,
        overwrite: bool,
    ) -> Result<(), HandlerError> {
        let (Some(url), JobTarget::Command { message_id, .. }) = (job.url.as_ref(), &job.target) else {
            return Ok(());
        };
        let locale = job.chat_cfg.locale();
        let language = job
            .params
            .0
            .get("lang")
            .map_or_else(Language::default, |lang| Language::from_str(lang).unwrap());
        let media = self.load_media(outcome, url, &language, overwrite).await;
        let Ok(Some(media)) = media else {
            let text = if let Err(err) = media {
                self.load_error_text(err, url, locale)
            } else {
                t!("format.unavailable", locale = locale.as_str()).into_owned()
            };
            return edit_notice(self.messenger.as_ref(), Some(outcome), target, &text, url).await;
        };
        let view = View::default();
        // Ephemeral IDs can be reused. Order overlapping requests by their original commands.
        if fsm.get_value::<_, FormatSelection>(SELECTION_KEY).await?.is_some_and(
            |active| matches!(active.job.target, JobTarget::Command { message_id: id, .. } if *message_id > 0 && id > *message_id),
        ) {
            let text = t!("format.expired", locale = locale.as_str());
            return edit_notice(self.messenger.as_ref(), Some(outcome), target, &text, url).await;
        }
        let selection = FormatSelection {
            target,
            job,
            media_id: media.id,
            source_id: media.source_id.clone(),
            source_url: media.source_url.clone(),
            view,
            choice: None,
        };
        fsm.set_value(SELECTION_KEY, selection).await?;
        let blocks = render(&media, view, None, target, locale);
        self.messenger
            .edit_rich_menu(EditRichMenuRequest {
                outcome: Some(outcome),
                target,
                blocks: &blocks,
            })
            .await?;
        Ok(())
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
    pub access: MenuAccessInput<'a>,
    pub rich_message_id: Option<i64>,
    pub data: &'a SelectFormat,
    pub chat_cfg: &'a ChatConfig,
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
        let Some(callback_id) = input.access.callback_id else {
            return Ok(());
        };
        let locale = input.chat_cfg.locale();
        let Some(target) = rich_target(&input.access, input.chat_cfg, input.rich_message_id) else {
            return self.answer(callback_id, locale, Some("menu.not_owner")).await;
        };
        let Some(mut selection) = input
            .fsm
            .get_value::<_, FormatSelection>(SELECTION_KEY)
            .await?
            .filter(|selection| selection.target == target)
        else {
            return self.answer(callback_id, locale, Some("format.expired")).await;
        };
        if let Action::Confirm(choice) = input.data.action {
            if selection.choice != Some(choice) {
                return self.answer(callback_id, locale, Some("format.choice_changed")).await;
            }
            self.prepare_download(input.fsm, callback_id, target, locale).await?;
        }
        let confirming = matches!(input.data.action, Action::Confirm(_));
        let media = self.tx_manager.media_reader().get(selection.media_id).await;
        if !confirming {
            let active = input.fsm.get_value::<_, FormatSelection>(SELECTION_KEY).await?;
            if active.is_none_or(|active| active.job.job_id != selection.job.job_id) {
                return self.answer(callback_id, locale, None).await;
            }
        }
        let media = match media {
            Ok(Some(media)) if media.source_id == selection.source_id && media.source_url == selection.source_url => media,
            Ok(_) => {
                if !confirming {
                    input.fsm.remove_data().await?;
                    let _ = self.answer(callback_id, locale, None).await;
                }
                return self
                    .open
                    .show(&ExecutionOutcome::default(), selection.job, target, input.fsm, true)
                    .await;
            }
            Err(err) => {
                error!(%err, "Read cached media error");
                if !confirming {
                    return self.answer(callback_id, locale, Some("format.error")).await;
                }
                if let Some(url) = &selection.job.url {
                    edit_notice(
                        self.messenger.as_ref(),
                        None,
                        target,
                        &t!("format.error", locale = locale.as_str()),
                        url,
                    )
                    .await?;
                }
                return Ok(());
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
                    let job = selection.into_job(input.chat_cfg, media, media_type, format)?;
                    return self.enqueue(target, &job).await;
                }
                selection.choice = None;
            }
        }
        let blocks = render(&media, selection.view, selection.choice, target, locale);
        input.fsm.set_value(SELECTION_KEY, selection).await?;
        if !confirming {
            let _ = self.answer(callback_id, locale, None).await;
        }
        self.messenger
            .edit_rich_menu(EditRichMenuRequest {
                outcome: None,
                target,
                blocks: &blocks,
            })
            .await
            .map_err(HandlerError::new)
    }
}

impl<Messenger> Select<Messenger>
where
    Messenger: MessengerPort,
{
    async fn prepare_download(&self, fsm: &Fsm, callback_id: &str, target: MenuMessage, locale: Locale) -> Result<(), HandlerError> {
        fsm.remove_data().await?;
        let blocks = [RichBlock::Paragraph(
            t!("download.preparing", locale = locale.as_str()).into_owned(),
        )];
        let _ = tokio::join!(
            self.answer(callback_id, locale, None),
            self.messenger.edit_rich_menu(EditRichMenuRequest {
                outcome: None,
                target,
                blocks: &blocks
            }),
        );
        Ok(())
    }

    async fn enqueue(&self, target: MenuMessage, job: &DownloadJob) -> Result<(), HandlerError> {
        if let Err(err) = self.queue.enqueue(job).await {
            error!(%err, "Enqueue format download error");
            if let Some(url) = &job.url {
                edit_notice(
                    self.messenger.as_ref(),
                    None,
                    target,
                    &t!("download.error_queue", locale = job.chat_cfg.locale().as_str()),
                    url,
                )
                .await?;
            }
        } else if let MenuMessage::EphemeralMessage {
            chat_id,
            receiver_user_id,
            ephemeral_message_id,
        } = target
        {
            if let Err(err) = self
                .messenger
                .delete_ephemeral_message(chat_id, receiver_user_id, ephemeral_message_id)
                .await
            {
                error!(%err, "Delete format menu error");
            }
        }
        Ok(())
    }

    async fn answer(&self, callback_id: &str, locale: Locale, key: Option<&str>) -> Result<(), HandlerError> {
        let text = key.map(|key| t!(key, locale = locale.as_str()));
        self.messenger
            .answer_callback(AnswerCallbackRequest {
                callback_id,
                text: text.as_deref(),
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
    outcome: Option<&ExecutionOutcome>,
    target: MenuMessage,
    text: &str,
    url: &Url,
) -> Result<(), HandlerError> {
    messenger
        .edit_menu(EditMenuRequest {
            outcome,
            target,
            text: &progress::with_optional_link(text, Some(url), Some(TextFormat::Html)),
            keyboard: &Keyboard { rows: vec![] },
        })
        .await?;
    Ok(())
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
