use sea_orm_migration::{async_trait::async_trait, prelude::*, schema::integer_null};

use crate::downloaded_media::{DownloadedMedia, INDEX_BY_LANGUAGE, INDEX_BY_SECTION, drop_cache_index};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        drop_cache_index(manager, INDEX_BY_LANGUAGE).await?;

        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .add_column(integer_null(DownloadedMedia::CropStartTime).default(Expr::null()))
                    .add_column(integer_null(DownloadedMedia::CropEndTime).default(Expr::null()))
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

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        drop_cache_index(manager, INDEX_BY_SECTION).await?;

        manager
            .alter_table(
                Table::alter()
                    .table(DownloadedMedia::Table)
                    .drop_column(DownloadedMedia::CropStartTime)
                    .drop_column(DownloadedMedia::CropEndTime)
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .table(DownloadedMedia::Table)
                    .name(INDEX_BY_LANGUAGE)
                    .col(DownloadedMedia::Id)
                    .col(DownloadedMedia::Domain)
                    .col(DownloadedMedia::MediaType)
                    .col(DownloadedMedia::AudioLanguage)
                    .unique()
                    .to_owned(),
            )
            .await
    }
}
