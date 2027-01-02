use std::{
    cmp::Reverse,
    collections::HashSet,
    fmt::Write,
    num::NonZeroI64,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

#[cfg(feature = "discord")]
use {
    crate::{
        auth::AuthModule,
        discord::{DiscordMessage, DiscordModule, hex_color_to_decimal},
        users::database::ActionsBreakdown,
    },
    poise::serenity_prelude::{CreateEmbed, CreateEmbedAuthor, Member, User},
    std::collections::HashMap,
};

#[cfg(feature = "web")]
use {
    crate::web::{WebModule, WebState},
    axum::{
        extract::{Path, Query, State},
        http::StatusCode,
        response::IntoResponse,
    },
};

#[cfg(feature = "analytics")]
use crate::analytics::{AnalyticsModule, Event as AnalyticsEvent, PlayerCountLog};

#[cfg(feature = "discord")]
use crate::users::discord_resolver::DiscordResolver;
use crate::{
    auth::ArgonError,
    core::{
        gd_api::{GDApiClient, GDApiFetchError},
        handler::{ClientStateHandle, ConnectionHandler},
        module::{ConfigurableModule, ModuleInitResult, ServerModule},
    },
    users::database::{AuditLogModel, LogAction, UsersDb},
};

use arc_swap::ArcSwap;
use moka::future::Cache;
use parking_lot::Mutex;
use rustc_hash::FxHashSet;
use serde::Deserialize;
use server_shared::{
    BinaryMultiColor, MultiColor,
    data::{ClientAccountData, SrvUserData},
    qunet::server::{ServerHandle, WeakServerHandle},
};

mod config;
pub mod database;
mod discord_resolver;
mod pwhash;

pub use config::{Config, Role};
pub use database::{DatabaseError, DatabaseResult, DbUser, UserPunishment, UserPunishmentType};
use smallvec::SmallVec;
use thiserror::Error;
use tracing::{debug, error, info, trace, warn};

#[derive(Error, Debug)]
pub enum PunishUserError {
    #[error("{0}")]
    Database(#[from] DatabaseError),
    #[error("User not found")]
    NotFound,
    #[error("Insufficient permissions")]
    Permissions,
    #[error("Specified punishment is not active")]
    NotPunished,
}

#[derive(Error, Debug)]
pub enum Error {
    #[error("Failed to edit user: {0}")]
    Punish(#[from] PunishUserError),
    #[error("Database error: {0}")]
    Database(#[from] DatabaseError),
    #[error("Failed to find user in the database")]
    NotFound,
    #[error("Insufficient permissions")]
    Permissions,
    #[error("Failed to fetch user from GD api: {0}")]
    Fetch(#[from] GDApiFetchError),
    #[error("Failed to get response from Argon API: {0}")]
    Argon(#[from] ArgonError),
    #[cfg(feature = "discord")]
    #[error("Failed to log action via discord bot: {0}")]
    Discord(#[from] crate::discord::BotError),
}

pub struct FetchedMod {
    pub account_id: i32,
    pub username: String,
    pub cube: i16,
    pub color1: u16,
    pub color2: u16,
    pub glow_color: u16,
}

#[derive(Default, Clone)]
pub struct ComputedRole {
    pub priority: i32,
    pub roles: heapless::Vec<u8, 32>,
    pub name_color: Option<MultiColor>,

    /// Controls base permissions: sending notices, editing roles, and just determines if the user is a moderator at all.
    pub is_staff: bool,
    pub can_kick: bool,
    pub can_mute: bool,
    pub can_ban: bool,
    pub can_set_password: bool,
    pub can_notice_everyone: bool,
    pub can_edit_roles: bool,
    pub can_send_features: bool,
    pub can_rate_features: bool,
    pub can_name_rooms: bool,
}

impl ComputedRole {
    pub fn can_moderate(&self) -> bool {
        self.is_staff
    }

    pub fn can_manage_rooms(&self) -> bool {
        self.can_moderate()
    }

    pub fn is_special(&self) -> bool {
        !self.roles.is_empty() || self.name_color.is_some()
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct DiscordUserData {
    pub id: u64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

impl DiscordUserData {
    #[cfg(feature = "discord")]
    pub fn from_discord_member(member: &Member) -> Self {
        Self::from_discord(&member.user)
    }

    #[cfg(feature = "discord")]
    pub fn from_discord(user: &User) -> Self {
        Self {
            id: user.id.get(),
            username: Some(user.name.clone()),
            avatar_url: user.avatar_url(),
        }
    }

    pub fn username(&self) -> &str {
        self.username.as_deref().unwrap_or("Unknown")
    }

    pub fn avatar_url(&self) -> &str {
        self.avatar_url.as_deref().unwrap_or("https://cdn.discordapp.com/embed/avatars/0.png")
    }
}

pub struct MaybeLinkedDbUser {
    pub user: DbUser,
    pub discord_user: Option<DiscordUserData>,
}

pub struct UsersModule {
    db: UsersDb,
    server: OnceLock<WeakServerHandle<ConnectionHandler>>,
    config: ArcSwap<Config>,
    roles: Vec<Role>, // index = numeric role ID
    gd_client: GDApiClient,
    #[cfg(feature = "discord")]
    discord: Option<Arc<DiscordModule>>,
    #[cfg(feature = "discord")]
    discord_role_map: HashMap<u64, u8>,
    #[cfg(feature = "discord")]
    discord_resolver: Option<DiscordResolver>,

    blacklisted_authors: ArcSwap<FxHashSet<i32>>,
    blacklisted_levels: ArcSwap<FxHashSet<i32>>,

    player_counts_cache: Cache<Duration, Vec<PlayerCountHistoryEntry>>,
    whitelisted_name_cache: Cache<String, ()>,

    last_recorded_player_count_db: Mutex<Instant>,
    #[cfg(feature = "analytics")]
    analytics: OnceLock<Arc<AnalyticsModule>>,
}

impl UsersModule {
    pub fn config(&self) -> arc_swap::Guard<Arc<Config>> {
        self.config.load()
    }

    pub fn disallow_room_names(&self) -> bool {
        self.config().disallow_room_names
    }

    pub fn can_name_rooms(&self, client: &ClientStateHandle) -> bool {
        !self.disallow_room_names() || client.role().as_ref().is_some_and(|r| r.can_name_rooms)
    }

    pub fn can_role_name_rooms(&self, role: &ComputedRole) -> bool {
        !self.disallow_room_names() || role.can_name_rooms
    }

    pub fn check_usernames(&self) -> bool {
        self.config().check_usernames
    }

    pub fn vc_requires_discord(&self) -> bool {
        self.config().vc_requires_discord_link
    }

    pub fn gather_user_data(&self, client: &ClientStateHandle) -> SrvUserData {
        let is_muted = client.active_mute.lock().is_some();
        let is_banned = client.active_ban.lock().is_some();
        let is_linked = client.is_discord_linked();
        let role = client.role();
        let role_ids = role.as_ref().map(|r| r.roles.iter().copied().collect()).unwrap_or_default();
        let name_color = role
            .as_ref()
            .and_then(|r| r.name_color.as_ref())
            .map(BinaryMultiColor::from_multicolor);

        // set mod status based on roles
        let is_moderator = role.as_ref().is_some_and(|r| r.can_moderate());

        SrvUserData {
            account_id: client.account_id(),
            user_id: client.user_id(),
            username: client.username().try_into().unwrap(),
            role_ids,
            name_color,
            is_moderator,

            is_linked,
            can_use_voice: !is_muted && (!self.vc_requires_discord() || is_linked),
            can_use_quick_chat: !is_muted,
            is_banned,
            is_muted,
        }
    }

    pub async fn is_whitelisted_username(&self, username: &str) -> bool {
        let username = username.to_ascii_lowercase();

        if self.whitelisted_name_cache.get(&username).await.is_some() {
            return true;
        }

        match self.db.get_name_whitelisted(&username).await {
            Ok(true) => {
                // whitelist only positive responses, because whitelisted names are few and far in between
                self.whitelisted_name_cache.insert(username, ()).await;
                true
            }
            Ok(false) => false,
            Err(e) => {
                warn!("Failed to check if username is whitelisted: {e}");
                false
            }
        }
    }

    pub async fn set_username_whitelisted(
        &self,
        username: &str,
        whitelist: bool,
    ) -> DatabaseResult<()> {
        let username = username.to_ascii_lowercase();
        if whitelist {
            self.db.whitelist_name(username.clone()).await?;
            // also add to cache
            self.whitelisted_name_cache.insert(username, ()).await;
        } else {
            self.db.remove_whitelisted_name(&username).await?;
            self.whitelisted_name_cache.invalidate(&username).await;
        }

        Ok(())
    }

    pub async fn get_user(&self, account_id: i32) -> DatabaseResult<Option<DbUser>> {
        self.db.get_user(account_id).await
    }

    #[cfg(feature = "discord")]
    pub async fn get_linked_discord(
        &self,
        account_id: i32,
    ) -> Result<Option<DiscordUserData>, Error> {
        Ok(match &self.discord_resolver {
            Some(r) => r.resolve_by_account_id(account_id).await?.map(|r| r.discord_user),
            None => None,
        })
    }

    #[cfg(not(feature = "discord"))]
    pub async fn get_linked_discord(
        &self,
        _account_id: i32,
    ) -> Result<Option<DiscordUserData>, Error> {
        Ok(None)
    }

    #[cfg(feature = "discord")]
    pub async fn get_all_linked_users_with_roles(&self) -> Result<Vec<MaybeLinkedDbUser>, Error> {
        let Some(resolver) = &self.discord_resolver else {
            return Ok(Vec::new());
        };

        // fetch all users with roles in our DB
        let all_with_roles = self.db.fetch_all_with_roles().await?;
        let ids: Vec<_> = all_with_roles.iter().map(|x| x.account_id).collect();

        // fetch all of those from the argon database
        // argon has a 1000 user cap, so paginate
        let mut linked = HashMap::new();
        for chunk in ids.chunks(500) {
            debug!("looking up chunk of {} linked users via argon", chunk.len());
            linked.extend(
                resolver
                    .get_all_linked_filtered(chunk)
                    .await?
                    .users
                    .into_iter()
                    .map(|u| (u.account_id, u.discord_user)),
            );
        }

        Ok(all_with_roles
            .into_iter()
            .map(|u| MaybeLinkedDbUser {
                discord_user: linked.remove(&u.account_id),
                user: u,
            })
            .collect())
    }

    #[cfg(not(feature = "discord"))]
    pub async fn get_all_linked_users_with_roles(&self) -> DatabaseResult<Vec<DbUser>> {
        Ok(Vec::new())
    }

    #[cfg(feature = "discord")]
    pub async fn get_linked_discord_inverse(
        &self,
        discord_id: u64,
    ) -> Result<Option<DbUser>, Error> {
        let account_id = match &self.discord_resolver {
            Some(r) => r.resolve_by_discord_id(discord_id).await?.map(|r| r.account_id),
            None => None,
        };

        let Some(account_id) = account_id else {
            return Ok(None);
        };

        Ok(self.db.get_user(account_id).await?)
    }

    #[cfg(feature = "discord")]
    pub async fn sync_discord_roles_for(
        &self,
        account_id: i32,
        discord_data: Option<&DiscordUserData>,
    ) -> Result<(), Error> {
        let Some(discord) = &self.discord else {
            return Ok(());
        };

        let Some(data) = discord_data else {
            // not linked
            return self.system_clear_linked_roles(account_id).await;
        };

        let dbuser = self.get_or_create_user(account_id).await?.ok_or(Error::NotFound)?;
        match discord.get_member_data(data.id).await? {
            Some(member_data) => {
                discord.sync_user_roles_for_dbuser(&member_data, &dbuser).await?;
                Ok(())
            }

            None => {
                // user not in server, clear roles
                self.system_clear_linked_roles(account_id).await
            }
        }
    }

    #[cfg(not(feature = "discord"))]
    pub async fn sync_discord_roles_for(
        &self,
        _account_id: i32,
        _discord_data: Option<&DiscordUserData>,
    ) -> Result<(), Error> {
        Ok(())
    }

    /// Query a user by account ID or username
    pub async fn query_user(&self, query: &str) -> DatabaseResult<Option<DbUser>> {
        self.db.query_user(query).await
    }

    /// Queries users with a similar username
    pub async fn query_matching_users(
        &self,
        query: &str,
        max_users: usize,
    ) -> DatabaseResult<Vec<DbUser>> {
        self.db.query_matching_users(query, max_users).await
    }

    /// Query a user by account ID or username, creating them if they don't exist
    /// If the user does not exist, this will fetch the data from GD servers
    pub async fn query_or_create_user(&self, query: &str) -> Result<Option<DbUser>, Error> {
        if let Some(user) = self.db.query_user(query).await? {
            return Ok(Some(user));
        }

        let user = match query.parse::<i32>() {
            Ok(id) => self.gd_client.fetch_user(id).await?,
            Err(_) => self.gd_client.fetch_user_by_username(query).await?,
        };

        let Some(user) = user else {
            return Ok(None);
        };

        self.admin_update_user(
            user.account_id,
            &user.username,
            user.cube,
            user.color1,
            user.color2,
            user.glow_color,
        )
        .await?;

        Ok(self.db.get_user(user.account_id).await?)
    }

    /// Get a user by account ID, creating them if they don't exist
    /// If the user does not exist, this will fetch the data from GD servers
    pub async fn get_or_create_user(&self, account_id: i32) -> Result<Option<DbUser>, Error> {
        if let Some(user) = self.db.get_user(account_id).await? {
            return Ok(Some(user));
        }

        let Some(user) = self.gd_client.fetch_user(account_id).await? else {
            return Ok(None);
        };

        self.admin_update_user(
            user.account_id,
            &user.username,
            user.cube,
            user.color1,
            user.color2,
            user.glow_color,
        )
        .await?;

        Ok(self.db.get_user(user.account_id).await?)
    }

    pub async fn update_username(&self, account_id: i32, new_username: &str) -> DatabaseResult<()> {
        self.db.update_username(account_id, new_username).await
    }

    pub async fn insert_uident(&self, account_id: i32, ident: &str) -> DatabaseResult<bool> {
        let r = self.db.insert_uident(account_id, ident).await?;
        if r {
            info!("Inserted uident association: {account_id} - {ident}");
        }
        Ok(r)
    }

    /// If `force` is true, returns accounts even if the ident is whitelisted
    pub async fn get_accounts_for_uident(
        &self,
        ident: &str,
        force: bool,
    ) -> DatabaseResult<SmallVec<[i32; 8]>> {
        if self.db.get_account_count_for_uident(ident, force).await? == 0 {
            Ok(SmallVec::new())
        } else {
            self.db.get_accounts_for_uident(ident).await
        }
    }

    pub async fn any_active_punishments_for_uident(&self, ident: &str) -> DatabaseResult<bool> {
        self.db.any_active_punishments_for_uident(ident).await
    }

    pub async fn get_user_uident(&self, account_id: i32) -> DatabaseResult<Option<String>> {
        self.db.get_user_uident(account_id).await
    }

    pub async fn get_user_uidents(&self, account_id: i32) -> DatabaseResult<Vec<String>> {
        self.db.get_user_uidents(account_id).await
    }

    pub async fn whitelist_uident(&self, ident: &str) -> DatabaseResult<()> {
        self.db.whitelist_uident(ident).await
    }

    pub async fn get_punishment_count(&self, account_id: i32) -> DatabaseResult<u32> {
        self.db.get_punishment_count(account_id).await
    }

    pub fn get_role(&self, id: u8) -> Option<&Role> {
        self.roles.get(id as usize)
    }

    pub fn get_role_by_str_id(&self, id: &str) -> Option<(usize, &Role)> {
        self.roles.iter().enumerate().find(|(_, role)| role.id == id)
    }

    pub fn get_roles(&self) -> &[Role] {
        &self.roles
    }

    pub fn whitelist(&self) -> bool {
        self.config().whitelist
    }

    pub async fn is_whitelisted(&self, account_id: i32) -> bool {
        if self.config().super_admins.contains(&account_id) {
            return true;
        }

        self.get_user(account_id).await.ok().flatten().is_some_and(|x| x.is_whitelisted)
    }

    /// Converts a comma-separated string of string role IDs into a vector of numeric IDs
    pub fn role_str_to_ids(&self, roles: &str) -> Vec<u8> {
        let mut ids: Vec<u8> = roles
            .split(',')
            .filter(|s| !s.is_empty())
            .filter_map(|id| self.get_role_by_str_id(id))
            .map(|(index, _)| index as u8)
            .collect();

        ids.sort_by_key(|k| Reverse(self.get_role(*k).unwrap().priority));

        ids
    }

    pub fn compute_from_role_ids(
        &self,
        account_id: i32,
        iter: impl Iterator<Item = u8>,
    ) -> ComputedRole {
        let config = self.config();

        // start with a baseline user role with minimum priority and no permissions
        let mut out_role = ComputedRole {
            priority: i32::MIN,
            ..Default::default()
        };

        let mut is_staff = None;
        let mut can_mute = None;
        let mut can_kick = None;
        let mut can_ban = None;
        let mut can_set_password = None;
        let mut can_notice_everyone = None;
        let mut can_edit_roles = None;
        let mut can_send_features = None;
        let mut can_rate_features = None;
        let mut can_name_rooms = None;

        let iter = iter.filter_map(|id| self.get_role(id).map(|role| (id, role)));

        for (role_id, role) in iter {
            // determine if this role is stronger than the current strongest role
            let is_weaker = role.priority < out_role.priority;

            let apply_permission = |out: &mut Option<bool>, r#in: Option<bool>| {
                if let Some(val) = r#in {
                    // assign only if the current value is None or if the new role is stronger
                    if out.is_none() || !is_weaker {
                        *out = Some(val);
                    }
                }
            };

            apply_permission(&mut is_staff, role.is_staff);
            apply_permission(&mut can_mute, role.can_mute);
            apply_permission(&mut can_kick, role.can_kick);
            apply_permission(&mut can_ban, role.can_ban);
            apply_permission(&mut can_set_password, role.can_set_password);
            apply_permission(&mut can_notice_everyone, role.can_notice_everyone);
            apply_permission(&mut can_edit_roles, role.can_edit_roles);
            apply_permission(&mut can_send_features, role.can_send_features);
            apply_permission(&mut can_rate_features, role.can_rate_features);
            apply_permission(&mut can_name_rooms, role.can_name_rooms);

            let _ = out_role.roles.push(role_id);

            if !is_weaker {
                out_role.priority = role.priority;
            }

            // name color can already be computer client-side from the roles
            // if !is_weaker {
            //     out_role.name_color = Some(role.name_color.clone());
            // }
        }

        let mut default = false;

        // super admin has the highest possible priority and perms
        if config.super_admins.contains(&account_id) {
            out_role.priority = i32::MAX;
            default = true;
        }

        out_role.is_staff = is_staff.unwrap_or(default);
        out_role.can_mute = can_mute.unwrap_or(default);
        out_role.can_kick = can_kick.unwrap_or(default);
        out_role.can_ban = can_ban.unwrap_or(default);
        out_role.can_set_password = can_set_password.unwrap_or(default);
        out_role.can_notice_everyone = can_notice_everyone.unwrap_or(default);
        out_role.can_edit_roles = can_edit_roles.unwrap_or(default);
        out_role.can_send_features = can_send_features.unwrap_or(default);
        out_role.can_rate_features = can_rate_features.unwrap_or(default);
        out_role.can_name_rooms = can_name_rooms.unwrap_or(default);

        // sort roles by priority descending
        out_role.roles.sort_unstable_by_key(|&id| {
            Reverse(self.get_role(id).map_or(i32::MIN, |r| r.priority))
        });

        out_role
    }

    pub fn compute_from_roles<'a>(
        &'a self,
        account_id: i32,
        iter: impl Iterator<Item = &'a str>,
    ) -> ComputedRole {
        self.compute_from_role_ids(
            account_id,
            iter.filter_map(|x| self.get_role_by_str_id(x).map(|(idx, _)| idx as u8)),
        )
    }

    pub fn compute_from_rolestr(&self, account_id: i32, rolestr: &str) -> ComputedRole {
        self.compute_from_roles(account_id, rolestr.split(',').filter(|x| !x.is_empty()))
    }

    pub fn compute_from_user(&self, user: &DbUser) -> ComputedRole {
        self.compute_from_rolestr(user.account_id, user.roles.as_deref().unwrap_or(""))
    }

    /// Converts a slice of role IDs into a comma-separated string of string IDs
    pub fn make_role_string(&self, roles: &[u8]) -> String {
        if roles.is_empty() {
            return String::new();
        }

        itertools::join(roles.iter().filter_map(|id| self.get_role(*id).map(|role| &role.id)), ",")
    }

    pub async fn get_all_users_with_role(&self, role_id: &str) -> DatabaseResult<Vec<DbUser>> {
        self.db.query_user_with_role(role_id).await
    }

    // Moderation utilities

    pub async fn admin_login(&self, account_id: i32, password: &str) -> DatabaseResult<bool> {
        // super admins can log in without a password
        let config = self.config();
        if config.super_admins.contains(&account_id) {
            return Ok(true);
        }

        let hash = self.db.get_admin_password_hash(account_id).await?;

        Ok(hash.map(|hash| pwhash::verify(password, &hash)).unwrap_or(false))
    }

    pub async fn admin_edit_roles(
        &self,
        issuer_id: i32,
        account_id: i32,
        new_roles: &[u8],
    ) -> Result<(), Error> {
        self.punishment_preconditions(issuer_id, account_id).await?;

        // disallow adding roles higher than your highest
        let highest_p = self.get_user_highest_priority(issuer_id).await?;

        debug!(
            "User {issuer_id} editing roles for {account_id}, new roles: {new_roles:?}, highest priority: {highest_p}"
        );

        if new_roles.iter().any(|id| self.get_role(*id).is_some_and(|r| r.priority > highest_p)) {
            return Err(Error::Permissions);
        }

        let rolediff = self.compute_role_diff(account_id, new_roles).await?;
        let updated = self.inner_set_roles(account_id, new_roles).await?;

        // log to db and discord
        if updated {
            self.perform_log(
                issuer_id,
                LogAction::EditRoles {
                    account_id,
                    rolediff: &rolediff,
                },
            )
            .await;
        }

        Ok(())
    }

    pub async fn system_set_roles(&self, account_id: i32, new_roles: &[u8]) -> Result<(), Error> {
        let updated = self.inner_set_roles(account_id, new_roles).await?;
        let rolestr = self.make_role_string(new_roles);

        if updated {
            self.perform_log(
                0,
                LogAction::SetRoles {
                    account_id,
                    new_roles: &rolestr,
                },
            )
            .await;
        }

        Ok(())
    }

    /// Sets roles, returns whether the roles were updated (not equal to previous roles). Does not log to db or discord.
    /// This will notify both the user and the game servers that the user's roles changed
    async fn inner_set_roles(&self, account_id: i32, new_roles: &[u8]) -> Result<bool, Error> {
        // construct the new role string
        let new_role_string = self.make_role_string(new_roles);

        // update the user
        let result = self.db.update_roles(account_id, &new_role_string).await?;
        if !result.found {
            return Err(Error::NotFound);
        }

        // if anything actually changed, notify about the change
        if result.updated {
            let new_role = self.compute_from_role_ids(account_id, new_roles.iter().cloned());

            let server = self.server();
            if let Err(e) =
                server.handler().notify_user_data_changed_with_roles(account_id, new_role).await
            {
                warn!("Failed to notify user data change for {account_id}: {e}");
            };
        }

        Ok(result.updated)
    }

    pub async fn system_clear_linked_roles(&self, account_id: i32) -> Result<(), Error> {
        let user = self.get_user(account_id).await?.ok_or(Error::NotFound)?;
        let role = self.compute_from_user(&user);
        let mut role_ids = role.roles.clone();

        // keep roles that do not have discord_id set, also remove invalid roles
        role_ids.retain(|id| self.roles.get(*id as usize).is_some_and(|r| r.discord_id == 0));

        self.system_set_roles(account_id, &role_ids).await
    }

    async fn compute_role_diff(&self, account_id: i32, new_roles: &[u8]) -> DatabaseResult<String> {
        // get the previous roles to compute the diff
        let prev_roles = match self.get_user(account_id).await? {
            Some(user) => user.roles.unwrap_or_default(),
            None => String::new(),
        };

        let prev_roles = self.role_str_to_ids(&prev_roles);

        let prev_set: HashSet<u8> = prev_roles.iter().copied().collect();
        let new_set: HashSet<u8> = new_roles.iter().copied().collect();
        let mut rolediff = String::new();

        for role in new_set.difference(&prev_set) {
            if let Some(role) = self.get_role(*role) {
                write!(rolediff, "+{},", role.id).unwrap();
            } else {
                warn!("Unknown role ID: {role}");
            }
        }

        for role in prev_set.difference(&new_set) {
            if let Some(role) = self.get_role(*role) {
                write!(rolediff, "-{},", role.id).unwrap();
            } else {
                warn!("Unknown role ID: {role}");
            }
        }

        // remove the last comma if it exists
        if rolediff.ends_with(',') {
            rolediff.pop();
        }

        Ok(rolediff)
    }

    pub async fn admin_set_password(
        &self,
        issuer_id: i32,
        account_id: i32,
        password: &str,
    ) -> DatabaseResult<()> {
        self.db.set_admin_password_hash(account_id, &pwhash::hash(password)).await?;
        self.perform_log(issuer_id, LogAction::EditPassword { account_id }).await;

        Ok(())
    }

    pub async fn admin_update_user(
        &self,
        account_id: i32,
        username: &str,
        cube: i16,
        color1: u16,
        color2: u16,
        glow_color: u16,
    ) -> DatabaseResult<()> {
        self.db.update_user(account_id, username, cube, color1, color2, glow_color).await
    }

    pub async fn admin_set_whitelisted(
        &self,
        _issuer_id: i32,
        account_id: i32,
        whitelisted: bool,
    ) -> DatabaseResult<()> {
        self.db.set_whitelisted(account_id, whitelisted).await
    }

    pub async fn fetch_moderators(&self) -> DatabaseResult<Vec<FetchedMod>> {
        let mut out = Vec::new();

        let mut users = self.db.fetch_all_with_roles().await?;

        users.retain(|user| {
            let role =
                self.compute_from_rolestr(user.account_id, user.roles.as_deref().unwrap_or(""));
            role.can_moderate()
        });

        for user in users {
            out.push(FetchedMod {
                account_id: user.account_id,
                username: user.username.unwrap_or_else(|| "Unknown".to_owned()),
                cube: user.cube,
                color1: user.color1,
                color2: user.color2,
                glow_color: user.glow_color,
            });
        }

        // sort by account id
        out.sort_by_key(|u| u.account_id);

        Ok(out)
    }

    async fn get_user_highest_priority(&self, account_id: i32) -> DatabaseResult<i32> {
        let config = self.config();
        if config.super_admins.contains(&account_id) {
            return Ok(i32::MAX);
        }

        let user = match self.get_user(account_id).await? {
            Some(u) => u,
            None => return Ok(0),
        };

        Ok(self.compute_from_user(&user).priority)
    }

    async fn punishment_preconditions(
        &self,
        issuer_id: i32,
        account_id: i32,
    ) -> Result<(), PunishUserError> {
        // Check that the user has ability to punish (meaning they have a higher role)

        if issuer_id == account_id {
            return Ok(());
        }

        // super admins can do anything
        let config = self.config();
        if config.super_admins.contains(&issuer_id) {
            return Ok(());
        }

        // compare roles, if the target doesn't exist then assume them as a regular user

        let issuer = self.get_user(issuer_id).await?;
        let target = self.get_user(account_id).await?;

        if issuer.is_none() {
            warn!("punishment failed: could not find the moderator in the database ({issuer_id})");
            return Err(PunishUserError::Permissions);
        }

        if target.is_none() {
            return Ok(());
        }

        let issuer = issuer.unwrap();
        let target = target.unwrap();

        if !self.has_stronger_role(&issuer, &target) {
            return Err(PunishUserError::Permissions);
        }

        Ok(())
    }

    /// Punishes the user in the database.
    /// Note: this does not refresh the punishment live, the user will continue playing on the server if currently connected.
    /// Use `ConnectionHandler::do_punish_user` for live punishing.
    pub async fn admin_punish_user(
        &self,
        issuer_id: i32,
        account_id: i32,
        reason: &str,
        expires_at: i64,
        r#type: UserPunishmentType,
    ) -> Result<(), PunishUserError> {
        self.punishment_preconditions(issuer_id, account_id).await?;

        let exp = NonZeroI64::new(expires_at);
        match self.db.punish_user(issuer_id, account_id, r#type, reason, exp).await? {
            Some(edit) => {
                self.perform_log(
                    issuer_id,
                    self.log_for_punish(account_id, reason, expires_at, r#type, edit),
                )
                .await;
            }

            None => {
                warn!("failed to ban user, did not find the target in the database ({account_id})");
                return Err(PunishUserError::NotFound);
            }
        }

        Ok(())
    }

    pub async fn admin_unpunish_user(
        &self,
        issuer_id: i32,
        account_id: i32,
        r#type: UserPunishmentType,
    ) -> Result<(), PunishUserError> {
        let did_unpunish = self.db.unpunish_user(account_id, r#type).await?;
        if !did_unpunish {
            return Err(PunishUserError::NotPunished);
        }

        self.perform_log(issuer_id, self.log_for_unpunish(account_id, r#type)).await;

        Ok(())
    }

    pub async fn admin_fetch_logs(
        &self,
        issuer: i32,
        target: i32,
        r#type: &str,
        before: i64,
        after: i64,
        page: u64,
        page_size: u64,
    ) -> DatabaseResult<(Vec<AuditLogModel>, Vec<ClientAccountData>)> {
        let logs =
            self.db.fetch_logs(issuer, target, r#type, before, after, page, page_size).await?;

        // build the account data vec, so that the user knows which account ids correspond to which person
        let mut datas: Vec<ClientAccountData> = Vec::new();

        let mut push_user = async |account_id: i32| -> Result<(), DatabaseError> {
            if !datas.iter().any(|c| c.account_id == account_id)
                && let Some(user) = self.get_user(account_id).await?
            {
                datas.push(ClientAccountData {
                    account_id,
                    user_id: 0,
                    username: user
                        .username
                        .and_then(|x| x.as_str().try_into().ok())
                        .unwrap_or_default(),
                });
            }

            Ok(())
        };

        for model in logs.iter() {
            push_user(model.account_id as i32).await?;

            if let Some(target_id) = model.target_account_id {
                push_user(target_id as i32).await?;
            }
        }

        Ok((logs, datas))
    }

    #[cfg(feature = "discord")]
    pub async fn check_actions_over_period_discord(
        &self,
        discord_id: u64,
        period: Option<Duration>,
    ) -> Result<ActionsBreakdown, Error> {
        let account_id = match self.get_linked_discord_inverse(discord_id).await? {
            Some(user) => user.account_id,
            None => return Ok(ActionsBreakdown::default()),
        };

        Ok(self.db.check_actions_over_period(account_id, period).await?)
    }

    pub async fn update_keep_when_unlinked(
        &self,
        account_id: i32,
        keep: bool,
    ) -> DatabaseResult<()> {
        self.db.update_keep_when_unlinked(account_id, keep).await
    }

    pub async fn get_punishment(&self, pun_id: i64) -> DatabaseResult<Option<UserPunishment>> {
        self.db.get_punishment(pun_id).await
    }

    pub async fn log_kick(&self, issuer_id: i32, account_id: i32, username: &str, reason: &str) {
        self.perform_log(issuer_id, LogAction::Kick { account_id, username, reason }).await
    }

    pub async fn log_notice(&self, issuer_id: i32, account_id: i32, message: &str) {
        self.perform_log(issuer_id, LogAction::Notice { account_id, message }).await
    }

    pub async fn log_notice_group(&self, issuer_id: i32, message: &str, count: u32) {
        self.perform_log(issuer_id, LogAction::NoticeGroup { message, count }).await
    }

    pub async fn log_notice_everyone(&self, issuer_id: i32, message: &str, count: u32) {
        self.perform_log(issuer_id, LogAction::NoticeEveryone { message, count }).await
    }

    pub async fn log_notice_reply(
        &self,
        issuer_id: i32,
        issuer_name: &str,
        account_id: i32,
        message: &str,
    ) {
        self.perform_log(
            issuer_id,
            LogAction::NoticeReply {
                username: issuer_name,
                reply_to: account_id,
                message,
            },
        )
        .await
    }

    fn log_for_punish<'a>(
        &self,
        account_id: i32,
        reason: &'a str,
        expires_at: i64,
        r#type: UserPunishmentType,
        edit: bool,
    ) -> LogAction<'a> {
        if edit {
            match r#type {
                UserPunishmentType::Ban => LogAction::EditBan { account_id, reason, expires_at },
                UserPunishmentType::Mute => LogAction::EditMute { account_id, reason, expires_at },
                UserPunishmentType::RoomBan => {
                    LogAction::EditRoomBan { account_id, reason, expires_at }
                }
            }
        } else {
            match r#type {
                UserPunishmentType::Ban => LogAction::Ban { account_id, reason, expires_at },
                UserPunishmentType::Mute => LogAction::Mute { account_id, reason, expires_at },
                UserPunishmentType::RoomBan => {
                    LogAction::RoomBan { account_id, reason, expires_at }
                }
            }
        }
    }

    fn log_for_unpunish<'a>(&self, account_id: i32, r#type: UserPunishmentType) -> LogAction<'a> {
        match r#type {
            UserPunishmentType::Ban => LogAction::Unban { account_id },
            UserPunishmentType::Mute => LogAction::Unmute { account_id },
            UserPunishmentType::RoomBan => LogAction::RoomUnban { account_id },
        }
    }

    async fn perform_log(&self, issuer_id: i32, log: LogAction<'_>) {
        if let Err(e) = self.db.log_action(issuer_id, log).await {
            warn!("Failed to log punishment in database: {e}");
        }

        #[cfg(feature = "discord")]
        {
            let config = self.config();
            if let Some(d) = &self.discord
                && config.mod_log_channel != 0
            {
                match self.convert_to_discord_log(log, issuer_id).await {
                    Ok(msg) => {
                        if msg.content.is_some() || !msg.embeds.is_empty() {
                            d.send_message(config.mod_log_channel, msg);
                        }
                    }

                    Err(e) => {
                        warn!("Failed to convert log to discord message: {e}");
                    }
                }
            }
        }
    }

    #[cfg(feature = "discord")]
    async fn convert_to_discord_log(
        &self,
        log: LogAction<'_>,
        issuer_id: i32,
    ) -> anyhow::Result<DiscordMessage<'_>> {
        let mut msg = DiscordMessage::new();

        let issuer = self.get_user(issuer_id).await?;

        let target = if log.account_id() != 0 {
            self.get_user(log.account_id()).await?
        } else {
            None
        };

        let mut issuer_name =
            issuer.as_ref().and_then(|u| u.username.as_deref()).unwrap_or("Unknown");
        let target_name = target.as_ref().and_then(|u| u.username.as_deref()).unwrap_or("Unknown");

        if issuer_name == "Unknown" {
            // try to extract the name from the log if possible
            match log {
                LogAction::Kick { username, .. } => {
                    issuer_name = username;
                }

                LogAction::NoticeReply { username, .. } => {
                    issuer_name = username;
                }

                _ => {}
            }
        }

        let issuer_combo = format!("{} ({})", issuer_name, issuer_id);
        let target_combo = format!("{} ({})", target_name, log.account_id());

        match log {
            // Notice to everyone or group
            LogAction::NoticeEveryone { message, count }
            | LogAction::NoticeGroup { message, count } => {
                msg = msg.add_embed(
                    CreateEmbed::new()
                        .title(format!("Notice to {} people", count))
                        .color(hex_color_to_decimal("#4dace8"))
                        .description(message)
                        .field("Performed by", issuer_combo, true),
                )
            }

            // Notice to user
            LogAction::Notice { message, .. } => {
                msg = msg.add_embed(
                    CreateEmbed::new()
                        .title(format!("Notice to {}", target_combo))
                        .color(hex_color_to_decimal("#4dace8"))
                        .description(message)
                        .field("Performed by", issuer_combo, true),
                )
            }

            LogAction::NoticeReply { message, username, .. } => {
                msg = msg.add_embed(
                    CreateEmbed::new()
                        .title(format!("Notice reply from {}", username))
                        .color(hex_color_to_decimal("#55d9ed"))
                        .description(message)
                        .field("Sent to", target_combo, true),
                )
            }

            LogAction::Kick { reason, .. } => {
                msg = msg.add_embed(
                    CreateEmbed::new()
                        .title("User kicked")
                        .color(hex_color_to_decimal("#e8d34d"))
                        .description(reason)
                        .author(CreateEmbedAuthor::new(target_combo))
                        .field("Performed by", issuer_combo, true),
                )
            }

            LogAction::Ban { reason, expires_at, .. }
            | LogAction::Mute { reason, expires_at, .. }
            | LogAction::RoomBan { reason, expires_at, .. }
            | LogAction::EditBan { reason, expires_at, .. }
            | LogAction::EditMute { reason, expires_at, .. }
            | LogAction::EditRoomBan { reason, expires_at, .. } => {
                let (title, color) = match log {
                    LogAction::Ban { .. } => ("User banned", "#de3023"),
                    LogAction::Mute { .. } => ("User muted", "#ded823"),
                    LogAction::RoomBan { .. } => ("User room banned", "#d2a126"),
                    LogAction::EditBan { .. } => ("User ban changed", "#de7a23"),
                    LogAction::EditMute { .. } => ("User mute changed", "#de7a23"),
                    LogAction::EditRoomBan { .. } => ("User room ban changed", "#de7a23"),
                    _ => unreachable!(),
                };

                msg = msg.add_embed(
                    CreateEmbed::new()
                        .title(title)
                        .color(hex_color_to_decimal(color))
                        .description(if reason.is_empty() { "No reason provided" } else { reason })
                        .author(CreateEmbedAuthor::new(target_combo))
                        .field("Performed by", issuer_combo, true)
                        .field("Expires", format_expiry(expires_at), true),
                )
            }

            LogAction::Unban { .. } | LogAction::Unmute { .. } | LogAction::RoomUnban { .. } => {
                let (title, color) = match log {
                    LogAction::Unban { .. } => ("User unbanned", "#31bd31"),
                    LogAction::Unmute { .. } => ("User unmuted", "#79bd31"),
                    LogAction::RoomUnban { .. } => ("User room unbanned", "#388e3c"),
                    _ => unreachable!(),
                };

                msg = msg.add_embed(
                    CreateEmbed::new()
                        .title(title)
                        .color(hex_color_to_decimal(color))
                        .author(CreateEmbedAuthor::new(target_combo))
                        .field("Performed by", issuer_combo, true),
                )
            }

            LogAction::EditRoles { rolediff, .. } => {
                let mut added = Vec::new();
                let mut removed = Vec::new();

                for part in rolediff.split(',') {
                    if let Some(part) = part.strip_prefix('+') {
                        added.push(part);
                    } else if let Some(part) = part.strip_prefix('-') {
                        removed.push(part);
                    }
                }

                msg = msg.add_embed(
                    CreateEmbed::new()
                        .title("Role change")
                        .color(hex_color_to_decimal("#8b4de8"))
                        .author(CreateEmbedAuthor::new(target_combo))
                        .field("Performed by", issuer_combo, true)
                        .field("Added roles", itertools::join(added.iter(), ", "), true)
                        .field("Removed roles", itertools::join(removed.iter(), ", "), true),
                )
            }

            LogAction::SetRoles { .. } => {
                // too noisy
            }

            LogAction::EditPassword { .. } => {
                // not logged
            }
        }

        Ok(msg)
    }

    fn has_stronger_role(&self, issuer: &DbUser, target: &DbUser) -> bool {
        let issuer_role = self.compute_from_user(issuer);
        let target_role = self.compute_from_user(target);

        issuer_role.priority > target_role.priority
    }

    #[cfg(feature = "discord")]
    pub fn get_role_by_discord_id(&self, id: u64) -> Option<&Role> {
        self.get_role(self.get_role_id_by_discord_id(id)?)
    }

    #[cfg(feature = "discord")]
    pub fn get_role_id_by_discord_id(&self, id: u64) -> Option<u8> {
        self.discord_role_map.get(&id).copied()
    }

    pub fn is_level_blacklisted(&self, level_id: i32) -> bool {
        self.blacklisted_levels.load().contains(&level_id)
    }

    pub fn is_author_blacklisted(&self, author_id: i32) -> bool {
        self.blacklisted_authors.load().contains(&author_id)
    }

    pub async fn refresh_blacklist_cache(&self) -> DatabaseResult<()> {
        let levels = self.db.fetch_blacklisted_levels().await?.into_iter().collect();
        let authors = self.db.fetch_blacklisted_authors().await?.into_iter().collect();

        self.blacklisted_levels.store(Arc::new(levels));
        self.blacklisted_authors.store(Arc::new(authors));

        Ok(())
    }

    async fn record_player_count(&self, count: u32) -> DatabaseResult<()> {
        trace!("Recording player count: {count}");

        // only record to db once a minute, record to clickhouse more often
        let record_db = {
            let mut last_recoreded = self.last_recorded_player_count_db.lock();
            if last_recoreded.elapsed() > Duration::from_secs(60) {
                *last_recoreded = Instant::now();
                true
            } else {
                false
            }
        };

        #[cfg(feature = "analytics")]
        if let Some(analytics) = self.analytics.get() {
            analytics.log_event(AnalyticsEvent::PlayerCountLog(PlayerCountLog::new(count)));
        }

        if record_db {
            self.db.record_player_count(count).await?;
        }

        Ok(())
    }

    pub async fn get_player_counts_cached(
        &self,
        period: Duration,
    ) -> DatabaseResult<Vec<PlayerCountHistoryEntry>> {
        const MAX_POINTS: usize = 400;

        if let Some(entry) = self.player_counts_cache.get(&period).await {
            return Ok(entry);
        }

        let counts: Vec<PlayerCountHistoryEntry> = self
            .db
            .get_player_counts(period)
            .await?
            .into_iter()
            .map(|e| PlayerCountHistoryEntry {
                timestamp: e.timestamp,
                count: e.count as u32,
            })
            .collect();

        let counts = if counts.len() > MAX_POINTS {
            // if there are more than MAX_POINTS, we need to downsample the data by averaging it into MAX_POINTS buckets
            let bucket_size = (counts.len() as f64 / MAX_POINTS as f64).ceil() as usize;

            counts
                .chunks(bucket_size)
                .map(|chunk| {
                    let sum: u64 = chunk.iter().map(|e| e.count as u64).sum();
                    let avg = (sum / chunk.len() as u64) as u32;

                    PlayerCountHistoryEntry {
                        timestamp: chunk[chunk.len() / 2].timestamp,
                        count: avg,
                    }
                })
                .collect()
        } else {
            counts
        };

        self.player_counts_cache.insert(period, counts.clone()).await;

        Ok(counts)
    }

    #[allow(unused)]
    fn server(&self) -> ServerHandle<ConnectionHandler> {
        self.server
            .get()
            .expect("server handle not set")
            .upgrade()
            .expect("server handle was dropped")
    }
}

impl ServerModule for UsersModule {
    async fn new(config: Arc<Config>, handler: &ConnectionHandler) -> ModuleInitResult<Self> {
        let db = UsersDb::new(&config.database_url, config.database_pool_size).await?;

        db.run_migrations().await?;
        db.truncate_unimportant_logs(Duration::from_days(180)).await?;

        let mut roles = Vec::new();
        for role in config.roles.iter() {
            roles.push(role.clone());
        }

        // sort roles by priority descending
        roles.sort_by_key(|role| Reverse(role.priority));

        #[cfg(feature = "discord")]
        let discord = handler.opt_module_owned::<DiscordModule>();

        #[cfg(feature = "discord")]
        let discord_role_map = {
            let mut map = HashMap::new();

            for (id, role) in roles.iter().enumerate() {
                if role.discord_id != 0 {
                    map.insert(role.discord_id, id as u8);
                }
            }

            map
        };

        #[cfg(feature = "discord")]
        let discord_resolver = {
            let auth = handler.module::<AuthModule>();
            auth.argon_client().cloned().map(DiscordResolver::new)
        };

        let _ = handler;

        // load blacklisted levels and authors
        let levels = db.fetch_blacklisted_levels().await?.into_iter().collect();
        let authors = db.fetch_blacklisted_authors().await?.into_iter().collect();

        #[cfg(feature = "web")]
        {
            use tower_http::cors::{Any, CorsLayer};

            let web = handler.module::<WebModule>();
            web.add_route(
                "/players",
                axum::routing::get(player_count_handler)
                    .layer(CorsLayer::new().allow_methods(Any).allow_origin(Any)),
            )
            .await;

            web.add_route("/players/{id}", axum::routing::get(get_user_handler)).await;
        }

        let player_counts_cache =
            Cache::builder().expire_after(PlayerCountCacheExpiry).max_capacity(16).build();

        let whitelisted_name_cache = Cache::builder()
            .max_capacity(1024)
            .time_to_idle(Duration::from_hours(1))
            .time_to_live(Duration::from_days(1))
            .build();

        Ok(Self {
            db,
            server: OnceLock::new(),
            roles,
            config: ArcSwap::new(config.clone()),
            gd_client: GDApiClient::new(handler.http_client()),
            #[cfg(feature = "discord")]
            discord,
            #[cfg(feature = "discord")]
            discord_role_map,
            #[cfg(feature = "discord")]
            discord_resolver,
            blacklisted_authors: ArcSwap::new(Arc::new(authors)),
            blacklisted_levels: ArcSwap::new(Arc::new(levels)),
            player_counts_cache,
            whitelisted_name_cache,
            #[cfg(feature = "analytics")]
            analytics: OnceLock::new(),
            last_recorded_player_count_db: Mutex::new(Instant::now()),
        })
    }

    fn on_launch(&self, server: &ServerHandle<ConnectionHandler>) {
        let _ = self.server.set(server.downgrade());

        #[cfg(feature = "analytics")]
        if let Some(analytics) = server.handler().opt_module_owned::<AnalyticsModule>() {
            let _ = self.analytics.set(analytics);
        }

        server.schedule(Duration::from_hours(12), async move |server| {
            if let Err(e) = server.handler().module::<Self>().refresh_blacklist_cache().await {
                error!("Failed to refresh blacklist cache: {e}");
            }
        });

        if self.config().record_player_counts {
            server.schedule(Duration::from_secs(15), async move |server| {
                let me = server.handler().module::<Self>();
                if let Err(e) = me.record_player_count(server.handler().client_count() as u32).await
                {
                    error!("Failed to record player count: {e}");
                }
            });

            server.schedule(Duration::from_hours(1), async move |server| {
                let me = server.handler().module::<Self>();
                let secs =
                    Duration::from_days(me.config().player_count_retention_days as u64).as_secs();
                if let Err(e) = me.db.delete_old_player_counts(secs).await {
                    error!("Failed to delete old player counts: {e}");
                }
            });
        }
    }

    fn reload(&self, _server: &ServerHandle<ConnectionHandler>, config: Arc<Config>) {
        self.config.store(config);
    }

    fn id() -> &'static str {
        "users"
    }

    fn name() -> &'static str {
        "User management"
    }
}

impl ConfigurableModule for UsersModule {
    type Config = Config;
}

#[cfg(feature = "discord")]
fn format_expiry(expires_at: i64) -> String {
    if expires_at == 0 {
        "Never".to_string()
    } else {
        format!("<t:{0}:f> (<t:{0}:R>)", expires_at)
    }
}

#[derive(serde::Serialize, Clone)]
pub struct PlayerCountHistoryEntry {
    pub timestamp: i64,
    pub count: u32,
}

#[cfg(feature = "web")]
#[derive(Debug, serde::Deserialize)]
struct PlayerCountQuery {
    pub period: String,
}

#[cfg(feature = "web")]
async fn player_count_handler(
    Query(query): Query<PlayerCountQuery>,
    State(state): State<Arc<WebState>>,
) -> impl IntoResponse {
    let server = state.server();
    let users = server.handler().module::<UsersModule>();
    let period = match &*query.period {
        "hour" => Duration::from_hours(1),
        "halfday" => Duration::from_hours(12),
        "day" => Duration::from_days(1),
        "week" => Duration::from_days(7),
        _ => Duration::from_hours(24),
    };

    match users.get_player_counts_cached(period).await {
        Ok(counts) => {
            (StatusCode::OK, serde_json::to_string(&counts).unwrap_or_else(|_| "[]".to_string()))
        }

        Err(e) => {
            warn!("Failed to get player counts: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "".to_owned())
        }
    }
}

#[derive(serde::Serialize, Clone)]
pub struct GetUserResponse {
    pub account_id: i32,
    pub username: String,
    pub roles: Vec<String>,
}

#[cfg(feature = "web")]
async fn get_user_handler(
    Path(id): Path<i32>,
    State(state): State<Arc<WebState>>,
) -> impl IntoResponse {
    let server = state.server();
    let users = server.handler().module::<UsersModule>();

    match users.get_user(id).await {
        Ok(Some(u)) => {
            let roles = u
                .roles
                .as_deref()
                .unwrap_or_default()
                .split(",")
                .filter(|x| !x.is_empty())
                .map(|x| x.to_owned())
                .collect::<Vec<_>>();

            let resp = GetUserResponse {
                account_id: u.account_id,
                username: u.username().to_owned(),
                roles,
            };
            (StatusCode::OK, serde_json::to_string(&resp).unwrap())
        }

        Ok(None) => (StatusCode::NOT_FOUND, "User not found".to_owned()),

        Err(e) => {
            error!("/players/{id} failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Unexpected database error".to_owned())
        }
    }
}

struct PlayerCountCacheExpiry;

impl<V> moka::policy::Expiry<Duration, V> for PlayerCountCacheExpiry {
    fn expire_after_create(
        &self,
        period: &Duration,
        _value: &V,
        _created_at: Instant,
    ) -> Option<Duration> {
        if *period <= Duration::from_hours(1) {
            Some(Duration::from_mins(3))
        } else if *period <= Duration::from_days(1) {
            Some(Duration::from_mins(15))
        } else {
            Some(Duration::from_mins(30))
        }
    }
}
