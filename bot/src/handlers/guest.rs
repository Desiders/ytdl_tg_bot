use crate::{
    entities::MediaOptions,
    interactors::{enqueue_download, Interactor as _},
    locale::Locale,
    services::messenger::MessengerPort,
};

use froodi::Inject;
use telers::{
    event::{telegram::HandlerResult, EventReturn},
    types::UpdateGuestMessage,
    Extension,
};
use tracing::instrument;
use url::Url;

#[instrument(skip_all, fields(url = url.as_str()))]
pub async fn download<Messenger>(
    update: UpdateGuestMessage,
    Extension(url): Extension<Url>,
    Extension(media_options): Extension<MediaOptions>,
    Inject(interactor): Inject<enqueue_download::EnqueueGuestDownload<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    let message = &update.guest_message;
    let Some(query_id) = message.guest_query_id().filter(|id| !id.is_empty()) else {
        return Ok(EventReturn::Finish);
    };
    let locale = Locale::from_code(message.from().and_then(|user| user.language_code.as_deref()));
    interactor
        .execute(enqueue_download::EnqueueGuestInput {
            query_id,
            media_options,
            url: &url,
            locale,
        })
        .await?;
    Ok(EventReturn::Finish)
}
