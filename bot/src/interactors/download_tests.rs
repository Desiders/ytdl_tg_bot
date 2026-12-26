use std::{
    collections::VecDeque,
    future::{poll_fn, ready, Future},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::Duration,
};

use downloader_client::{outcome::ExecutionOutcome, DownloadErrorKind, NodeRouter};
use futures_util::{stream, Stream, StreamExt as _};
use migration::{Migrator, MigratorTrait as _};
use proto::{
    downloader::{
        download_chunk::Payload,
        downloader_server::{Downloader, DownloaderServer},
        node_capabilities_server::{NodeCapabilities, NodeCapabilitiesServer},
        CatalogFormatEntry, DownloadChunk, DownloadMeta, DownloadRequest, Empty, ExactFormat, ListMediaFormatsRequest, MediaEntry,
        MediaFormatCatalog, MediaFormatEntry, MediaInfoRequest, MediaInfoResponse, NodeStatus, PostEntry, SupportedDomainsResponse,
    },
    FORMAT_UNAVAILABLE, TERMINAL_DOWNLOAD_STATUS_HEADER,
};
use rust_i18n::t;
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
use telers::fsm::{MemoryStorage, StorageKey};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{runners::AsyncRunner as _, ContainerAsync, ImageExt as _},
};
use tokio::{
    net::TcpListener,
    sync::{watch, Notify},
    task::JoinHandle,
    time::Instant,
};
use tonic::{
    transport::{Identity, Server, ServerTlsConfig},
    Request, Response, Status,
};
use url::Url;

use super::{
    audio,
    auto::{self, AudioFulfiller, FulfillCtx},
    chosen_inline, format,
    menu::Fsm,
    photo, post, test_support, video, Interactor,
};
use crate::{
    config::Config,
    database::{SeaOrmTxManager, TxManager, TxManagerFactories},
    entities::{
        language::Language, ChatConfig, DownloadJob, JobTarget, Media, MediaDescription, MediaForUpload, MediaFormat, MediaInPlaylist,
        MediaOptions, Params, Range,
    },
    services::{
        download::media,
        downloaded_media,
        get_media::{self, GetMediaByURLKind},
        messenger::{
            AnswerCallbackRequest, AnswerGuestRequest, AnswerInlineErrorRequest, AnswerInlineQueryRequest, DeleteMessageRequest,
            EditCaptionRequest, EditMediaByIdRequest, EditMenuRequest, EditRichMenuRequest, EditTarget, EditTextRequest, MenuMessage,
            MessengerError, MessengerPort, SendMediaByIdRequest, SendMediaGroupRequest, SendMenuRequest, SendRichMenuRequest,
            SendTextRequest, SentMessage, TextFormat, UploadAudioRequest, UploadPhotoRequest, UploadPhotoUrlRequest, UploadTarget,
            UploadVideoRequest, UploadedMedia,
        },
        send_media,
    },
    utils::{ErrorFormatter, UrlCleaner},
    value_objects::{video_preferences::VideoPreferences, MediaType, SelectedFormat, SelectedMedia},
};

#[derive(Default)]
struct State {
    events: Mutex<Vec<String>>,
    media_options: Mutex<Vec<MediaOptions>>,
    upload_targets: Mutex<Vec<UploadTarget>>,
    audio_uploads: Mutex<Vec<(Option<String>, Option<String>)>>,
    replies: Mutex<VecDeque<Option<Status>>>,
    download_requests: Mutex<Vec<DownloadRequest>>,
    download_meta: DownloadMeta,
    catalog_error: Option<Status>,
    video_info: Mutex<Option<MediaInfoResponse>>,
    expected_video_height: Mutex<Option<u32>>,
    post_replies: Mutex<VecDeque<Result<MediaInfoResponse, Status>>>,
    post_video_ids: Mutex<Vec<Option<String>>>,
    post_albums: Mutex<Vec<Vec<(MediaType, String)>>>,
    post_delay: Duration,
    post_edit_error: Mutex<Option<MessengerError>>,
    post_send_error: Mutex<Option<MessengerError>>,
    photo_url_error: Mutex<Option<MessengerError>>,
    album_send_error: Mutex<Option<MessengerError>>,
    post_metadata_active: AtomicBool,
    edits: Mutex<Vec<String>>,
    media_edits: Mutex<Vec<String>>,
    progress_edits: Mutex<Vec<String>>,
    progress_edit_started: Notify,
    progress_edit_recorded: Notify,
    delay_progress_edit: bool,
    meta_waits_for_progress_edit: bool,
    reject_upload: bool,
    reject_media_edit: bool,
}

impl State {
    fn event(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    fn post_edit(&self, target: &EditTarget<'_>, text: &str, as_caption: bool) -> Result<(), MessengerError> {
        if let Some(error) = self.post_edit_error.lock().unwrap().take() {
            self.event("post edit rejected");
            return Err(error);
        }
        let target = match target {
            EditTarget::ChatMessage { chat_id, message_id } => format!("chat:{chat_id}:{message_id}"),
            EditTarget::InlineMessage { inline_message_id } => format!("inline:{inline_message_id}"),
        };
        self.event(format!("post edit {target} caption={as_caption}: {text}"));
        self.edits.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

struct FakeNode(Arc<State>);

#[tonic::async_trait]
impl Downloader for FakeNode {
    type DownloadMediaStream = Pin<Box<dyn Stream<Item = Result<DownloadChunk, Status>> + Send>>;

    async fn list_media_formats(&self, _: Request<ListMediaFormatsRequest>) -> Result<Response<MediaFormatCatalog>, Status> {
        Err(self
            .0
            .catalog_error
            .clone()
            .unwrap_or_else(|| Status::unimplemented("Download tests do not fetch format catalogs")))
    }

    async fn get_media_info(&self, request: Request<MediaInfoRequest>) -> Result<Response<MediaInfoResponse>, Status> {
        let request = request.into_inner();
        if request.allow_mixed_album {
            self.0.event(format!("album probe {}", request.media_type));
            if request.media_type == "photo" {
                return Ok(Response::new(self.0.video_info.lock().unwrap().clone().unwrap()));
            }
            return Err(Status::not_found("No stream"));
        }
        if request.media_type == "audio" {
            return Err(Status::not_found("No stream"));
        }
        if request.media_type == "video" {
            assert_eq!(
                request.video_preferences.and_then(|preferences| preferences.max_height),
                *self.0.expected_video_height.lock().unwrap(),
            );
            let response = self.0.video_info.lock().unwrap().clone().expect("Expected video metadata request");
            return Ok(Response::new(response));
        }
        assert_eq!(
            request.media_type, "post",
            "Download tests use prefetched metadata or an exact format"
        );
        self.0.post_metadata_active.store(true, Relaxed);
        self.0.post_video_ids.lock().unwrap().push(request.post_video_id);
        self.0.event("post metadata");
        if !self.0.post_delay.is_zero() {
            tokio::time::sleep(self.0.post_delay).await;
        }
        self.0
            .post_replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("Expected post metadata request")
            .map(Response::new)
    }

    async fn download_media(&self, request: Request<DownloadRequest>) -> Result<Response<Self::DownloadMediaStream>, Status> {
        let request = request.into_inner();
        self.0.event(format!("download {}", request.url));
        self.0.download_requests.lock().unwrap().push(request.clone());
        let error = self.0.replies.lock().unwrap().pop_front().flatten();
        if let Some(error) = error {
            return Ok(Response::new(Box::pin(stream::iter([Err(error)]))));
        }
        let state = self.0.clone();
        let ext = if request.media_type == "photo" {
            "jpg".into()
        } else if request.audio_ext.is_empty() {
            "mp4".into()
        } else {
            request.audio_ext
        };
        let chunks = stream::unfold(0, move |index| {
            let state = state.clone();
            let ext = ext.clone();
            async move {
                let payload = match index {
                    0 => Payload::Progress(serde_json::json!({"downloaded_bytes": 1_000_000, "total_bytes": 2_000_000}).to_string()),
                    1 => {
                        if state.delay_progress_edit {
                            state.progress_edit_started.notified().await;
                        }
                        if state.meta_waits_for_progress_edit {
                            state.progress_edit_recorded.notified().await;
                        }
                        Payload::Meta(DownloadMeta {
                            ext,
                            ..state.download_meta.clone()
                        })
                    }
                    2..=9 => Payload::Data(vec![1; 1024]),
                    10 => Payload::Complete(true),
                    _ => return None,
                };
                Some((Ok(DownloadChunk { payload: Some(payload) }), index + 1))
            }
        });
        Ok(Response::new(Box::pin(chunks)))
    }
}

#[tonic::async_trait]
impl NodeCapabilities for FakeNode {
    async fn get_status(&self, _: Request<Empty>) -> Result<Response<NodeStatus>, Status> {
        Ok(Response::new(NodeStatus {
            active_downloads: 0,
            max_concurrent: 5,
        }))
    }
    async fn get_supported_domains(&self, _: Request<Empty>) -> Result<Response<SupportedDomainsResponse>, Status> {
        Ok(Response::new(SupportedDomainsResponse::default()))
    }
}

struct RecordingMessenger(Arc<State>);

impl RecordingMessenger {
    fn edit_media(
        &self,
        kind: &str,
        target: &EditTarget<'_>,
        remote_id: &str,
        caption: Option<&str>,
        description: Option<&MediaDescription>,
    ) -> Result<(), MessengerError> {
        if self.0.reject_media_edit {
            self.0.event("media edit rejected");
            return Err(MessengerError::new("Synthetic media edit failure"));
        }
        match target {
            EditTarget::ChatMessage { chat_id, message_id } => {
                let mut event = format!("{kind} chat:{chat_id}:{message_id} id={remote_id} caption={caption:?}");
                if let Some(description) = description {
                    event.push_str(" description=");
                    event.push_str(&description.text);
                }
                self.0.media_edits.lock().unwrap().push(event);
                self.0.event("final command edit");
            }
            EditTarget::InlineMessage { inline_message_id } => {
                assert_eq!(*inline_message_id, "synthetic-inline");
                self.0.event("final inline edit");
            }
        }
        Ok(())
    }

    fn uploaded(
        &self,
        kind: &str,
        target: UploadTarget,
        caption: Option<&str>,
        description: Option<&MediaDescription>,
    ) -> Result<UploadedMedia, MessengerError> {
        self.0.upload_targets.lock().unwrap().push(target);
        let remote_id = if kind == "photo" && matches!(target, UploadTarget::Staging { .. }) {
            "synthetic-photo-id"
        } else {
            "synthetic-file-id"
        };
        let message = match target {
            UploadTarget::Staging { chat_id } => {
                assert_eq!(chat_id, 99);
                None
            }
            UploadTarget::Edit { chat_id, message_id } => {
                self.edit_media(
                    kind,
                    &EditTarget::ChatMessage { chat_id, message_id },
                    remote_id,
                    caption,
                    description,
                )?;
                Some(SentMessage { message_id })
            }
            UploadTarget::Reply { .. } => Some(SentMessage { message_id: 43 }),
        };
        Ok(UploadedMedia {
            remote_id: remote_id.into(),
            message,
        })
    }

    async fn upload(&self, media: MediaForUpload) -> Result<(), MessengerError> {
        self.0.event("upload started");
        // A later item must not already have spent time waiting behind this upload.
        assert!(media.deadline.duration_since(Instant::now()) > Duration::from_secs(350));
        let mut bytes = media.stream.into_inner();
        let mut total = 0;
        while let Some(chunk) = bytes.next().await {
            total += chunk.unwrap().len();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(total, 8 * 1024);
        self.0.event("upload finished");
        if self.0.reject_upload {
            return Err(MessengerError::RetryAfter(2));
        }
        Ok(())
    }
}

impl MessengerPort for RecordingMessenger {
    async fn is_chat_administrator(&self, _: i64, _: i64) -> Result<bool, MessengerError> {
        unreachable!()
    }
    async fn answer_guest(&self, _: AnswerGuestRequest<'_>) -> Result<String, MessengerError> {
        unreachable!()
    }
    async fn username(&self) -> Result<String, MessengerError> {
        Ok("test_bot".into())
    }
    async fn send_text(&self, request: SendTextRequest<'_>) -> Result<SentMessage, MessengerError> {
        if self.0.post_metadata_active.load(Relaxed) && request.format == Some(TextFormat::Html) {
            assert!(request.disable_link_preview);
            if let Some(error) = self.0.post_send_error.lock().unwrap().take() {
                self.0.event("post send rejected");
                return Err(error);
            }
            self.0.event(format!(
                "post text {} reply={:?}: {}",
                request.chat_id, request.reply_to_message_id, request.text
            ));
        }
        Ok(SentMessage { message_id: 1 })
    }
    async fn edit_text(&self, request: EditTextRequest<'_>) -> Result<(), MessengerError> {
        if self.0.post_metadata_active.load(Relaxed) && !request.is_progress && matches!(request.target, EditTarget::InlineMessage { .. }) {
            assert_eq!(request.format, Some(TextFormat::Html));
            assert!(request.disable_link_preview);
            assert!(request.clear_inline_keyboard);
            return self.0.post_edit(&request.target, request.text, false);
        }
        assert!(request.disable_link_preview);
        if request.text.contains("Sending") {
            self.0.event("sending");
        } else if request.is_progress {
            if self.0.delay_progress_edit {
                self.0.progress_edit_started.notify_one();
                tokio::time::sleep(Duration::from_millis(50)).await;
                self.0.event("progress edit finished");
            }
            self.0.progress_edits.lock().unwrap().push(request.text.to_owned());
            self.0.progress_edit_recorded.notify_one();
        } else {
            self.0.edits.lock().unwrap().push(request.text.to_owned());
        }
        Ok(())
    }
    fn send_rich_menu(&self, request: SendRichMenuRequest<'_>) -> impl Future<Output = Result<MenuMessage, MessengerError>> + Send {
        let target = request.ephemeral.unwrap();
        ready(Ok(MenuMessage::EphemeralMessage {
            chat_id: request.chat_id,
            receiver_user_id: target.receiver_user_id,
            ephemeral_message_id: 2,
        }))
    }
    fn delete_ephemeral_message(&self, _: i64, _: i64, _: i64) -> impl Future<Output = Result<(), MessengerError>> + Send {
        poll_fn(|_| unreachable!())
    }
    fn edit_rich_menu(&self, _: EditRichMenuRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send {
        poll_fn(|_| unreachable!())
    }
    async fn edit_caption(&self, request: EditCaptionRequest<'_>) -> Result<(), MessengerError> {
        assert!(self.0.post_metadata_active.load(Relaxed));
        assert_eq!(request.format, Some(TextFormat::Html));
        assert!(request.clear_inline_keyboard);
        self.0.post_edit(&request.target, request.text, true)
    }
    async fn delete_message(&self, _: DeleteMessageRequest<'_>) -> Result<(), MessengerError> {
        self.0.event("delete");
        Ok(())
    }
    async fn upload_video(&self, request: UploadVideoRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        self.0.media_options.lock().unwrap().push(request.media_options);
        self.upload(request.media_for_upload).await?;
        self.uploaded("video", request.target, None, request.description)
    }
    async fn upload_audio(&self, request: UploadAudioRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        self.upload(request.media_for_upload).await?;
        if let Some(title) = request.title {
            assert_eq!(request.name, title);
        }
        self.0
            .audio_uploads
            .lock()
            .unwrap()
            .push((request.title.map(str::to_owned), request.performer.map(str::to_owned)));
        self.uploaded("audio", request.target, request.caption, request.description)
    }
    async fn send_video_by_id(&self, _: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        self.0.event("final command send");
        Ok(SentMessage { message_id: 42 })
    }
    async fn send_audio_by_id(&self, _: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        self.0.event("final command send");
        Ok(SentMessage { message_id: 42 })
    }
    async fn send_media_group(&self, request: SendMediaGroupRequest<'_>) -> Result<Option<SentMessage>, MessengerError> {
        self.0.media_options.lock().unwrap().push(request.media_options);
        if request.items.iter().any(|item| item.photo_url().is_some()) || !request.retry_server_errors {
            assert!(request.shared_caption);
            self.0
                .post_albums
                .lock()
                .unwrap()
                .push(request.items.iter().map(|item| (item.media_type, item.file_id.clone())).collect());
            self.0.event("post album");
        }
        if let Some(error) = self.0.album_send_error.lock().unwrap().take() {
            return Err(error);
        }
        if request.shared_caption {
            let order = request
                .items
                .iter()
                .map(|item| format!("{}:{:?}", item.playlist_index, item.media_type))
                .collect::<Vec<_>>()
                .join(",");
            self.0.event(format!("shared caption {order}"));
        }
        if request.items.is_empty() {
            return Ok(None);
        }
        self.0.event("final command send");
        Ok(Some(SentMessage { message_id: 42 }))
    }
    async fn edit_video_by_id(&self, request: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        self.0.media_options.lock().unwrap().push(request.media_options);
        self.edit_media("video", &request.target, request.remote_id, request.caption, request.description)
    }
    async fn edit_audio_by_id(&self, request: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        self.edit_media("audio", &request.target, request.remote_id, request.caption, request.description)
    }
    async fn send_menu(&self, _: SendMenuRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    fn edit_menu(&self, request: EditMenuRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send {
        assert_eq!(
            request.target,
            MenuMessage::EphemeralMessage {
                chat_id: -7,
                receiver_user_id: 1,
                ephemeral_message_id: 2
            }
        );
        self.0.edits.lock().unwrap().push(request.text.to_owned());
        ready(Ok(()))
    }
    async fn answer_callback(&self, _: AnswerCallbackRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn answer_inline_error(&self, _: AnswerInlineErrorRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn answer_inline_query(&self, _: AnswerInlineQueryRequest<'_>) -> Result<(), MessengerError> {
        unreachable!()
    }
    async fn upload_photo(&self, request: UploadPhotoRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        assert_eq!(request.media_for_upload.path.extension().unwrap(), "jpg");
        self.0.media_options.lock().unwrap().push(request.media_options);
        self.0.event("photo bytes upload");
        self.upload(request.media_for_upload).await?;
        self.uploaded("photo", request.target, None, request.description)
    }
    async fn upload_photo_url(&self, request: UploadPhotoUrlRequest<'_>) -> Result<UploadedMedia, MessengerError> {
        self.0.media_options.lock().unwrap().push(request.media_options);
        assert_eq!(request.photo_url.host_str(), Some("example.test"));
        self.0.event("photo upload");
        if let Some(error) = self.0.photo_url_error.lock().unwrap().take() {
            return Err(error);
        }
        self.uploaded("photo", request.target, None, request.description)
    }
    async fn send_photo_by_id(&self, _: SendMediaByIdRequest<'_>) -> Result<SentMessage, MessengerError> {
        self.0.event("final command send");
        Ok(SentMessage { message_id: 42 })
    }
    async fn edit_photo_by_id(&self, request: EditMediaByIdRequest<'_>) -> Result<(), MessengerError> {
        self.0.media_options.lock().unwrap().push(request.media_options);
        self.edit_media("photo", &request.target, request.remote_id, request.caption, request.description)
    }
}

struct Fixture {
    outcome: ExecutionOutcome,
    media_options: MediaOptions,
    state: Arc<State>,
    router: Arc<NodeRouter>,
    messenger: Arc<RecordingMessenger>,
    cfg: Arc<Config>,
    formatter: Arc<ErrorFormatter>,
    tx: Arc<Box<dyn TxManager>>,
    cleaner: Arc<UrlCleaner>,
    url: Url,
    base_text: Option<&'static str>,
    video_preferences: VideoPreferences,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    fn send_photo_url(&self) -> Arc<send_media::upload::SendPhotoUrl<RecordingMessenger>> {
        Arc::new(send_media::upload::SendPhotoUrl::new(
            self.messenger.clone(),
            Arc::new(media::DownloadPhoto::new(self.router.clone())),
            Arc::new(send_media::upload::SendPhoto::new(self.messenger.clone())),
        ))
    }

    fn send_playlist(&self) -> Arc<send_media::id::SendPlaylist<RecordingMessenger>> {
        Arc::new(send_media::id::SendPlaylist::new(
            self.messenger.clone(),
            self.send_photo_url(),
            self.cfg.chat.receiver_chat_id,
        ))
    }

    async fn new(state: State) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let state = Arc::new(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let incoming = stream::unfold(listener, |listener| async {
            Some((listener.accept().await.map(|(socket, _)| socket), listener))
        });
        let server = Server::builder()
            .tls_config(ServerTlsConfig::new().identity(Identity::from_pem(
                include_bytes!("test_data/cert.pem"),
                include_bytes!("test_data/key.pem"),
            )))
            .unwrap()
            .add_service(DownloaderServer::new(FakeNode(state.clone())))
            .add_service(NodeCapabilitiesServer::new(FakeNode(state.clone())));
        let server = tokio::spawn(async move {
            server.serve_with_incoming(incoming).await.unwrap();
        });
        let router = test_support::router(port);
        router.refresh_status().await;
        assert_eq!(router.subscribe_capacity().borrow().available, 5);
        let mut cfg = test_support::config();
        cfg.chat.receiver_chat_id = 99;
        Self {
            router,
            server,
            outcome: ExecutionOutcome::default(),
            media_options: MediaOptions::default(),
            messenger: Arc::new(RecordingMessenger(state.clone())),
            state,
            cleaner: Arc::new(UrlCleaner::from_embedded_rules(&cfg.tracking_params).unwrap()),
            cfg: Arc::new(cfg),
            url: Url::parse("https://example.test/playlist").unwrap(),
            base_text: None,
            video_preferences: VideoPreferences::default(),
            formatter: Arc::new(ErrorFormatter::new("test")),
            // Metadata is prefetched; cache writes may fail without affecting delivery.
            tx: Arc::new(Box::new(SeaOrmTxManager::new(
                Arc::new(DatabaseConnection::default()),
                Arc::new(TxManagerFactories::default()),
            ))),
        }
    }

    async fn with_database() -> (ContainerAsync<Postgres>, Self) {
        let postgres = Postgres::default().with_tag("18-alpine").start().await.unwrap();
        let port = postgres.get_host_port_ipv4(5432).await.unwrap();
        let conn = Database::connect(ConnectOptions::new(format!(
            "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
        )))
        .await
        .unwrap();
        Migrator::up(&conn, None).await.unwrap();

        let mut fixture = Self::new(State::default()).await;
        fixture.tx = Arc::new(Box::new(SeaOrmTxManager::new(
            Arc::new(conn),
            Arc::new(TxManagerFactories::default()),
        )));
        (postgres, fixture)
    }

    async fn command(&self, audio: bool, count: i16) -> Option<SentMessage> {
        self.command_media(if audio { MediaType::Audio } else { MediaType::Video }, playlist(count), None)
            .await
    }

    fn audio_download(&self) -> audio::Download<RecordingMessenger> {
        audio::Download::new(
            self.cfg.clone(),
            self.formatter.clone(),
            self.messenger.clone(),
            Arc::new(get_media::GetAudioByURL::new(
                self.router.clone(),
                self.cleaner.clone(),
                self.tx.clone(),
            )),
            Arc::new(media::DownloadAudio::new(self.router.clone())),
            Arc::new(send_media::upload::SendAudio::new(self.messenger.clone())),
            Arc::new(send_media::id::SendAudio::new(self.messenger.clone())),
            self.send_playlist(),
            Arc::new(downloaded_media::AddAudio::new(self.tx.clone())),
        )
    }

    async fn command_media(
        &self,
        media_type: MediaType,
        prefetched: GetMediaByURLKind,
        progress: Option<(i64, &str)>,
    ) -> Option<SentMessage> {
        let params = Params::default();
        let chat = ChatConfig::new(1, false, "en".into());
        let current = watch::channel(None).0;
        if matches!(media_type, MediaType::Audio) {
            Box::pin(self.audio_download().execute(audio::DownloadInput {
                current_message: &current,
                message_id: 1,
                chat_id: 1,
                params: &params,
                url: &self.url,
                chat_cfg: &chat,
                link_is_visible: false,
                media_options: self.media_options,
                outcome: &self.outcome,
                prefetched: Some(prefetched),
                selected_media: None,
                base_text: progress.map(|(_, text)| text).or(self.base_text),
                progress_message_id: progress.map(|(message_id, _)| message_id),
            }))
            .await
            .unwrap()
        } else if matches!(media_type, MediaType::Video) {
            let interactor = video::Download::new(
                self.cfg.clone(),
                self.formatter.clone(),
                self.messenger.clone(),
                Arc::new(get_media::GetVideoByURL::new(
                    self.router.clone(),
                    self.cleaner.clone(),
                    self.tx.clone(),
                )),
                Arc::new(media::DownloadVideo::new(self.router.clone())),
                Arc::new(send_media::upload::SendVideo::new(self.messenger.clone())),
                Arc::new(send_media::id::SendVideo::new(self.messenger.clone())),
                self.send_playlist(),
                Arc::new(downloaded_media::AddVideo::new(self.tx.clone())),
                self.send_photo_url(),
                Arc::new(downloaded_media::AddPhoto::new(self.tx.clone())),
            );
            Box::pin(interactor.execute(video::DownloadInput {
                current_message: &current,
                message_id: 1,
                chat_id: 1,
                params: &params,
                url: &self.url,
                chat_cfg: &chat,
                link_is_visible: false,
                media_options: self.media_options,
                outcome: &self.outcome,
                prefetched: Some(prefetched),
                skip_slideshow: false,
                selected_media: None,
                video_preferences: self.video_preferences,
                progress_message_id: progress.map(|(message_id, _)| message_id),
            }))
            .await
            .unwrap()
        } else {
            photo::Download::new(
                self.cfg.clone(),
                self.formatter.clone(),
                self.messenger.clone(),
                Arc::new(get_media::GetPhotoByURL::new(
                    self.router.clone(),
                    self.cleaner.clone(),
                    self.tx.clone(),
                )),
                self.send_photo_url(),
                Arc::new(send_media::id::SendPhoto::new(self.messenger.clone())),
                self.send_playlist(),
                Arc::new(downloaded_media::AddPhoto::new(self.tx.clone())),
            )
            .execute(photo::DownloadInput {
                current_message: &current,
                message_id: 1,
                chat_id: 1,
                params: &params,
                url: &self.url,
                chat_cfg: &chat,
                link_is_visible: false,
                media_options: self.media_options,
                outcome: &self.outcome,
                prefetched: Some(prefetched),
            })
            .await
            .unwrap()
        }
    }

    async fn inline(&self, audio: bool) -> bool {
        self.state.post_metadata_active.store(false, Relaxed);
        let params = Params::default();
        let chat = ChatConfig::new(1, false, "en".into());
        let input = chosen_inline::DownloadInput {
            params: &params,
            url: Some(&self.url),
            chat_cfg: &chat,
            link_is_visible: false,
            media_options: self.media_options,
            outcome: &self.outcome,
            inline_message_id: "synthetic-inline",
            result_id: "synthetic-result",
            prefetched: Some(playlist(1)),
            skip_slideshow: false,
            video_preferences: VideoPreferences::default(),
        };
        if audio {
            chosen_inline::DownloadAudio::new(
                self.cfg.clone(),
                self.formatter.clone(),
                self.messenger.clone(),
                Arc::new(get_media::GetAudioByURL::new(
                    self.router.clone(),
                    self.cleaner.clone(),
                    self.tx.clone(),
                )),
                Arc::new(media::DownloadAudio::new(self.router.clone())),
                Arc::new(send_media::upload::SendAudio::new(self.messenger.clone())),
                Arc::new(send_media::id::EditAudio::new(self.messenger.clone())),
                Arc::new(downloaded_media::AddAudio::new(self.tx.clone())),
            )
            .execute(input)
            .await
            .unwrap()
        } else {
            chosen_inline::DownloadVideo::new(
                self.cfg.clone(),
                self.formatter.clone(),
                self.messenger.clone(),
                Arc::new(get_media::GetVideoByURL::new(
                    self.router.clone(),
                    self.cleaner.clone(),
                    self.tx.clone(),
                )),
                Arc::new(media::DownloadVideo::new(self.router.clone())),
                Arc::new(send_media::upload::SendVideo::new(self.messenger.clone())),
                Arc::new(send_media::id::EditVideo::new(self.messenger.clone())),
                Arc::new(downloaded_media::AddVideo::new(self.tx.clone())),
            )
            .execute(input)
            .await
            .unwrap()
        }
    }

    async fn quiet(&self, audio: bool, count: i16) -> Option<SentMessage> {
        self.state.post_metadata_active.store(false, Relaxed);
        let language = Language::default();
        let ctx = FulfillCtx {
            chat_id: 1,
            message_id: 1,
            url: &self.url,
            link_is_visible: false,
            media_options: self.media_options,
            outcome: &self.outcome,
            link_label: "Link",
            sections: None,
            audio_language: &language,
            overwrite_cache: false,
            video_preferences: VideoPreferences::default(),
        };
        if audio {
            AudioFulfiller::new(
                self.cfg.clone(),
                self.formatter.clone(),
                Arc::new(media::DownloadAudio::new(self.router.clone())),
                Arc::new(send_media::upload::SendAudio::new(self.messenger.clone())),
                Arc::new(send_media::id::SendAudio::new(self.messenger.clone())),
                self.send_playlist(),
                Arc::new(downloaded_media::AddAudio::new(self.tx.clone())),
            )
            .fulfill(playlist(count), &ctx)
            .await
        } else {
            video::DownloadQuiet::new(
                self.cfg.clone(),
                self.formatter.clone(),
                Arc::new(get_media::GetVideoByURL::new(
                    self.router.clone(),
                    self.cleaner.clone(),
                    self.tx.clone(),
                )),
                Arc::new(media::DownloadVideo::new(self.router.clone())),
                Arc::new(send_media::upload::SendVideo::new(self.messenger.clone())),
                Arc::new(send_media::id::SendVideo::new(self.messenger.clone())),
                self.send_playlist(),
                Arc::new(downloaded_media::AddVideo::new(self.tx.clone())),
                self.send_photo_url(),
                Arc::new(downloaded_media::AddPhoto::new(self.tx.clone())),
            )
            .fulfill(playlist(count), &ctx)
            .await
        }
    }
}

fn playlist(count: i16) -> GetMediaByURLKind {
    GetMediaByURLKind::Playlist {
        skipped: vec![],
        cached: vec![],
        uncached: (0..count)
            .map(|index| {
                (
                    Media {
                        description: None,
                        id: index.to_string(),
                        scoped_cache_id: None,
                        display_id: None,
                        webpage_url: Url::parse(&format!("https://example.test/watch?v={index}&list=synthetic")).unwrap(),
                        direct_url: Some(Url::parse(&format!("https://example.test/{index}.jpg")).unwrap()),
                        title: Some("Source title".into()),
                        title_is_generated: false,
                        language: None,
                        uploader: Some("Source uploader".into()),
                        duration: None,
                        playlist_index: index + 1,
                        thumbnail: None,
                        thumbnails: vec![],
                    },
                    vec![(
                        MediaFormat {
                            id: None,
                            format_id: index.to_string(),
                            format_note: None,
                            ext: "mp4".into(),
                            width: None,
                            height: None,
                            fps: None,
                            vcodec: None,
                            acodec: None,
                            abr: None,
                            aspect_ratio: None,
                            filesize_approx: None,
                        },
                        Some(serde_json::json!({}).to_string()),
                    )],
                )
            })
            .collect(),
    }
}

#[tokio::test]
async fn presentation_follows_each_request_through_upload_cache_and_inline_edit() {
    let mut fixture = Fixture::new(State::default()).await;
    let options = MediaOptions {
        has_spoiler: true,
        start_timestamp: Some(12),
        hide_title: true,
        ..MediaOptions::default()
    };
    fixture.media_options = options;
    let progress = fixture.outcome.subscribe_progress();
    assert!(fixture.command(false, 1).await.is_some());
    assert!(progress.has_changed().unwrap());
    assert!(fixture.quiet(false, 1).await.is_some());
    assert!(fixture.inline(false).await);
    assert_eq!(*fixture.state.media_options.lock().unwrap(), [options; 4]);

    let cached = || GetMediaByURLKind::SingleCached {
        file_id: "synthetic-file-id".into(),
        title: None,
        description: None,
        source_id: "synthetic-source".into(),
    };
    for expected in [options, MediaOptions::default()] {
        fixture.media_options = expected;
        fixture.state.media_options.lock().unwrap().clear();
        assert!(fixture.command_media(MediaType::Video, cached(), None).await.is_some());
        assert!(fixture.command_media(MediaType::Photo, cached(), None).await.is_some());
        assert!(fixture.command_media(MediaType::Photo, playlist(2), None).await.is_some());
        assert_eq!(*fixture.state.media_options.lock().unwrap(), [expected; 5]);
    }
}

#[tokio::test]
async fn single_media_replaces_progress_while_albums_send_new_messages() {
    for (media_type, kind) in [
        (MediaType::Video, "video"),
        (MediaType::Audio, "audio"),
        (MediaType::Photo, "photo"),
    ] {
        let fixture = Fixture::new(State::default()).await;
        let cached = |count| GetMediaByURLKind::Playlist {
            skipped: vec![],
            cached: (0..count)
                .map(|index| MediaInPlaylist {
                    source_id: None,
                    media_type,
                    title: None,
                    description: None,
                    file_id: "synthetic-file-id".into(),
                    playlist_index: index + 1,
                    webpage_url: None,
                })
                .collect(),
            uncached: vec![],
        };
        let mut mixed = playlist(1);
        if let GetMediaByURLKind::Playlist { cached, .. } = &mut mixed {
            cached.push(MediaInPlaylist {
                source_id: None,
                media_type,
                title: None,
                description: None,
                file_id: "cached-file-id".into(),
                playlist_index: 2,
                webpage_url: None,
            });
        }
        for (message_id, metadata) in [
            (
                1,
                GetMediaByURLKind::SingleCached {
                    file_id: "synthetic-file-id".into(),
                    title: None,
                    description: None,
                    source_id: "synthetic-source".into(),
                },
            ),
            (1, cached(1)),
            (1, playlist(1)),
            (42, cached(2)),
            (42, playlist(2)),
            (42, mixed),
        ] {
            let uploads = match &metadata {
                GetMediaByURLKind::Playlist { uncached, .. } => uncached.len(),
                _ => 0,
            };
            fixture.state.upload_targets.lock().unwrap().clear();
            fixture.state.events.lock().unwrap().clear();
            fixture.state.media_edits.lock().unwrap().clear();
            let message = tokio::time::timeout(Duration::from_secs(5), fixture.command_media(media_type, metadata, None))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message.message_id, message_id);
            let events = fixture.state.events.lock().unwrap();
            let is_album = message_id == 42;
            let target = if is_album {
                UploadTarget::Staging { chat_id: 99 }
            } else {
                UploadTarget::Edit { chat_id: 1, message_id: 1 }
            };
            assert_eq!(*fixture.state.upload_targets.lock().unwrap(), vec![target; uploads]);
            assert_eq!(events.iter().filter(|event| *event == "delete").count(), usize::from(is_album));
            assert_eq!(
                events.iter().filter(|event| *event == "final command send").count(),
                usize::from(is_album)
            );
            assert_eq!(
                events.iter().filter(|event| *event == "final command edit").count(),
                usize::from(!is_album)
            );
            let edits = fixture.state.media_edits.lock().unwrap();
            if is_album {
                assert!(edits.is_empty());
            } else {
                assert_eq!(*edits, [format!("{kind} chat:1:1 id=synthetic-file-id caption=None")]);
            }
        }
    }
}

#[tokio::test]
async fn failed_media_edit_keeps_progress_and_reports_the_error() {
    for media_type in [MediaType::Video, MediaType::Audio, MediaType::Photo] {
        let fixture = Fixture::new(State {
            reject_media_edit: true,
            ..Default::default()
        })
        .await;
        for metadata in [
            GetMediaByURLKind::SingleCached {
                file_id: "synthetic-file-id".into(),
                title: None,
                description: None,
                source_id: "synthetic-source".into(),
            },
            playlist(1),
        ] {
            assert!(fixture.command_media(media_type, metadata, None).await.is_none());
            assert!(fixture
                .state
                .edits
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .contains("Synthetic media edit failure"));
        }
        let events = fixture.state.events.lock().unwrap();
        assert_eq!(events.iter().filter(|event| *event == "media edit rejected").count(), 2);
        assert!(!events.iter().any(|event| event == "delete" || event == "final command send"));
    }
}

#[tokio::test]
async fn audio_uploads_prefer_downloaded_tags_and_fall_back_per_field() {
    for (title, artist, expected_title, expected_artist) in [
        (Some("Track"), Some("Artist"), "Track", "Artist"),
        (Some("Track"), None, "Track", "Source uploader"),
        (None, Some("Artist"), "Source title", "Artist"),
        (None, None, "Source title", "Source uploader"),
    ] {
        let fixture = Fixture::new(State {
            download_meta: DownloadMeta {
                audio_title: title.map(str::to_owned),
                audio_artist: artist.map(str::to_owned),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        assert!(fixture.command(true, 1).await.is_some());
        assert!(fixture.quiet(true, 1).await.is_some());
        assert!(fixture.inline(true).await);
        assert_eq!(
            *fixture.state.audio_uploads.lock().unwrap(),
            vec![(Some(expected_title.to_owned()), Some(expected_artist.to_owned())); 3]
        );
    }
}

#[tokio::test]
async fn audio_replaces_supplied_progress_and_keeps_recognition_text() {
    let fixture = Fixture::new(State::default()).await;
    let text = "<b>Synthetic artist — Synthetic song</b>";
    for metadata in [
        GetMediaByURLKind::SingleCached {
            file_id: "synthetic-file-id".into(),
            title: None,
            description: None,
            source_id: "synthetic-source".into(),
        },
        playlist(1),
    ] {
        let message = fixture.command_media(MediaType::Audio, metadata, Some((17, text))).await.unwrap();
        assert_eq!(message.message_id, 17);
        assert_eq!(
            fixture.state.media_edits.lock().unwrap().last().unwrap(),
            &format!("audio chat:1:17 id=synthetic-file-id caption={:?}", Some(text))
        );
    }
    assert!(!fixture
        .state
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event == "delete" || event == "final command send"));
}

#[tokio::test]
async fn playlist_waits_for_upload_before_starting_next_media() {
    for audio in [false, true] {
        let fixture = Fixture::new(State::default()).await;
        let message = tokio::time::timeout(Duration::from_secs(10), fixture.command(audio, 2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.message_id, 42);
        let events = fixture.state.events.lock().unwrap();
        let execution = events
            .iter()
            .filter(|event| event.starts_with("download ") || event.starts_with("upload "))
            .collect::<Vec<_>>();
        assert_eq!(
            execution,
            [
                "download https://example.test/playlist",
                "upload started",
                "upload finished",
                "download https://example.test/playlist",
                "upload started",
                "upload finished",
            ]
        );
    }
}

#[tokio::test]
async fn fatal_download_error_is_rendered_once_and_not_deleted() {
    for audio in [false, true] {
        for error in [
            Status::internal("Synthetic transport failure"),
            Status::deadline_exceeded("Synthetic hard timeout"),
        ] {
            let fixture = Fixture::new(State {
                replies: Mutex::new(VecDeque::from([Some(error)])),
                ..Default::default()
            })
            .await;

            assert!(tokio::time::timeout(Duration::from_secs(10), fixture.command(audio, 2))
                .await
                .unwrap()
                .is_none());
            assert!(fixture.outcome.is_uncertain());
            let events = fixture.state.events.lock().unwrap();
            assert_eq!(events.iter().filter(|event| event.starts_with("download ")).count(), 1);
            assert!(!events.iter().any(|event| event == "delete"));
            let edits = fixture.state.edits.lock().unwrap();
            let error_text = DownloadErrorKind::ExecutionUncertain.to_string();
            assert_eq!(edits.iter().map(|text| text.matches(&error_text).count()).sum::<usize>(), 1);
            assert!(edits.last().unwrap().contains(&error_text));
        }
    }
}

#[tokio::test]
async fn format_catalog_error_shows_escaped_details_and_original_link() {
    let fixture = Fixture::new(State {
        catalog_error: Some(Status::unimplemented(
            "Synthetic <extractor> & detail for https://source.invalid/media?a=1&b=2",
        )),
        ..Default::default()
    })
    .await;
    let open = format::Open::new(
        fixture.messenger.clone(),
        fixture.router.clone(),
        fixture.tx.clone(),
        fixture.formatter.clone(),
    );
    let fsm = Fsm::new(
        MemoryStorage::new(),
        StorageKey::new(1, -7, 1, None, None).destiny(format::FORMAT_FSM_DESTINY),
    );
    let url = Url::parse("https://example.test/watch?v=synthetic&index=0").unwrap();
    let job = DownloadJob::new(
        MediaType::Video,
        Some(url),
        Params::default(),
        ChatConfig::new(1, false, "en".into()),
        true,
        JobTarget::Command {
            chat_id: -7,
            message_id: 1,
        },
    );
    tokio::time::timeout(Duration::from_secs(10), open.refresh(&job, &fsm, &fixture.outcome))
        .await
        .unwrap()
        .unwrap();

    let edits = fixture.state.edits.lock().unwrap();
    let [text] = edits.as_slice() else {
        panic!("Expected one format error edit");
    };
    let (heading, details) = text.split_once("\n<blockquote expandable>").unwrap();
    assert!(heading.starts_with("Failed to get formats"));
    assert!(details.contains("Synthetic &lt;extractor&gt; &amp; detail for https://source.invalid/media?a=1&amp;b=2"));
    assert!(details.ends_with("</blockquote>\n\nhttps://example.test/watch?v=synthetic&amp;index=0"));
}

#[tokio::test]
async fn download_error_names_the_failed_playlist_item() {
    for audio in [false, true] {
        let mut fixture = Fixture::new(State {
            replies: Mutex::new(VecDeque::from([Some(Status::internal("Synthetic transport failure"))])),
            ..Default::default()
        })
        .await;
        fixture.url = Url::parse("https://example.test/playlist?list=synthetic&index=0").unwrap();

        tokio::time::timeout(Duration::from_secs(10), fixture.command(audio, 2))
            .await
            .unwrap();

        let edits = fixture.state.edits.lock().unwrap();
        let error_message = edits.last().unwrap();
        assert!(error_message.contains("1. https://example.test/watch?v=0&amp;list=synthetic"));
        assert!(!error_message.contains("v=1"));
        assert!(error_message.ends_with("\n\nhttps://example.test/playlist?list=synthetic&amp;index=0"));
    }
}

#[tokio::test]
async fn playlist_progress_names_the_current_item() {
    for audio in [false, true] {
        let fixture = Fixture::new(State {
            meta_waits_for_progress_edit: true,
            ..Default::default()
        })
        .await;
        tokio::time::timeout(Duration::from_secs(10), fixture.command(audio, 2))
            .await
            .unwrap();

        let progress_edits = fixture.state.progress_edits.lock().unwrap();
        assert_eq!(progress_edits.len(), 2);
        assert!(progress_edits.iter().all(|edit| edit.contains("50% · 1.0 / 2.0 MB")));
        assert!(progress_edits[0].contains("Downloading playlist... 1/2\nhttps://example.test/watch?v=0&list=synthetic\n"));
        assert!(progress_edits[1].contains("Downloading playlist... 2/2\nhttps://example.test/watch?v=1&list=synthetic\n"));
    }
}

#[tokio::test]
async fn download_error_keeps_the_single_link_of_a_base_text() {
    let mut fixture = Fixture::new(State {
        replies: Mutex::new(VecDeque::from([Some(Status::internal("Synthetic transport failure"))])),
        ..Default::default()
    })
    .await;
    fixture.base_text = Some("Synthetic song\n<a href=\"https://example.test/playlist\">Link</a>");

    tokio::time::timeout(Duration::from_secs(10), fixture.command(true, 2))
        .await
        .unwrap();

    let edits = fixture.state.edits.lock().unwrap();
    let error_message = edits.last().unwrap();
    assert!(error_message.starts_with("Synthetic song"));
    assert_eq!(error_message.matches("https://example.test/playlist").count(), 1);
}

#[tokio::test]
async fn inline_download_error_names_the_link() {
    for audio in [false, true] {
        let fixture = Fixture::new(State {
            replies: Mutex::new(VecDeque::from([Some(Status::internal("Synthetic transport failure"))])),
            ..Default::default()
        })
        .await;

        Box::pin(tokio::time::timeout(Duration::from_secs(10), fixture.inline(audio)))
            .await
            .unwrap();

        let edits = fixture.state.edits.lock().unwrap();
        assert!(edits.last().unwrap().ends_with("\n\nhttps://example.test/playlist"));
    }
}

#[tokio::test]
async fn inline_media_waits_for_the_last_progress_edit() {
    for audio in [false, true] {
        let fixture = Fixture::new(State {
            delay_progress_edit: true,
            ..Default::default()
        })
        .await;
        assert!(tokio::time::timeout(Duration::from_secs(5), fixture.inline(audio)).await.unwrap());
        assert_eq!(
            *fixture.state.events.lock().unwrap(),
            [
                "download https://example.test/playlist",
                "progress edit finished",
                "sending",
                "upload started",
                "upload finished",
                "final inline edit",
            ]
        );
    }
}

#[tokio::test]
async fn sending_status_is_set_before_staging() {
    for audio in [false, true] {
        let fixture = Fixture::new(State::default()).await;
        assert!(tokio::time::timeout(Duration::from_secs(5), fixture.inline(audio)).await.unwrap());
        assert_eq!(
            *fixture.state.events.lock().unwrap(),
            [
                "download https://example.test/playlist",
                "sending",
                "upload started",
                "upload finished",
                "final inline edit",
            ]
        );
        let fixture = Fixture::new(State::default()).await;
        tokio::time::timeout(Duration::from_secs(5), fixture.command(audio, 2))
            .await
            .unwrap();
        let events = fixture.state.events.lock().unwrap();
        let started = events.iter().position(|event| event == "upload started").unwrap();
        let sending = events.iter().position(|event| event == "sending").unwrap();
        let finished = events.iter().position(|event| event == "upload finished").unwrap();
        assert!(sending < started && started < finished);
    }
}

#[tokio::test]
async fn direct_upload_replaces_the_progress_message_without_a_concurrent_sending_edit() {
    for audio in [false, true] {
        let fixture = Fixture::new(State::default()).await;
        let sent = tokio::time::timeout(Duration::from_secs(5), fixture.command(audio, 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent.message_id, 1);
        assert_eq!(
            *fixture.state.events.lock().unwrap(),
            [
                "download https://example.test/playlist",
                "upload started",
                "upload finished",
                "final command edit",
            ]
        );
    }
}

#[tokio::test]
async fn rejected_upload_is_not_retried_and_tells_user_to_resend() {
    for audio in [false, true] {
        for inline in [false, true] {
            let fixture = Fixture::new(State {
                reject_upload: true,
                ..Default::default()
            })
            .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                if inline {
                    assert!(!fixture.inline(audio).await);
                } else {
                    assert!(fixture.command(audio, 1).await.is_none());
                }
            })
            .await
            .unwrap();
            let events = fixture.state.events.lock().unwrap();
            assert_eq!(events.iter().filter(|event| event.starts_with("download ")).count(), 1);
            assert_eq!(events.iter().filter(|event| *event == "upload started").count(), 1);
            assert!(!events.iter().any(|event| event == "delete" || event == "final inline edit"));
            let edits = fixture.state.edits.lock().unwrap();
            let final_error = edits.last().unwrap();
            assert!(final_error.contains(t!("download.flood", locale = "en", seconds = 2).as_ref()));
            assert!(final_error.contains(t!("download.upload_failed_resend", locale = "en").as_ref()));
        }
    }
}

#[tokio::test]
async fn every_rejected_playlist_upload_is_named() {
    for audio in [false, true] {
        let fixture = Fixture::new(State {
            reject_upload: true,
            ..Default::default()
        })
        .await;
        tokio::time::timeout(Duration::from_secs(10), fixture.command(audio, 2))
            .await
            .unwrap();

        let edits = fixture.state.edits.lock().unwrap();
        let error_message = edits.last().unwrap();
        assert!(error_message.contains("1. https://example.test/watch?v=0&amp;list=synthetic"));
        assert!(error_message.contains("2. https://example.test/watch?v=1&amp;list=synthetic"));
    }
}

#[tokio::test]
async fn known_failed_playlist_item_does_not_stop_next_item() {
    for audio in [false, true] {
        let mut error = Status::internal("Synthetic known failure");
        error.metadata_mut().insert("x-download-terminal", "true".parse().unwrap());
        let fixture = Fixture::new(State {
            replies: Mutex::new(VecDeque::from([Some(error), None])),
            ..Default::default()
        })
        .await;
        let message = tokio::time::timeout(Duration::from_secs(10), fixture.command(audio, 2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.message_id, 42);
        let events = fixture.state.events.lock().unwrap();
        assert_eq!(events.iter().filter(|event| event.starts_with("download ")).count(), 2);
        assert_eq!(events.iter().filter(|event| *event == "upload finished").count(), 1);
        assert_eq!(events.iter().filter(|event| *event == "final command send").count(), 1);
        assert!(!events.iter().any(|event| event == "final command edit"));
        assert!(!events.iter().any(|event| event == "delete"));
        assert!(fixture.state.media_edits.lock().unwrap().is_empty());
        let edits = fixture.state.edits.lock().unwrap();
        assert_eq!(edits.iter().filter(|text| text.contains("Synthetic known failure")).count(), 1);
    }
}

#[tokio::test]
async fn failed_photo_in_playlist_keeps_error_when_other_photo_succeeds() {
    let fixture = Fixture::new(State::default()).await;
    let mut metadata = playlist(2);
    if let GetMediaByURLKind::Playlist { uncached, .. } = &mut metadata {
        uncached[0].0.direct_url = None;
    }

    let message = fixture.command_media(MediaType::Photo, metadata, None).await.unwrap();
    assert_eq!(message.message_id, 42);
    let events = fixture.state.events.lock().unwrap();
    assert_eq!(events.iter().filter(|event| *event == "photo upload").count(), 1);
    assert_eq!(events.iter().filter(|event| *event == "final command send").count(), 1);
    assert!(!events.iter().any(|event| event == "final command edit" || event == "delete"));
    assert!(fixture.state.media_edits.lock().unwrap().is_empty());
    let edits = fixture.state.edits.lock().unwrap();
    assert_eq!(
        edits
            .iter()
            .filter(|text| text.contains(t!("download.photo_missing", locale = "en").as_ref()))
            .count(),
        1
    );
}

#[tokio::test]
async fn quiet_single_upload_replies_in_the_original_chat_without_resending() {
    for audio in [false, true] {
        let fixture = Fixture::new(State::default()).await;
        let message = fixture.quiet(audio, 1).await.unwrap();
        assert_eq!(message.message_id, 43);
        assert_eq!(
            *fixture.state.upload_targets.lock().unwrap(),
            [UploadTarget::Reply { chat_id: 1, message_id: 1 }]
        );
        assert!(!fixture
            .state
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "final command send" || event == "delete"));
    }
}

#[tokio::test]
async fn quiet_playlists_also_finish_each_upload_before_next_download() {
    for audio in [false, true] {
        let fixture = Fixture::new(State::default()).await;
        let message = tokio::time::timeout(Duration::from_secs(10), fixture.quiet(audio, 2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.message_id, 42);
        assert_eq!(
            *fixture.state.events.lock().unwrap(),
            [
                "download https://example.test/playlist",
                "upload started",
                "upload finished",
                "download https://example.test/playlist",
                "upload started",
                "upload finished",
                "final command send",
            ]
        );
        assert!(fixture.state.edits.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn post_album_is_prepared_before_the_video_is_sent() {
    use proto::downloader::PostAlbum;
    use telers::utils::text::{html_bold, html_expandable_blockquote, html_quote};

    let title = "Synthetic <title>";
    let caption_text = "Synthetic caption";
    let captions_on = MediaOptions {
        hide_caption: false,
        ..MediaOptions::default()
    };
    for (cached, media_options, delay) in [
        (false, captions_on, Duration::ZERO),
        (true, MediaOptions::default(), Duration::ZERO),
        (
            true,
            MediaOptions {
                hide_title: true,
                ..captions_on
            },
            Duration::ZERO,
        ),
        (false, captions_on, Duration::from_secs(proto::POST_INFO_TIMEOUT_SECS + 3)),
    ] {
        let fixture = Fixture::new(State {
            post_replies: Mutex::new(VecDeque::from([Ok(MediaInfoResponse {
                posts: vec![PostEntry {
                    text: caption_text.into(),
                    ..Default::default()
                }],
                post_album: Some(PostAlbum {
                    video_index: 1,
                    photo_urls: vec!["https://example.test/first.jpg".into(), "https://example.test/last.jpg".into()],
                }),
                ..Default::default()
            })])),
            post_delay: delay,
            ..Default::default()
        })
        .await;
        let display = post::Display::new(fixture.router.clone(), fixture.messenger.clone(), fixture.formatter.clone());
        let mut media = if cached {
            GetMediaByURLKind::SingleCached {
                file_id: "synthetic-cached-video".into(),
                source_id: "0".into(),
                title: Some(title.into()),
                description: None,
            }
        } else {
            let mut media = playlist(1);
            let GetMediaByURLKind::Playlist { uncached, .. } = &mut media else {
                unreachable!()
            };
            uncached[0].0.title = Some(title.into());
            media
        };
        let caption = tokio::time::timeout(
            Duration::from_secs(proto::POST_INFO_TIMEOUT_SECS + 1),
            display.prepare_media(
                post::MetadataInput {
                    outcome: &fixture.outcome,
                    url: &fixture.url,
                    audio_language: None,
                    link_label: None,
                },
                &mut media,
                true,
                media_options,
            ),
        )
        .await
        .expect("Post metadata must respect the delivery budget");

        let message = fixture.command_media(MediaType::Video, media, None).await.unwrap();
        assert_eq!(*fixture.state.post_video_ids.lock().unwrap(), [Some("0".into())]);
        let events = fixture.state.events.lock().unwrap();
        assert_eq!(
            events.iter().filter(|event| *event == "upload started").count(),
            usize::from(!cached)
        );
        assert!(
            events.iter().position(|event| event == "post metadata").unwrap()
                < events
                    .iter()
                    .position(|event| event.starts_with("download ") || event == "post album")
                    .unwrap()
        );

        if delay.is_zero() {
            assert_eq!(message.message_id, 42);
            let text = html_quote(caption_text);
            let body = if media_options.hide_title {
                text
            } else {
                format!("{}\n{text}", html_bold(html_quote(title)))
            };
            assert_eq!(caption, Some(html_expandable_blockquote(body)));
            assert_eq!(
                *fixture.state.post_albums.lock().unwrap(),
                [vec![
                    (MediaType::Photo, "https://example.test/first.jpg".into()),
                    (
                        MediaType::Video,
                        if cached { "synthetic-cached-video" } else { "synthetic-file-id" }.into(),
                    ),
                    (MediaType::Photo, "https://example.test/last.jpg".into()),
                ]]
            );
            assert_eq!(events.iter().filter(|event| *event == "final command send").count(), 1);
            assert!(!events.iter().any(|event| event == "final command edit"));
        } else {
            assert_eq!(message.message_id, 1);
            assert!(caption.is_none());
            assert!(fixture.state.post_albums.lock().unwrap().is_empty());
            assert_eq!(events.iter().filter(|event| *event == "final command edit").count(), 1);
        }
    }
}

async fn apply_post_caption(
    display: &post::Display<RecordingMessenger>,
    outcome: &ExecutionOutcome,
    job: &DownloadJob,
    target: EditTarget<'_>,
) -> bool {
    let Some(caption) = display
        .prepare_media(
            post::MetadataInput {
                outcome,
                url: job.url.as_ref().unwrap(),
                audio_language: None,
                link_label: job.link_is_visible.then_some("Link"),
            },
            &mut playlist(1),
            false,
            job.media_options,
        )
        .await
    else {
        return false;
    };
    display.edit_caption(outcome, target, &caption).await;
    true
}

#[tokio::test]
async fn post_lookup_respects_caption_visibility() {
    use telers::utils::text::{html_bold, html_expandable_blockquote, html_quote};

    let text = "Synthetic caption";
    let response = MediaInfoResponse {
        posts: vec![PostEntry {
            text: text.into(),
            text_is_caption: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixture = Fixture::new(State {
        post_replies: Mutex::new(VecDeque::from([Ok(response.clone()), Ok(response)])),
        ..Default::default()
    })
    .await;
    let display = post::Display::new(fixture.router.clone(), fixture.messenger.clone(), fixture.formatter.clone());
    let mut job = DownloadJob::new(
        MediaType::Photo,
        Some(fixture.url.clone()),
        Params::default(),
        ChatConfig::new(1, false, "en".into()),
        false,
        JobTarget::Command { chat_id: 1, message_id: 9 },
    );
    for hide_caption in [true, false] {
        job.media_options.hide_caption = hide_caption;
        let edited = apply_post_caption(
            &display,
            &fixture.outcome,
            &job,
            EditTarget::ChatMessage { chat_id: 1, message_id: 1 },
        )
        .await;
        assert_eq!(edited, !hide_caption);
    }
    let edits = fixture.state.edits.lock().unwrap();
    let expected = html_expandable_blockquote(format!("{}\n{}", html_bold("Source title"), html_quote(text)));
    assert_eq!(edits.as_slice(), [expected]);
}

#[tokio::test]
async fn post_lookup_hides_titles_copied_from_generated_descriptions() {
    let response = MediaInfoResponse {
        posts: vec![PostEntry {
            text: "Provided to YouTube by Synthetic Distributor\n\nSynthetic track\n\nAuto-generated by YouTube.".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixture = Fixture::new(State {
        post_replies: Mutex::new(VecDeque::from([Ok(response)])),
        ..Default::default()
    })
    .await;
    let display = post::Display::new(fixture.router.clone(), fixture.messenger.clone(), fixture.formatter.clone());
    let title = "Provided to YouTube by Synthetic…";
    let mut media = playlist(1);
    let GetMediaByURLKind::Playlist { uncached, .. } = &mut media else {
        panic!("Expected uncached media");
    };
    uncached[0].0.title = Some(title.into());
    let description = "Synthetic source description";
    uncached[0].0.description = Some(MediaDescription {
        text: description.into(),
        is_post_text: false,
    });

    let caption = display
        .prepare_media(
            post::MetadataInput {
                outcome: &fixture.outcome,
                url: &fixture.url,
                audio_language: None,
                link_label: None,
            },
            &mut media,
            false,
            MediaOptions {
                hide_caption: false,
                ..MediaOptions::default()
            },
        )
        .await;
    assert!(caption.is_none());
    let GetMediaByURLKind::Playlist { uncached, .. } = &media else {
        panic!("Expected uncached media");
    };
    assert_eq!(uncached[0].0.title.as_deref(), Some(title));
    assert!(uncached[0].0.display_title().is_none());
    assert_eq!(
        uncached[0].0.description.as_ref().and_then(MediaDescription::display_text),
        Some(description)
    );
    assert!(fixture.state.post_replies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn post_text_enriches_delivered_media_without_repeating_downloads() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let short = "Synthetic <caption> & text";
        let footer = "<a href=\"https://example.test/playlist\">Link</a>";
        let short_text = "Synthetic &lt;caption&gt; &amp; text";
        let short_rendered = format!("<blockquote expandable>{short_text}</blockquote>\n{footer}");
        let short_caption = format!("<blockquote expandable><b>Source title</b>\n{short_text}</blockquote>\n{footer}");
        let long = "Long caption 😀<&> ".repeat(110);
        let very_long = "Long post 😀<&> ".repeat(500);
        let assert_truncated = |event: &str, prefix: &str, limit: usize| {
            let html = event.strip_prefix(prefix).unwrap();
            assert!(html.contains("<blockquote expandable>"));
            assert!(html.contains("&lt;") && html.contains("&amp;"));
            let (body, source) = html.rsplit_once('\n').unwrap();
            assert!(body.ends_with("…</blockquote>"));
            assert_eq!(source, footer);
            let visible = regex::Regex::new("<[^>]*>")
                .unwrap()
                .replace_all(html, "")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            assert!(visible.encode_utf16().count() <= limit);
            assert!(visible.ends_with("Link"));
            assert!(visible.contains('😀'));
        };
        let response = |text: &str| {
            Ok(MediaInfoResponse {
                posts: vec![PostEntry {
                    text: text.into(),
                    author: Some("Synthetic Author".into()),
                    webpage_url: "https://example.test/playlist".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
        let mut hidden = response(short).unwrap();
        hidden.posts.push(PostEntry {
            text: "Synthetic <context> & text".into(),
            author: Some("Synthetic Context Author".into()),
            author_handle: Some("synthetic_context".into()),
            webpage_url: "https://example.test/context".into(),
            ..Default::default()
        });
        let fixture = Fixture::new(State {
            post_replies: Mutex::new(VecDeque::from([
                response(short),
                response(short),
                Err(Status::not_found("Synthetic metadata failure")),
                response(&long),
                response(short),
                response(&long),
                response(short),
                response(&very_long),
                response(short),
                response(&very_long),
                Ok(hidden),
                response(short),
                response(short),
                response(short),
            ])),
            ..Default::default()
        })
        .await;
        let display = post::Display::new(fixture.router.clone(), fixture.messenger.clone(), fixture.formatter.clone());
        let mut job = DownloadJob::new(
            MediaType::Video,
            Some(Url::parse("https://example.test/playlist").unwrap()),
            Params::default(),
            ChatConfig::new(1, false, "en".into()),
            true,
            JobTarget::Command { chat_id: 1, message_id: 9 },
        )
        .with_auto(false);
        job.media_options.hide_caption = false;

        let message = fixture.command(false, 1).await.unwrap();
        assert_eq!(message.message_id, 1);
        assert!(apply_post_caption(&display, &fixture.outcome, &job, EditTarget::ChatMessage { chat_id: 1, message_id: message.message_id }).await);
        assert_eq!(
            fixture.state.events.lock().unwrap().last().unwrap(),
            &format!("post edit chat:1:1 caption=true: {short_caption}")
        );

        let edits = fixture.state.edits.lock().unwrap().len();
        *fixture.state.post_edit_error.lock().unwrap() = Some(MessengerError::new("Synthetic caption edit failure"));
        assert!(apply_post_caption(&display, &fixture.outcome, &job, EditTarget::ChatMessage { chat_id: 1, message_id: message.message_id }).await);
        assert_eq!(fixture.state.edits.lock().unwrap().len(), edits);
        assert_eq!(fixture.state.events.lock().unwrap().last().unwrap(), "post edit rejected");

        assert!(!apply_post_caption(&display, &fixture.outcome, &job, EditTarget::ChatMessage { chat_id: 1, message_id: message.message_id }).await);
        assert_eq!(fixture.state.edits.lock().unwrap().len(), edits);
        assert_eq!(fixture.state.events.lock().unwrap().last().unwrap(), "post metadata");

        assert!(apply_post_caption(&display, &fixture.outcome, &job, EditTarget::ChatMessage { chat_id: 1, message_id: message.message_id }).await);
        assert_truncated(
            fixture.state.events.lock().unwrap().last().unwrap(),
            "post edit chat:1:1 caption=true: ",
            1_024,
        );

        assert!(fixture.inline(false).await);
        job.target = JobTarget::Inline {
            inline_message_id: "synthetic-inline".into(),
            result_id: "synthetic-result".into(),
        };
        assert!(apply_post_caption(&display, &fixture.outcome, &job, EditTarget::InlineMessage { inline_message_id: "synthetic-inline" }).await);
        assert_eq!(
            fixture.state.events.lock().unwrap().last().unwrap(),
            &format!("post edit inline:synthetic-inline caption=true: {short_caption}")
        );
        assert!(apply_post_caption(&display, &fixture.outcome, &job, EditTarget::InlineMessage { inline_message_id: "synthetic-inline" }).await);
        assert_truncated(
            fixture.state.events.lock().unwrap().last().unwrap(),
            "post edit inline:synthetic-inline caption=true: ",
            1_024,
        );

        assert!(display
            .execute(post::DisplayInput { outcome: &fixture.outcome,
                job: &job,
            })
            .await
            .unwrap());
        assert_eq!(
            fixture.state.events.lock().unwrap().last().unwrap(),
            &format!("post edit inline:synthetic-inline caption=false: {short_rendered}")
        );
        assert!(display
            .execute(post::DisplayInput { outcome: &fixture.outcome,
                job: &job,
            })
            .await
            .unwrap());
        assert_truncated(
            fixture.state.events.lock().unwrap().last().unwrap(),
            "post edit inline:synthetic-inline caption=false: ",
            4_096,
        );

        job.target = JobTarget::Command { chat_id: 1, message_id: 9 };
        assert!(display
            .execute(post::DisplayInput { outcome: &fixture.outcome,
                job: &job,
            })
            .await
            .unwrap());
        assert_eq!(
            fixture.state.events.lock().unwrap().last().unwrap(),
            &format!("post text 1 reply=Some(9): {short_rendered}")
        );
        assert!(display
            .execute(post::DisplayInput { outcome: &fixture.outcome,
                job: &job,
            })
            .await
            .unwrap());
        assert_truncated(
            fixture.state.events.lock().unwrap().last().unwrap(),
            "post text 1 reply=Some(9): ",
            4_096,
        );

        job.link_is_visible = false;
        assert!(apply_post_caption(&display, &fixture.outcome, &job, EditTarget::ChatMessage { chat_id: 1, message_id: message.message_id }).await);
        let hidden = fixture.state.events.lock().unwrap().last().unwrap().clone();
        let hidden = hidden.strip_prefix("post edit chat:1:1 caption=true: ").unwrap();
        assert_eq!(
            hidden,
            concat!(
                "<blockquote expandable><b>Synthetic Context Author (@synthetic_context)</b>\nSynthetic &lt;context&gt; &amp; text</blockquote>\n\n",
                "<blockquote expandable><b>Synthetic Author</b>\n<b>Source title</b>\nSynthetic &lt;caption&gt; &amp; text</blockquote>"
            )
        );

        *fixture.state.post_send_error.lock().unwrap() = Some(MessengerError::new("Synthetic <delivery> failure & text token=test"));
        let error = display
            .execute(post::DisplayInput { outcome: &fixture.outcome,
                job: &job,
            })
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Messenger error: Synthetic <delivery> failure & text token=...");
        let command_error = fixture.state.events.lock().unwrap().last().unwrap().clone();
        let error_title = t!("download.error_send_message", locale = "en");
        assert!(command_error.starts_with(&format!("post text 1 reply=Some(9): {error_title}\n")));
        assert!(command_error
            .contains("<blockquote expandable>Messenger error: Synthetic &lt;delivery&gt; failure &amp; text token=...</blockquote>"));
        assert!(command_error.ends_with("</blockquote>\n\nhttps://example.test/playlist"));

        job.target = JobTarget::Inline {
            inline_message_id: "synthetic-inline".into(),
            result_id: "synthetic-result".into(),
        };
        *fixture.state.post_edit_error.lock().unwrap() = Some(MessengerError::new("Synthetic <edit> failure & text"));
        assert!(display
            .execute(post::DisplayInput { outcome: &fixture.outcome,
                job: &job,
            })
            .await
            .is_err());
        let inline_error = fixture.state.events.lock().unwrap().last().unwrap().clone();
        assert!(inline_error.starts_with(&format!("post edit inline:synthetic-inline caption=false: {error_title}\n")));
        assert!(inline_error.contains("<blockquote expandable>Messenger error: Synthetic &lt;edit&gt; failure &amp; text</blockquote>"));
        assert!(inline_error.ends_with("</blockquote>\n\nhttps://example.test/playlist"));

        job.target = JobTarget::Command { chat_id: 1, message_id: 9 };
        job.quiet = true;
        *fixture.state.post_send_error.lock().unwrap() = Some(MessengerError::new("Synthetic quiet delivery failure"));
        assert!(display
            .execute(post::DisplayInput { outcome: &fixture.outcome,
                job: &job,
            })
            .await
            .is_err());
        assert_eq!(fixture.state.events.lock().unwrap().last().unwrap(), "post send rejected");

        let events = fixture.state.events.lock().unwrap();
        assert_eq!(events.iter().filter(|event| event.starts_with("post text ")).count(), 3);
        assert!(!events
            .iter()
            .any(|event| event.starts_with("post text 1 reply=Some(1):") || event.starts_with("post text 1 reply=None:")));
        assert_eq!(events.iter().filter(|event| *event == "post metadata").count(), 14);
        assert_eq!(events.iter().filter(|event| event.starts_with("download ")).count(), 2);
        assert_eq!(events.iter().filter(|event| *event == "upload finished").count(), 2);
        assert_eq!(events.iter().filter(|event| *event == "final command edit").count(), 1);
        assert_eq!(events.iter().filter(|event| *event == "final inline edit").count(), 1);
        assert!(fixture.state.post_replies.lock().unwrap().is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn generic_manifest_ids_are_scoped_to_the_requested_page() {
    let (_postgres, fixture) = Fixture::with_database().await;
    let first = fixture.url.join("first-page").unwrap();
    let second = fixture.url.join("second-page").unwrap();
    let media_id = "shared-manifest";
    downloaded_media::AddVideo::new(fixture.tx.clone())
        .execute(downloaded_media::AddMediaInput {
            file_id: "old-unscoped-file".into(),
            id: media_id.into(),
            display_id: Some(media_id.into()),
            title: None,
            title_is_generated: false,
            description: None,
            media_format_id: None,
            domain: first.host_str().map(ToOwned::to_owned),
            audio_language: Language::default(),
            sections: None,
            overwrite_cache: false,
        })
        .await
        .unwrap();
    *fixture.state.video_info.lock().unwrap() = Some(MediaInfoResponse {
        entries: vec![MediaEntry {
            id: media_id.into(),
            display_id: Some(media_id.into()),
            webpage_url: fixture.url.to_string(),
            playlist_index: 1,
            raw_info_json: serde_json::json!({"extractor_key": "Generic", "id": media_id}).to_string(),
            formats: vec![MediaFormatEntry {
                format_id: "stream".into(),
                ext: "mp4".into(),
                raw_format_json: serde_json::json!({}).to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    });
    let video = get_media::GetVideoByURL::new(fixture.router.clone(), fixture.cleaner.clone(), fixture.tx.clone());
    let range = Range::default();
    let language = Language::default();
    let lookup = async |url: &Url| {
        video.execute(get_media::GetMediaByURLInput {
            outcome: &fixture.outcome,
            url,
            playlist_range: &range,
            cache_search: url.as_str(),
            domain: url.domain(),
            audio_language: &language,
            sections: None,
            overwrite_cache: false,
            skip_slideshow: false,
            allow_mixed_album: false,
            selected_media: None,
            video_preferences: VideoPreferences::default(),
        })
        .await
    };

    let first_result = lookup(&first).await.unwrap();
    assert!(matches!(&first_result, GetMediaByURLKind::Playlist { cached, uncached, .. } if cached.is_empty() && uncached.len() == 1));
    assert!(fixture.command_media(MediaType::Video, first_result, None).await.is_some());
    assert!(
        matches!(lookup(&second).await.unwrap(), GetMediaByURLKind::Playlist { cached, uncached, .. } if cached.is_empty() && uncached.len() == 1)
    );
    let GetMediaByURLKind::Playlist { cached, uncached, .. } = lookup(&first).await.unwrap() else {
        panic!("Expected a cached video");
    };
    assert!(uncached.is_empty());
    let [item] = cached.as_slice() else { panic!("Expected one cached video") };
    assert_eq!(item.file_id, "synthetic-file-id");
    assert_eq!(item.source_id.as_deref(), Some(media_id));
}

#[tokio::test]
async fn media_text_is_cached_for_requesters_with_different_caption_settings() {
    let text = "Synthetic source text <&>";
    for (is_post_text, title) in [(true, "Synthetic title"), (false, text)] {
        let (_postgres, mut fixture) = Fixture::with_database().await;
        let source_id = "synthetic-captioned-source";
        fixture.url = Url::parse(&format!("https://example.test/{source_id}")).unwrap();
        *fixture.state.video_info.lock().unwrap() = Some(MediaInfoResponse {
            entries: vec![MediaEntry {
                id: source_id.into(),
                title: Some(title.into()),
                webpage_url: fixture.url.to_string(),
                playlist_index: 1,
                description: Some(text.into()),
                description_is_post_text: is_post_text,
                raw_info_json: serde_json::json!({"id": source_id}).to_string(),
                formats: vec![MediaFormatEntry {
                    format_id: "stream".into(),
                    ext: "mp4".into(),
                    raw_format_json: serde_json::json!({}).to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
        let get_video = get_media::GetVideoByURL::new(fixture.router.clone(), fixture.cleaner.clone(), fixture.tx.clone());
        let range = Range::default();
        let language = Language::default();
        let lookup = async |fixture: &Fixture| {
            get_video
                .execute(get_media::GetMediaByURLInput {
                    outcome: &fixture.outcome,
                    url: &fixture.url,
                    playlist_range: &range,
                    cache_search: fixture.url.as_str(),
                    domain: fixture.url.domain(),
                    audio_language: &language,
                    sections: None,
                    overwrite_cache: false,
                    skip_slideshow: false,
                    allow_mixed_album: false,
                    selected_media: None,
                    video_preferences: VideoPreferences::default(),
                })
                .await
                .unwrap()
        };
        let first = ChatConfig::new(1, false, "en".into());
        fixture.media_options = MediaOptions::default().with_caption_preferences(Some(&first));
        assert!(fixture.media_options.hide_caption);
        assert!(fixture
            .command_media(MediaType::Video, lookup(&fixture).await, None)
            .await
            .is_some());

        let saved = fixture
            .tx
            .downloaded_media_reader()
            .get(source_id, fixture.url.domain(), None, MediaType::Video, None, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.title.as_deref(), Some(title));

        *fixture.state.video_info.lock().unwrap() = None;
        let cached = lookup(&fixture).await;
        let GetMediaByURLKind::SingleCached {
            title: cached_title,
            description: Some(description),
            ..
        } = &cached
        else {
            panic!("Expected source text from the cached video");
        };
        assert_eq!(description.text, text);
        assert_eq!(description.is_post_text, is_post_text);
        assert_eq!(cached_title.as_deref(), is_post_text.then_some(title));

        let second = ChatConfig {
            media_captions_hidden: false,
            ..ChatConfig::new(2, false, "en".into())
        };
        fixture.media_options = MediaOptions::default().with_caption_preferences(Some(&second));
        assert!(!fixture.media_options.hide_caption);
        assert!(fixture.command_media(MediaType::Video, cached, None).await.is_some());
        assert_eq!(fixture.state.download_requests.lock().unwrap().len(), 1);
        let edits = fixture.state.media_edits.lock().unwrap();
        assert_eq!(edits.iter().filter(|edit| edit.ends_with(text)).count(), 2);
    }
}

#[tokio::test]
async fn preferred_video_reuses_only_the_chosen_rendition() {
    let (_postgres, mut fixture) = Fixture::with_database().await;
    let preferences = VideoPreferences {
        max_height: Some(1440),
        ..Default::default()
    };
    fixture.video_preferences = preferences;
    *fixture.state.expected_video_height.lock().unwrap() = preferences.max_height;
    fixture.url = Url::parse("https://www.youtube.com/watch?v=abcdefghijk").unwrap();
    let source_id = "abcdefghijk";
    let cache = downloaded_media::AddVideo::new(fixture.tx.clone());
    cache
        .execute(downloaded_media::AddMediaInput {
            file_id: "automatic-file".into(),
            id: source_id.into(),
            domain: fixture.url.host_str().map(ToOwned::to_owned),
            media_format_id: None,
            display_id: None,
            title: Some("Cached source title".into()),
            title_is_generated: false,
            description: None,
            audio_language: Language::default(),
            sections: None,
            overwrite_cache: false,
        })
        .await
        .unwrap();

    *fixture.state.video_info.lock().unwrap() = Some(MediaInfoResponse {
        entries: vec![MediaEntry {
            id: source_id.into(),
            title: Some("Original source title".into()),
            webpage_url: fixture.url.to_string(),
            playlist_index: 1,
            raw_info_json: serde_json::json!({"id": source_id}).to_string(),
            formats: vec![MediaFormatEntry {
                format_id: "preferred".into(),
                ext: "mp4".into(),
                width: Some(2560),
                height: Some(1440),
                raw_format_json: serde_json::json!({"vcodec": "avc1", "acodec": "mp4a"}).to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    });

    let get_video = get_media::GetVideoByURL::new(fixture.router.clone(), fixture.cleaner.clone(), fixture.tx.clone());
    let playlist_range = Range::default();
    let audio_language = Language::default();
    let input = |video_preferences| get_media::GetMediaByURLInput {
        outcome: &fixture.outcome,
        allow_mixed_album: false,
        url: &fixture.url,
        playlist_range: &playlist_range,
        cache_search: source_id,
        domain: fixture.url.domain(),
        audio_language: &audio_language,
        sections: None,
        overwrite_cache: false,
        skip_slideshow: false,
        selected_media: None,
        video_preferences,
    };
    let GetMediaByURLKind::Playlist { cached, uncached, skipped } = get_video.execute(input(preferences)).await.unwrap() else {
        panic!("Expected a preferred rendition, despite the cached automatic video");
    };
    assert!(cached.is_empty());
    assert!(uncached[0].1[0].0.id.is_some());
    assert!(fixture
        .tx
        .media_reader()
        .get_by_url(fixture.url.as_str(), "", i64::try_from(fixture.router.max_file_size()).unwrap())
        .await
        .unwrap()
        .is_none());
    assert!(fixture
        .command_media(MediaType::Video, GetMediaByURLKind::Playlist { cached, uncached, skipped }, None)
        .await
        .is_some());
    {
        let requests = fixture.state.download_requests.lock().unwrap();
        let [request] = requests.as_slice() else {
            panic!("Expected one request for the preferred rendition");
        };
        assert_eq!(request.format_id, "preferred");
        let info: serde_json::Value = serde_json::from_str(&request.raw_info_json).unwrap();
        assert_eq!(info["id"], source_id);
        assert_eq!(info["vcodec"], "avc1");
        assert!(request.exact_format.is_none());
    }
    fixture.state.video_info.lock().unwrap().as_mut().unwrap().entries[0].title = Some("Changed source title".into());
    let GetMediaByURLKind::Playlist { cached, uncached, .. } = get_video.execute(input(preferences)).await.unwrap() else {
        panic!("Expected the cached rendition for the selected format");
    };
    assert!(uncached.is_empty());
    assert_eq!(cached[0].file_id, "synthetic-file-id");
    assert_eq!(cached[0].title.as_deref(), Some("Original source title"));
    assert!(matches!(
        get_video.execute(input(VideoPreferences::default())).await.unwrap(),
        GetMediaByURLKind::SingleCached { file_id, title, .. }
            if file_id == "automatic-file" && title.as_deref() == Some("Cached source title")
    ));
    *fixture.state.expected_video_height.lock().unwrap() = None;
    let short_url = Url::parse("https://youtu.be/abcdefghijk").unwrap();
    assert!(matches!(
        get_video
            .execute(get_media::GetMediaByURLInput {
                url: &short_url,
                cache_search: short_url.as_str(),
                domain: short_url.domain(),
                ..input(VideoPreferences::default())
            })
            .await
            .unwrap(),
        GetMediaByURLKind::Playlist { cached, uncached, .. }
            if uncached.is_empty() && matches!(cached.as_slice(), [item] if item.file_id == "automatic-file")
    ));
}

#[tokio::test]
async fn selected_audio_downloads_the_chosen_source_once_and_reuses_the_menu_message() {
    let format = CatalogFormatEntry {
        format_id: "audio1".into(),
        ext: "webm".into(),
        acodec: Some("opus".into()),
        abr: Some(96.0),
        ..Default::default()
    };
    let selected = SelectedMedia {
        media_format_id: 21,
        source_id: "synthetic-audio".into(),
        source_url: "https://example.test/selected/audio".parse().unwrap(),
        title: None,
        description: Some("Synthetic <audio> description".into()),
        uploader: Some("Synthetic artist".into()),
        format: SelectedFormat::new(&format.into(), MediaType::Audio).unwrap(),
    };
    let (_postgres, fixture) = Fixture::with_database().await;
    let other_source = Url::parse("https://example.test/other/audio").unwrap();
    downloaded_media::AddAudio::new(fixture.tx.clone())
        .execute(downloaded_media::AddMediaInput {
            file_id: "other-file-id".into(),
            id: selected.source_id.clone(),
            display_id: None,
            title: None,
            title_is_generated: false,
            description: None,
            media_format_id: Some(22),
            domain: other_source.host_str().map(ToOwned::to_owned),
            audio_language: Language::default(),
            sections: None,
            overwrite_cache: false,
        })
        .await
        .unwrap();
    let current = watch::channel(None).0;
    let params = Params::default();
    let mut overwrite = Params::default();
    overwrite.0.insert("overwrite".into(), "true".into());
    let chat = ChatConfig::new(1, false, "en".into());
    let input = |params, message_id| audio::DownloadInput {
        current_message: &current,
        message_id: 1,
        chat_id: 1,
        params,
        url: &fixture.url,
        chat_cfg: &chat,
        link_is_visible: false,
        media_options: fixture.media_options,
        outcome: &fixture.outcome,
        prefetched: None,
        selected_media: Some(&selected),
        base_text: None,
        progress_message_id: Some(message_id),
    };
    let download = fixture.audio_download();
    for message_id in [2, 3] {
        let sent = download.execute(input(&params, message_id)).await.unwrap().unwrap();
        assert_eq!(sent.message_id, message_id);
    }

    {
        let requests = fixture.state.download_requests.lock().unwrap();
        let [request] = requests.as_slice() else {
            panic!("Expected the second selection to use the cached file");
        };
        assert_eq!(request.url, selected.source_url.as_str());
        assert_eq!(request.format_id, "audio1");
        assert_eq!(request.audio_ext, "m4a");
        assert_eq!(request.raw_info_json, "");
        assert_eq!(
            request.exact_format,
            Some(ExactFormat {
                media_id: "synthetic-audio".into(),
                ext: "webm".into(),
                acodec: Some("opus".into()),
                abr: Some(96.0),
                ..Default::default()
            }),
        );
    }
    let mut unavailable = Status::not_found(FORMAT_UNAVAILABLE);
    unavailable
        .metadata_mut()
        .insert(TERMINAL_DOWNLOAD_STATUS_HEADER, "true".parse().unwrap());
    fixture.state.replies.lock().unwrap().push_back(Some(unavailable));
    let Err(err) = download.execute(input(&overwrite, 4)).await else {
        panic!("Expected the downloader to report an unavailable format");
    };
    assert!(matches!(
        err.downcast_ref::<media::DownloadMediaErrorKind>(),
        Some(media::DownloadMediaErrorKind::FormatUnavailable)
    ));
    let events = fixture.state.events.lock().unwrap();
    assert_eq!(events.iter().filter(|event| *event == "upload finished").count(), 1);
    assert!(!events.iter().any(|event| event == "sending"));
    assert_eq!(
        fixture.state.media_edits.lock().unwrap().as_slice(),
        [
            "audio chat:1:2 id=synthetic-file-id caption=None description=Synthetic <audio> description",
            "audio chat:1:3 id=synthetic-file-id caption=None description=Synthetic <audio> description",
        ],
    );
}

#[tokio::test]
async fn photo_upload_falls_back_only_after_a_confirmed_url_rejection() {
    let url = Url::parse("https://example.test/image.jpg").unwrap();
    for (error, uncertain, downloaded, sent) in [
        (None, false, false, true),
        (Some(MessengerError::MediaUrlFetchFailed("Rejected URL".into())), false, true, true),
        (Some(MessengerError::MediaUrlFetchFailed("Rejected URL".into())), true, false, false),
        (Some(MessengerError::new("Request timed out")), false, false, false),
    ] {
        let fixture = Fixture::new(State {
            photo_url_error: Mutex::new(error),
            ..Default::default()
        })
        .await;
        if uncertain {
            fixture.outcome.mark_uncertain();
        }
        let target = UploadTarget::Edit { chat_id: 1, message_id: 5 };
        let media_options = MediaOptions {
            has_spoiler: true,
            ..Default::default()
        };
        let result = fixture
            .send_photo_url()
            .execute(send_media::upload::SendPhotoUrlInput {
                outcome: &fixture.outcome,
                media_options,
                target,
                photo_url: &url,
                media_title: None,
                description: Some(&MediaDescription {
                    text: "Synthetic caption".into(),
                    is_post_text: false,
                }),
                webpage_url: &fixture.url,
                link_label: None,
            })
            .await;
        assert_eq!(
            result.ok().and_then(|upload| upload.message).map(|message| message.message_id),
            sent.then_some(5)
        );
        let requests = fixture.state.download_requests.lock().unwrap();
        assert_eq!(requests.len(), usize::from(downloaded));
        if downloaded {
            assert_eq!(requests[0].media_type, "photo");
            assert_eq!(requests[0].url, fixture.url.as_str());
            assert_eq!(requests[0].max_file_size, fixture.router.max_file_size());
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&requests[0].raw_info_json).unwrap(),
                serde_json::json!({ "direct_url": url })
            );
            assert_eq!(*fixture.state.media_options.lock().unwrap(), [media_options, media_options]);
        }
        let expected_targets = [target];
        assert_eq!(
            fixture.state.upload_targets.lock().unwrap().as_slice(),
            &expected_targets[..usize::from(sent)]
        );
    }
}

#[tokio::test]
async fn mixed_album_uploads_url_photos_only_if_telegram_rejected_the_whole_group() {
    let photo_url = "https://example.test/album-photo.jpg";
    for sent in [0, 1] {
        let fixture = Fixture::new(State {
            album_send_error: Mutex::new(Some(MessengerError::PartialGroup {
                sent,
                total: 2,
                failures: vec![(sent..2, MessengerError::MediaUrlFetchFailed("Rejected URL".into()))],
            })),
            ..Default::default()
        })
        .await;
        let items = [
            MediaInPlaylist {
                media_type: MediaType::Video,
                source_id: None,
                file_id: "synthetic-video-id".into(),
                title: None,
                description: None,
                playlist_index: 1,
                webpage_url: Some(fixture.url.clone()),
            },
            MediaInPlaylist {
                media_type: MediaType::Photo,
                source_id: None,
                file_id: photo_url.into(),
                title: None,
                description: None,
                playlist_index: 2,
                webpage_url: Some(fixture.url.clone()),
            },
        ];
        let result = fixture
            .send_playlist()
            .execute(send_media::id::SendPlaylistInput {
                outcome: &fixture.outcome,
                media_options: MediaOptions::default(),
                shared_caption: true,
                chat_id: 1,
                reply_to_message_id: Some(5),
                edit_message_id: None,
                playlist: &items,
                link_label: None,
                caption: Some("Synthetic caption"),
            })
            .await;
        let albums = fixture.state.post_albums.lock().unwrap();
        assert_eq!(
            albums[0],
            [
                (MediaType::Video, "synthetic-video-id".into()),
                (MediaType::Photo, photo_url.into())
            ]
        );
        if sent == 0 {
            assert_eq!(result.unwrap().unwrap().message_id, 42);
            assert_eq!(albums.len(), 2);
            assert_eq!(
                albums[1],
                [
                    (MediaType::Video, "synthetic-video-id".into()),
                    (MediaType::Photo, "synthetic-photo-id".into())
                ]
            );
            assert_eq!(
                *fixture.state.upload_targets.lock().unwrap(),
                [UploadTarget::Staging { chat_id: 99 }]
            );
            assert_eq!(fixture.state.download_requests.lock().unwrap().len(), 1);
        } else {
            assert!(matches!(result, Err(MessengerError::PartialGroup { sent: 1, .. })));
            assert_eq!(albums.len(), 1);
            assert!(fixture.state.download_requests.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn mixed_album_keeps_order_across_partial_and_full_cache_hits() {
    let (_postgres, fixture) = Fixture::with_database().await;
    let generated_title = "Video by Synthetic author";
    let entries = (1..=3)
        .map(|index| {
            let photo = index != 2;
            MediaEntry {
                id: format!("entry_album_{index}"),
                webpage_url: fixture.url.to_string(),
                direct_url: Some(format!("https://example.test/{index}")),
                playlist_index: index,
                raw_info_json: serde_json::json!({}).to_string(),
                formats: vec![MediaFormatEntry {
                    format_id: if photo { proto::PHOTO_FORMAT_ID } else { "direct" }.into(),
                    ext: if photo { "jpg" } else { "mp4" }.into(),
                    width: photo.then_some(800),
                    raw_format_json: serde_json::json!({}).to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }
        })
        .collect();
    *fixture.state.video_info.lock().unwrap() = Some(MediaInfoResponse {
        entries,
        ..Default::default()
    });
    downloaded_media::AddPhoto::new(fixture.tx.clone())
        .execute(downloaded_media::AddMediaInput {
            file_id: "cached-photo".into(),
            id: "entry_album_3".into(),
            domain: fixture.url.host_str().map(ToOwned::to_owned),
            media_format_id: None,
            display_id: None,
            title: Some(generated_title.into()),
            title_is_generated: true,
            description: None,
            audio_language: Language::default(),
            sections: None,
            overwrite_cache: false,
        })
        .await
        .unwrap();
    let video = get_media::GetVideoByURL::new(fixture.router.clone(), fixture.cleaner.clone(), fixture.tx.clone());
    let audio = get_media::GetAudioByURL::new(fixture.router.clone(), fixture.cleaner.clone(), fixture.tx.clone());
    let photo = get_media::GetPhotoByURL::new(fixture.router.clone(), fixture.cleaner.clone(), fixture.tx.clone());
    for (expected, title, display_title) in [(1, generated_title, None), (3, "Updated title", Some("Updated title"))] {
        fixture.state.video_info.lock().unwrap().as_mut().unwrap().entries[2].title = Some(title.into());
        let (kind, result) = auto::classify(
            &fixture.outcome,
            &video,
            &audio,
            &photo,
            &fixture.url,
            &Range::default(),
            None,
            &Language::default(),
            false,
            VideoPreferences::default(),
            false,
            true,
        )
        .await;
        assert_eq!(kind, MediaType::Video);
        let result = result.unwrap();
        let GetMediaByURLKind::Playlist { cached, .. } = &result else {
            panic!("Expected album")
        };
        assert_eq!(cached.len(), expected);
        let cached_photo = cached.iter().find(|item| item.file_id == "cached-photo").unwrap();
        assert_eq!(cached_photo.title.as_deref(), display_title);
        assert_eq!(fixture.command_media(kind, result, None).await.unwrap().message_id, 42);
    }
    let events = fixture.state.events.lock().unwrap();
    assert_eq!(events.iter().filter(|e| *e == "shared caption 1:Photo,2:Video,3:Photo").count(), 2);
    assert_eq!(events.iter().filter(|e| *e == "photo upload").count(), 1);
    assert_eq!(fixture.state.download_requests.lock().unwrap().len(), 1);
    assert_eq!(fixture.state.upload_targets.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn mixed_album_keeps_shared_caption_and_source_indices_when_video_fails() {
    let mut error = Status::internal("Synthetic known failure");
    error.metadata_mut().insert("x-download-terminal", "true".parse().unwrap());
    let fixture = Fixture::new(State {
        replies: Mutex::new(VecDeque::from([Some(error)])),
        ..Default::default()
    })
    .await;
    let mut metadata = playlist(3);
    if let GetMediaByURLKind::Playlist { uncached, .. } = &mut metadata {
        for index in [0, 2] {
            let format = &mut uncached[index].1[0].0;
            format.format_id = proto::PHOTO_FORMAT_ID.into();
            format.ext = "jpg".into();
        }
    }
    assert_eq!(
        fixture.command_media(MediaType::Video, metadata, None).await.unwrap().message_id,
        42
    );
    assert!(fixture
        .state
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e == "shared caption 1:Photo,3:Photo"));
    assert!(fixture
        .state
        .edits
        .lock()
        .unwrap()
        .iter()
        .any(|text| text.contains("2. https://example.test/watch?v=1") && text.contains("Synthetic known failure")));
}
