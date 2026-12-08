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
    entities::CachedMedia,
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

#[async_trait]
impl<Conn: ConnectionTrait> MediaRepo for SeaOrmMediaRepo<'_, Conn> {
    async fn replace(&self, mut media: CachedMedia) -> Result<CachedMedia, ErrorKind<Infallible>> {
        use media::{
            Column::{AudioLanguage, Description, MaxFileSize, Title, Uploader, Url},
            Entity,
        };
        use media_formats::Column::{FilesizeApprox, FormatId, Id, MediaId, MediaType as FormatMediaType, Position};

        // The upsert locks the catalog row and returns its existing source identity.
        let row = Entity::insert(media::ActiveModel {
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
        .on_conflict(
            OnConflict::columns([AudioLanguage, MaxFileSize])
                .expr(Func::md5(Expr::col(Url)))
                .update_columns([Title, Description, Uploader])
                // A digest collision must leave the existing catalog intact.
                .action_and_where(Expr::col((Entity, Url)).equals(("excluded", Url)))
                .to_owned(),
        )
        .exec_with_returning(self.conn)
        .await?;
        media.id = row.id;

        let mut obsolete_formats = media_formats::Entity::delete_many().filter(MediaId.eq(media.id));
        if row.source_id != media.source_id || row.source_url != media.source_url {
            let mut row = row.into_active_model();
            row.source_id = Set(media.source_id.clone());
            row.source_url = Set(media.source_url.clone());
            row.update(self.conn).await?;
        } else {
            let current_formats = media_formats::Entity::find().filter(MediaId.eq(media.id)).all(self.conn).await?;
            let new_formats: HashMap<_, _> = media
                .formats
                .iter()
                .map(|entry| ((entry.media_type, entry.format.format_id.as_str()), &entry.format))
                .collect();
            #[allow(clippy::float_cmp)]
            let retained_ids = current_formats.into_iter().filter_map(|row| {
                new_formats
                    .get(&(MediaType::from(row.media_type.clone()), row.format_id.as_str()))
                    .filter(|format| {
                        row.ext == format.ext
                            && row.width == format.width
                            && row.height == format.height
                            && row.fps == format.fps
                            && row.abr == format.abr
                            && row.vcodec == format.vcodec
                            && row.acodec == format.acodec
                    })
                    .map(|_| row.id)
            });
            obsolete_formats = obsolete_formats.filter(Id.is_not_in(retained_ids));
        }
        obsolete_formats.exec(self.conn).await?;
        if media.formats.is_empty() {
            return Ok(media);
        }

        let formats = media
            .formats
            .iter()
            .enumerate()
            .map(|(position, entry)| {
                let format = &entry.format;
                media_formats::ActiveModel {
                    id: NotSet,
                    media_id: Set(media.id),
                    format_id: Set(format.format_id.clone()),
                    media_type: Set(entry.media_type.into()),
                    position: Set(i32::try_from(position).unwrap()),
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
        let saved = media_formats::Entity::insert_many(formats)
            .on_conflict(
                OnConflict::columns([MediaId, FormatMediaType, FormatId])
                    .update_columns([Position, FilesizeApprox])
                    .to_owned(),
            )
            .exec_with_returning(self.conn)
            .await?;
        let ids: HashMap<_, _> = saved
            .into_iter()
            .map(|format| ((MediaType::from(format.media_type), format.format_id), format.id))
            .collect();
        for format in &mut media.formats {
            format.id = ids[&(format.media_type, format.format.format_id.clone())];
        }
        Ok(media)
    }
}
