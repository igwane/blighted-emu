// SPDX-License-Identifier: AGPL-3.0-or-later
//! PostgreSQL migrations and records (M2 spec sections 5.1 and 7).
//!
//! The global database holds accounts, logins, launcher sessions, the global character name
//! table, the stats and leaderboards, and the analytics stream. Each world has its own database
//! with its characters and their saved positions, items, quests and progression, and its
//! trading post. Migrations run
//! only through `edge-http migrate`; the server checks the schema version at start.

mod account;
mod account_delete;
mod account_totp;
mod admin;
mod analytics;
mod arena;
mod character;
mod character_save;
mod community_goals;
mod conflicts;
mod connect;
mod consumable_cooldowns;
mod contact;
pub mod database_admin;
mod control_points;
mod economy_check;
mod entitlements;
mod entity;
mod error;
mod faction;
mod gather_nodes;
mod invasions;
mod items;
mod log_out_state;
mod login_ban;
mod loot_tracker;
mod market_admin;
mod meta_achievements;
mod migrate;
mod mounts;
mod music;
mod notifications;
mod player_raids;
mod position;
mod privacy;
mod progression;
mod quests;
mod recipe_cooldowns;
mod rested;
mod seasons;
mod session;
mod social;
mod social_graph;
mod staff;
mod staff_world;
mod stats;
mod status_effects;
mod territory;
mod town_projects;
mod trading_post;
mod travel;
mod wars;
mod world_audit;
mod world_clock;
mod world_map;

#[cfg(any(test, feature = "test-util"))]
pub mod test_db;

pub use account::{
    DiscordLogin, account_by_discord, account_by_id, account_by_login_name,
    create_password_account, discord_account, discord_login, link_discord_login, password_login,
    set_banned,
};
pub use account_delete::{
    RemovedFromWorld, WORLD_ACCOUNT_TABLES, delete_account_from_global, delete_account_from_world,
};
pub use account_totp::{
    AccountTotp, account_totp, begin_totp, clear_totp, confirm_totp, recovery_codes_left,
    use_recovery_code, use_totp_step,
};
pub use admin::{
    AdminRank, AuditEntry, AuditRow, RankRow, admin_rank, admin_ranks, audit_rows, insert_audit,
    remove_admin_rank, set_admin_rank,
};
pub use analytics::{AnalyticsRecord, delete_old_analytics_events, insert_analytics_events};
pub use arena::{DUNGEON_ID_LEN, SavedArena, SavedStay};
pub use character::{
    CHANGED_LOOK_KEY, character_by_id, character_name_taken, characters_for_account,
    delete_character, insert_character, release_character_name, reserve_character_name,
    save_changed_look, save_published_look,
};
pub use character_save::CharacterSave;
pub use community_goals::SavedCommunityGoal;
pub use conflicts::{
    Declaration, LotteryDraw, LotteryEntry, TerritoryConflict, WAR_DEC_THRESHOLD_POINTS,
    WAR_DECLARATION_COST, WarRefusal, WarRequest, add_influence, advance_conflicts,
    declare_in_lottery, territory_conflicts, war_cost,
};
pub use connect::{DatabaseConfig, GlobalDatabase, connect, connect_lazy, connect_options};
pub use consumable_cooldowns::SavedConsumableCooldown;
pub use contact::{
    AccountContact, SEALED_CONTACTS_MIGRATION, Sealed, account_contact, migrate_global,
    record_login_address,
};
pub use control_points::{
    ControlPoint, FIRST_TOWER_POINT, FORT_EXPERIENCE_BONUS_PERCENT, FORT_LOCK_MS, FORT_POINTS,
    RACE_WINDOW_MS, TOWER_BONUS_PERCENT, TOWER_INFLUENCE_POINTS, TOWERS_PER_TERRITORY,
    control_points, in_race_window, is_tower, store_control_point, with_bonus,
};
pub use economy_check::{
    ChangeKind, EconomyChange, EconomyDay, EconomyTotals, JumpRule, ReasonJump, check_economy_day,
    insert_economy_changes,
};
pub use entitlements::{
    AccountConsumable, AccountEntitlement, Purchase, Wallet, account_consumables,
    account_entitlements, buy_consumable, buy_entitlement, give_marks, use_consumable, wallet,
};
pub use entity::{MAX_ENTITY_NUMBER, next_entity_number};
pub use error::DbError;
pub use faction::SavedFaction;
pub use gather_nodes::{NODE_ID_LEN, SavedGatherNode, level_gather_nodes, save_gather_node};
pub use invasions::{
    DARKNESS_INVASION_LEVEL, DarknessRow, DarknessStep, InvasionScheduled, TerritoryDarkness,
    TerritoryUpgrade, UPGRADE_TIER_MAX, apply_darkness, darkness_rows, fill_invasion_roster,
    lose_invasion, schedule_invasion, set_darkness, set_territory_upgrade, territory_darkness,
    territory_upgrades,
};
pub use items::{
    AccountSkins, SavedInventory, SavedItem, SavedItemRolls, SavedLoadout, SavedPlace,
    SavedStoredItem, character_inventory, character_items, collect_account_skins,
    save_character_items,
};
pub use log_out_state::{
    ENDLESS_COOLDOWN_END_US, SavedAbilityCooldown, SavedLogOutState, SavedVitals,
};
pub use login_ban::{
    BanKey, BanKind, LoginBanRow, account_login_refused, add_login_ban, login_ban_hit, login_bans,
    remove_login_ban,
};
pub use loot_tracker::SavedTrackedLoot;
pub use meta_achievements::SavedSlot;
pub use migrate::{GLOBAL_MIGRATOR, WORLD_MIGRATOR, check_schema};
pub use mounts::{DYE_LEN, SavedMount, SavedMounts};
pub use music::SavedMusic;
pub use notifications::SavedNotifications;
pub use player_raids::{PlayerRaidRecord, delete_player_raid, load_player_raids, save_player_raid};
pub use position::{
    SaveOutcome, SavedCharacter, SavedPosition, character_position, save_character_position,
    saved_characters,
};
pub use privacy::{
    AccountPrivacySetting, PRIVACY_EVERYONE, PRIVACY_FRIEND_REQUESTS, PRIVACY_FRIENDS,
    PRIVACY_NO_ONE, PRIVACY_ONLINE_STATUS, PRIVACY_ONLY_ME, PRIVACY_PRIVATE_CHAT,
    PRIVACY_PUBLIC_CHAT, PRIVACY_VOICE, PrivacySetting, privacy_changes_since, privacy_settings,
    set_privacy_settings,
};
pub use progression::{
    SavedLootLimit, SavedProgression, character_progression, save_character_progression,
};
pub use quests::{SavedQuests, character_quests, save_character_quests};
pub use recipe_cooldowns::SavedRecipeCooldown;
pub use rested::SavedRested;
pub use seasons::{
    SEASON_PASS_PROGRESSION, SavedAccountSeason, SavedCard, SavedSeason, account_season,
    save_account_season,
};
pub use session::{create_launcher_session, delete_launcher_session, launcher_session_account};
pub use social::{
    AccountTitle, StoredPlayer, clear_new_account_titles, earn_account_titles, stored_players,
};
pub use social_graph::{
    CREST_LEN, CROSSPLAY_LEN, CoinReturn, Company, CompanyInvite, CompanyListing, CompanyMember,
    ICON_LEN, LinkKind, PlayerReport, STREAMER_MODE_LEN, SocialCharacter, SocialGroup,
    SocialRecords, SocialSettings, TreasuryReason, WITHDRAWAL_WINDOW_MS, add_coin_return,
    add_company_invite, add_social_link, change_treasury, company_by_id, company_listings,
    create_company, delete_company, delete_group, display_names, insert_player_report, load_social,
    remove_coin_return, remove_company_invite, remove_company_member, remove_social_link,
    save_group, save_social_settings, set_company_member, update_company,
};
pub use sqlx::PgPool;
pub use staff::{
    AccountHold, AccountHolds, ReportReview, account_holds, ban_account_until, claim_rollback,
    close_report, release_rollback, report_reviews, rolled_back, set_account_hold,
};
pub use staff_world::{
    EconomyRow, PlayerReportRow, ReportQuery, ReportState, SavedTake, WorldAuditQuery,
    WorldAuditRow, economy_rows, economy_rows_by_id, player_report, player_reports,
    take_saved_goods, world_audit_row, world_audit_rows,
};
pub use stats::{
    BoardEntry, BoardOrder, BoardPage, GLOBAL_ENTITY, StatMerge, StatUpdate, StatValue, StatValues,
    leaderboard_entries, leaderboard_page, stat_values, submit_stats,
};
pub use status_effects::SavedStatusEffect;
pub use territory::{
    TerritoryOwner, UPKEEP_INTERVAL_MS, UPKEEP_PAYABLE_BEFORE_MS, clear_territory_owner,
    set_territory_owner, territory_claim_counts, territory_owners,
};
pub use town_projects::{
    LifestyleBuff, PROJECT_ACTIVE, PROJECT_BLOCKING, PROJECT_CANCELLED, PROJECT_COMPLETED,
    PROJECT_EXPIRED, ProjectBuff, ProjectProgress, ProjectRefusal, ProjectStart, ProjectStarted,
    TownProject, add_project_points, advance_town_projects, cancel_town_project, lifestyle_buffs,
    start_town_project, town_projects,
};
pub use market_admin::{market_admin_status, market_item_summary, market_player_choices, market_merchant_is_locked, provision_market_merchant};
pub use trading_post::AUDIT_TRADE as ECONOMY_KIND_PLAYER_TRADE;
pub use trading_post::{
    CharacterOrders, Completed, Delivery, DeliveryNotice, MAX_COUNTED_MATCHES, NewOrder, Order,
    OrderEnd, OrderItem, OrderKind, OrderPage, OrderRefusal, OrderSearch, OrderStatus,
    ShopPurchase, TakenDelivery, TradeSide, cancel_order, character_orders, claim_shop_purchase,
    complete_order, expire_orders, orders_by_id, owe_deliveries, post_order, record_trade,
    release_shop_purchase, return_deliveries, search_orders, shop_purchases_of, take_deliveries,
    tax_of,
};
pub use travel::{
    PLOT_ID_LEN, SavedCamp, SavedHome, SavedHomeRecord, SavedHousingItem, SavedTravel,
};
pub use uuid::Uuid;
pub use wars::{
    Declared, INVASION_LENGTH_MS, NO_ATTACKER, RosterSeat, SeatChange, TerritoryWar, WAR_LENGTH_MS,
    WAR_RESULT_SHOWN_MS, WarSignup, cancel_war, change_roster, declare_war, leave_war, resolve_war,
    sign_up_for_war, territory_wars,
};
pub use world_audit::{WorldAuditEntry, WorldAuditKind, insert_world_audit};
pub use world_clock::{set_world_clock, world_clock_start};
pub use world_map::{WorldMapPoint, store_world_map_points, world_map_points};

/// What Discord says about a user at one login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordProfile {
    /// Discord user id (snowflake text).
    pub user_id: String,
    /// Unique Discord username.
    pub username: String,
    /// Global display name, or the username when none is set.
    pub display_name: String,
    /// Email of the Discord account; `None` when Discord has none.
    pub email: Option<String>,
    /// Discord has verified the email.
    pub email_verified: bool,
    /// The user's role ids in the Discord server that logins need; empty without a server check.
    pub guild_role_ids: Vec<String>,
}

/// An account row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// Account id.
    pub id: Uuid,
    /// Name shown to other players and in logs.
    pub display_name: String,
    /// Unix time of creation, seconds.
    pub created_at_unix: i64,
    /// A banned account (for good, or until its temporary ban ends) cannot log in or play.
    pub banned: bool,
}

/// A character row in one world database.
#[derive(Debug, Clone, PartialEq)]
pub struct Character {
    /// Character id.
    pub id: Uuid,
    /// Owning account id (global database).
    pub account_id: Uuid,
    /// Name as the player typed it.
    pub name: String,
    /// The client's create request body, stored as received.
    pub appearance: serde_json::Value,
    /// Unix time of creation, seconds.
    pub created_at_unix: i64,
    /// The level (zero-based) when it was last online; 0 before its first time in game.
    pub level: u32,
    /// The armor look the character select screen shows (migration 0032): per armor slot the
    /// CRC-32 of the appearance worn there, 0 for none; `None` before its first item save.
    pub published_look: Option<Vec<u32>>,
    /// Unix time it was last in the world, seconds: its newest position save; its creation
    /// before its first time in the world.
    pub last_played_unix: i64,
}

/// A character to insert.
#[derive(Debug, Clone, PartialEq)]
pub struct NewCharacter {
    /// New character id.
    pub id: Uuid,
    /// Owning account id.
    pub account_id: Uuid,
    /// Name as the player typed it.
    pub name: String,
    /// The client's create request body.
    pub appearance: serde_json::Value,
}
