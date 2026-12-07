use sea_orm_migration::{
    async_trait::async_trait,
    prelude::*,
    schema::{
        big_integer, big_integer_null, double_null, enumeration, integer, integer_null, string, string_null, text, text_null,
        timestamp_with_time_zone, uuid,
    },
    sea_orm::Iterable as _,
};

use crate::m20220101_000001_create_table::MediaTypeVariants;

const DOWNLOADED_MEDIA_PRIMARY_KEY: &str = "downloaded_media_pkey";
const SECTIONS_CONSTRAINT: &str = "idx_downloaded_media_id_domain_type_lang_sections";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_constraint(SECTIONS_CONSTRAINT)
                    .drop_constraint(DOWNLOADED_MEDIA_PRIMARY_KEY)
                    .add_column(text_null(DownloadedMedia::Description))
                    .add_column(big_integer(DownloadedMedia::CacheId).auto_increment().primary_key())
                    .add_column(text(DownloadedMedia::FormatKey).default(""))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name("idx_downloaded_media_file_format")
                    .col(DownloadedMedia::FileId)
                    .col(DownloadedMedia::FormatKey)
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name("idx_downloaded_media_lookup")
                    .col(DownloadedMedia::Id)
                    .col(DownloadedMedia::Domain)
                    .col(DownloadedMedia::MediaType)
                    .col(DownloadedMedia::AudioLanguage)
                    .col(DownloadedMedia::CropStartTime)
                    .col(DownloadedMedia::CropEndTime)
                    .col(DownloadedMedia::FormatKey)
                    .unique()
                    .to_owned(),
            )
            .await?;
        // Exact formats also conflict when language or section columns are null.
        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name("idx_downloaded_media_exact")
                    .col(DownloadedMedia::Id)
                    .col(DownloadedMedia::Domain)
                    .col(DownloadedMedia::MediaType)
                    .col(DownloadedMedia::AudioLanguage)
                    .col(DownloadedMedia::CropStartTime)
                    .col(DownloadedMedia::CropEndTime)
                    .col(DownloadedMedia::FormatKey)
                    .unique()
                    .nulls_not_distinct()
                    .and_where(Expr::col(DownloadedMedia::FormatKey).ne(Expr::Constant("".into())))
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(Media::Table)
                    .col(uuid(Media::Id).primary_key())
                    .col(text(Media::Url))
                    .col(string(Media::AudioLanguage))
                    .col(big_integer(Media::MaxFileSize))
                    .col(text(Media::Title))
                    .col(text_null(Media::Description))
                    .col(timestamp_with_time_zone(Media::UpdatedAt))
                    .index(
                        Index::create()
                            .name("idx_media_source")
                            .col(Media::Url)
                            .col(Media::AudioLanguage)
                            .col(Media::MaxFileSize)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(MediaFormats::Table)
                    .col(big_integer(MediaFormats::Id).auto_increment().primary_key())
                    .col(uuid(MediaFormats::MediaId))
                    .col(text(MediaFormats::FormatId))
                    .col(enumeration(MediaFormats::MediaType, MediaType, MediaTypeVariants::iter()))
                    .col(integer(MediaFormats::Position))
                    .col(string(MediaFormats::Ext))
                    .col(big_integer_null(MediaFormats::Width))
                    .col(big_integer_null(MediaFormats::Height))
                    .col(double_null(MediaFormats::Fps))
                    .col(double_null(MediaFormats::Abr))
                    .col(string_null(MediaFormats::Vcodec))
                    .col(string_null(MediaFormats::Acodec))
                    .col(big_integer_null(MediaFormats::FilesizeApprox))
                    .index(
                        Index::create()
                            .name("idx_media_formats_native")
                            .col(MediaFormats::MediaId)
                            .col(MediaFormats::MediaType)
                            .col(MediaFormats::FormatId)
                            .unique(),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_media_formats_media")
                            .from(MediaFormats::Table, MediaFormats::MediaId)
                            .to(Media::Table, Media::Id)
                            .on_update(ForeignKeyAction::Cascade)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.drop_table(Table::drop().table(MediaFormats::Table).to_owned()).await?;
        manager.drop_table(Table::drop().table(Media::Table).to_owned()).await?;

        // The sections migration expects a named UNIQUE constraint. SeaQuery can create it with a table.
        manager
            .rename_table(Table::rename().table(DownloadedMedia::Table, DownloadedMediaWithFormats).to_owned())
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMediaWithFormats)
                    .drop_constraint(DOWNLOADED_MEDIA_PRIMARY_KEY)
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(DownloadedMedia::Table)
                    .col(string(DownloadedMedia::FileId).primary_key())
                    .col(string(DownloadedMedia::Id))
                    .col(string_null(DownloadedMedia::DisplayId).default(Expr::null()))
                    .col(string_null(DownloadedMedia::Domain).default(Expr::null()))
                    .col(enumeration(DownloadedMedia::MediaType, MediaType, MediaTypeVariants::iter()))
                    .col(timestamp_with_time_zone(DownloadedMedia::CreatedAt).default(Expr::current_timestamp()))
                    .col(string_null(DownloadedMedia::AudioLanguage).default(Expr::null()))
                    .col(integer_null(DownloadedMedia::CropStartTime).default(Expr::null()))
                    .col(integer_null(DownloadedMedia::CropEndTime).default(Expr::null()))
                    .index(
                        Index::create()
                            .name(SECTIONS_CONSTRAINT)
                            .col(DownloadedMedia::Id)
                            .col(DownloadedMedia::Domain)
                            .col(DownloadedMedia::MediaType)
                            .col(DownloadedMedia::AudioLanguage)
                            .col(DownloadedMedia::CropStartTime)
                            .col(DownloadedMedia::CropEndTime)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;

        let columns = [
            DownloadedMedia::FileId,
            DownloadedMedia::Id,
            DownloadedMedia::DisplayId,
            DownloadedMedia::Domain,
            DownloadedMedia::MediaType,
            DownloadedMedia::CreatedAt,
            DownloadedMedia::AudioLanguage,
            DownloadedMedia::CropStartTime,
            DownloadedMedia::CropEndTime,
        ];
        let rows = Query::select()
            .columns(columns)
            .from(DownloadedMediaWithFormats)
            .and_where(Expr::col(DownloadedMedia::FormatKey).eq(""))
            .to_owned();
        manager
            .execute(
                Query::insert()
                    .into_table(DownloadedMedia::Table)
                    .columns(columns)
                    .select_from(rows)
                    .map_err(|err| DbErr::Migration(err.to_string()))?
                    .to_owned(),
            )
            .await?;
        manager.drop_table(Table::drop().table(DownloadedMediaWithFormats).to_owned()).await
    }
}

#[derive(Clone, Copy, DeriveIden)]
enum DownloadedMedia {
    Table,
    FileId,
    Id,
    DisplayId,
    Description,
    Domain,
    MediaType,
    CreatedAt,
    AudioLanguage,
    CropStartTime,
    CropEndTime,
    FormatKey,
    CacheId,
}

#[derive(DeriveIden)]
struct DownloadedMediaWithFormats;

#[derive(DeriveIden)]
enum Media {
    Table,
    Id,
    Url,
    AudioLanguage,
    MaxFileSize,
    Title,
    Description,
    UpdatedAt,
}

#[derive(DeriveIden)]
struct MediaType;

#[derive(DeriveIden)]
enum MediaFormats {
    Table,
    Id,
    MediaId,
    FormatId,
    MediaType,
    Position,
    Ext,
    Width,
    Height,
    Fps,
    Abr,
    Vcodec,
    Acodec,
    FilesizeApprox,
}
