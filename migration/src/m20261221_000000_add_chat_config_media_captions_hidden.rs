use sea_orm_migration::{
    async_trait::async_trait,
    prelude::{sea_orm, DbErr, DeriveIden, DeriveMigrationName, MigrationTrait, SchemaManager, Table},
    schema::boolean,
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfig::Table)
                    .add_column(boolean(ChatConfig::MediaCaptionsHidden).default(false))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ChatConfig::Table)
                    .drop_column(ChatConfig::MediaCaptionsHidden)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ChatConfig {
    #[sea_orm(iden = "chat_configs")]
    Table,
    MediaCaptionsHidden,
}
