use async_trait::async_trait;
use sea_orm::{
    sea_query::{Expr, ExprTrait as _, OnConflict},
    ActiveValue::Set,
    ConnectionTrait, EntityTrait as _,
};
use std::convert::Infallible;

use crate::{
    database::{interfaces::downloaded_media::DownloadedMediaRepo, models::downloaded_media},
    entities::DownloadedMedia,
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
    async fn insert_or_ignore(
        &self,
        DownloadedMedia {
            file_id,
            id,
            domain,
            display_id,
            title,
            title_is_generated,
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
            title: Set(title),
            title_is_generated: Set(title_is_generated),
            description_is_post_text: Set(description.as_ref().is_some_and(|description| description.is_post_text)),
            description: Set(description.map(|description| description.text)),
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
            title,
            title_is_generated,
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
                AudioLanguage, CreatedAt, CropEndTime, CropStartTime, Description, DescriptionIsPostText, DisplayId, Domain, FileId, Id,
                MediaFormatId, MediaType, Title, TitleIsGenerated,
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
            title: Set(title),
            title_is_generated: Set(title_is_generated),
            description_is_post_text: Set(description.as_ref().is_some_and(|description| description.is_post_text)),
            description: Set(description.map(|description| description.text)),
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
                    .update_columns([
                        FileId,
                        DisplayId,
                        CreatedAt,
                        Title,
                        TitleIsGenerated,
                        Description,
                        DescriptionIsPostText,
                    ])
                    .to_owned(),
            )
            .exec_without_returning(self.conn)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }
}
