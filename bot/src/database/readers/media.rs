use async_trait::async_trait;
use sea_orm::{ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _, QueryOrder as _, Select};
use std::convert::Infallible;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    database::{
        interfaces::media::MediaReader,
        models::{media, media_formats},
    },
    entities::{CachedMedia, CachedMediaFormat, MediaFormat},
    errors::ErrorKind,
};

pub struct SeaOrmMediaReader<'a, Conn> {
    conn: &'a Conn,
}

impl<'a, Conn> SeaOrmMediaReader<'a, Conn> {
    pub const fn new(conn: &'a Conn) -> Self {
        Self { conn }
    }
}

impl<Conn: ConnectionTrait> SeaOrmMediaReader<'_, Conn> {
    async fn load(&self, query: Select<media::Entity>) -> Result<Option<CachedMedia>, ErrorKind<Infallible>> {
        use media_formats::{Column::Position, Entity};

        let Some((row, formats)) = query.find_with_related(Entity).order_by_asc(Position).all(self.conn).await?.pop() else {
            return Ok(None);
        };
        if formats.is_empty() {
            return Ok(None);
        }
        Ok(Some(CachedMedia {
            id: row.id,
            url: row.url,
            audio_language: row.audio_language,
            max_file_size: row.max_file_size,
            title: row.title,
            description: row.description,
            updated_at: row.updated_at,
            formats: formats
                .into_iter()
                .map(|format| CachedMediaFormat {
                    id: format.id,
                    media_type: format.media_type.into(),
                    format: MediaFormat {
                        format_id: format.format_id,
                        format_note: None,
                        ext: format.ext,
                        width: format.width,
                        height: format.height,
                        fps: format.fps,
                        abr: format.abr,
                        vcodec: format.vcodec,
                        acodec: format.acodec,
                        aspect_ratio: None,
                        filesize_approx: format.filesize_approx.and_then(|size| u64::try_from(size).ok()),
                    },
                })
                .collect(),
        }))
    }
}

#[async_trait]
impl<Conn: ConnectionTrait> MediaReader for SeaOrmMediaReader<'_, Conn> {
    async fn get_by_url(
        &self,
        url: &str,
        audio_language: &str,
        max_file_size: i64,
        since: OffsetDateTime,
    ) -> Result<Option<CachedMedia>, ErrorKind<Infallible>> {
        use media::{
            Column::{AudioLanguage, MaxFileSize, UpdatedAt, Url},
            Entity,
        };

        let query = Entity::find()
            .filter(Url.eq(url))
            .filter(AudioLanguage.eq(audio_language))
            .filter(MaxFileSize.eq(max_file_size))
            .filter(UpdatedAt.gte(since));
        self.load(query).await
    }

    async fn get(&self, id: Uuid) -> Result<Option<CachedMedia>, ErrorKind<Infallible>> {
        use media::Entity;

        self.load(Entity::find_by_id(id)).await
    }
}
