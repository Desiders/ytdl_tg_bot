use sea_orm_migration::{
    async_trait::async_trait,
    prelude::*,
    schema::{big_integer, text},
};

use crate::downloaded_media::{DownloadedMedia, INDEX_BY_SECTION, drop_cache_index};

const FORMAT_INDEX: &str = "idx_downloaded_media_id_domain_type_lang_sections_format";
const FILE_INDEX: &str = "idx_downloaded_media_file_id_format_key";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        drop_cache_index(manager, INDEX_BY_SECTION).await?;
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_constraint("downloaded_media_pkey")
                    .add_column(big_integer(DownloadedMedia::CacheId).auto_increment().primary_key())
                    .add_column(text(DownloadedMedia::FormatKey).default(""))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name(FILE_INDEX)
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
                    .name(FORMAT_INDEX)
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
                    .name("idx_downloaded_media_selected_format")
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
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .execute(
                Query::delete()
                    .from_table(DownloadedMedia::Table)
                    .and_where(Expr::col(DownloadedMedia::FormatKey).ne(""))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_column(DownloadedMedia::CacheId)
                    .drop_column(DownloadedMedia::FormatKey)
                    .modify_column(ColumnDef::new(DownloadedMedia::FileId).primary_key())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name(INDEX_BY_SECTION)
                    .col(DownloadedMedia::Id)
                    .col(DownloadedMedia::Domain)
                    .col(DownloadedMedia::MediaType)
                    .col(DownloadedMedia::AudioLanguage)
                    .col(DownloadedMedia::CropStartTime)
                    .col(DownloadedMedia::CropEndTime)
                    .unique()
                    .to_owned(),
            )
            .await
    }
}
