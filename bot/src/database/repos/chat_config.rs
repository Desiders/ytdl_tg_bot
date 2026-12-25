use async_trait::async_trait;
use sea_orm::{
    sea_query::{Expr, ExprTrait as _, Func, OnConflict},
    ActiveValue::{NotSet, Set, Unchanged},
    ColumnTrait as _, ConnectionTrait, DbErr, EntityTrait as _, QueryFilter as _, QueryTrait,
};
use std::convert::Infallible;

use crate::{
    database::{
        interfaces::chat_config::ChatConfigRepo,
        models::{chat_config_exclude_domains, chat_configs},
    },
    entities::{chat_config::DEFAULT_MEDIA_TITLES_HIDDEN, ChatConfig, ChatConfigExcludeDomain, ChatConfigUpdate},
    errors::ErrorKind,
};

pub struct SeaOrmChatConfigRepo<'a, Conn> {
    conn: &'a Conn,
}

impl<'a, Conn> SeaOrmChatConfigRepo<'a, Conn> {
    pub const fn new(conn: &'a Conn) -> Self {
        Self { conn }
    }
}

impl<Conn: ConnectionTrait> SeaOrmChatConfigRepo<'_, Conn> {
    async fn update_by_id(&self, tg_id: i64, column: chat_configs::Column, expression: Expr) -> Result<ChatConfig, ErrorKind<Infallible>> {
        use chat_configs::{ActiveModel, Column::UpdatedAt, Entity};

        let model = ActiveModel {
            tg_id: Set(tg_id),
            ..Default::default()
        };
        let mut update = Entity::update(model).validate()?;
        QueryTrait::query(&mut update)
            .value(column, expression)
            .value(UpdatedAt, Expr::current_timestamp());

        let updated = update.exec(self.conn).await.map_err(|err| match err {
            DbErr::RecordNotUpdated => DbErr::RecordNotFound("Chat configuration not found".into()),
            err => err,
        })?;
        Ok(updated.into())
    }
}

#[async_trait]
impl<Conn: ConnectionTrait> ChatConfigRepo for SeaOrmChatConfigRepo<'_, Conn> {
    async fn insert_or_update(
        &self,
        ChatConfig {
            tg_id,
            cmd_random_enabled,
            link_is_visible,
            media_captions_hidden,
            media_titles_hidden,
            language,
            video_preferences,
            updated_at,
        }: ChatConfig,
    ) -> Result<ChatConfig, ErrorKind<Infallible>> {
        use chat_configs::{
            ActiveModel,
            Column::{CmdRandomEnabled, TgId, UpdatedAt},
            Entity,
        };

        let model = ActiveModel {
            tg_id: Set(tg_id),
            cmd_random_enabled: Set(cmd_random_enabled),
            link_is_visible: Unchanged(link_is_visible),
            media_captions_hidden: Unchanged(media_captions_hidden),
            media_titles_hidden: Unchanged(media_titles_hidden),
            language: Unchanged(language),
            video_max_height: Unchanged(video_preferences.max_height.map(i64::from)),
            video_codec: Unchanged(video_preferences.codec.map(|codec| codec.as_str().to_owned())),
            video_container: Unchanged(video_preferences.container.map(|container| container.as_str().to_owned())),
            updated_at: Set(updated_at),
        };

        Entity::insert(model)
            .on_conflict(OnConflict::column(TgId).update_columns([CmdRandomEnabled, UpdatedAt]).to_owned())
            .exec_with_returning(self.conn)
            .await
            .map(Into::into)
            .map_err(Into::into)
    }

    async fn update(
        &self,
        ChatConfigUpdate {
            tg_id,
            cmd_random_enabled,
            link_is_visible,
            media_captions_hidden,
            media_titles_hidden,
            language,
            video_max_height,
            video_codec,
            video_container,
            updated_at,
        }: ChatConfigUpdate,
    ) -> Result<ChatConfig, ErrorKind<Infallible>> {
        use chat_configs::{ActiveModel, Entity};

        let model = ActiveModel {
            tg_id: Set(tg_id),
            cmd_random_enabled: cmd_random_enabled.map_or(NotSet, Set),
            link_is_visible: link_is_visible.map_or(NotSet, Set),
            media_captions_hidden: media_captions_hidden.map_or(NotSet, Set),
            media_titles_hidden: media_titles_hidden.map_or(NotSet, |hidden| Set(Some(hidden))),
            language: language.map_or(NotSet, Set),
            video_max_height: video_max_height.map_or(NotSet, |height| Set(height.map(i64::from))),
            video_codec: video_codec.map_or(NotSet, |codec| Set(codec.map(|codec| codec.as_str().to_owned()))),
            video_container: video_container.map_or(NotSet, |container| Set(container.map(|container| container.as_str().to_owned()))),
            updated_at: Set(updated_at),
        };

        Entity::update(model).exec(self.conn).await.map(Into::into).map_err(Into::into)
    }

    async fn toggle_link_visibility(&self, tg_id: i64) -> Result<ChatConfig, ErrorKind<Infallible>> {
        use chat_configs::Column::LinkIsVisible;

        self.update_by_id(tg_id, LinkIsVisible, Expr::col(LinkIsVisible).not()).await
    }

    async fn toggle_title_visibility(&self, tg_id: i64) -> Result<ChatConfig, ErrorKind<Infallible>> {
        use chat_configs::Column::MediaTitlesHidden;

        let hidden = Func::coalesce([Expr::col(MediaTitlesHidden), Expr::val(DEFAULT_MEDIA_TITLES_HIDDEN)]);
        self.update_by_id(tg_id, MediaTitlesHidden, Expr::from(hidden).not()).await
    }

    async fn toggle_caption_visibility(&self, tg_id: i64) -> Result<ChatConfig, ErrorKind<Infallible>> {
        use chat_configs::Column::MediaCaptionsHidden;

        self.update_by_id(tg_id, MediaCaptionsHidden, Expr::col(MediaCaptionsHidden).not())
            .await
    }

    async fn insert_exclude_domain_or_update(
        &self,
        ChatConfigExcludeDomain { tg_id, domain }: ChatConfigExcludeDomain,
    ) -> Result<ChatConfigExcludeDomain, ErrorKind<Infallible>> {
        use chat_config_exclude_domains::{
            ActiveModel,
            Column::{Domain, TgId},
            Entity,
        };

        let model = ActiveModel {
            tg_id: Set(tg_id),
            domain: Set(domain),
        };

        Entity::insert(model)
            .on_conflict(OnConflict::columns([TgId, Domain]).update_columns([Domain]).to_owned())
            .exec_with_returning(self.conn)
            .await
            .map(Into::into)
            .map_err(Into::into)
    }

    async fn delete_exclude_domain(
        &self,
        ChatConfigExcludeDomain { tg_id, domain }: ChatConfigExcludeDomain,
    ) -> Result<bool, ErrorKind<Infallible>> {
        use chat_config_exclude_domains::{
            Column::{Domain, TgId},
            Entity,
        };

        Entity::delete_many()
            .filter(TgId.eq(tg_id))
            .filter(Domain.eq(domain))
            .exec(self.conn)
            .await
            .map_err(Into::into)
            .map(|res| res.rows_affected > 0)
    }
}
