use crate::{
    config::TimeoutsConfig,
    entities::{display_media_title, MediaByteStream, MediaDescription, MediaForUpload, MediaOptions},
    services::{messenger::MessengerPort, progress_throttle::ProgressThrottle},
    utils::{caption_title, media_link, sanitize_send_filename, truncate_text, ErrorFormatter, CAPTION_UNITS},
    value_objects::MediaType,
};

use backoff::ExponentialBackoff;
use bytes::Bytes;
use downloader_client::outcome::ExecutionOutcome;
use futures_util::{Stream, StreamExt as _};
use std::{
    future::Future,
    io,
    sync::{
        atomic::{AtomicU8, Ordering::Relaxed},
        Arc,
    },
    time::Duration,
};
use telers::{
    enums::ParseMode,
    errors::{SessionErrorKind, TelegramErrorKind},
    methods::{
        self, AnswerCallbackQuery, AnswerGuestQuery, AnswerInlineQuery, DeleteEphemeralMessage, DeleteMessage, EditEphemeralMessageText,
        EditMessageText, GetChatAdministrators, GetMe, SendMediaGroup, SendMessage, SendRichMessage, TelegramMethod,
    },
    types::{
        ChatIdKind, ChatMember, EphemeralMessageParameters, InlineKeyboardButton, InlineKeyboardMarkup, InlineQueryResult,
        InlineQueryResultArticle, InputFile, InputMedia, InputMediaAudio, InputMediaPhoto, InputMediaVideo, InputRichBlock,
        InputRichBlockButtons, InputRichBlockExpandableBlockQuotation, InputRichBlockParagraph, InputRichBlockPhoto,
        InputRichBlockSectionHeading, InputRichBlockSlideshow, InputRichMessage, InputTextMessageContent, LinkPreviewOptions, Message,
        ReplyParameters, RichMessageButton,
    },
    utils::text::{html_expandable_blockquote, html_quote},
    Bot, Either,
};
use tokio::{
    sync::Mutex,
    time::{timeout, Instant},
};
use tracing::{error, warn};
use url::Url;

mod description;

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(proto::MEDIA_EXECUTION_LIMIT_SECS);
const PROGRESS_EDIT_INTERVAL: Duration = Duration::from_secs(5);
const INLINE_PROGRESS_EDIT_INTERVAL: Duration = Duration::from_secs(15);
const PROGRESS_EDIT_TIMEOUT_SECS: f32 = 2.0;
const WAIT_LIVENESS_INTERVAL: Duration = Duration::from_secs(30);
const REQUEST_INTERVAL: Duration = Duration::from_millis(100);
const ADMIN_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

use super::{
    AnswerCallbackRequest, AnswerGuestRequest, AnswerInlineErrorRequest, AnswerInlineQueryRequest, Button, ButtonAction, ButtonStyle,
    DeleteMessageRequest, EditCaptionRequest, EditMediaByIdRequest, EditMenuRequest, EditRichMenuRequest, EditTarget, EditTextRequest,
    EphemeralMessage, InlineQueryArticle, Keyboard, MenuMessage, MessengerError, RichBlock, SendMediaByIdRequest, SendMediaGroupRequest,
    SendMenuRequest, SendRichMenuRequest, SendTextRequest, SentMessage, TextFormat, UploadAudioRequest, UploadPhotoRequest,
    UploadPhotoUrlRequest, UploadTarget, UploadVideoRequest, UploadedMedia,
};

#[derive(Clone)]
pub struct TelegramMessenger {
    bot: Arc<Bot>,
    error_formatter: Arc<ErrorFormatter>,
    timeouts_cfg: Arc<TimeoutsConfig>,
    limits: Arc<Mutex<RequestLimits>>,
    progress_throttle: Arc<ProgressThrottle>,
}

struct RequestLimits {
    cooldown_until: Instant,
    next_request: Instant,
}

impl Default for RequestLimits {
    fn default() -> Self {
        Self {
            cooldown_until: Instant::now(),
            next_request: Instant::now(),
        }
    }
}

impl TelegramMessenger {
    pub fn new(
        bot: Arc<Bot>,
        error_formatter: Arc<ErrorFormatter>,
        timeouts_cfg: Arc<TimeoutsConfig>,
        progress_throttle: Arc<ProgressThrottle>,
    ) -> Self {
        Self {
            bot,
            error_formatter,
            timeouts_cfg,
            limits: Arc::new(Mutex::new(RequestLimits::default())),
            progress_throttle,
        }
    }

    async fn allow_progress(&self, target: &EditTarget<'_>) -> bool {
        {
            let limits = self.limits.lock().await;
            if limits.cooldown_until.max(limits.next_request) > Instant::now() {
                return false;
            }
        }
        let (target, interval) = match target {
            EditTarget::ChatMessage { chat_id, .. } => (format!("chat:{chat_id}"), PROGRESS_EDIT_INTERVAL),
            EditTarget::InlineMessage { inline_message_id } => (format!("inline:{inline_message_id}"), INLINE_PROGRESS_EDIT_INTERVAL),
        };
        let key = format!("telegram:{}:progress:{target}", self.bot.id);
        match tokio::time::timeout(Duration::from_secs(1), self.progress_throttle.try_acquire(&key, interval)).await {
            Ok(Ok(allowed)) => allowed,
            Ok(Err(err)) => {
                warn!(%err, "Redis progress throttling failed; skipping update");
                false
            }
            Err(err) => {
                warn!(%err, "Redis progress throttling timed out; skipping update");
                false
            }
        }
    }
}

impl From<SessionErrorKind> for MessengerError {
    fn from(value: SessionErrorKind) -> Self {
        if let Some(delay) = telegram_retry_after(&value) {
            return Self::RetryAfter(delay.as_secs());
        }
        if let SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { message }) = &value {
            let description = message.strip_prefix("Bad Request: ").unwrap_or(message);
            if description == "BOT_NOT_ADMIN" {
                return Self::AdministratorRequired(value.to_string().into());
            }
            if description.trim().eq_ignore_ascii_case("failed to get HTTP URL content") {
                return Self::MediaUrlFetchFailed(value.to_string().into());
            }
        }
        Self::new(value.to_string())
    }
}

impl MessengerPort for TelegramMessenger {
    async fn username(&self) -> Result<String, MessengerError> {
        let me = with_retries(self, None, GetMe::new(), 0, None).await?;
        Ok(me.username.expect("Bots always have a username").into())
    }

    async fn is_chat_administrator(&self, chat_id: i64, user_id: i64) -> Result<bool, MessengerError> {
        let administrators = timeout(
            ADMIN_CHECK_TIMEOUT,
            with_retries(
                self,
                None,
                GetChatAdministrators::new(chat_id),
                0,
                Some(ADMIN_CHECK_TIMEOUT.as_secs_f32()),
            ),
        )
        .await
        .map_err(|err| MessengerError::new(err.to_string()))??;
        Ok(administrators
            .iter()
            .any(|member| matches!(member, ChatMember::Creator(_) | ChatMember::Administrator(_)) && member.user().id == user_id))
    }

    async fn send_text(&self, request: SendTextRequest<'_>) -> Result<SentMessage, MessengerError> {
        let message = with_retries(
            self,
            request.outcome,
            SendMessage::new(request.text)
                .chat_id(request.chat_id)
                .message_thread_id_option(request.message_thread_id)
                .parse_mode_option(request.format.map(ParseMode::from))
                .link_preview_options(LinkPreviewOptions::new().is_disabled(request.disable_link_preview))
                .ephemeral_message_parameters_option(
                    request
                        .ephemeral
                        .map(|target| EphemeralMessageParameters::new().receiver_user_id(target.receiver_user_id)),
                )
                .reply_parameters_option(reply_parameters(request.ephemeral, request.reply_to_message_id)),
            0,
            None,
        )
        .await?;
        Ok(SentMessage {
            message_id: message.message_id(),
        })
    }

    async fn edit_text(&self, request: EditTextRequest<'_>) -> Result<(), MessengerError> {
        if request.is_progress {
            if !self.allow_progress(&request.target).await {
                return Ok(());
            }
            let mut limits = self.limits.lock().await;
            if limits.cooldown_until.max(limits.next_request) > Instant::now() {
                return Ok(());
            }
            limits.next_request = Instant::now() + REQUEST_INTERVAL;
        }
        let method = EditMessageText::new()
            .text(request.text)
            .parse_mode_option(request.format.map(ParseMode::from))
            .link_preview_options(LinkPreviewOptions::new().is_disabled(request.disable_link_preview));

        let method = match request.target {
            EditTarget::ChatMessage { chat_id, message_id } => method.chat_id(chat_id).message_id(message_id),
            EditTarget::InlineMessage { inline_message_id } => {
                let method = method.inline_message_id(inline_message_id);
                if request.clear_inline_keyboard {
                    method.reply_markup(InlineKeyboardMarkup::new([[]]))
                } else {
                    method
                }
            }
        };
        if request.is_progress {
            let result = perform_request(self, request.outcome, method, Some(PROGRESS_EDIT_TIMEOUT_SECS)).await;
            if result.as_ref().err().is_none_or(|err| telegram_retry_after(err).is_none()) {
                result?;
            }
        } else {
            with_retries(self, request.outcome, method, 0, None).await?;
        }
        Ok(())
    }

    async fn edit_caption(&self, request: EditCaptionRequest<'_>) -> Result<(), MessengerError> {
        let method = methods::EditMessageCaption::new()
            .caption(request.text)
            .parse_mode_option(request.format.map(ParseMode::from));
        let method = match request.target {
            EditTarget::ChatMessage { chat_id, message_id } => method.chat_id(chat_id).message_id(message_id),
            EditTarget::InlineMessage { inline_message_id } => {
                let method = method.inline_message_id(inline_message_id);
                if request.clear_inline_keyboard {
                    method.reply_markup(InlineKeyboardMarkup::new([[]]))
                } else {
                    method
                }
            }
        };
        with_retries(self, request.outcome, method, 2, Some(self.timeouts_cfg.send_by_id)).await?;
        Ok(())
    }

    async fn delete_message(&self, request: DeleteMessageRequest<'_>) -> Result<(), MessengerError> {
        with_retries(
            self,
            request.outcome,
            DeleteMessage::new(request.chat_id, request.message_id),
            0,
            None,
        )
        .await?;
        Ok(())
    }

    async fn delete_ephemeral_message(&self, chat_id: i64, receiver_user_id: i64, ephemeral_message_id: i64) -> Result<(), MessengerError> {
        with_retries(
            self,
            None,
            DeleteEphemeralMessage::new(chat_id, receiver_user_id, ephemeral_message_id),
            0,
            None,
        )
        .await?;
        Ok(())
    }

    async fn send_menu(&self, request: SendMenuRequest<'_>) -> Result<(), MessengerError> {
        with_retries(
            self,
            None,
            SendMessage::new(request.text)
                .chat_id(request.chat_id)
                .parse_mode(ParseMode::HTML)
                .link_preview_options(LinkPreviewOptions::new().is_disabled(true))
                .ephemeral_message_parameters_option(
                    request
                        .ephemeral
                        .map(|target| EphemeralMessageParameters::new().receiver_user_id(target.receiver_user_id)),
                )
                .reply_parameters_option(reply_parameters(request.ephemeral, None))
                .reply_markup(InlineKeyboardMarkup::from(request.keyboard)),
            0,
            None,
        )
        .await?;
        Ok(())
    }

    async fn edit_menu(&self, request: EditMenuRequest<'_>) -> Result<(), MessengerError> {
        let result = match request.target {
            MenuMessage::ChatMessage { chat_id, message_id } => {
                let method = EditMessageText::new()
                    .chat_id(chat_id)
                    .message_id(message_id)
                    .text(request.text)
                    .parse_mode(ParseMode::HTML)
                    .link_preview_options(LinkPreviewOptions::new().is_disabled(true))
                    .reply_markup(InlineKeyboardMarkup::from(request.keyboard));
                with_retries(self, request.outcome, method, 0, None).await.map(|_| ())
            }
            MenuMessage::EphemeralMessage {
                chat_id,
                receiver_user_id,
                ephemeral_message_id,
            } => {
                let method = EditEphemeralMessageText::new(chat_id, receiver_user_id, ephemeral_message_id)
                    .text(request.text)
                    .parse_mode(ParseMode::HTML)
                    .link_preview_options(LinkPreviewOptions::new().is_disabled(true))
                    .reply_markup(InlineKeyboardMarkup::from(request.keyboard));
                with_retries(self, request.outcome, method, 0, None).await.map(|_| ())
            }
        };

        match result {
            Err(err) if !is_message_not_modified(&err) => Err(err.into()),
            _ => Ok(()),
        }
    }

    async fn send_rich_menu(&self, request: SendRichMenuRequest<'_>) -> Result<MenuMessage, MessengerError> {
        let chat_id = request.chat_id;
        let method = SendRichMessage::new(rich_message(request.blocks))
            .chat_id(chat_id)
            .ephemeral_message_parameters_option(
                request
                    .ephemeral
                    .map(|target| EphemeralMessageParameters::new().receiver_user_id(target.receiver_user_id)),
            )
            .reply_parameters_option(reply_parameters(request.ephemeral, request.reply_to_message_id));
        let message = with_retries(self, request.outcome, method, 0, None)
            .await
            .map_err(rich_message_error)?;
        if let Some(target) = request.ephemeral {
            let ephemeral_message_id = message
                .ephemeral_message_id()
                .ok_or_else(|| MessengerError::new("Missing ephemeral message ID"))?;
            return Ok(MenuMessage::EphemeralMessage {
                chat_id,
                receiver_user_id: target.receiver_user_id,
                ephemeral_message_id,
            });
        }
        Ok(MenuMessage::ChatMessage {
            chat_id,
            message_id: message.message_id(),
        })
    }

    async fn edit_rich_menu(&self, request: EditRichMenuRequest<'_>) -> Result<(), MessengerError> {
        let rich_message = rich_message(request.blocks);
        let result = match request.target {
            MenuMessage::ChatMessage { chat_id, message_id } => {
                let method = EditMessageText::new()
                    .chat_id(chat_id)
                    .message_id(message_id)
                    .rich_message(rich_message);
                with_retries(self, request.outcome, method, 0, None).await.map(|_| ())
            }
            MenuMessage::EphemeralMessage {
                chat_id,
                receiver_user_id,
                ephemeral_message_id,
            } => {
                let method = EditEphemeralMessageText::new(chat_id, receiver_user_id, ephemeral_message_id).rich_message(rich_message);
                with_retries(self, request.outcome, method, 0, None).await.map(|_| ())
            }
        };
        match result {
            Err(err) if !is_message_not_modified(&err) => Err(rich_message_error(err)),
            _ => Ok(()),
        }
    }

    async fn answer_callback(&self, request: AnswerCallbackRequest<'_>) -> Result<(), MessengerError> {
        once(
            self,
            None,
            AnswerCallbackQuery::new(request.callback_id).text_option(request.text),
            None,
        )
        .await?;
        Ok(())
    }

    async fn answer_inline_error(&self, request: AnswerInlineErrorRequest<'_>) -> Result<(), MessengerError> {
        let result = InlineQueryResultArticle::new(request.query_id, request.text, InputTextMessageContent::new(request.text));

        once(self, None, AnswerInlineQuery::new(request.query_id, [result]).cache_time(0), None).await?;
        Ok(())
    }

    async fn answer_inline_query(&self, request: AnswerInlineQueryRequest<'_>) -> Result<(), MessengerError> {
        let results: Vec<InlineQueryResult> = request.results.into_iter().map(InlineQueryResult::from).collect();

        once(
            self,
            None,
            AnswerInlineQuery::new(request.query_id, results)
                .cache_time(request.cache_time)
                .is_personal(request.is_personal),
            None,
        )
        .await?;
        Ok(())
    }

    async fn answer_guest(&self, request: AnswerGuestRequest<'_>) -> Result<String, MessengerError> {
        let result = InlineQueryResultArticle::new(
            "guest",
            request.text,
            InputTextMessageContent::new(request.text).link_preview_options(LinkPreviewOptions::new().is_disabled(true)),
        );
        let sent = with_retries(self, None, AnswerGuestQuery::new(request.query_id, result), 0, None).await?;
        Ok(sent.inline_message_id.into())
    }

    async fn upload_video(&self, request: UploadVideoRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        let UploadVideoRequest {
            outcome,
            media_options,
            target,
            media_for_upload:
                MediaForUpload {
                    path,
                    thumb_stream,
                    temp_dir,
                    stream,
                    deadline,
                },
            name,
            width,
            height,
            duration,
            media_title,
            description,
            webpage_url,
            link_label,
        } = request;
        let start_timestamp = media_options
            .start_timestamp
            .filter(|&start| duration.is_none_or(|length| length <= 0 || start < length));
        let send_name = sanitize_send_filename(path.as_ref(), name);
        let video = InputFile::stream_with_name(upload_stream(stream, outcome.clone()), &send_name);
        let thumbnail = thumb_stream.map(|stream| InputFile::stream_with_name(stream.into_inner(), "thumbnail.jpg"));
        let caption = upload_caption(target, media_options, None, media_title, description, link_label, webpage_url);
        let message = if let UploadTarget::Edit { chat_id, message_id } = target {
            let media = InputMediaVideo::new(video)
                .has_spoiler_option(media_options.has_spoiler.then_some(true))
                .start_timestamp_option(start_timestamp)
                .width_option(width)
                .height_option(height)
                .supports_streaming(true)
                .duration_option(duration)
                .thumbnail_option(thumbnail)
                .caption_option(caption)
                .parse_mode(ParseMode::HTML);
            self.edit_upload(outcome, chat_id, message_id, media.into(), deadline).await?
        } else {
            let method = methods::SendVideo::new(video)
                .has_spoiler_option(media_options.has_spoiler.then_some(true))
                .start_timestamp_option(start_timestamp)
                .chat_id(target.chat_id())
                .disable_notification(true)
                .reply_parameters_option(upload_reply_parameters(target))
                .width_option(width)
                .height_option(height)
                .supports_streaming(true)
                .duration_option(duration)
                .thumbnail_option(thumbnail)
                .caption_option(caption)
                .parse_mode(ParseMode::HTML);
            until_upload_deadline(
                Box::pin(once(self, Some(outcome), method, Some(UPLOAD_TIMEOUT.as_secs_f32()))),
                deadline,
            )
            .await?
        };
        drop(temp_dir);
        self.uploaded_media(target, &message)
    }

    async fn upload_audio(&self, request: UploadAudioRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        let UploadAudioRequest {
            outcome,
            media_options,
            target,
            media_for_upload:
                MediaForUpload {
                    path,
                    thumb_stream,
                    temp_dir,
                    stream,
                    deadline,
                },
            name,
            title,
            performer,
            caption,
            duration,
            media_title,
            description,
            webpage_url,
            link_label,
        } = request;
        let send_name = sanitize_send_filename(path.as_ref(), name);
        let audio = InputFile::stream_with_name(upload_stream(stream, outcome.clone()), &send_name);
        let thumbnail = thumb_stream.map(|stream| InputFile::stream_with_name(stream.into_inner(), "thumbnail.jpg"));
        let caption = upload_caption(target, media_options, caption, media_title, description, link_label, webpage_url);
        let message = if let UploadTarget::Edit { chat_id, message_id } = target {
            let media = InputMediaAudio::new(audio)
                .title_option(title)
                .performer_option(performer)
                .duration_option(duration)
                .thumbnail_option(thumbnail)
                .caption_option(caption)
                .parse_mode(ParseMode::HTML);
            self.edit_upload(outcome, chat_id, message_id, media.into(), deadline).await?
        } else {
            let method = methods::SendAudio::new(audio)
                .chat_id(target.chat_id())
                .disable_notification(true)
                .reply_parameters_option(upload_reply_parameters(target))
                .title_option(title)
                .performer_option(performer)
                .duration_option(duration)
                .thumbnail_option(thumbnail)
                .caption_option(caption)
                .parse_mode(ParseMode::HTML);
            until_upload_deadline(
                Box::pin(once(self, Some(outcome), method, Some(UPLOAD_TIMEOUT.as_secs_f32()))),
                deadline,
            )
            .await?
        };
        drop(temp_dir);
        self.uploaded_media(target, &message)
    }

    async fn upload_photo(&self, request: UploadPhotoRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        let UploadPhotoRequest {
            outcome,
            media_options,
            target,
            media_for_upload:
                MediaForUpload {
                    path,
                    temp_dir,
                    stream,
                    deadline,
                    ..
                },
            name,
            media_title,
            description,
            webpage_url,
            link_label,
        } = request;
        let send_name = sanitize_send_filename(path.as_ref(), name);
        let photo = InputFile::stream_with_name(upload_stream(stream, outcome.clone()), &send_name);
        let caption = upload_caption(target, media_options, None, media_title, description, link_label, webpage_url);
        let message = self
            .send_photo(outcome, media_options.has_spoiler, target, photo, caption, deadline)
            .await?;
        drop(temp_dir);
        self.uploaded_media(target, &message)
    }

    async fn upload_photo_url(&self, request: UploadPhotoUrlRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        let UploadPhotoUrlRequest {
            outcome,
            media_options,
            target,
            photo_url,
            media_title,
            description,
            webpage_url,
            link_label,
        } = request;
        let caption = upload_caption(target, media_options, None, media_title, description, link_label, webpage_url);
        let message = self
            .send_photo(
                outcome,
                media_options.has_spoiler,
                target,
                InputFile::url(photo_url.as_str()),
                caption,
                Instant::now() + UPLOAD_TIMEOUT,
            )
            .await?;
        self.uploaded_media(target, &message)
    }

    async fn send_video_by_id(&self, request: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        let message = with_retries(
            self,
            Some(request.outcome),
            methods::SendVideo::new(InputFile::id(request.remote_id))
                .has_spoiler_option(request.media_options.has_spoiler.then_some(true))
                .start_timestamp_option(request.media_options.start_timestamp)
                .chat_id(request.chat_id)
                .reply_parameters_option(
                    request
                        .reply_to_message_id
                        .map(|id| ReplyParameters::new().message_id(id).allow_sending_without_reply(true)),
                )
                .caption_option(caption_with_link(
                    request.media_options,
                    request.caption,
                    request.media_title,
                    request.description,
                    request.link_label,
                    request.webpage_url,
                ))
                .disable_notification(true)
                .supports_streaming(true)
                .parse_mode(ParseMode::HTML),
            2,
            Some(self.timeouts_cfg.send_by_id),
        )
        .await?;
        Ok(SentMessage {
            message_id: message.message_id(),
        })
    }

    async fn send_audio_by_id(&self, request: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        let message = with_retries(
            self,
            Some(request.outcome),
            methods::SendAudio::new(InputFile::id(request.remote_id))
                .chat_id(request.chat_id)
                .reply_parameters_option(
                    request
                        .reply_to_message_id
                        .map(|id| ReplyParameters::new().message_id(id).allow_sending_without_reply(true)),
                )
                .caption_option(caption_with_link(
                    request.media_options,
                    request.caption,
                    request.media_title,
                    request.description,
                    request.link_label,
                    request.webpage_url,
                ))
                .disable_notification(true)
                .parse_mode(ParseMode::HTML),
            2,
            Some(self.timeouts_cfg.send_by_id),
        )
        .await?;
        Ok(SentMessage {
            message_id: message.message_id(),
        })
    }

    async fn send_photo_by_id(&self, request: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        let message = with_retries(
            self,
            Some(request.outcome),
            methods::SendPhoto::new(InputFile::id(request.remote_id))
                .has_spoiler_option(request.media_options.has_spoiler.then_some(true))
                .chat_id(request.chat_id)
                .reply_parameters_option(
                    request
                        .reply_to_message_id
                        .map(|id| ReplyParameters::new().message_id(id).allow_sending_without_reply(true)),
                )
                .caption_option(caption_with_link(
                    request.media_options,
                    request.caption,
                    request.media_title,
                    request.description,
                    request.link_label,
                    request.webpage_url,
                ))
                .disable_notification(true)
                .parse_mode(ParseMode::HTML),
            2,
            Some(self.timeouts_cfg.send_by_id),
        )
        .await?;
        Ok(SentMessage {
            message_id: message.message_id(),
        })
    }

    async fn edit_video_by_id(&self, request: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        let method = methods::EditMessageMedia::new(
            InputMediaVideo::new(InputFile::id(request.remote_id))
                .has_spoiler_option(request.media_options.has_spoiler.then_some(true))
                .start_timestamp_option(request.media_options.start_timestamp)
                .caption_option(caption_with_link(
                    request.media_options,
                    request.caption,
                    request.media_title,
                    request.description,
                    request.link_label,
                    request.webpage_url,
                ))
                .supports_streaming(true)
                .parse_mode(ParseMode::HTML),
        )
        .reply_markup(InlineKeyboardMarkup::new([[]]));
        let method = match request.target {
            EditTarget::ChatMessage { chat_id, message_id } => method.chat_id(chat_id).message_id(message_id),
            EditTarget::InlineMessage { inline_message_id } => method.inline_message_id(inline_message_id),
        };
        let result = with_retries(self, Some(request.outcome), method, 2, Some(self.timeouts_cfg.send_by_id))
            .await
            .map(|_| ());
        media_edit_result(result)
    }

    async fn edit_audio_by_id(&self, request: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        let method = methods::EditMessageMedia::new(
            InputMediaAudio::new(InputFile::id(request.remote_id))
                .caption_option(caption_with_link(
                    request.media_options,
                    request.caption,
                    request.media_title,
                    request.description,
                    request.link_label,
                    request.webpage_url,
                ))
                .parse_mode(ParseMode::HTML),
        )
        .reply_markup(InlineKeyboardMarkup::new([[]]));
        let method = match request.target {
            EditTarget::ChatMessage { chat_id, message_id } => method.chat_id(chat_id).message_id(message_id),
            EditTarget::InlineMessage { inline_message_id } => method.inline_message_id(inline_message_id),
        };
        let result = with_retries(self, Some(request.outcome), method, 2, Some(self.timeouts_cfg.send_by_id))
            .await
            .map(|_| ());
        media_edit_result(result)
    }

    async fn edit_photo_by_id(&self, request: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        let method = methods::EditMessageMedia::new(
            InputMediaPhoto::new(InputFile::id(request.remote_id))
                .has_spoiler_option(request.media_options.has_spoiler.then_some(true))
                .caption_option(caption_with_link(
                    request.media_options,
                    request.caption,
                    request.media_title,
                    request.description,
                    request.link_label,
                    request.webpage_url,
                ))
                .parse_mode(ParseMode::HTML),
        )
        .reply_markup(InlineKeyboardMarkup::new([[]]));
        let method = match request.target {
            EditTarget::ChatMessage { chat_id, message_id } => method.chat_id(chat_id).message_id(message_id),
            EditTarget::InlineMessage { inline_message_id } => method.inline_message_id(inline_message_id),
        };
        with_retries(self, Some(request.outcome), method, 2, Some(self.timeouts_cfg.send_by_id)).await?;
        Ok(())
    }

    async fn send_media_group(&self, request: SendMediaGroupRequest<'_>) -> Result<Option<SentMessage>, MessengerError> {
        if let [item] = request.items {
            let single = SendMediaByIdRequest {
                outcome: request.outcome,
                media_options: request.media_options,
                chat_id: request.chat_id,
                reply_to_message_id: request.reply_to_message_id,
                remote_id: &item.file_id,
                webpage_url: item.webpage_url.as_ref(),
                link_label: request.link_label,
                caption: request.caption,
                media_title: item.title.as_deref(),
                description: item.description.as_ref(),
            };
            return match item.media_type {
                MediaType::Photo => self.send_photo_by_id(single).await,
                MediaType::Video => self.send_video_by_id(single).await,
                MediaType::Audio => self.send_audio_by_id(single).await,
            }
            .map(Some);
        }
        let (shared_title, shared_description) = if request.shared_caption {
            let title = request
                .items
                .iter()
                .find_map(|item| item.title.as_deref().filter(|title| !title.trim().is_empty()));
            let description = request
                .items
                .iter()
                .filter_map(|item| item.description.as_ref())
                .filter(|description| description.display_text().is_some())
                .min_by_key(|description| !description.is_post_text);
            (title, description)
        } else {
            (None, None)
        };
        let messages = media_groups(
            self,
            Some(request.outcome),
            request.chat_id,
            request
                .items
                .iter()
                .enumerate()
                .map(|(index, item)| -> InputMedia {
                    let caption = if request.shared_caption && index != 0 {
                        None
                    } else {
                        caption_with_link(
                            request.media_options,
                            request.caption,
                            if request.shared_caption {
                                shared_title
                            } else {
                                item.title.as_deref()
                            },
                            shared_description.or(item.description.as_ref()),
                            request.link_label,
                            item.webpage_url.as_ref(),
                        )
                    };
                    let file = item.photo_url().map_or_else(|| InputFile::id(&item.file_id), InputFile::url);
                    match item.media_type {
                        MediaType::Photo => InputMediaPhoto::new(file)
                            .has_spoiler_option(request.media_options.has_spoiler.then_some(true))
                            .caption_option(caption)
                            .parse_mode(ParseMode::HTML)
                            .into(),
                        MediaType::Video => InputMediaVideo::new(file)
                            .has_spoiler_option(request.media_options.has_spoiler.then_some(true))
                            .caption_option(caption)
                            .parse_mode(ParseMode::HTML)
                            .into(),
                        MediaType::Audio => InputMediaAudio::new(file)
                            .caption_option(caption)
                            .parse_mode(ParseMode::HTML)
                            .into(),
                    }
                })
                .collect(),
            request.reply_to_message_id,
            Some(self.timeouts_cfg.send_by_id),
            request.retry_server_errors,
        )
        .await?;
        if messages.len() != request.items.len() {
            return Err(MessengerError::new("Telegram did not confirm every item in the media group"));
        }
        Ok(messages.first().map(|message| SentMessage {
            message_id: message.message_id(),
        }))
    }
}

impl TelegramMessenger {
    async fn send_photo(
        &self,
        outcome: &ExecutionOutcome,
        has_spoiler: bool,
        target: UploadTarget,
        photo: InputFile,
        caption: Option<String>,
        deadline: Instant,
    ) -> Result<Message, MessengerError> {
        if let UploadTarget::Edit { chat_id, message_id } = target {
            let media = InputMediaPhoto::new(photo)
                .has_spoiler_option(has_spoiler.then_some(true))
                .caption_option(caption)
                .parse_mode(ParseMode::HTML);
            self.edit_upload(outcome, chat_id, message_id, media.into(), deadline).await
        } else {
            let method = methods::SendPhoto::new(photo)
                .has_spoiler_option(has_spoiler.then_some(true))
                .chat_id(target.chat_id())
                .disable_notification(true)
                .reply_parameters_option(upload_reply_parameters(target))
                .caption_option(caption)
                .parse_mode(ParseMode::HTML);
            until_upload_deadline(once(self, Some(outcome), method, Some(UPLOAD_TIMEOUT.as_secs_f32())), deadline).await
        }
    }

    async fn edit_upload(
        &self,
        outcome: &ExecutionOutcome,
        chat_id: i64,
        message_id: i64,
        media: InputMedia,
        deadline: Instant,
    ) -> Result<Message, MessengerError> {
        let method = methods::EditMessageMedia::new(media)
            .chat_id(chat_id)
            .message_id(message_id)
            .reply_markup(InlineKeyboardMarkup::new([[]]));
        // A streamed upload cannot be replayed if Telegram rejects the edit.
        match until_upload_deadline(once(self, Some(outcome), method, Some(UPLOAD_TIMEOUT.as_secs_f32())), deadline).await? {
            Either::Left(message) => Ok(message),
            Either::Right(_) => Err(MessengerError::new("Telegram returned no message for a chat media edit")),
        }
    }

    fn uploaded_media(&self, target: UploadTarget, message: &Message) -> Result<UploadedMedia, MessengerError> {
        let message_id = message.message_id();
        let file_id = message
            .video()
            .map(|video| &video.file_id)
            .or_else(|| message.audio().map(|audio| &audio.file_id))
            .or_else(|| message.voice().map(|voice| &voice.file_id))
            .or_else(|| message.photo().and_then(|photos| photos.last()).map(|photo| &photo.file_id))
            .or_else(|| message.document().map(|document| &document.file_id))
            .ok_or_else(|| MessengerError::new("Telegram returned no file ID for uploaded media"))?;
        let message = if let UploadTarget::Staging { chat_id } = target {
            self.spawn_delete_message(chat_id, message_id);
            None
        } else {
            Some(SentMessage { message_id })
        };
        Ok(UploadedMedia {
            remote_id: file_id.clone(),
            message,
        })
    }

    /// Best-effort fire-and-forget delete that logs failures via `error_formatter`.
    /// Used after every "send + auto-delete" upload (the receiver chat is just a
    /// staging area whose messages get deleted once we have the `file_id`).
    fn spawn_delete_message(&self, chat_id: i64, message_id: i64) {
        let messenger = self.clone();
        let error_formatter = self.error_formatter.clone();
        tokio::spawn(async move {
            if let Err(err) = with_retries(&messenger, None, methods::DeleteMessage::new(chat_id, message_id), 0, None).await {
                let err = MessengerError::from(err);
                error!(err = %error_formatter.format(&err), "Delete message error");
            }
        });
    }
}

impl From<TextFormat> for ParseMode {
    fn from(value: TextFormat) -> Self {
        match value {
            TextFormat::Html => ParseMode::HTML,
        }
    }
}

impl From<InlineQueryArticle> for InlineQueryResult {
    fn from(article: InlineQueryArticle) -> Self {
        let mut result = InlineQueryResultArticle::new(
            article.id,
            article.title,
            InputTextMessageContent::new(article.content_text).parse_mode_option(article.content_format.map(ParseMode::from)),
        );

        if let Some(thumbnail_url) = article.thumbnail_url {
            result = result.thumbnail_url(thumbnail_url);
        }
        if let Some(description) = article.description {
            result = result.description(description);
        }
        if let Some(callback_data) = article.callback_data {
            result = result.reply_markup(InlineKeyboardMarkup::new([[
                InlineKeyboardButton::new("...").callback_data(callback_data)
            ]]));
        }

        result.into()
    }
}

impl From<&Keyboard> for InlineKeyboardMarkup {
    fn from(keyboard: &Keyboard) -> Self {
        InlineKeyboardMarkup::new(keyboard.rows.iter().map(|row| {
            row.iter()
                .map(|button| {
                    let telegram_button = InlineKeyboardButton::new(button.text.as_str());
                    match &button.action {
                        ButtonAction::Callback(data) => telegram_button.callback_data(data.as_str()),
                        ButtonAction::Url(url) => telegram_button.url(url.as_str()),
                    }
                })
                .collect::<Vec<_>>()
        }))
    }
}

impl From<&Button> for RichMessageButton {
    fn from(button: &Button) -> Self {
        let rich_button = Self::new(button.text.as_str());
        match &button.action {
            ButtonAction::Callback(data) => rich_button.callback_data(data.as_str()),
            ButtonAction::Url(url) => rich_button.url(url.as_str()),
        }
    }
}

impl From<&RichBlock> for InputRichBlock {
    fn from(block: &RichBlock) -> Self {
        match block {
            RichBlock::Heading(text) => InputRichBlockSectionHeading::new(text.as_str(), 2_u8).into(),
            RichBlock::Paragraph(text) => InputRichBlockParagraph::new(text.as_str()).into(),
            RichBlock::ExpandableBlockquote(text) => {
                InputRichBlockExpandableBlockQuotation::new([InputRichBlockParagraph::new(text.as_str())]).into()
            }
            RichBlock::PhotoSlideshow(slides) => InputRichBlockSlideshow::new(
                slides
                    .iter()
                    .map(|png| InputRichBlockPhoto::new(InputMediaPhoto::new(InputFile::buffered_with_name(png.clone(), "trends.png")))),
            )
            .into(),
            RichBlock::Choice { button, selected, is_best } => {
                let marker = if *selected { "◉" } else { "○" };
                let label = format!("{marker} {}", button.text);
                let style = if *is_best { "success" } else { "primary" };
                InputRichBlockButtons::new([RichMessageButton::from(button).text(label).style(style)])
                    .align("left")
                    .into()
            }
            RichBlock::Buttons(buttons) => InputRichBlockButtons::new(buttons.iter().map(RichMessageButton::from)).into(),
            RichBlock::StyledButtons(buttons) => InputRichBlockButtons::new(buttons.iter().map(|(button, style)| {
                let style = match style {
                    ButtonStyle::Default => None,
                    ButtonStyle::Success => Some("success"),
                    ButtonStyle::Danger => Some("danger"),
                };
                RichMessageButton::from(button).style_option(style)
            }))
            .into(),
        }
    }
}

fn rich_message(blocks: &[RichBlock]) -> InputRichMessage {
    let blocks = blocks.iter().map(InputRichBlock::from).collect::<Vec<_>>();
    InputRichMessage::new().blocks(blocks).skip_entity_detection(true)
}

fn rich_message_error(error: SessionErrorKind) -> MessengerError {
    let rejected = matches!(
        &error,
        SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { .. } | TelegramErrorKind::Forbidden { .. })
    );
    match MessengerError::from(error) {
        MessengerError::Other(message) if rejected => MessengerError::RichMessageRejected(message),
        error => error,
    }
}

// Pressing the button of the screen already shown edits to identical content, which the Bot API rejects.
//  https://github.com/tdlib/telegram-bot-api/blob/e3e9dd8e5b3d7ab8537cd5a10dc31d5ffa8f82d1/telegram-bot-api/Client.cpp#L110-L112
fn is_message_not_modified(error: &SessionErrorKind) -> bool {
    let SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { message }) = error else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    message.contains("message is not modified") || message.contains("message_not_modified")
}

fn media_edit_result(result: Result<(), SessionErrorKind>) -> Result<(), MessengerError> {
    let Err(err) = result else {
        return Ok(());
    };
    if is_message_not_modified(&err) {
        return Ok(());
    }
    if let SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { message }) = &err {
        let message = message.trim().to_ascii_lowercase();
        if matches!(
            message.strip_prefix("bad request: ").unwrap_or(&message),
            "message to edit not found"
                | "message not found"
                | "message can't be edited"
                | "message media can't be edited"
                | "there is no media in the message to edit"
                | "message_id_invalid"
                | "message_author_required"
                | "message_edit_time_expired"
        ) {
            return Err(MessengerError::EditTargetUnavailable(err.to_string().into()));
        }
    }
    Err(err.into())
}

fn reply_parameters(ephemeral: Option<EphemeralMessage>, message_id: Option<i64>) -> Option<ReplyParameters> {
    match ephemeral {
        Some(target) => target
            .reply_to_ephemeral_message_id
            .map(|id| ReplyParameters::new().ephemeral_message_id(id)),
        None => message_id
            .filter(|&id| id > 0)
            .map(|id| ReplyParameters::new().message_id(id).allow_sending_without_reply(true)),
    }
}

fn upload_reply_parameters(target: UploadTarget) -> Option<ReplyParameters> {
    match target {
        UploadTarget::Reply { message_id, .. } => Some(ReplyParameters::new().message_id(message_id).allow_sending_without_reply(true)),
        _ => None,
    }
}

fn upload_caption(
    target: UploadTarget,
    media_options: MediaOptions,
    caption: Option<&str>,
    media_title: Option<&str>,
    description: Option<&MediaDescription>,
    link_label: Option<&str>,
    webpage_url: &Url,
) -> Option<String> {
    match target {
        UploadTarget::Staging { .. } => link_label.map(|label| media_link(webpage_url, label)),
        _ => caption_with_link(media_options, caption, media_title, description, link_label, Some(webpage_url)),
    }
}

/// A custom caption or a quote containing the source title and description, with an optional link.
fn caption_with_link(
    media_options: MediaOptions,
    caption: Option<&str>,
    media_title: Option<&str>,
    description: Option<&MediaDescription>,
    link_label: Option<&str>,
    webpage_url: Option<&Url>,
) -> Option<String> {
    let link = webpage_url.zip(link_label).map(|(url, label)| media_link(url, label));
    let caption = caption.filter(|_| !media_options.hide_caption);
    let separator = if caption.is_some() { "\n\n" } else { "\n" };
    let caption = caption.map(ToOwned::to_owned).or_else(|| {
        let is_post_text = description.is_some_and(|description| description.is_post_text);
        let source_text = description.map(|description| description.text.as_str());
        let title = display_media_title(media_title, source_text).filter(|_| !media_options.hide_title);
        let description = description
            .filter(|_| is_post_text || !media_options.hide_caption)
            .and_then(MediaDescription::display_text);
        // One line break and two invisible characters precede the visible link.
        let footer_units = webpage_url.zip(link_label).map_or(0, |(_, label)| 3 + label.encode_utf16().count());
        let limit = CAPTION_UNITS.saturating_sub(footer_units);
        let (mut body, title_units) = caption_title(title, description, limit);
        if let Some(description) = description.filter(|_| limit > title_units) {
            let remaining = limit - title_units;
            if is_post_text {
                body.push_str(&html_quote(truncate_text(description, remaining)));
            } else {
                body.push_str(&description::render(description, remaining));
            }
        }
        (!body.is_empty()).then(|| html_expandable_blockquote(body))
    });
    match (caption, link) {
        (Some(caption), Some(link)) => Some(format!("{caption}{separator}{link}")),
        (Some(text), None) | (None, Some(text)) => Some(text),
        (None, None) => None,
    }
}

#[allow(clippy::cast_sign_loss)]
async fn once<T>(
    messenger: &TelegramMessenger,
    outcome: Option<&ExecutionOutcome>,
    method: T,
    request_timeout: Option<f32>,
) -> Result<T::Return, SessionErrorKind>
where
    T: TelegramMethod + Send + Sync,
    T::Method: Send + Sync,
{
    wait_for_request(&messenger.limits, outcome).await;
    perform_request(messenger, outcome, method, request_timeout).await
}

async fn wait_for_request(limits: &Mutex<RequestLimits>, outcome: Option<&ExecutionOutcome>) {
    loop {
        let mut limits = limits.lock().await;
        let ready = limits.cooldown_until.max(limits.next_request);
        if ready <= Instant::now() {
            limits.next_request = Instant::now() + REQUEST_INTERVAL;
            break;
        }
        drop(limits);
        // Intentional Telegram waiting keeps the queue delivery alive, not its media deadline.
        if let Some(outcome) = outcome {
            outcome.record_progress();
        }
        tokio::time::sleep_until(ready.min(Instant::now() + WAIT_LIVENESS_INTERVAL)).await;
    }
}

async fn perform_request<T>(
    messenger: &TelegramMessenger,
    outcome: Option<&ExecutionOutcome>,
    method: T,
    request_timeout: Option<f32>,
) -> Result<T::Return, SessionErrorKind>
where
    T: TelegramMethod + Send + Sync,
    T::Method: Send + Sync,
{
    let result = if let Some(request_timeout) = request_timeout {
        messenger.bot.send_with_timeout(method, request_timeout).await
    } else {
        messenger.bot.send(method).await
    };
    if let Some(delay) = result.as_ref().err().and_then(telegram_retry_after) {
        let mut limits = messenger.limits.lock().await;
        limits.cooldown_until = limits.cooldown_until.max(Instant::now() + delay);
    }
    if result.is_ok() {
        if let Some(outcome) = outcome {
            outcome.record_progress();
        }
    }
    result
}

fn telegram_retry_after(error: &SessionErrorKind) -> Option<Duration> {
    let seconds = match error {
        SessionErrorKind::Telegram(TelegramErrorKind::RetryAfter { retry_after, .. }) => u32::try_from(*retry_after).ok()?,
        SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { message }) => {
            // The local Bot API can return a flood wait as HTTP 400 without response parameters.
            let message = message.trim().to_ascii_lowercase();
            let message = message.strip_prefix("bad request: ").unwrap_or(&message);
            message.strip_prefix("too many requests: retry after ")?.parse::<u32>().ok()?
        }
        _ => return None,
    };
    (seconds > 0).then(|| Duration::from_secs(u64::from(seconds)))
}

fn upload_stream(stream: MediaByteStream, outcome: ExecutionOutcome) -> impl Stream<Item = Result<Bytes, io::Error>> + Send + Sync + Unpin {
    stream.into_inner().inspect(move |item| {
        if matches!(item, Ok(bytes) if !bytes.is_empty()) {
            outcome.record_progress();
        }
    })
}

async fn until_upload_deadline<T>(
    upload: impl Future<Output = Result<T, SessionErrorKind>>,
    deadline: Instant,
) -> Result<T, MessengerError> {
    tokio::time::timeout_at(deadline, upload)
        .await
        .map_err(|_| MessengerError::new("Media execution exceeded the per-media time limit"))?
        .map_err(Into::into)
}

#[allow(clippy::cast_sign_loss)]
async fn with_retries<T>(
    messenger: &TelegramMessenger,
    outcome: Option<&ExecutionOutcome>,
    method: T,
    max_retries: u8,
    request_timeout: Option<f32>,
) -> Result<T::Return, SessionErrorKind>
where
    T: TelegramMethod + Clone + Send + Sync,
    T::Method: Send + Sync,
{
    let cur_retry_count = AtomicU8::new(0);

    backoff::future::retry(ExponentialBackoff::default(), || async {
        match once(messenger, outcome, method.clone(), request_timeout).await {
            Ok(res) => Ok(res),
            Err(err) if telegram_retry_after(&err).is_some() => {
                warn!(error = %err, "Waiting for Telegram cooldown");
                // The shared request gate owns this wait and records queue liveness.
                Err(backoff::Error::retry_after(err, Duration::ZERO))
            }
            Err(err) => Err(match err {
                SessionErrorKind::Telegram(TelegramErrorKind::ServerError { .. } | TelegramErrorKind::MigrateToChat { .. }) => {
                    cur_retry_count.fetch_add(1, Relaxed);
                    if cur_retry_count.load(Relaxed) > max_retries {
                        backoff::Error::permanent(err)
                    } else {
                        backoff::Error::transient(err)
                    }
                }
                _ => backoff::Error::permanent(err),
            }),
        }
    })
    .await
}

/// Telegram media groups are limited to 10 items; continue past failed batches,
/// but report a partial send to the caller after processing the list.
async fn media_groups(
    messenger: &TelegramMessenger,
    outcome: Option<&ExecutionOutcome>,
    chat_id: impl Into<ChatIdKind>,
    input_media_list: Vec<impl Into<InputMedia>>,
    reply_to_message_id: Option<i64>,
    request_timeout: Option<f32>,
    retry_server_errors: bool,
) -> Result<Box<[Message]>, MessengerError> {
    use proto::MAX_MEDIA_GROUP;

    let chat_id = chat_id.into();
    let input_media_len = input_media_list.len();

    if input_media_len == 0 {
        return Ok(Box::new([]));
    }

    let mut messages = Vec::with_capacity(input_media_len);
    let mut remaining = input_media_list.into_iter().map(Into::into).collect::<Vec<InputMedia>>();
    let mut failures = vec![];

    while !remaining.is_empty() {
        // Keep two items for the last group instead of sending an invalid singleton.
        let group_len = if remaining.len() == MAX_MEDIA_GROUP + 1 {
            MAX_MEDIA_GROUP - 1
        } else {
            remaining.len().min(MAX_MEDIA_GROUP)
        };
        let start = input_media_len - remaining.len();
        match send_media_group(
            messenger,
            outcome,
            &chat_id,
            remaining.drain(..group_len).collect(),
            reply_to_message_id,
            request_timeout,
            retry_server_errors,
        )
        .await
        {
            Ok(new_messages) => messages.extend(new_messages),
            Err(err) => {
                warn!("Skip {group_len} media count to send");
                failures.push((start..start + group_len, MessengerError::from(err)));
            }
        }
    }

    if !failures.is_empty() {
        return Err(MessengerError::PartialGroup {
            sent: messages.len(),
            total: input_media_len,
            failures,
        });
    }
    Ok(messages.into())
}

async fn send_media_group(
    messenger: &TelegramMessenger,
    outcome: Option<&ExecutionOutcome>,
    chat_id: &ChatIdKind,
    media_group: Vec<InputMedia>,
    reply_to_message_id: Option<i64>,
    request_timeout: Option<f32>,
    retry_server_errors: bool,
) -> Result<Box<[Message]>, SessionErrorKind> {
    // A group with external photos can fall back after Telegram explicitly rejects the URLs.
    // Avoid preceding that rejection with a retry whose outcome could be ambiguous.
    let has_photo_url = media_group
        .iter()
        .any(|item| matches!(item, InputMedia::Photo(photo) if matches!(photo.media, InputFile::Url(_))));
    with_retries(
        messenger,
        outcome,
        SendMediaGroup::new(chat_id.clone(), media_group)
            .disable_notification(true)
            .reply_parameters_option(reply_to_message_id.map(|id| ReplyParameters::new().message_id(id).allow_sending_without_reply(true))),
        if retry_server_errors && !has_photo_url { 3 } else { 0 },
        request_timeout,
    )
    .await
}

#[cfg(test)]
mod upload_deadline_tests {
    use super::*;
    use futures_util::stream;

    #[tokio::test(start_paused = true)]
    async fn each_playlist_upload_has_a_fresh_hard_budget() {
        let started = Instant::now();
        for _ in 0..10 {
            let upload = async {
                tokio::time::sleep(Duration::from_secs(8)).await;
                Ok::<_, SessionErrorKind>(())
            };
            until_upload_deadline(upload, Instant::now() + Duration::from_secs(10))
                .await
                .unwrap();
        }
        assert_eq!(started.elapsed(), Duration::from_secs(80));
    }

    #[tokio::test(start_paused = true)]
    async fn progress_does_not_extend_an_upload_deadline() {
        let outcome = ExecutionOutcome::default();
        let upload = async {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                outcome.record_progress();
            }
            std::future::pending::<Result<(), SessionErrorKind>>().await
        };
        let started = Instant::now();
        let error = until_upload_deadline(upload, started + Duration::from_millis(500))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("time limit"));
        assert_eq!(started.elapsed(), Duration::from_millis(500));
    }

    #[tokio::test]
    async fn consumed_upload_bytes_report_progress_even_on_another_task() {
        let outcome = ExecutionOutcome::default();
        let mut updates = outcome.subscribe_progress();
        let upload = upload_stream(MediaByteStream::new(stream::iter([Ok(Bytes::from_static(b"media"))])), outcome);
        let bytes = tokio::spawn(async move { upload.collect::<Vec<_>>().await }).await.unwrap();
        assert_eq!(bytes.len(), 1);
        tokio::time::timeout(Duration::from_secs(1), updates.changed())
            .await
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::*;
    use crate::{
        entities::MediaInPlaylist,
        services::{messenger::Button, queue::test_support::Fixture},
    };
    use futures_util::stream;
    use serde_json::json;
    use std::{borrow::Cow, net::SocketAddr};
    use telers::{
        client::{
            telegram::{APIServer, BareFilesPathWrapper},
            Reqwest,
        },
        utils::text::html_bold,
    };
    use tempfile::TempDir;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
        time::{pause, resume},
    };

    #[test]
    fn media_edit_fallback_requires_a_definitive_target_rejection() {
        let bad_request = |message: &str| SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { message: message.into() });

        assert!(media_edit_result(Err(bad_request("Bad Request: MESSAGE_NOT_MODIFIED"))).is_ok());
        assert!(matches!(
            media_edit_result(Err(bad_request("Bad Request: Message media can't be edited"))),
            Err(MessengerError::EditTargetUnavailable(_))
        ));
        assert!(matches!(
            media_edit_result(Err(bad_request("Bad Request: wrong file identifier specified"))),
            Err(MessengerError::Other(_))
        ));
        assert!(matches!(
            media_edit_result(Err(SessionErrorKind::Telegram(TelegramErrorKind::NetworkError {
                message: "Synthetic request timeout".into(),
            }))),
            Err(MessengerError::Other(_))
        ));
    }

    #[test]
    fn photo_url_fetch_rejection_is_recognized_from_telegram_bad_request() {
        let bad_request = |message: &str| SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { message: message.into() });
        assert!(matches!(
            MessengerError::from(bad_request("Bad Request: failed to get HTTP URL content")),
            MessengerError::MediaUrlFetchFailed(_)
        ));
        assert!(matches!(
            MessengerError::from(bad_request("Bad Request: wrong type of the web page content")),
            MessengerError::Other(_)
        ));
    }

    #[tokio::test]
    async fn photo_url_group_does_not_repeat_an_ambiguous_server_error() {
        let fixture = Fixture::new().await;
        let response = json!({"ok": false, "error_code": 500, "description": "Synthetic ambiguous failure"});
        let server = reply_once("500 Internal Server Error", &response.to_string()).await;
        let messenger = test_messenger(server.address, &fixture);
        let items = vec![
            InputMediaPhoto::new(InputFile::id("synthetic-photo-id")),
            InputMediaPhoto::new(InputFile::url("https://example.test/photo.jpg")),
        ];
        let error = media_groups(&messenger, None, 1, items, None, Some(5.0), true).await.unwrap_err();
        let MessengerError::PartialGroup { sent: 0, failures, .. } = error else {
            panic!("Expected an unconfirmed album");
        };
        assert!(failures[0].1.to_string().contains("Synthetic ambiguous failure"));
        server.request.await.unwrap();
    }

    #[tokio::test]
    async fn media_groups_report_a_failed_batch_without_sending_a_singleton_group() {
        let fixture = Fixture::new().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut group_sizes = Vec::new();
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await;
                let media_start = request
                    .windows(b"name=\"media\"\r\n\r\n".len())
                    .position(|bytes| bytes == b"name=\"media\"\r\n\r\n")
                    .unwrap()
                    + b"name=\"media\"\r\n\r\n".len();
                let media_end = request[media_start..].windows(4).position(|bytes| bytes == b"\r\n--").unwrap() + media_start;
                let media: Vec<serde_json::Value> = serde_json::from_slice(&request[media_start..media_end]).unwrap();
                let size = media.len();
                group_sizes.push(size);
                let (status, body) = if index == 0 {
                    let messages = (0..size)
                        .map(|id| serde_json::json!({"message_id": id + 1, "date": 1, "chat": {"id": 1, "type": "private"}}))
                        .collect::<Vec<_>>();
                    ("200 OK", serde_json::json!({"ok": true, "result": messages}).to_string())
                } else {
                    (
                        "400 Bad Request",
                        serde_json::json!({"ok": false, "error_code": 400, "description": "Synthetic group rejection"}).to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            group_sizes
        });
        let messenger = test_messenger(address, &fixture);
        let items = (0..11)
            .map(|index| InputMediaPhoto::new(InputFile::id(format!("synthetic-{index}"))))
            .collect();
        let error = media_groups(&messenger, None, 1, items, None, Some(5.0), true).await.unwrap_err();
        let MessengerError::PartialGroup {
            sent: 9,
            total: 11,
            failures,
        } = error
        else {
            panic!("Expected partial delivery")
        };
        assert_eq!(failures[0].0, 9..11);
        assert!(failures[0].1.to_string().contains("Synthetic group rejection"));
        assert_eq!(server.await.unwrap(), vec![9, 2]);
    }

    #[tokio::test]
    async fn mixed_album_keeps_the_post_order_and_has_one_caption() {
        let fixture = Fixture::new().await;
        let response = serde_json::json!({"ok":true,"result":[
            {"message_id":42,"date":1,"chat":{"id":1,"type":"private"}},
            {"message_id":43,"date":1,"chat":{"id":1,"type":"private"}}
        ]})
        .to_string();
        let server = reply_once("200 OK", &response).await;
        let messenger = test_messenger(server.address, &fixture);
        let photo_url = "https://cdn.example.test/photo.jpg";
        let items = [(1, MediaType::Photo), (2, MediaType::Video)].map(|(playlist_index, media_type)| MediaInPlaylist {
            source_id: None,
            media_type,
            playlist_index,
            file_id: if media_type == MediaType::Photo {
                photo_url.into()
            } else {
                "file-1".into()
            },
            webpage_url: Some(Url::parse("https://example.test/post").unwrap()),
            title: (media_type == MediaType::Video).then(|| "Synthetic <title>".into()),
            description: (media_type == MediaType::Video).then(|| MediaDescription {
                text: "Synthetic <caption>".into(),
                is_post_text: true,
            }),
        });
        let sent = messenger
            .send_media_group(SendMediaGroupRequest {
                outcome: &ExecutionOutcome::default(),
                media_options: MediaOptions {
                    has_spoiler: true,
                    start_timestamp: Some(4),
                    ..MediaOptions::default()
                },
                shared_caption: true,
                chat_id: 1,
                reply_to_message_id: Some(7),
                items: &items,
                link_label: Some("Link"),
                caption: None,
                retry_server_errors: true,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent.message_id, 42);
        let request = server.request.await.unwrap();
        assert!(request.contains("/sendMediaGroup "));
        let media = request.split_once("name=\"media\"\r\n\r\n").unwrap().1;
        let media: serde_json::Value = serde_json::from_str(media.split_once("\r\n--").unwrap().0).unwrap();
        assert_eq!(media[0]["has_spoiler"], true);
        assert_eq!(media[1]["has_spoiler"], true);
        assert!(media[0].get("start_timestamp").is_none());
        assert_eq!(media[0]["type"], "photo");
        assert_eq!(media[0]["media"], photo_url);
        assert!(media[0]["caption"]
            .as_str()
            .unwrap()
            .starts_with("<blockquote expandable><b>Synthetic &lt;title&gt;</b>\nSynthetic &lt;caption&gt;</blockquote>"));
        assert_eq!(media[1]["type"], "video");
        assert_eq!(media[1]["media"], "file-1");
        assert!(media[1]["caption"].is_null());
    }

    #[tokio::test]
    async fn media_playlists_return_the_first_delivered_message() {
        let fixture = Fixture::new().await;
        let server = reply_once(
            "200 OK",
            r#"{"ok":true,"result":{"message_id":1,"date":1,"chat":{"id":1,"type":"private"}}}"#,
        )
        .await;
        let messenger = test_messenger(server.address, &fixture);
        let sent = messenger
            .send_media_group(SendMediaGroupRequest {
                outcome: &ExecutionOutcome::default(),
                media_options: MediaOptions {
                    hide_caption: false,
                    ..MediaOptions::default()
                },
                shared_caption: false,
                chat_id: 1,
                reply_to_message_id: None,
                items: &[MediaInPlaylist {
                    source_id: None,
                    media_type: MediaType::Photo,
                    playlist_index: 1,
                    file_id: "synthetic-photo".into(),
                    webpage_url: None,
                    title: None,
                    description: Some(MediaDescription {
                        text: "  Synthetic <photo> & description  ".into(),
                        is_post_text: false,
                    }),
                }],
                link_label: None,
                caption: None,
                retry_server_errors: true,
            })
            .await
            .unwrap();
        assert_eq!(sent.unwrap().message_id, 1);
        let request = server.request.await.unwrap();
        assert!(request.contains("/sendPhoto "));
        assert!(request.contains("<blockquote expandable>Synthetic &lt;photo&gt; &amp; description</blockquote>"));

        let url = Url::parse("https://example.test/first").unwrap();
        let server = reply_once(
            "200 OK",
            r#"{"ok":true,"result":[{"message_id":42,"date":1,"chat":{"id":1,"type":"private"}},{"message_id":43,"date":1,"chat":{"id":1,"type":"private"}}]}"#,
        )
        .await;
        let messenger = test_messenger(server.address, &fixture);
        let sent = messenger
            .send_media_group(SendMediaGroupRequest {
                outcome: &ExecutionOutcome::default(),
                media_options: MediaOptions {
                    hide_caption: false,
                    ..MediaOptions::default()
                },
                shared_caption: false,
                chat_id: 1,
                reply_to_message_id: None,
                items: &[
                    MediaInPlaylist {
                        source_id: None,
                        media_type: MediaType::Photo,
                        playlist_index: 1,
                        file_id: "synthetic-first-photo".into(),
                        webpage_url: Some(url.clone()),
                        title: Some("<A>".into()),
                        description: Some(MediaDescription {
                            text: "😀".repeat(512),
                            is_post_text: false,
                        }),
                    },
                    MediaInPlaylist {
                        source_id: None,
                        media_type: MediaType::Photo,
                        playlist_index: 2,
                        file_id: "synthetic-second-photo".into(),
                        webpage_url: None,
                        title: None,
                        description: Some(MediaDescription {
                            text: " \n\t ".into(),
                            is_post_text: false,
                        }),
                    },
                ],
                link_label: Some("Ссылка"),
                caption: None,
                retry_server_errors: true,
            })
            .await
            .unwrap();
        assert_eq!(sent.unwrap().message_id, 42);
        let request = server.request.await.unwrap();
        assert!(request.contains("/sendMediaGroup "));
        let media = request.split_once("name=\"media\"\r\n\r\n").unwrap().1;
        let media: serde_json::Value = serde_json::from_str(media.split_once("\r\n--").unwrap().0).unwrap();
        assert_eq!(
            media[0]["caption"],
            format!(
                "<blockquote expandable><b>&lt;A&gt;</b>\n{}…</blockquote>\n{}",
                "😀".repeat(505),
                media_link(&url, "Ссылка"),
            )
        );
        assert!(media[1]["caption"].is_null());
        let sent = messenger
            .send_media_group(SendMediaGroupRequest {
                outcome: &ExecutionOutcome::default(),
                media_options: MediaOptions::default(),
                shared_caption: false,
                chat_id: 1,
                reply_to_message_id: None,
                items: &[],
                link_label: None,
                caption: None,
                retry_server_errors: true,
            })
            .await
            .unwrap();
        assert!(sent.is_none());
    }

    #[tokio::test]
    async fn video_upload_replaces_progress_with_stream_and_thumbnail() {
        let fixture = Fixture::new().await;
        let response = json!({"ok": true, "result": {
            "message_id": 7, "date": 1, "chat": {"id": 321, "type": "private"},
            "video": {"file_id": "video-id", "file_unique_id": "unique-id", "width": 640, "height": 360, "duration": 8}
        }});
        let server = reply_once("200 OK", &response.to_string()).await;
        let temp_dir = TempDir::new().unwrap();
        let url = Url::parse("https://example.test/video").unwrap();
        let uploaded = test_messenger(server.address, &fixture)
            .upload_video(UploadVideoRequest {
                outcome: &ExecutionOutcome::default(),
                media_options: MediaOptions {
                    has_spoiler: true,
                    start_timestamp: Some(4),
                    hide_caption: false,
                    ..MediaOptions::default()
                },
                target: UploadTarget::Edit {
                    chat_id: 321,
                    message_id: 7,
                },
                media_for_upload: MediaForUpload {
                    path: temp_dir.path().join("media.mp4"),
                    thumb_stream: Some(MediaByteStream::new(stream::iter([Ok(Bytes::from_static(b"synthetic thumbnail"))]))),
                    temp_dir,
                    stream: MediaByteStream::new(stream::iter([Ok(Bytes::from_static(b"synthetic media"))])),
                    deadline: Instant::now() + Duration::from_secs(10),
                },
                name: "Synthetic video",
                width: Some(640),
                height: Some(360),
                duration: Some(8),
                media_title: Some("Source & title"),
                description: Some(&MediaDescription {
                    text: "**Description**".into(),
                    is_post_text: false,
                }),
                webpage_url: &url,
                link_label: None,
            })
            .await
            .unwrap();
        assert_eq!(uploaded.remote_id.as_ref(), "video-id");
        assert_eq!(uploaded.message.unwrap().message_id, 7);
        let request = server.request.await.unwrap();
        assert!(request.contains("/editMessageMedia "));
        assert!(request.contains(r#""start_timestamp":4"#));
        assert!(request.contains(r#""has_spoiler":true"#));
        assert!(request.contains("synthetic media") && request.contains("synthetic thumbnail"));
        assert_eq!(request.matches("attach://").count(), 2);
        assert!(request.contains(r"<blockquote expandable><b>Source &amp; title</b>\n<b>Description</b></blockquote>"));
        assert!(!request.contains(url.as_str()));
    }

    #[tokio::test]
    async fn cached_video_options_apply_only_to_the_current_job() {
        let fixture = Fixture::new().await;
        let response = json!({"ok":true,"result":{"message_id":1,"date":1,"chat":{"id":1,"type":"private"}}});
        for enabled in [true, false] {
            let server = reply_once("200 OK", &response.to_string()).await;
            let messenger = test_messenger(server.address, &fixture);
            messenger
                .send_video_by_id(SendMediaByIdRequest {
                    outcome: &ExecutionOutcome::default(),
                    media_options: MediaOptions {
                        has_spoiler: enabled,
                        start_timestamp: enabled.then_some(125),
                        hide_title: !enabled,
                        ..MediaOptions::default()
                    },
                    chat_id: 1,
                    reply_to_message_id: None,
                    remote_id: "synthetic-video",
                    webpage_url: None,
                    link_label: None,
                    caption: None,
                    media_title: Some("Cached & title"),
                    description: Some(&MediaDescription {
                        text: "Cached description".into(),
                        is_post_text: false,
                    }),
                })
                .await
                .unwrap();
            let request = server.request.await.unwrap();
            assert_eq!(request.contains("name=\"start_timestamp\"\r\n\r\n125"), enabled);
            assert_eq!(request.contains("name=\"has_spoiler\"\r\n\r\ntrue"), enabled);
            assert_eq!(
                request.contains("<blockquote expandable><b>Cached &amp; title</b></blockquote>"),
                enabled
            );
            assert!(!request.contains("Cached description"));
        }
    }

    #[test]
    fn descriptions_follow_caption_visibility() {
        let description = MediaDescription {
            text: "Synthetic & caption".into(),
            is_post_text: false,
        };
        for hide_caption in [false, true] {
            let caption = caption_with_link(
                MediaOptions {
                    hide_caption,
                    ..MediaOptions::default()
                },
                None,
                None,
                Some(&description),
                None,
                None,
            );
            assert_eq!(
                caption.as_deref(),
                (!hide_caption).then_some("<blockquote expandable>Synthetic &amp; caption</blockquote>")
            );
        }
    }

    #[test]
    fn caption_and_title_visibility_are_independent() {
        let url = Url::parse("https://example.test/media").unwrap();
        let link = media_link(&url, "Link");
        for (hide_title, hide_caption, quote) in [
            (false, false, Some("<b>A &lt;title&gt;</b>\n<b>Details</b>")),
            (true, false, Some("<b>Details</b>")),
            (false, true, Some("<b>A &lt;title&gt;</b>")),
            (true, true, None),
        ] {
            let caption = caption_with_link(
                MediaOptions {
                    hide_caption,
                    hide_title,
                    ..MediaOptions::default()
                },
                None,
                Some(" A <title> "),
                Some(&MediaDescription {
                    text: "**Details**".into(),
                    is_post_text: false,
                }),
                Some("Link"),
                Some(&url),
            );
            let expected = quote.map_or_else(|| link.clone(), |quote| format!("{}\n{link}", html_expandable_blockquote(quote)));
            assert_eq!(caption.as_deref(), Some(expected.as_str()));
        }

        let captions_on = MediaOptions {
            hide_caption: false,
            ..MediaOptions::default()
        };
        for hide_caption in [false, true] {
            let text = "Same text";
            let quote = caption_with_link(
                MediaOptions {
                    hide_caption,
                    ..captions_on
                },
                None,
                Some(text),
                Some(&MediaDescription {
                    text: text.into(),
                    is_post_text: false,
                }),
                None,
                None,
            );
            assert_eq!(quote, (!hide_caption).then(|| html_expandable_blockquote(text)));
        }
        assert_eq!(
            caption_with_link(captions_on, None, Some("Only title"), None, None, None),
            Some(html_expandable_blockquote(html_bold("Only title")))
        );

        let description = MediaDescription {
            text: "Provided to YouTube by Synthetic Distributor\n\nAuto-generated by YouTube.".into(),
            is_post_text: true,
        };
        for (title, expected) in [("Provided to YouTube by Synthetic…", None), ("Source title", Some("Source title"))] {
            let caption = caption_with_link(captions_on, None, Some(title), Some(&description), None, None);
            assert_eq!(caption, expected.map(|title| html_expandable_blockquote(html_bold(title))));
        }
    }

    #[tokio::test]
    async fn media_edits_support_chat_and_inline_targets() {
        let fixture = Fixture::new().await;
        let url = Url::parse("https://example.test/media?a=1&b=2").unwrap();
        let base_text = "<b>Synthetic artist — Synthetic song</b>";
        let description = concat!(
            "  **Source** *details*\n**[Documentation](https://docs.example.test/?a=1&b=2)**\n\n",
            "Unsafe [link](javascript:alert) & <iframe src=\"unsafe\">\n",
            "**Unclosed and [broken](https://example.test  "
        );
        let description_html = concat!(
            "<blockquote expandable><b>Source &amp; title</b>\n<b>Source</b> <i>details</i>\n",
            "<b><a href=\"https://docs.example.test/?a=1&amp;b=2\">Documentation</a></b>\n\n",
            "Unsafe link &amp; &lt;iframe src=\"unsafe\"&gt;\n",
            "**Unclosed and [broken](https://example.test</blockquote>"
        );
        for kind in ["video", "audio", "photo"] {
            for is_inline in [false, true] {
                for link_label in [None, Some("Link")] {
                    let body = if is_inline {
                        r#"{"ok":true,"result":true}"#
                    } else {
                        r#"{"ok":true,"result":{"message_id":7,"date":1,"chat":{"id":321,"type":"private"}}}"#
                    };
                    let server = reply_once("200 OK", body).await;
                    let target = if is_inline {
                        EditTarget::InlineMessage {
                            inline_message_id: "synthetic-inline-message",
                        }
                    } else {
                        EditTarget::ChatMessage {
                            chat_id: 321,
                            message_id: 7,
                        }
                    };
                    let caption = (!is_inline).then_some(base_text);
                    let input = EditMediaByIdRequest {
                        outcome: &ExecutionOutcome::default(),
                        media_options: MediaOptions {
                            has_spoiler: true,
                            start_timestamp: Some(12),
                            hide_caption: false,
                            ..MediaOptions::default()
                        },
                        target,
                        remote_id: "synthetic-file-id",
                        webpage_url: Some(&url),
                        link_label,
                        caption,
                        media_title: Some("Source & title"),
                        description: Some(&MediaDescription {
                            text: description.into(),
                            is_post_text: false,
                        }),
                    };
                    let messenger = test_messenger(server.address, &fixture);
                    match kind {
                        "video" => messenger.edit_video_by_id(input).await,
                        "audio" => messenger.edit_audio_by_id(input).await,
                        _ => messenger.edit_photo_by_id(input).await,
                    }
                    .unwrap();
                    let request = server.request.await.unwrap();
                    assert!(request.contains("/editMessageMedia "));
                    assert!(request.contains(r#""inline_keyboard":[[]]"#));
                    if is_inline {
                        assert!(request.contains("name=\"inline_message_id\"\r\n\r\nsynthetic-inline-message"));
                        assert!(!request.contains("name=\"chat_id\""));
                    } else {
                        assert!(request.contains("name=\"chat_id\"\r\n\r\n321"));
                        assert!(request.contains("name=\"message_id\"\r\n\r\n7"));
                        assert!(!request.contains("name=\"inline_message_id\""));
                    }
                    let media = request.split_once("name=\"media\"\r\n\r\n").unwrap().1;
                    let media = media.split_once("\r\n--").unwrap().0;
                    let media: serde_json::Value = serde_json::from_str(media).unwrap();
                    assert_eq!(media["type"], kind);
                    assert_eq!(
                        media.get("has_spoiler").and_then(serde_json::Value::as_bool),
                        (kind != "audio").then_some(true)
                    );
                    assert_eq!(
                        media.get("start_timestamp").and_then(serde_json::Value::as_i64),
                        (kind == "video").then_some(12)
                    );
                    assert_eq!(media["media"], "synthetic-file-id");
                    assert_eq!(media["parse_mode"], "HTML");
                    if kind == "video" {
                        assert_eq!(media["supports_streaming"], true);
                    }
                    let actual_caption = media["caption"].as_str().unwrap_or_default();
                    assert_eq!(actual_caption.contains(base_text), caption.is_some());
                    assert_eq!(actual_caption.contains(description_html), caption.is_none(), "{actual_caption}");
                    assert_eq!(actual_caption.contains(url.as_str()), link_label.is_some());
                    if caption.is_some() && link_label.is_some() {
                        assert!(actual_caption.starts_with(&format!("{base_text}\n\n")));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn post_text_and_caption_edits_keep_the_source_footer_and_content() {
        let fixture = Fixture::new().await;
        let text = concat!(
            "<blockquote>Synthetic post &amp; content</blockquote>\n\n",
            "<a href=\"https://example.test/post?a=1&amp;b=2\">Link</a>"
        );
        let server = reply_once(
            "200 OK",
            r#"{"ok":true,"result":{"message_id":1,"date":1,"chat":{"id":1,"type":"private"}}}"#,
        )
        .await;
        test_messenger(server.address, &fixture)
            .send_text(SendTextRequest {
                outcome: None,
                chat_id: 1,
                message_thread_id: None,
                reply_to_message_id: Some(7),
                text,
                ephemeral: None,
                format: Some(TextFormat::Html),
                disable_link_preview: true,
            })
            .await
            .unwrap();
        let request = server.request.await.unwrap();
        assert!(request.contains("/sendMessage "));
        assert!(request.contains("name=\"text\""));
        assert!(request.contains(text));
        assert!(request.contains("HTML"));
        assert!(!request.contains("name=\"reply_markup\""));
        assert!(!request.contains(r#""url":"https://example.test/post"#));
        assert!(request.contains(r#""message_id":7"#));
        assert!(request.contains(r#""is_disabled":true"#));

        for as_caption in [true, false] {
            for (is_inline, clear_inline_keyboard) in [(false, false), (true, false), (true, true)] {
                let server = reply_once("200 OK", r#"{"ok":true,"result":true}"#).await;
                let target = if is_inline {
                    EditTarget::InlineMessage {
                        inline_message_id: "synthetic-inline-message",
                    }
                } else {
                    EditTarget::ChatMessage {
                        chat_id: 321,
                        message_id: 7,
                    }
                };
                let messenger = test_messenger(server.address, &fixture);
                if as_caption {
                    messenger
                        .edit_caption(EditCaptionRequest {
                            outcome: None,
                            target,
                            text,
                            format: Some(TextFormat::Html),
                            clear_inline_keyboard,
                        })
                        .await
                } else {
                    messenger
                        .edit_text(EditTextRequest {
                            outcome: None,
                            is_progress: false,
                            target,
                            text,
                            format: Some(TextFormat::Html),
                            disable_link_preview: true,
                            clear_inline_keyboard,
                        })
                        .await
                }
                .unwrap();
                let request = server.request.await.unwrap();
                let (method, field) = if as_caption {
                    ("editMessageCaption", "caption")
                } else {
                    ("editMessageText", "text")
                };
                assert!(request.contains(&format!("/{method} ")));
                assert!(request.contains(&format!("name=\"{field}\"")));
                assert!(request.contains(text));
                assert!(request.contains("HTML"));
                if clear_inline_keyboard {
                    assert!(request.contains(r#""inline_keyboard":[[]]"#));
                } else {
                    assert!(!request.contains("name=\"reply_markup\""));
                }
                assert!(!request.contains(r#""url":"https://example.test/post"#));
                assert!(!request.contains("name=\"media\""));
                if is_inline {
                    assert!(request.contains("synthetic-inline-message"));
                } else {
                    assert!(request.contains("name=\"chat_id\"\r\n\r\n321"));
                    assert!(request.contains("name=\"message_id\"\r\n\r\n7"));
                }
                if !as_caption {
                    assert!(request.contains(r#""is_disabled":true"#));
                }
            }
        }
    }

    #[tokio::test]
    async fn administrator_checks_accept_owners_and_administrators_and_reject_other_users() {
        let fixture = Fixture::new().await;
        let body = json!({
            "ok": true,
            "result": [
                {
                    "status": "creator",
                    "user": {
                        "id": 1,
                        "is_bot": false,
                        "first_name": "Synthetic owner"
                    },
                    "is_anonymous": false
                },
                {
                    "status": "administrator",
                    "user": {
                        "id": 2,
                        "is_bot": false,
                        "first_name": "Synthetic administrator"
                    },
                    "can_be_edited": false,
                    "is_anonymous": false,
                    "can_manage_chat": true,
                    "can_delete_messages": false,
                    "can_manage_video_chats": false,
                    "can_restrict_members": false,
                    "can_promote_members": false,
                    "can_change_info": false,
                    "can_invite_users": false,
                    "can_post_stories": false,
                    "can_edit_stories": false,
                    "can_delete_stories": false,
                    "can_send_welcome_messages": false
                }
            ]
        });
        for (user_id, expected) in [(1, true), (2, true), (3, false)] {
            let server = reply_once("200 OK", &body.to_string()).await;
            let actual = test_messenger(server.address, &fixture)
                .is_chat_administrator(-100, user_id)
                .await
                .unwrap();
            assert_eq!(actual, expected);
            let request = server.request.await.unwrap();
            assert!(request.contains("/getChatAdministrators "));
            assert!(request.contains("name=\"chat_id\"\r\n\r\n-100"));
        }

        let server = reply_once(
            "400 Bad Request",
            &json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: chat not found"
            })
            .to_string(),
        )
        .await;
        assert!(test_messenger(server.address, &fixture)
            .is_chat_administrator(-100, 1)
            .await
            .is_err());
        server.request.await.unwrap();
    }

    #[tokio::test]
    async fn administrator_checks_have_a_deadline_while_telegram_is_in_cooldown() {
        let fixture = Fixture::new().await;
        let messenger = test_messenger("127.0.0.1:1".parse().unwrap(), &fixture);
        pause();
        messenger.limits.lock().await.cooldown_until = Instant::now() + Duration::from_secs(60);
        let started = Instant::now();
        assert!(messenger.is_chat_administrator(-100, 1).await.is_err());
        assert!(started.elapsed() >= ADMIN_CHECK_TIMEOUT);
        assert!(started.elapsed() < Duration::from_secs(6));
        resume();
    }

    #[tokio::test]
    async fn text_and_menus_send_privately_or_to_the_ephemeral_receiver() {
        let fixture = Fixture::new().await;
        for ephemeral in [
            None,
            Some(EphemeralMessage {
                receiver_user_id: 1,
                reply_to_ephemeral_message_id: None,
            }),
            Some(EphemeralMessage {
                receiver_user_id: 1,
                reply_to_ephemeral_message_id: Some(7),
            }),
        ] {
            let (chat_id, body) = if ephemeral.is_some() {
                (
                    -100,
                    json!({
                        "ok": true,
                        "result": {
                            "message_id": 0,
                            "date": 1,
                            "chat": {
                                "id": -100,
                                "type": "group",
                                "title": "Synthetic group"
                            },
                            "receiver_user": {
                                "id": 1,
                                "is_bot": false,
                                "first_name": "Synthetic user"
                            },
                            "ephemeral_message_id": 8,
                            "text": "Synthetic menu"
                        }
                    }),
                )
            } else {
                (
                    1,
                    json!({
                        "ok": true,
                        "result": {
                            "message_id": 8,
                            "date": 1,
                            "chat": {
                                "id": 1,
                                "type": "private"
                            },
                            "text": "Synthetic menu"
                        }
                    }),
                )
            };
            for is_menu in [true, false] {
                let server = reply_once("200 OK", &body.to_string()).await;
                let messenger = test_messenger(server.address, &fixture);
                if is_menu {
                    messenger
                        .send_menu(SendMenuRequest {
                            chat_id,
                            ephemeral,
                            text: "Synthetic menu",
                            keyboard: &Keyboard { rows: Vec::new() },
                        })
                        .await
                        .unwrap();
                } else {
                    messenger
                        .send_text(SendTextRequest {
                            outcome: None,
                            chat_id,
                            message_thread_id: None,
                            ephemeral,
                            reply_to_message_id: ephemeral.map(|_| 9),
                            text: "Synthetic notice",
                            format: Some(TextFormat::Html),
                            disable_link_preview: true,
                        })
                        .await
                        .unwrap();
                }
                let request = server.request.await.unwrap();
                assert!(request.contains("/sendMessage "));
                assert!(request.contains(&format!("name=\"chat_id\"\r\n\r\n{chat_id}")));
                assert_eq!(request.contains("name=\"ephemeral_message_parameters\""), ephemeral.is_some());
                assert_eq!(request.contains(r#""receiver_user_id":1"#), ephemeral.is_some());
                assert_eq!(
                    request.contains(r#""ephemeral_message_id":7"#),
                    ephemeral.and_then(|target| target.reply_to_ephemeral_message_id).is_some()
                );
                assert_eq!(request.contains("name=\"reply_markup\""), is_menu);
                assert!(!request.contains(r#""message_id":"#));
                assert!(!request.contains("allow_sending_without_reply"));
            }
        }
    }

    #[tokio::test]
    async fn private_notices_and_public_replies_include_the_forum_topic() {
        let fixture = Fixture::new().await;
        let response = json!({
            "ok": true,
            "result": {"message_id": 8, "date": 1, "chat": {"id": -100, "type": "supergroup", "title": "Synthetic forum"}}
        });
        for is_ephemeral in [true, false] {
            let server = reply_once("200 OK", &response.to_string()).await;
            test_messenger(server.address, &fixture)
                .send_text(SendTextRequest {
                    outcome: None,
                    chat_id: -100,
                    message_thread_id: Some(6),
                    text: "Synthetic visibility confirmation",
                    reply_to_message_id: (!is_ephemeral).then_some(7),
                    ephemeral: is_ephemeral.then_some(EphemeralMessage {
                        receiver_user_id: 1,
                        reply_to_ephemeral_message_id: None,
                    }),
                    format: Some(TextFormat::Html),
                    disable_link_preview: true,
                })
                .await
                .unwrap();
            let request = server.request.await.unwrap();
            assert!(request.contains("/sendMessage "));
            assert!(request.contains("name=\"message_thread_id\"\r\n\r\n6"));
            assert_eq!(request.contains(r#""receiver_user_id":1"#), is_ephemeral);
            assert_eq!(request.contains(r#""message_id":7"#), !is_ephemeral);
        }
    }

    #[tokio::test]
    async fn ephemeral_menu_rejections_do_not_send_a_public_menu() {
        let fixture = Fixture::new().await;
        for (description, administrator_required) in [
            ("ephemeral messages are unavailable", false),
            ("BOT_NOT_ADMIN", true),
            ("BOT_NOT_ADMIN: synthetic other failure", false),
        ] {
            let server = reply_once(
                "400 Bad Request",
                &json!({
                    "ok": false,
                    "error_code": 400,
                    "description": format!("Bad Request: {description}")
                })
                .to_string(),
            )
            .await;
            let error = test_messenger(server.address, &fixture)
                .send_menu(SendMenuRequest {
                    chat_id: -100,
                    ephemeral: Some(EphemeralMessage {
                        receiver_user_id: 1,
                        reply_to_ephemeral_message_id: None,
                    }),
                    text: "Synthetic menu",
                    keyboard: &Keyboard { rows: Vec::new() },
                })
                .await
                .unwrap_err();
            let request = server.request.await.unwrap();
            assert!(request.contains("/sendMessage "));
            assert!(request.contains(r#""receiver_user_id":1"#));
            assert!(error.to_string().contains(description), "{error}");
            assert_eq!(matches!(error, MessengerError::AdministratorRequired(_)), administrator_required);
        }
    }

    #[tokio::test]
    async fn menu_edits_keep_the_keyboard_and_accept_unchanged_messages() {
        let fixture = Fixture::new().await;
        let keyboard = Keyboard {
            rows: vec![
                vec![Button {
                    text: "Synthetic screen".into(),
                    action: ButtonAction::Callback("open:synthetic".into()),
                }],
                vec![Button {
                    text: "Synthetic link".into(),
                    action: ButtonAction::Url("https://example.com/".into()),
                }],
            ],
        };

        for message in [
            MenuMessage::ChatMessage { chat_id: 1, message_id: 2 },
            MenuMessage::EphemeralMessage {
                chat_id: -100,
                receiver_user_id: 1,
                ephemeral_message_id: 2,
            },
        ] {
            for (status, body) in [
                (
                    "200 OK",
                    json!({
                        "ok": true,
                        "result": true
                    }),
                ),
                (
                    "400 Bad Request",
                    json!({
                        "ok": false,
                        "error_code": 400,
                        "description": "Bad Request: message is not modified: specified new message content and reply markup are exactly the same as a current content and reply markup of the message"
                    }),
                ),
            ] {
                let server = reply_once(status, &body.to_string()).await;
                test_messenger(server.address, &fixture)
                    .edit_menu(EditMenuRequest {
                        outcome: None,
                        target: message,
                        text: "Synthetic menu",
                        keyboard: &keyboard,
                    })
                    .await
                    .unwrap();

                let request = server.request.await.unwrap();
                match message {
                    MenuMessage::ChatMessage { chat_id, message_id } => {
                        assert!(request.contains("/editMessageText "));
                        assert!(request.contains(&format!("name=\"chat_id\"\r\n\r\n{chat_id}")));
                        assert!(request.contains(&format!("name=\"message_id\"\r\n\r\n{message_id}")));
                        assert!(!request.contains("name=\"receiver_user_id\""));
                        assert!(!request.contains("name=\"ephemeral_message_id\""));
                    }
                    MenuMessage::EphemeralMessage {
                        chat_id,
                        receiver_user_id,
                        ephemeral_message_id,
                    } => {
                        assert!(request.contains("/editEphemeralMessageText "));
                        assert!(request.contains(&format!("name=\"chat_id\"\r\n\r\n{chat_id}")));
                        assert!(request.contains(&format!("name=\"receiver_user_id\"\r\n\r\n{receiver_user_id}")));
                        assert!(request.contains(&format!("name=\"ephemeral_message_id\"\r\n\r\n{ephemeral_message_id}")));
                        assert!(!request.contains("name=\"message_id\""));
                    }
                }
                assert!(request.contains(r#""callback_data":"open:synthetic""#), "{request}");
                assert!(request.contains(r#""url":"https://example.com/""#), "{request}");
                assert!(request.contains("name=\"parse_mode\"\r\n\r\nHTML"));
                assert!(request.contains(r#""is_disabled":true"#));
            }
        }
    }

    #[tokio::test]
    async fn edit_menu_reports_other_rejections() {
        let fixture = Fixture::new().await;
        for message in [
            MenuMessage::ChatMessage { chat_id: 1, message_id: 2 },
            MenuMessage::EphemeralMessage {
                chat_id: -100,
                receiver_user_id: 1,
                ephemeral_message_id: 2,
            },
        ] {
            let server = reply_once(
                "400 Bad Request",
                &json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: message to edit not found"
                })
                .to_string(),
            )
            .await;

            let error = test_messenger(server.address, &fixture)
                .edit_menu(EditMenuRequest {
                    outcome: None,
                    target: message,
                    text: "Synthetic menu",
                    keyboard: &Keyboard { rows: Vec::new() },
                })
                .await
                .unwrap_err();

            server.request.await.unwrap();
            assert!(error.to_string().contains("message to edit not found"), "{error}");
        }
    }

    #[tokio::test]
    async fn rich_menu_edits_send_native_buttons_with_radio_indicators() {
        let fixture = Fixture::new().await;
        let server = reply_once("200 OK", &json!({"ok": true, "result": true}).to_string()).await;
        let button = |text: &str, callback: &str| Button {
            text: text.into(),
            action: ButtonAction::Callback(callback.into()),
        };
        let choice = |text: &str, callback: &str, selected, is_best| RichBlock::Choice {
            button: button(text, callback),
            selected,
            is_best,
        };
        let blocks = [
            RichBlock::Heading("Synthetic title".into()),
            RichBlock::Buttons(vec![button("▸ Video", "format:v.0"), button("Audio", "format:a.0")]),
            RichBlock::Buttons(vec![
                button("▸ 480×270", "format:v.0.480.270"),
                button("320×180", "format:v.0.320.180"),
            ]),
            choice("Best available", "format:s.video", false, true),
            choice("MP4 · H.264", "format:s.91", true, false),
            choice("WebM · VP9", "format:s.92", false, false),
            RichBlock::Buttons(vec![button("Download", "format:d.91")]),
        ];
        test_messenger(server.address, &fixture)
            .edit_rich_menu(EditRichMenuRequest {
                outcome: None,
                target: MenuMessage::ChatMessage {
                    chat_id: 1,
                    message_id: 42,
                },
                blocks: &blocks,
            })
            .await
            .unwrap();

        let request = server.request.await.unwrap();
        assert!(request.contains("/editMessageText "));
        assert!(request.contains("name=\"message_id\"\r\n\r\n42"));
        assert!(!request.contains("name=\"reply_markup\""));
        assert!(!request.contains("name=\"text\""));
        let field = request.split_once("name=\"rich_message\"\r\n\r\n").unwrap().1;
        let mut payload: serde_json::Value = serde_json::from_str(field.split("\r\n").next().unwrap()).unwrap();
        assert_eq!(
            payload["blocks"],
            json!([
                {"type": "heading", "text": "Synthetic title", "size": 2},
                {"type": "buttons", "buttons": [
                    {"text": "▸ Video", "callback_data": "format:v.0"},
                    {"text": "Audio", "callback_data": "format:a.0"}
                ]},
                {"type": "buttons", "buttons": [
                    {"text": "▸ 480×270", "callback_data": "format:v.0.480.270"},
                    {"text": "320×180", "callback_data": "format:v.0.320.180"}
                ]},
                {"type": "buttons", "align": "left", "buttons": [{
                    "text": "○ Best available", "callback_data": "format:s.video", "style": "success"
                }]},
                {"type": "buttons", "align": "left", "buttons": [{
                    "text": "◉ MP4 · H.264", "callback_data": "format:s.91", "style": "primary"
                }]},
                {"type": "buttons", "align": "left", "buttons": [{
                    "text": "○ WebM · VP9", "callback_data": "format:s.92", "style": "primary"
                }]},
                {"type": "buttons", "buttons": [{"text": "Download", "callback_data": "format:d.91"}]},
            ])
        );

        payload.as_object_mut().unwrap().remove("skip_entity_detection");
        let response = json!({
            "ok": true,
            "result": [{
                "update_id": 1,
                "callback_query": {
                    "id": "synthetic-callback",
                    "from": {"id": 1, "is_bot": false, "first_name": "Synthetic user"},
                    "message": {
                        "message_id": 42,
                        "date": 1,
                        "chat": {"id": 1, "type": "private"},
                        "rich_message": payload
                    },
                    "chat_instance": "synthetic-chat",
                    "data": "format:d.91"
                }
            }]
        });
        let server = reply_once("200 OK", &response.to_string()).await;
        let updates = with_retries(&test_messenger(server.address, &fixture), None, methods::GetUpdates::new(), 0, None)
            .await
            .unwrap();
        let Either::Left(update) = &updates[0] else {
            panic!("Rich callback did not deserialize as a Telegram update");
        };
        let query = update.callback_query().unwrap();
        assert_eq!(query.data.as_deref(), Some("format:d.91"));
        let message = query.message.as_deref().unwrap();
        assert_eq!(message.message_id(), 42);
        assert!(message.rich_message().is_some());
        assert!(server.request.await.unwrap().contains("/getUpdates "));
    }

    #[tokio::test]
    async fn rich_chart_slides_upload_distinct_photos_on_send_and_edit() {
        const SLIDES: [&str; 3] = ["synthetic downloads chart", "synthetic chats chart", "synthetic domains chart"];

        fn assert_multipart_slides(request: &str, method: &str) {
            assert!(request.contains(method));
            let field = request.split_once("name=\"rich_message\"\r\n\r\n").unwrap().1;
            let payload: serde_json::Value = serde_json::from_str(field.split("\r\n").next().unwrap()).unwrap();
            let slideshow = &payload["blocks"][0];
            assert_eq!(slideshow["type"], "slideshow");
            let blocks = slideshow["blocks"].as_array().unwrap();
            assert_eq!(blocks.len(), SLIDES.len());
            for (block, png) in blocks.iter().zip(SLIDES) {
                assert_eq!(block["type"], "photo");
                assert_eq!(block["photo"]["type"], "photo");
                let attachment = block["photo"]["media"].as_str().unwrap().strip_prefix("attach://").unwrap();
                let part = request
                    .split_once(&format!("name=\"{attachment}\"; filename=\"trends.png\""))
                    .unwrap()
                    .1;
                assert!(part.split_once("\r\n\r\n").unwrap().1.starts_with(png));
            }
        }

        let fixture = Fixture::new().await;
        let blocks = [RichBlock::PhotoSlideshow(
            SLIDES.map(|png| Bytes::from_static(png.as_bytes())).into(),
        )];
        let response = json!({
            "ok": true,
            "result": {
                "message_id": 42, "date": 1,
                "chat": {"id": -100, "type": "group", "title": "Synthetic group"},
                "rich_message": {"blocks": []}
            }
        });
        let server = reply_once("200 OK", &response.to_string()).await;
        let target = test_messenger(server.address, &fixture)
            .send_rich_menu(SendRichMenuRequest {
                outcome: None,
                chat_id: -100,
                ephemeral: None,
                reply_to_message_id: None,
                blocks: &blocks,
            })
            .await
            .unwrap();
        assert_multipart_slides(&server.request.await.unwrap(), "/sendRichMessage ");

        for (target, method) in [
            (target, "/editMessageText "),
            (
                MenuMessage::EphemeralMessage {
                    chat_id: -100,
                    receiver_user_id: 1,
                    ephemeral_message_id: 42,
                },
                "/editEphemeralMessageText ",
            ),
        ] {
            let server = reply_once("200 OK", &json!({"ok": true, "result": true}).to_string()).await;
            test_messenger(server.address, &fixture)
                .edit_rich_menu(EditRichMenuRequest {
                    outcome: None,
                    target,
                    blocks: &blocks,
                })
                .await
                .unwrap();
            assert_multipart_slides(&server.request.await.unwrap(), method);
        }
    }

    #[tokio::test]
    async fn rich_preference_menu_serializes_button_rows_and_colors() {
        use crate::{
            locale::Locale,
            services::messenger::format::render_preferences,
            value_objects::{menu::Screen, video_preferences::VideoPreferences},
        };

        let fixture = Fixture::new().await;
        let blocks = render_preferences(VideoPreferences::default(), Locale::En, Screen::Settings);
        let response = json!({
            "ok": true,
            "result": {
                "message_id": 0, "ephemeral_message_id": 42, "date": 1,
                "chat": {"id": -100, "type": "group", "title": "Synthetic group"},
                "receiver_user": {"id": 1, "is_bot": false, "first_name": "Synthetic user"},
                "rich_message": {"blocks": []}
            }
        });
        let server = reply_once("200 OK", &response.to_string()).await;
        let target = test_messenger(server.address, &fixture)
            .send_rich_menu(SendRichMenuRequest {
                outcome: None,
                chat_id: -100,
                ephemeral: Some(EphemeralMessage {
                    receiver_user_id: 1,
                    reply_to_ephemeral_message_id: Some(7),
                }),
                reply_to_message_id: None,
                blocks: &blocks,
            })
            .await
            .unwrap();
        let request = server.request.await.unwrap();
        assert!(request.contains("/sendRichMessage "));
        assert!(request.contains(r#""receiver_user_id":1"#));
        assert!(request.contains(r#""ephemeral_message_id":7"#));

        let server = reply_once("200 OK", &json!({"ok": true, "result": true}).to_string()).await;
        test_messenger(server.address, &fixture)
            .edit_rich_menu(EditRichMenuRequest {
                outcome: None,
                target,
                blocks: &blocks,
            })
            .await
            .unwrap();
        let request = server.request.await.unwrap();
        assert!(request.contains("/editEphemeralMessageText "));
        assert!(request.contains("name=\"ephemeral_message_id\"\r\n\r\n42"));
        assert!(request.contains("name=\"receiver_user_id\"\r\n\r\n1"));
        assert!(!request.contains("name=\"message_id\""));
        let field = request.split_once("name=\"rich_message\"\r\n\r\n").unwrap().1;
        let payload: serde_json::Value = serde_json::from_str(field.split("\r\n").next().unwrap()).unwrap();
        let rows: Vec<_> = payload["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|block| block["buttons"].as_array())
            .collect();
        let (back_row, rows) = rows.split_last().unwrap();
        assert_eq!(back_row.len(), 1);
        assert_eq!(back_row[0]["callback_data"], "open:settings");
        let actions: Vec<Vec<_>> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|button| button["callback_data"].as_str().unwrap().strip_prefix("video_preference:").unwrap())
                    .collect()
            })
            .collect();
        assert_eq!(
            actions,
            [
                vec!["height.360", "height.480"],
                vec!["height.720", "height.1080"],
                vec!["height.1440", "height.2160"],
                vec!["height.auto"],
                vec!["codec.h264", "codec.vp9"],
                vec!["codec.av1", "codec.hevc"],
                vec!["codec.auto"],
                vec!["container.mp4", "container.webm"],
                vec!["container.mov", "container.mkv"],
                vec!["container.auto"],
                vec!["reset"],
            ]
        );
        for (action, style) in [
            ("height.auto", Some("success")),
            ("codec.auto", Some("success")),
            ("container.auto", Some("success")),
            ("height.360", None),
            ("codec.hevc", None),
            ("container.mkv", None),
            ("reset", Some("danger")),
        ] {
            let callback = format!("video_preference:{action}");
            let button = rows
                .iter()
                .copied()
                .flatten()
                .find(|button| button["callback_data"] == callback)
                .unwrap();
            assert_eq!(button.get("style"), style.map(serde_json::Value::from).as_ref(), "{callback}");
        }
    }

    #[tokio::test]
    async fn answer_callback_sends_the_notice() {
        let fixture = Fixture::new().await;
        let server = reply_once("200 OK", r#"{"ok":true,"result":true}"#).await;

        test_messenger(server.address, &fixture)
            .answer_callback(AnswerCallbackRequest {
                callback_id: "synthetic-callback",
                text: Some("Synthetic notice"),
            })
            .await
            .unwrap();

        let request = server.request.await.unwrap();
        assert!(request.contains("/answerCallbackQuery "));
        assert!(request.contains("synthetic-callback"), "{request}");
        assert!(request.contains("Synthetic notice"), "{request}");
    }

    struct FakeServer {
        address: SocketAddr,
        request: tokio::task::JoinHandle<String>,
    }

    async fn reply_once(status: &'static str, body: &str) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let body = body.to_owned();

        let request = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;

            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });
        FakeServer { address, request }
    }

    async fn read_http_request(socket: &mut TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&buffer[..count]);
            if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .map(|value| value.parse::<usize>().unwrap());
                let complete = if let Some(length) = length {
                    request.len() >= end + 4 + length
                } else {
                    headers.contains("transfer-encoding: chunked") && request.ends_with(b"0\r\n\r\n")
                };
                if complete {
                    return request;
                }
            }
        }
    }

    fn test_messenger(address: SocketAddr, fixture: &Fixture) -> TelegramMessenger {
        let api = APIServer::new(
            &format!("http://{address}/bot{{token}}/{{method_name}}"),
            &format!("http://{address}/files/{{path}}"),
            true,
            BareFilesPathWrapper,
        );
        TelegramMessenger::new(
            Arc::new(Bot::with_client(
                "123:synthetic",
                Reqwest::default().with_api_server(Cow::Owned(api)),
            )),
            Arc::new(ErrorFormatter::new("synthetic")),
            Arc::new(TimeoutsConfig::default()),
            Arc::new(ProgressThrottle::new(fixture.connection())),
        )
    }

    #[tokio::test]
    async fn telegram_cooldown_is_shared_and_final_error_edits_are_not_dropped() {
        assert_shared_cooldown(
            "429 Too Many Requests",
            r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":2}}"#,
        )
        .await;
    }

    #[tokio::test]
    async fn text_form_flood_wait_also_sets_the_shared_cooldown() {
        assert_shared_cooldown(
            "400 Bad Request",
            r#"{"ok":false,"error_code":400,"description":"Bad Request: too Many Requests: retry after 2"}"#,
        )
        .await;
    }

    async fn assert_shared_cooldown(error_status: &'static str, error_body: &'static str) {
        let fixture = Fixture::new().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut received = Vec::new();
            for index in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _request = read_http_request(&mut socket).await;
                received.push(Instant::now());
                let (status, body) = if index == 0 {
                    (error_status, error_body)
                } else {
                    ("200 OK", r#"{"ok":true,"result":true}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            received
        });
        let messenger = test_messenger(address, &fixture);
        messenger
            .edit_text(EditTextRequest {
                outcome: None,
                is_progress: true,
                target: EditTarget::ChatMessage { chat_id: 1, message_id: 1 },
                text: "Downloading",
                format: None,
                disable_link_preview: true,
                clear_inline_keyboard: false,
            })
            .await
            .unwrap();
        // This request must be discarded rather than sent during the shared cooldown.
        messenger
            .clone()
            .edit_text(EditTextRequest {
                outcome: None,
                is_progress: true,
                target: EditTarget::ChatMessage { chat_id: 2, message_id: 2 },
                text: "Downloading",
                format: None,
                disable_link_preview: true,
                clear_inline_keyboard: false,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let (edit, delete) = tokio::join!(
                messenger.edit_text(EditTextRequest {
                    outcome: None,
                    is_progress: false,
                    target: EditTarget::ChatMessage { chat_id: 1, message_id: 1 },
                    text: "Download failed",
                    format: None,
                    disable_link_preview: true,
                    clear_inline_keyboard: false,
                }),
                messenger.delete_message(DeleteMessageRequest {
                    outcome: None,
                    chat_id: 2,
                    message_id: 2
                }),
            );
            edit.unwrap();
            delete.unwrap();
        })
        .await
        .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(1), server).await.unwrap().unwrap();
        assert!(received[1].duration_since(received[0]) >= Duration::from_secs(2));
        // Arrival times include connection scheduling, unlike the dispatch gate's clock.
        assert!(received[2].duration_since(received[1]) >= REQUEST_INTERVAL / 2);
    }

    #[test]
    fn flood_wait_parser_accepts_only_explicit_positive_delays() {
        for (message, seconds) in [
            ("Bad Request: too Many Requests: retry after 2", Some(2)),
            ("Too Many Requests: retry after 17", Some(17)),
            ("Bad Request: MESSAGE_ID_INVALID", None),
            ("Bad Request: retry after 2", None),
            ("Bad Request: too many requests: retry after -1", None),
            ("Bad Request: too many requests: retry after 0", None),
            ("Bad Request: too many requests: retry after 2 garbage", None),
            ("Bad Request: too many requests: retry after 99999999999999999999", None),
        ] {
            let error = SessionErrorKind::Telegram(TelegramErrorKind::BadRequest { message: message.into() });
            assert_eq!(telegram_retry_after(&error), seconds.map(Duration::from_secs), "{message}");
        }
    }

    #[tokio::test]
    async fn stream_upload_flood_wait_returns_error_without_replaying_consumed_bytes() {
        let fixture = Fixture::new().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut received = Vec::new();
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await;
                let path = String::from_utf8_lossy(&request).lines().next().unwrap().to_owned();
                received.push((path, Instant::now()));
                let (status, body) = if index == 0 {
                    (
                        "400 Bad Request",
                        r#"{"ok":false,"error_code":400,"description":"Bad Request: too Many Requests: retry after 2"}"#,
                    )
                } else {
                    ("200 OK", r#"{"ok":true,"result":true}"#)
                };
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len(),
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            received
        });
        let api = APIServer::new(
            &format!("http://{address}/bot{{token}}/{{method_name}}"),
            &format!("http://{address}/files/{{path}}"),
            true,
            BareFilesPathWrapper,
        );
        let messenger = TelegramMessenger::new(
            Arc::new(Bot::with_client(
                "123:synthetic",
                Reqwest::default().with_api_server(Cow::Owned(api)),
            )),
            Arc::new(ErrorFormatter::new("synthetic")),
            Arc::new(TimeoutsConfig::default()),
            Arc::new(ProgressThrottle::new(fixture.connection())),
        );
        let temp_dir = TempDir::new().unwrap();
        let url = Url::parse("https://example.test/media").unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            messenger.upload_video(UploadVideoRequest {
                outcome: &ExecutionOutcome::default(),
                media_options: MediaOptions::default(),
                target: UploadTarget::Reply { chat_id: 1, message_id: 1 },
                media_for_upload: MediaForUpload {
                    path: temp_dir.path().join("media.mp4"),
                    thumb_stream: None,
                    temp_dir,
                    stream: MediaByteStream::new(stream::iter([Ok(Bytes::from_static(b"synthetic media"))])),
                    deadline: Instant::now() + Duration::from_secs(10),
                },
                name: "Synthetic media",
                width: None,
                height: None,
                duration: None,
                media_title: None,
                description: None,
                webpage_url: &url,
                link_label: None,
            }),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(error, MessengerError::RetryAfter(2)));
        assert!(messenger.limits.lock().await.cooldown_until > Instant::now());
        tokio::time::timeout(
            Duration::from_secs(5),
            messenger.delete_message(DeleteMessageRequest {
                outcome: None,
                chat_id: 1,
                message_id: 1,
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(1), server).await.unwrap().unwrap();
        assert!(received[0].0.contains("/sendVideo"));
        assert!(received[1].0.contains("/deleteMessage"));
        assert!(received[1].1.duration_since(received[0].1) >= Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn cooldown_wait_refreshes_queue_liveness_without_extending_upload_deadline() {
        let limits = Mutex::new(RequestLimits::default());
        limits.lock().await.cooldown_until = Instant::now() + Duration::from_secs(1_200);
        let outcome = ExecutionOutcome::default();
        let progress = outcome.subscribe_progress();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(360);
        let result = until_upload_deadline(
            async {
                wait_for_request(&limits, Some(&outcome)).await;
                Ok(())
            },
            deadline,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(Instant::now(), deadline);
        assert!(progress.borrow().duration_since(start) >= Duration::from_secs(300));
        assert!(limits.lock().await.cooldown_until > deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn final_error_cooldown_wait_stays_live_even_after_uncertain_execution() {
        let limits = Mutex::new(RequestLimits::default());
        let start = Instant::now();
        limits.lock().await.cooldown_until = start + Duration::from_secs(1_200);
        let outcome = ExecutionOutcome::default();
        outcome.mark_uncertain();
        let progress = outcome.subscribe_progress();
        wait_for_request(&limits, Some(&outcome)).await;
        assert_eq!(Instant::now(), start + Duration::from_secs(1_200));
        assert!(Instant::now().duration_since(*progress.borrow()) <= WAIT_LIVENESS_INTERVAL);
        assert!(outcome.is_uncertain());
    }

    #[tokio::test(start_paused = true)]
    async fn queued_requests_recheck_an_extended_cooldown() {
        let limits = Arc::new(Mutex::new(RequestLimits::default()));
        limits.lock().await.cooldown_until = Instant::now() + Duration::from_secs(10);
        let waiter = {
            let limits = limits.clone();
            tokio::spawn(async move { wait_for_request(&limits, None).await })
        };
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        limits.lock().await.cooldown_until = Instant::now() + Duration::from_secs(20);
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        tokio::time::advance(Duration::from_secs(15)).await;
        waiter.await.unwrap();
    }
}
