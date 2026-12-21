use async_trait::async_trait;
use sea_orm::{
    sea_query::{Expr, ExprTrait as _, OnConflict},
    ActiveValue::Set,
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _,
};
use std::convert::Infallible;

use crate::{
    database::{
        interfaces::downloaded_media::DownloadedMediaRepo,
        models::{download_request_cache, downloaded_media},
    },
    entities::{
        download_request_cache::{CachedDownload, DownloadRequestKey},
        DownloadedMedia,
    },
    errors::ErrorKind,
};

pub struct SeaOrmDownloadedMediaRepo<'a, Conn> {
    conn: &'a Conn,
}

impl<'a, Conn> SeaOrmDownloadedMediaRepo<'a, Conn> {
    pub const fn new(conn: &'a Conn) -> Self {
        Self { conn }
    }
}

#[async_trait]
impl<Conn: ConnectionTrait> DownloadedMediaRepo for SeaOrmDownloadedMediaRepo<'_, Conn> {
    async fn remember_request(&self, media: CachedDownload<'_>) -> Result<(), ErrorKind<Infallible>> {
        use download_request_cache::{
            ActiveModel,
            Column::{Description, FileId, Key, MediaType, Options, SourceId, SourceUrl, Url},
            Entity,
        };

        Entity::insert(ActiveModel {
            key: Set(media.source.key.digest()),
            url: Set(media.source.key.url.to_string()),
            options: Set(media.source.key.options.clone()),
            file_id: Set(media.file_id.to_owned()),
            media_type: Set(media.media_type.into()),
            source_id: Set(media.source.source_id.to_owned()),
            source_url: Set(media.source.source_url.to_string()),
            description: Set(media.description.map(ToOwned::to_owned)),
        })
        .on_conflict(
            OnConflict::column(Key)
                .update_columns([FileId, MediaType, SourceId, SourceUrl, Description])
                .action_and_where(Expr::col((Entity, Url)).equals(("excluded", Url)))
                .action_and_where(Expr::col((Entity, Options)).equals(("excluded", Options)))
                .to_owned(),
        )
        .exec_without_returning(self.conn)
        .await?;
        Ok(())
    }

    async fn forget_request(&self, key: &DownloadRequestKey) -> Result<(), ErrorKind<Infallible>> {
        use download_request_cache::{
            Column::{Options, Url},
            Entity,
        };

        Entity::delete_by_id(key.digest())
            .filter(Url.eq(key.url.as_str()))
            .filter(Options.eq(key.options.as_str()))
            .exec(self.conn)
            .await?;
        Ok(())
    }

    async fn insert_or_ignore(
        &self,
        DownloadedMedia {
            file_id,
            id,
            domain,
            display_id,
            description,
            media_format_id,
            media_type,
            created_at,
            audio_language,
            crop_start_time,
            crop_end_time,
        }: DownloadedMedia,
    ) -> Result<(), ErrorKind<Infallible>> {
        use downloaded_media::{ActiveModel, Entity};

        let model = ActiveModel {
            file_id: Set(file_id),
            id: Set(id),
            display_id: Set(display_id),
            description: Set(description),
            media_format_id: Set(media_format_id),
            domain: Set(domain),
            media_type: Set(media_type.into()),
            created_at: Set(created_at),
            audio_language: Set(audio_language),
            crop_start_time: Set(crop_start_time),
            crop_end_time: Set(crop_end_time),
        };

        Entity::insert(model)
            .on_conflict(OnConflict::new().do_nothing().to_owned())
            .exec_without_returning(self.conn)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }

    async fn insert_or_replace(
        &self,
        DownloadedMedia {
            file_id,
            id,
            domain,
            display_id,
            description,
            media_format_id,
            media_type,
            created_at,
            audio_language,
            crop_start_time,
            crop_end_time,
        }: DownloadedMedia,
    ) -> Result<(), ErrorKind<Infallible>> {
        use downloaded_media::{
            ActiveModel,
            Column::{
                AudioLanguage, CreatedAt, CropEndTime, CropStartTime, Description, DisplayId, Domain, FileId, Id, MediaFormatId, MediaType,
            },
            Entity,
        };

        let columns = [Id, Domain, MediaType, AudioLanguage, CropStartTime, CropEndTime];
        let (mut conflict, format_condition) = if media_format_id.is_some() {
            (
                OnConflict::columns(columns.into_iter().chain([MediaFormatId])),
                Expr::col(MediaFormatId).is_not_null(),
            )
        } else {
            (OnConflict::columns(columns), Expr::col(MediaFormatId).is_null())
        };
        let model = ActiveModel {
            file_id: Set(file_id),
            id: Set(id),
            display_id: Set(display_id),
            description: Set(description),
            media_format_id: Set(media_format_id),
            domain: Set(domain),
            media_type: Set(media_type.into()),
            created_at: Set(created_at),
            audio_language: Set(audio_language),
            crop_start_time: Set(crop_start_time),
            crop_end_time: Set(crop_end_time),
        };

        Entity::insert(model)
            .on_conflict(
                conflict
                    .target_and_where(format_condition)
                    .update_columns([FileId, DisplayId, CreatedAt, Description])
                    .to_owned(),
            )
            .exec_without_returning(self.conn)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }
}
