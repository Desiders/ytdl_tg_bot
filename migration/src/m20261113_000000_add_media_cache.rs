use sea_orm_migration::{
    async_trait::async_trait,
    prelude::*,
    schema::{
        big_integer, big_integer_null, double_null, enumeration, integer_null, string, string_null, text, text_null,
        timestamp_with_time_zone, uuid,
    },
    sea_orm::Iterable as _,
    sea_query::Func,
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
                    .add_column(text_null(DownloadedMedia::Description))
                    .add_column(big_integer_null(DownloadedMedia::MediaFormatId))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name("idx_downloaded_media_auto")
                    .col(DownloadedMedia::Id)
                    .col(DownloadedMedia::Domain)
                    .col(DownloadedMedia::MediaType)
                    .col(DownloadedMedia::AudioLanguage)
                    .col(DownloadedMedia::CropStartTime)
                    .col(DownloadedMedia::CropEndTime)
                    .unique()
                    .and_where(Expr::col(DownloadedMedia::MediaFormatId).is_null())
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
                    .col(DownloadedMedia::MediaFormatId)
                    .unique()
                    .nulls_not_distinct()
                    .and_where(Expr::col(DownloadedMedia::MediaFormatId).is_not_null())
                    .to_owned(),
            )
            .await?;
        create_media_tables(manager).await?;
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfigs::Table)
                    .add_column(big_integer_null(ChatConfigs::VideoMaxHeight))
                    .add_column(string_null(ChatConfigs::VideoCodec))
                    .add_column(string_null(ChatConfigs::VideoContainer))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfigs::Table)
                    .drop_column(ChatConfigs::VideoMaxHeight)
                    .drop_column(ChatConfigs::VideoCodec)
                    .drop_column(ChatConfigs::VideoContainer)
                    .to_owned(),
            )
            .await?;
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
            .and_where(Expr::col(DownloadedMedia::MediaFormatId).is_null())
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

async fn create_media_tables(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table(Media::Table)
                .col(uuid(Media::Id).primary_key())
                .col(text(Media::Url))
                .col(text(Media::SourceId))
                .col(text(Media::SourceUrl))
                .col(string(Media::AudioLanguage))
                .col(big_integer(Media::MaxFileSize))
                .col(text_null(Media::Title))
                .col(text_null(Media::Description))
                .col(text_null(Media::Uploader))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .table(Media::Table)
                .name("idx_media_source")
                .col(Func::md5(Expr::col(Media::Url)))
                .col(Media::AudioLanguage)
                .col(Media::MaxFileSize)
                .unique()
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
                .col(integer_null(MediaFormats::Position))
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
        .await
}

#[derive(DeriveIden)]
enum ChatConfigs {
    Table,
    VideoMaxHeight,
    VideoCodec,
    VideoContainer,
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
    MediaFormatId,
}

#[derive(DeriveIden)]
struct DownloadedMediaWithFormats;

#[derive(DeriveIden)]
enum Media {
    Table,
    Id,
    Url,
    SourceId,
    SourceUrl,
    AudioLanguage,
    MaxFileSize,
    Title,
    Description,
    Uploader,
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
