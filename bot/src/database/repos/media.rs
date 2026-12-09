use async_trait::async_trait;
use sea_orm::{
    sea_query::{Expr, ExprTrait as _, Func, OnConflict},
    ActiveModelTrait as _,
    ActiveValue::{NotSet, Set},
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, IntoActiveModel as _, QueryFilter as _,
};
use std::{collections::HashMap, convert::Infallible};

use crate::{
    database::{
        interfaces::media::MediaRepo,
        models::{media, media_formats},
    },
    entities::{CachedMedia, MediaFormat},
    errors::ErrorKind,
    value_objects::MediaType,
};

pub struct SeaOrmMediaRepo<'a, Conn> {
    conn: &'a Conn,
}

impl<'a, Conn> SeaOrmMediaRepo<'a, Conn> {
    pub const fn new(conn: &'a Conn) -> Self {
        Self { conn }
    }
}

impl<Conn: ConnectionTrait> SeaOrmMediaRepo<'_, Conn> {
    async fn lock_media(&self, media: &CachedMedia, update_catalog: bool) -> Result<media::Model, ErrorKind<Infallible>> {
        use media::{
            Column::{AudioLanguage, Description, MaxFileSize, Title, Uploader, Url},
            Entity,
        };

        // A no-op update still locks the catalog row for format writes in this transaction.
        let mut conflict = OnConflict::columns([AudioLanguage, MaxFileSize]);
        conflict.expr(Func::md5(Expr::col(Url)));
        if update_catalog {
            conflict.update_columns([Title, Description, Uploader]);
        } else {
            conflict.update_column(Url);
        }
        Entity::insert(media::ActiveModel {
            id: Set(media.id),
            url: Set(media.url.clone()),
            source_id: Set(media.source_id.clone()),
            source_url: Set(media.source_url.clone()),
            audio_language: Set(media.audio_language.clone()),
            max_file_size: Set(media.max_file_size),
            title: Set(media.title.clone()),
            description: Set(media.description.clone()),
            uploader: Set(media.uploader.clone()),
        })
        // A digest collision must leave the existing catalog intact.
        .on_conflict(
            conflict
                .action_and_where(Expr::col((Entity, Url)).equals(("excluded", Url)))
                .to_owned(),
        )
        .exec_with_returning(self.conn)
        .await
        .map_err(Into::into)
    }

    async fn replace_source(&self, row: media::Model, media: &CachedMedia) -> Result<(), ErrorKind<Infallible>> {
        let mut row = row.into_active_model();
        row.source_id = Set(media.source_id.clone());
        row.source_url = Set(media.source_url.clone());
        row.title = Set(media.title.clone());
        row.description = Set(media.description.clone());
        row.uploader = Set(media.uploader.clone());
        row.update(self.conn).await?;
        media_formats::Entity::delete_many()
            .filter(media_formats::Column::MediaId.eq(media.id))
            .exec(self.conn)
            .await?;
        Ok(())
    }

    async fn save_formats(&self, media: &mut CachedMedia, update_catalog: bool) -> Result<(), ErrorKind<Infallible>> {
        use media_formats::Column::{FilesizeApprox, FormatId, MediaId, MediaType as FormatMediaType, Position};

        let formats = media
            .formats
            .iter()
            .enumerate()
            .filter(|(_, entry)| update_catalog || entry.id == 0)
            .map(|(position, entry)| {
                let format = &entry.format;
                media_formats::ActiveModel {
                    id: NotSet,
                    media_id: Set(media.id),
                    format_id: Set(format.format_id.clone()),
                    media_type: Set(entry.media_type.into()),
                    position: Set(update_catalog.then(|| i32::try_from(position).unwrap())),
                    ext: Set(format.ext.clone()),
                    width: Set(format.width),
                    height: Set(format.height),
                    fps: Set(format.fps),
                    abr: Set(format.abr),
                    vcodec: Set(format.vcodec.clone()),
                    acodec: Set(format.acodec.clone()),
                    filesize_approx: Set(format.filesize_approx.and_then(|size| i64::try_from(size).ok())),
                }
            })
            .collect::<Vec<_>>();
        if formats.is_empty() {
            return Ok(());
        }
        let mut insert = media_formats::Entity::insert_many(formats);
        if update_catalog {
            insert = insert.on_conflict(
                OnConflict::columns([MediaId, FormatMediaType, FormatId])
                    .update_columns([Position, FilesizeApprox])
                    .to_owned(),
            );
        }
        let saved = insert.exec_with_returning(self.conn).await?;
        let ids: HashMap<_, _> = saved
            .into_iter()
            .map(|format| ((MediaType::from(format.media_type), format.format_id), format.id))
            .collect();
        for format in &mut media.formats {
            if let Some(id) = ids.get(&(format.media_type, format.format.format_id.clone())) {
                format.id = *id;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl<Conn: ConnectionTrait> MediaRepo for SeaOrmMediaRepo<'_, Conn> {
    async fn replace(&self, mut media: CachedMedia) -> Result<CachedMedia, ErrorKind<Infallible>> {
        use media_formats::{
            Column::{Id, MediaId},
            Entity,
        };

        let row = self.lock_media(&media, true).await?;
        media.id = row.id;
        if row.source_id != media.source_id || row.source_url != media.source_url {
            self.replace_source(row, &media).await?;
        } else {
            let current = Entity::find().filter(MediaId.eq(media.id)).all(self.conn).await?;
            let desired: HashMap<_, _> = media
                .formats
                .iter()
                .map(|entry| ((entry.media_type, entry.format.format_id.as_str()), &entry.format))
                .collect();
            let obsolete = current.iter().filter_map(|row| {
                let key = (MediaType::from(row.media_type.clone()), row.format_id.as_str());
                let remove = desired
                    .get(&key)
                    .map_or_else(|| row.position.is_some(), |format| !matches_format(row, format));
                remove.then_some(row.id)
            });
            Entity::delete_many()
                .filter(MediaId.eq(media.id))
                .filter(Id.is_in(obsolete))
                .exec(self.conn)
                .await?;
        }
        self.save_formats(&mut media, true).await?;
        Ok(media)
    }

    async fn upsert_formats(&self, mut media: CachedMedia) -> Result<CachedMedia, ErrorKind<Infallible>> {
        use media_formats::{
            Column::{Id, MediaId},
            Entity,
        };

        if media.formats.is_empty() {
            return Ok(media);
        }
        let row = self.lock_media(&media, false).await?;
        media.id = row.id;
        let current = Entity::find().filter(MediaId.eq(media.id)).all(self.conn).await?;
        if row.source_id != media.source_id || row.source_url != media.source_url {
            if current.iter().any(|format| format.position.is_some()) {
                // Ordinary downloads cannot replace the catalog used by an open format menu.
                media.formats.clear();
                return Ok(media);
            }
            self.replace_source(row, &media).await?;
            for entry in &mut media.formats {
                entry.id = 0;
            }
        } else {
            let existing: HashMap<_, _> = current
                .iter()
                .map(|row| ((MediaType::from(row.media_type.clone()), row.format_id.as_str()), row))
                .collect();
            let mut obsolete = vec![];
            media.formats.retain_mut(|entry| {
                entry.id = 0;
                let Some(row) = existing.get(&(entry.media_type, entry.format.format_id.as_str())) else {
                    return true;
                };
                if matches_format(row, &entry.format) {
                    entry.id = row.id;
                } else if row.position.is_some() {
                    return false;
                } else {
                    obsolete.push(row.id);
                }
                true
            });
            if !obsolete.is_empty() {
                Entity::delete_many()
                    .filter(MediaId.eq(media.id))
                    .filter(Id.is_in(obsolete))
                    .exec(self.conn)
                    .await?;
            }
        }
        self.save_formats(&mut media, false).await?;
        Ok(media)
    }
}

#[allow(clippy::float_cmp)]
fn matches_format(row: &media_formats::Model, format: &MediaFormat) -> bool {
    row.ext == format.ext
        && row.width == format.width
        && row.height == format.height
        && row.fps == format.fps
        && row.abr == format.abr
        && row.vcodec == format.vcodec
        && row.acodec == format.acodec
}
