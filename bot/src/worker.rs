//! One Redis dispatcher with node-derived backpressure and concurrent job tasks.
//! Known and ambiguous outcomes finish their entry; abandoned deliveries are discarded.

use std::{future::Future, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use downloader_client::outcome::ExecutionOutcome;
use downloader_client::Capacity;
use froodi::{async_impl::Container, DefaultScope::Request, ScopeWithErrorKind};
use futures_util::FutureExt as _;
use redis::aio::ConnectionManager;
use rust_i18n::t;
use telers::{
    errors::HandlerError,
    fsm::{MemoryStorage, StorageKey},
    methods::SetMessageReaction,
    Bot,
};
use tokio::{
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{error, info, instrument, warn};
use uuid::Uuid;

use crate::{
    config::{DomainsWithReactionsConfig, PROGRESS_REFRESH_INTERVAL_SECS},
    entities::{DownloadJob, JobTarget},
    handlers_utils::progress,
    interactors::{audio, auto, chosen_inline, format, menu::Fsm, photo, post, video, Interactor as _, MediaDelivery},
    services::{
        download::media::DownloadMediaErrorKind,
        messenger::{telegram::TelegramMessenger, MessengerError},
        node_router::NodeRouter,
        queue::{QueuedJob, RedisJobQueue},
    },
    value_objects::MediaType,
};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(20);
const PROGRESS_REFRESH_INTERVAL: Duration = Duration::from_secs(PROGRESS_REFRESH_INTERVAL_SECS);

#[derive(Debug, thiserror::Error)]
enum JobError {
    #[error(transparent)]
    Scope(#[from] ScopeWithErrorKind),
    #[error(transparent)]
    Handler(#[from] HandlerError),
    #[error("Command job is missing its URL")]
    MissingUrl,
}

#[derive(Clone)]
struct PostTasks {
    tracker: TaskTracker,
    shutdown: CancellationToken,
}

struct PostUpdate {
    display: Arc<post::Display<TelegramMessenger>>,
    media: MediaDelivery,
}

impl PostUpdate {
    async fn execute(self, job: DownloadJob) -> Result<bool, HandlerError> {
        let outcome = ExecutionOutcome::default();
        self.display
            .execute(post::DisplayInput {
                outcome: &outcome,
                job: &job,
                media: Some(&self.media),
            })
            .await
    }
}

impl PostTasks {
    fn spawn(&self, update: impl Future<Output = Result<bool, HandlerError>> + Send + 'static) {
        let shutdown = self.shutdown.clone();
        self.tracker.spawn(async move {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {}
                result = update => {
                    if let Err(err) = result {
                        warn!(%err, "Post enrichment failed");
                    }
                }
            }
        });
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.tracker.close();
        self.tracker.wait().await;
    }
}

/// Starts one consumer, with separate ownership for optional updates to delivered posts.
pub async fn spawn_dispatcher(container: Container, shutdown: CancellationToken) -> JoinHandle<()> {
    let queue = container.get::<RedisJobQueue>().await.unwrap();
    let router = container.get::<NodeRouter>().await.unwrap();
    queue.ensure_group().await.unwrap();
    let read_conn = container.get_transient::<ConnectionManager>().await.unwrap();
    let capacity = router.subscribe_capacity();
    let post_tasks = PostTasks {
        tracker: TaskTracker::new(),
        shutdown: shutdown.child_token(),
    };
    tokio::spawn(async move {
        let job_post_tasks = post_tasks.clone();
        dispatch(queue.clone(), read_conn, capacity, shutdown, move |queued, consumer| {
            let container = container.clone();
            let queue = queue.clone();
            let post_tasks = job_post_tasks.clone();
            async move { process(container, &queue, &consumer, queued, &post_tasks).await }
        })
        .await;
        post_tasks.stop().await;
    })
}

async fn dispatch<F, Fut>(
    queue: Arc<RedisJobQueue>,
    mut read_conn: ConnectionManager,
    mut capacity: watch::Receiver<Capacity>,
    shutdown: CancellationToken,
    mut execute: F,
) where
    F: FnMut(QueuedJob, String) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let consumer = format!("bot-instance-{}", Uuid::now_v7());
    let mut credits = capacity.borrow_and_update().dispatch_budget(0);
    let mut tasks = JoinSet::new();
    let mut cursor = "0-0".to_owned();
    let mut next_cleanup = Instant::now();
    info!(%consumer, "Starting download dispatcher");
    loop {
        while let Some(result) = tasks.try_join_next() {
            if let Err(err) = result {
                error!(%err, "Download job task failed; entry remains pending");
            }
        }
        if shutdown.is_cancelled() {
            break;
        }
        if Instant::now() >= next_cleanup {
            if let Err(err) = queue.cleanup_stale(&consumer, &mut cursor).await {
                error!(%err, "Failed to clean abandoned queue entries");
            }
            next_cleanup = Instant::now() + Duration::from_secs(5);
        }
        if capacity.has_changed().unwrap_or(false) {
            // A status generation can be spent only once. Local task count caps
            // pre-dispatch work when successive snapshots have not observed it yet.
            credits = capacity.borrow_and_update().dispatch_budget(tasks.len());
        }
        if credits == 0 {
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = tokio::time::sleep_until(next_cleanup) => {}
                changed = capacity.changed() => {
                    if changed.is_err() { break; }
                    credits = capacity.borrow_and_update().dispatch_budget(tasks.len());
                }
                result = tasks.join_next(), if !tasks.is_empty() => {
                    if let Some(Err(err)) = result { error!(%err, "Download job task failed"); }
                }
            }
            continue;
        }
        let next = tokio::select! {
            () = shutdown.cancelled() => break,
            next = queue.read_next(&mut read_conn, &consumer) => next,
        };
        if shutdown.is_cancelled() {
            break;
        }
        match next {
            Ok(Some(queued)) => {
                credits -= 1;
                tasks.spawn(execute(queued, consumer.clone()));
            }
            Ok(None) => {}
            Err(err) => {
                error!(%err, "Read queued job error");
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
    drain(&mut tasks, SHUTDOWN_GRACE).await;
    info!("Download dispatcher stopped");
}

async fn drain(tasks: &mut JoinSet<()>, grace: Duration) {
    if tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} })
        .await
        .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}

#[instrument(skip_all, fields(job_id = %queued.job.job_id, entry_id = queued.entry_id))]
async fn process(container: Container, queue: &RedisJobQueue, consumer: &str, queued: QueuedJob, post_tasks: &PostTasks) {
    let outcome = ExecutionOutcome::default();
    let initial_message = match queued.job.target {
        JobTarget::Command { chat_id, .. } => queued.job.progress_message_id.map(|id| (chat_id, id)),
        JobTarget::Inline { .. } => None,
    };
    let (current_message, message) = watch::channel(initial_message);
    let running = process_inner(container.clone(), queue, consumer, &queued, &outcome, &current_message, post_tasks);
    if !run_with_queue_liveness(running, queue, consumer, &queued.entry_id, &outcome, PROGRESS_REFRESH_INTERVAL).await {
        warn!("Job lost queue liveness; stopping execution");
        let notification = tokio::time::timeout(Duration::from_secs(30), async {
            let messenger = container.get::<TelegramMessenger>().await.unwrap();
            let current = *message.borrow();
            notify_lost_liveness(messenger.as_ref(), &queued.job, current).await
        })
        .await;
        match notification {
            Ok(Ok(())) => {}
            Ok(Err(err)) => error!(%err, "Send queue liveness error failed"),
            Err(err) => error!(%err, "Send queue liveness error timed out"),
        }
        finish(queue, consumer, &queued, Ok(Ok(())), &outcome).await;
    }
}

async fn notify_lost_liveness(
    messenger: &TelegramMessenger,
    job: &DownloadJob,
    current_message: Option<(i64, i64)>,
) -> Result<(), MessengerError> {
    let text = t!("download.execution_unknown", locale = job.chat_cfg.locale().as_str());
    match &job.target {
        JobTarget::Command { chat_id, message_id } => {
            let url = job.url.as_ref();
            if let Some((chat_id, message_id)) = current_message {
                return progress::is_error_in_progress(messenger, None, chat_id, message_id, &text, url, None).await;
            }

            progress::new(
                messenger,
                None,
                &progress::with_optional_link(&text, url, None),
                *chat_id,
                Some(*message_id),
                None,
            )
            .await
            .map(|_| ())
        }
        JobTarget::Inline {
            inline_message_id,
            result_id,
        } => {
            let url = chosen_inline::resolve_url(job.url.as_ref(), result_id);
            progress::is_error_in_chosen_inline(messenger, None, inline_message_id, &text, &url, None).await
        }
    }
}

async fn run_with_queue_liveness(
    running: impl Future<Output = ()>,
    queue: &RedisJobQueue,
    consumer: &str,
    entry_id: &str,
    outcome: &ExecutionOutcome,
    refresh_interval: Duration,
) -> bool {
    tokio::pin!(running);
    let mut progress = outcome.subscribe_progress();
    let mut refreshed_at = Instant::now();
    loop {
        tokio::select! {
            biased;
            () = &mut running => return true,
            changed = progress.changed() => {
                if changed.is_err() { return false; }
                if refreshed_at.elapsed() >= refresh_interval {
                    match tokio::time::timeout(Duration::from_secs(5), queue.refresh_liveness(entry_id, consumer)).await {
                        Ok(Ok(true)) => refreshed_at = Instant::now(),
                        _ => return false,
                    }
                }
            }
        }
    }
}

async fn process_inner(
    container: Container,
    queue: &RedisJobQueue,
    consumer: &str,
    queued: &QueuedJob,
    outcome: &ExecutionOutcome,
    current_message: &watch::Sender<Option<(i64, i64)>>,
    post_tasks: &PostTasks,
) {
    match queue.is_done(queued.job.job_id).await {
        Ok(true) => {
            if let Err(err) = queue.ack(&queued.entry_id, consumer).await {
                warn!(%err, "Ack deduplicated job error");
            }
            return;
        }
        Ok(false) => {}
        Err(err) => {
            warn!(%err, "Dedup check failed; leaving job pending");
            return;
        }
    }
    info!("Processing download job");
    let result = AssertUnwindSafe(run_job(container, &queued.job, outcome, current_message))
        .catch_unwind()
        .await;
    let (result, update) = match result {
        Ok(Ok(update)) => (Ok(Ok(())), update),
        Ok(Err(err)) => (Ok(Err(err)), None),
        Err(panic) => (Err(panic), None),
    };
    let acknowledged = finish(queue, consumer, queued, result, outcome).await;
    if let (true, Some(update)) = (acknowledged, update) {
        post_tasks.spawn(update.execute(queued.job.clone()));
    }
}

async fn finish(
    queue: &RedisJobQueue,
    consumer: &str,
    queued: &QueuedJob,
    result: std::thread::Result<Result<(), JobError>>,
    outcome: &ExecutionOutcome,
) -> bool {
    if outcome.is_uncertain() {
        warn!("Remote execution outcome is uncertain; finishing without automatic re-execution");
    }
    if result.is_err() {
        error!("Download job panicked; finishing without automatic re-execution");
    }
    if let Ok(Err(err)) = result {
        warn!(%err, "Job reached a known failure; finishing queue delivery");
    }
    if let Err(err) = queue.mark_done(queued.job.job_id).await {
        error!(%err, "Mark job done error");
        return false;
    }
    match queue.ack(&queued.entry_id, consumer).await {
        Ok(true) => {
            info!("Finished download queue delivery");
            return true;
        }
        Ok(false) => warn!("Job is no longer owned by this consumer"),
        Err(err) => error!(%err, "Ack job error"),
    }
    false
}

async fn run_job(
    container: Container,
    job: &DownloadJob,
    outcome: &ExecutionOutcome,
    current_message: &watch::Sender<Option<(i64, i64)>>,
) -> Result<Option<PostUpdate>, JobError> {
    let child = container.enter().with_scope(Request).build()?;
    let result = Box::pin(run_in_scope(&child, job, outcome, current_message)).await;
    // Clear the acknowledgment reaction once processing is done, on success or failure alike (the
    // handler only enqueued). No-op for inline jobs and links the reaction middleware ignored.
    if let JobTarget::Command { chat_id, message_id } = &job.target {
        let _ = tokio::time::timeout(Duration::from_secs(5), clear_reaction(&child, job, *chat_id, *message_id)).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), child.close()).await;
    result
}

#[allow(clippy::too_many_lines)]
async fn run_in_scope(
    child: &Container,
    job: &DownloadJob,
    outcome: &ExecutionOutcome,
    current_message: &watch::Sender<Option<(i64, i64)>>,
) -> Result<Option<PostUpdate>, JobError> {
    let mut media_options = job.media_options;
    if job.params.0.contains_key("crop") {
        media_options.start_timestamp = None;
    }
    if job.auto {
        let result = match &job.target {
            JobTarget::Command { chat_id, message_id } => {
                let url = job.url.as_ref().ok_or(JobError::MissingUrl)?;
                if job.quiet {
                    let interactor = child.get::<auto::AutoQuiet<TelegramMessenger>>().await.unwrap();
                    Box::pin(interactor.execute(auto::AutoQuietInput {
                        message_id: *message_id,
                        chat_id: *chat_id,
                        params: &job.params,
                        url,
                        link_is_visible: job.link_is_visible,
                        media_options,
                        outcome,
                        link_label: &t!("download.link", locale = job.chat_cfg.locale().as_str()),
                        video_preferences: job.video_preferences,
                    }))
                    .await?
                } else {
                    let interactor = child.get::<auto::Auto<TelegramMessenger>>().await.unwrap();
                    Box::pin(interactor.execute(auto::AutoInput {
                        current_message,
                        message_id: *message_id,
                        chat_id: *chat_id,
                        url,
                        params: &job.params,
                        chat_cfg: &job.chat_cfg,
                        link_is_visible: job.link_is_visible,
                        media_options,
                        outcome,
                        video_preferences: job.video_preferences,
                    }))
                    .await?
                }
            }
            JobTarget::Inline {
                inline_message_id,
                result_id,
            } => {
                let interactor = child.get::<chosen_inline::DownloadAuto<TelegramMessenger>>().await.unwrap();
                Box::pin(interactor.execute(chosen_inline::DownloadInput {
                    params: &job.params,
                    url: job.url.as_ref(),
                    chat_cfg: &job.chat_cfg,
                    link_is_visible: job.link_is_visible,
                    media_options,
                    outcome,
                    inline_message_id,
                    result_id,
                    prefetched: None,
                    skip_slideshow: job.auto,
                    video_preferences: job.video_preferences,
                }))
                .await?
            }
        };
        let display = child.get::<post::Display<TelegramMessenger>>().await.unwrap();
        match result {
            auto::AutoResult::Sent(media) => return Ok(Some(PostUpdate { display, media })),
            auto::AutoResult::SentSlideshow | auto::AutoResult::Failed => return Ok(None),
            auto::AutoResult::NoMedia => {
                if Box::pin(display.execute(post::DisplayInput { outcome, job, media: None })).await? || job.quiet {
                    return Ok(None);
                }
            }
        }
    }
    match &job.target {
        JobTarget::Command { chat_id, message_id } => {
            let url = job.url.as_ref().ok_or(JobError::MissingUrl)?;
            // Each media type has its own interactor + `Input` type (same fields, distinct types),
            // so these can't collapse into a macro the way the inline arm below does.
            let result = match if job.auto { MediaType::Video } else { job.media_type } {
                MediaType::Video => {
                    let interactor = child.get::<video::Download<TelegramMessenger>>().await.unwrap();
                    Box::pin(interactor.execute(video::DownloadInput {
                        current_message,
                        message_id: *message_id,
                        chat_id: *chat_id,
                        params: &job.params,
                        url,
                        chat_cfg: &job.chat_cfg,
                        link_is_visible: job.link_is_visible,
                        media_options,
                        outcome,
                        prefetched: None,
                        skip_slideshow: job.auto,
                        selected_media: job.selected_media.as_ref(),
                        progress_message_id: job.progress_message_id,
                        video_preferences: job.video_preferences,
                    }))
                    .await
                    .map(|delivery| delivery.map(|delivery| delivery.message))
                }
                MediaType::Audio => {
                    let interactor = child.get::<audio::Download<TelegramMessenger>>().await.unwrap();
                    Box::pin(interactor.execute(audio::DownloadInput {
                        current_message,
                        message_id: *message_id,
                        chat_id: *chat_id,
                        params: &job.params,
                        url,
                        chat_cfg: &job.chat_cfg,
                        link_is_visible: job.link_is_visible,
                        media_options,
                        outcome,
                        progress_message_id: job.progress_message_id,
                        base_text: job.base_text.as_deref(),
                        prefetched: None,
                        selected_media: job.selected_media.as_ref(),
                    }))
                    .await
                }
                MediaType::Photo => {
                    let interactor = child.get::<photo::Download<TelegramMessenger>>().await.unwrap();
                    interactor
                        .execute(photo::DownloadInput {
                            current_message,
                            message_id: *message_id,
                            chat_id: *chat_id,
                            params: &job.params,
                            url,
                            chat_cfg: &job.chat_cfg,
                            link_is_visible: job.link_is_visible,
                            media_options,
                            outcome,
                            prefetched: None,
                        })
                        .await
                }
            };
            if let Err(err) = result {
                if !matches!(
                    err.downcast_ref::<DownloadMediaErrorKind>(),
                    Some(DownloadMediaErrorKind::FormatUnavailable)
                ) {
                    return Err(err.into());
                }
                let menu = child.get::<format::Open<TelegramMessenger>>().await.unwrap();
                let bot = child.get::<Bot>().await.unwrap();
                let storage = child.get::<MemoryStorage>().await.unwrap();
                let fsm = Fsm::new(
                    (*storage).clone(),
                    StorageKey::new(bot.id, *chat_id, job.chat_cfg.tg_id, None, None).destiny(format::FORMAT_FSM_DESTINY),
                );
                if job.progress_message_id.is_none() {
                    let progress_message = current_message.send_replace(None);
                    if let Some((chat_id, message_id)) = progress_message {
                        let messenger = child.get::<TelegramMessenger>().await.unwrap();
                        let _ = progress::delete(messenger.as_ref(), outcome, chat_id, message_id).await;
                    }
                }
                Box::pin(menu.refresh(job, &fsm, outcome)).await?;
            }
        }
        JobTarget::Inline {
            inline_message_id,
            result_id,
        } => {
            let url = job.url.as_ref();
            macro_rules! run {
                ($download:ty) => {{
                    let interactor = child.get::<$download>().await.unwrap();
                    interactor
                        .execute(chosen_inline::DownloadInput {
                            params: &job.params,
                            url,
                            chat_cfg: &job.chat_cfg,
                            link_is_visible: job.link_is_visible,
                            media_options,
                            outcome,
                            inline_message_id,
                            result_id,
                            prefetched: None,
                            skip_slideshow: job.auto,
                            video_preferences: job.video_preferences,
                        })
                        .await?;
                }};
            }
            match if job.auto { MediaType::Video } else { job.media_type } {
                MediaType::Video => run!(chosen_inline::DownloadVideo<TelegramMessenger>),
                MediaType::Audio => run!(chosen_inline::DownloadAudio<TelegramMessenger>),
                MediaType::Photo => run!(chosen_inline::DownloadPhoto<TelegramMessenger>),
            }
        }
    }
    Ok(None)
}

// Removes the acknowledgment reaction the middleware set on the user's message. The middleware sets
// it on receipt; the worker clears it here once the job is actually done (not when the handler
// finished enqueuing). No-op for links the reaction middleware ignores.
async fn clear_reaction(child: &Container, job: &DownloadJob, chat_id: i64, message_id: i64) {
    let Some(domain) = job.url.as_ref().and_then(|url| url.domain()) else {
        return;
    };
    let domains_with_reactions = child.get::<DomainsWithReactionsConfig>().await.unwrap();
    if !domains_with_reactions
        .domains
        .contains(&domain.trim_start_matches("www.").to_owned())
    {
        return;
    }
    let bot = child.get::<Bot>().await.unwrap();
    if let Err(err) = bot.send(SetMessageReaction::new(chat_id, message_id)).await {
        error!(%err, "Unset reaction error");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::queue::test_support::Fixture;

    #[tokio::test]
    async fn post_enrichment_is_independent_and_stops_on_shutdown() {
        let posts = PostTasks {
            tracker: TaskTracker::new(),
            shutdown: CancellationToken::new(),
        };
        let (started, ready) = tokio::sync::oneshot::channel();
        posts.spawn(async move {
            started.send(()).unwrap();
            std::future::pending().await
        });
        ready.await.unwrap();
        assert_eq!(posts.tracker.len(), 1);
        tokio::time::timeout(Duration::from_secs(1), posts.stop()).await.unwrap();
    }

    #[tokio::test]
    async fn progressing_playlist_outlives_cleanup_but_abandoned_work_is_discarded() {
        let fixture = Fixture::with_config(700).await;
        let queued = fixture.enqueue().await;
        let outcome = ExecutionOutcome::default();
        let playlist = async {
            for _ in 0..12 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                outcome.record_progress();
                assert_eq!(fixture.queue.cleanup_stale("cleanup", &mut "0-0".into()).await.unwrap(), 0);
            }
        };
        assert!(
            run_with_queue_liveness(
                playlist,
                &fixture.queue,
                "first",
                &queued.entry_id,
                &outcome,
                Duration::from_millis(100),
            )
            .await
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if fixture.queue.cleanup_stale("cleanup", &mut "0-0".into()).await.unwrap() > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(!fixture.queue.ack(&queued.entry_id, "first").await.unwrap());
        assert_eq!(fixture.queue.stats().await.unwrap().pending, 0);
    }

    #[tokio::test]
    async fn intentional_wait_after_uncertainty_protects_delivery_until_waiter_stops() {
        let fixture = Fixture::with_config(700).await;
        let queued = fixture.enqueue().await;
        let outcome = ExecutionOutcome::default();
        outcome.mark_uncertain();
        let wait = async {
            for _ in 0..12 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                outcome.record_progress();
                assert_eq!(fixture.queue.cleanup_stale("cleanup", &mut "0-0".into()).await.unwrap(), 0);
            }
        };
        assert!(
            run_with_queue_liveness(
                wait,
                &fixture.queue,
                "first",
                &queued.entry_id,
                &outcome,
                Duration::from_millis(100),
            )
            .await
        );
        assert_eq!(fixture.queue.stats().await.unwrap().pending, 1);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if fixture.queue.cleanup_stale("cleanup", &mut "0-0".into()).await.unwrap() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(fixture.queue.stats().await.unwrap().pending, 0);
    }

    #[tokio::test]
    async fn stale_progress_cannot_restore_a_cleaned_entry() {
        let fixture = Fixture::new().await;
        let queued = fixture.enqueue().await;
        fixture.queue.cleanup_stale("cleanup", &mut "0-0".into()).await.unwrap();
        let outcome = ExecutionOutcome::default();
        let stale_work = async {
            outcome.record_progress();
            std::future::pending::<()>().await;
        };
        assert!(!run_with_queue_liveness(stale_work, &fixture.queue, "first", &queued.entry_id, &outcome, Duration::ZERO,).await);
        assert!(!fixture.queue.refresh_liveness(&queued.entry_id, "first").await.unwrap());
        assert!(!fixture.queue.refresh_liveness(&queued.entry_id, "cleanup").await.unwrap());
        assert!(!fixture.queue.ack(&queued.entry_id, "first").await.unwrap());
        assert!(!fixture.queue.ack(&queued.entry_id, "cleanup").await.unwrap());
    }

    #[tokio::test]
    async fn lack_of_progress_does_not_abort_processing() {
        let fixture = Fixture::new().await;
        let queued = fixture.enqueue().await;
        let outcome = ExecutionOutcome::default();
        assert!(tokio::time::timeout(
            Duration::from_millis(30),
            run_with_queue_liveness(
                std::future::pending(),
                &fixture.queue,
                "first",
                &queued.entry_id,
                &outcome,
                Duration::ZERO
            )
        )
        .await
        .is_err());
        assert_eq!(fixture.queue.stats().await.unwrap().pending, 1);
    }
    use tokio::sync::{mpsc, Semaphore};

    #[tokio::test]
    async fn known_success_and_failure_finish_without_replacement() {
        let fixture = Fixture::new().await;
        for result in [Ok(()), Err(JobError::MissingUrl)] {
            let queued = fixture.enqueue().await;
            finish(&fixture.queue, "first", &queued, Ok(result), &ExecutionOutcome::default()).await;
            let stats = fixture.queue.stats().await.unwrap();
            assert_eq!((stats.waiting, stats.pending), (0, 0));
            assert!(fixture.queue.is_done(queued.job.job_id).await.unwrap());
            assert!(fixture.queue.read_next(&mut fixture.connection(), "next").await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn ambiguous_execution_and_panic_finish_without_replacement() {
        let fixture = Fixture::new().await;
        let queued = fixture.enqueue().await;
        let outcome = ExecutionOutcome::default();
        outcome.mark_uncertain();
        finish(&fixture.queue, "first", &queued, Ok(Ok(())), &outcome).await;
        assert!(fixture.queue.is_done(queued.job.job_id).await.unwrap());
        let panicked = fixture.enqueue().await;
        finish(&fixture.queue, "first", &panicked, Err(Box::new(())), &ExecutionOutcome::default()).await;
        let stats = fixture.queue.stats().await.unwrap();
        assert_eq!((stats.waiting, stats.pending), (0, 0));
    }

    #[tokio::test]
    async fn abandoned_entry_is_cleaned_without_running_a_job() {
        let fixture = Fixture::new().await;
        let queued = fixture.enqueue().await;
        assert_eq!(fixture.queue.cleanup_stale("cleanup", &mut "0-0".into()).await.unwrap(), 1);
        assert!(!fixture.queue.ack(&queued.entry_id, "first").await.unwrap());
        let stats = fixture.queue.stats().await.unwrap();
        assert_eq!((stats.waiting, stats.pending), (0, 0));
    }

    #[tokio::test]
    async fn dispatcher_exploits_capacity_and_does_not_spend_a_stale_sample_twice() {
        let fixture = Fixture::with_config(30_000).await;
        let seed = fixture.enqueue().await;
        fixture.queue.ack(&seed.entry_id, "first").await.unwrap();
        for _ in 0..8 {
            fixture.queue.enqueue(&seed.job).await.unwrap();
        }
        let (status, capacity) = watch::channel(Capacity { available: 5, total: 5 });
        let (started, mut starts) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let shutdown = CancellationToken::new();
        let queue = fixture.queue.clone();
        let task_queue = queue.clone();
        let task_gate = gate.clone();
        let dispatcher = tokio::spawn(dispatch(
            queue,
            fixture.connection(),
            capacity,
            shutdown.clone(),
            move |queued, consumer| {
                let queue = task_queue.clone();
                let gate = task_gate.clone();
                let started = started.clone();
                async move {
                    started.send(queued.entry_id.clone()).unwrap();
                    let permit = gate.acquire().await.unwrap();
                    permit.forget();
                    queue.ack(&queued.entry_id, &consumer).await.unwrap();
                }
            },
        ));
        for _ in 0..5 {
            tokio::time::timeout(Duration::from_secs(3), starts.recv()).await.unwrap().unwrap();
        }
        assert_eq!(fixture.queue.stats().await.unwrap().waiting, 3);
        status.send_replace(Capacity { available: 5, total: 5 });
        assert!(tokio::time::timeout(Duration::from_millis(100), starts.recv()).await.is_err());
        status.send_replace(Capacity { available: 3, total: 8 });
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_secs(3), starts.recv()).await.unwrap().unwrap();
        }
        assert_eq!(fixture.queue.stats().await.unwrap().pending, 8);
        gate.add_permits(8);
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(3), dispatcher).await.unwrap().unwrap();
        assert_eq!(fixture.queue.stats().await.unwrap().pending, 0);
    }

    #[tokio::test]
    async fn full_cluster_keeps_work_undelivered_and_idle_shutdown_is_prompt() {
        let fixture = Fixture::new().await;
        let seed = fixture.enqueue().await;
        fixture.queue.ack(&seed.entry_id, "first").await.unwrap();
        fixture.queue.enqueue(&seed.job).await.unwrap();
        let (_status, capacity) = watch::channel(Capacity { available: 0, total: 5 });
        let shutdown = CancellationToken::new();
        let dispatcher = tokio::spawn(dispatch(
            fixture.queue.clone(),
            fixture.connection(),
            capacity,
            shutdown.clone(),
            |_, _| async {
                panic!("Full capacity snapshot must not claim a job");
            },
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stats = fixture.queue.stats().await.unwrap();
        assert_eq!((stats.waiting, stats.pending), (1, 0));
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), dispatcher).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dispatcher_discards_abandoned_delivery_without_executing_it() {
        let fixture = Fixture::with_config(50).await;
        let queued = fixture.enqueue().await;
        let (_status, capacity) = watch::channel(Capacity { available: 0, total: 0 });
        let shutdown = CancellationToken::new();
        let dispatcher = tokio::spawn(dispatch(
            fixture.queue.clone(),
            fixture.connection(),
            capacity,
            shutdown.clone(),
            |_, _| async { panic!("Abandoned work must not execute") },
        ));
        tokio::time::timeout(Duration::from_secs(7), async {
            loop {
                if fixture.queue.stats().await.unwrap().pending == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert!(!fixture.queue.ack(&queued.entry_id, "first").await.unwrap());
        shutdown.cancel();
        dispatcher.await.unwrap();
    }

    #[tokio::test]
    async fn forced_shutdown_aborts_owned_tasks_and_leaves_cleanup_entries() {
        let fixture = Fixture::new().await;
        let queued = fixture.enqueue().await;
        let mut tasks = JoinSet::new();
        tasks.spawn(std::future::pending::<()>());
        drain(&mut tasks, Duration::from_millis(10)).await;
        assert!(tasks.is_empty());
        assert_eq!(fixture.queue.stats().await.unwrap().pending, 1);
        assert_eq!(fixture.queue.cleanup_stale("cleanup", &mut "0-0".into()).await.unwrap(), 1);
        assert!(!fixture.queue.ack(&queued.entry_id, "first").await.unwrap());
    }
}
