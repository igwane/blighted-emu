// SPDX-License-Identifier: AGPL-3.0-or-later
//! Staff roles and actions (anti-cheat notes 2026-11-28, "Player reports" and "Staff roles and
//! actions"): the reports queue, the world audit log, and warn, mute, kick, jail, bans and the
//! rollback of coins and items.
//!
//! The roles are the admin ranks of the global table `admin_rank` under the names of the
//! notes: a moderator is a CSR, a game master a game master, an admin a head admin. A higher
//! role does all a lower one does ([`nw_db::AdminRank`] is ordered).
//!
//! The site reads the world rows (reports, world audit, economy audit) from the world database
//! of `[staff]`, configured like the global database of `[access]`. The public website never
//! reads them.
//!
//! The login bans (an address, an email, a Discord user), the contact data of an account and
//! the authenticator clear use the global database and the machine's contact key of `[staff]`
//! (the same key file as `[auth] contact_key_file` of `edge-http`): the database holds the
//! emails and addresses sealed, and only this site opens them for staff.

pub mod api;
pub(crate) mod live_settings;
pub(crate) mod events;
pub(crate) mod database;
pub(crate) mod market;

use std::collections::BTreeMap;

use nw_db::{
    AccountContact, AccountHold, AccountHolds, AdminRank, BanKey, DbError, Delivery,
    DeliveryNotice, EconomyRow, LoginBanRow, PgPool, PlayerReportRow, ReportQuery, ReportReview,
    ReportState, SaveOutcome, SavedCharacter, SavedItemRolls, SavedPosition, SavedTake,
    WorldAuditQuery, WorldAuditRow,
};
use nw_login::contact_keys::ContactKeys;
use serde::Serialize;
use uuid::Uuid;

/// The moderator role: chat and reports.
pub const MODERATOR: AdminRank = AdminRank::Csr;
/// The game master role: the world and its players.
pub const GAME_MASTER: AdminRank = AdminRank::GameMaster;
/// The admin role: everything.
pub const ADMIN: AdminRank = AdminRank::HeadAdmin;

/// The name of the role of `rank`, as the notes and the pages name it.
pub const fn role_name(rank: AdminRank) -> &'static str {
    match rank {
        AdminRank::Csr => "moderator",
        AdminRank::GameMaster => "game master",
        AdminRank::HeadAdmin => "admin",
    }
}

/// A staff action and the lowest role that may do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ActionRole {
    /// The action, as the audit log names it.
    pub action: &'static str,
    /// The lowest rank.
    pub rank: AdminRank,
}

/// Look at the reports queue and close reports.
pub const REPORTS: ActionRole = ActionRole {
    action: "staff_reports",
    rank: MODERATOR,
};
/// Send a warning to a player.
pub const WARN: ActionRole = ActionRole {
    action: "staff_warn",
    rank: MODERATOR,
};
/// Mute or unmute an account's chat.
pub const MUTE: ActionRole = ActionRole {
    action: "staff_mute",
    rank: MODERATOR,
};
/// Kick an account's players out of the game.
pub const KICK: ActionRole = ActionRole {
    action: "staff_kick",
    rank: MODERATOR,
};
/// Look at the world audit log and the economy rows of a character.
pub const WORLD_AUDIT: ActionRole = ActionRole {
    action: "staff_world_audit",
    rank: GAME_MASTER,
};
/// Jail or release an account's players.
pub const JAIL: ActionRole = ActionRole {
    action: "staff_jail",
    rank: GAME_MASTER,
};
/// Ban an account for some hours.
pub const TEMP_BAN: ActionRole = ActionRole {
    action: "staff_temp_ban",
    rank: GAME_MASTER,
};
/// Ban an account for good (the rank of the GM page's ban).
pub const PERM_BAN: ActionRole = ActionRole {
    action: "staff_perm_ban",
    rank: GAME_MASTER,
};
/// Roll back coins and items of a character from economy audit rows.
pub const ROLLBACK: ActionRole = ActionRole {
    action: "staff_rollback",
    rank: ADMIN,
};
/// List the world's characters, in the game or not, and move one that is not in the game to
/// another place (the rank of the GM page's teleport).
pub const MOVE_OFFLINE: ActionRole = ActionRole {
    action: "staff_move_offline",
    rank: GAME_MASTER,
};
/// List, add and remove login bans of an address, an email or a Discord user.
pub const LOGIN_BANS: ActionRole = ActionRole {
    action: "staff_login_bans",
    rank: GAME_MASTER,
};
/// Read the opened email and last address of an account (each read is audited).
pub const CONTACT: ActionRole = ActionRole {
    action: "staff_contact",
    rank: ADMIN,
};
/// Clear the authenticator of an account (a player who lost it and its recovery codes).
pub const CLEAR_TOTP: ActionRole = ActionRole {
    action: "staff_clear_totp",
    rank: ADMIN,
};
/// Read the world-wide trading post and virtual merchant snapshot.
pub const MARKET_READ: ActionRole = ActionRole {
    action: "staff_market_read",
    rank: GAME_MASTER,
};
/// Every staff action, for the page.
pub const ACTION_ROLES: [ActionRole; 14] = [
    REPORTS,
    WARN,
    MUTE,
    KICK,
    WORLD_AUDIT,
    JAIL,
    TEMP_BAN,
    PERM_BAN,
    ROLLBACK,
    MOVE_OFFLINE,
    LOGIN_BANS,
    CONTACT,
    CLEAR_TOTP,
    MARKET_READ,
];

/// A report with its staff state.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReportView {
    /// The report and its proof.
    pub report: PlayerReportRow,
    /// Its close, when staff closed it.
    pub review: Option<ReportReview>,
}

/// An economy row and whether staff rolled it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EconomyView {
    /// The row.
    pub row: EconomyRow,
    /// True when a rollback took it back.
    pub rolled_back: bool,
}

/// What a list of reports holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportFilter {
    /// Open, closed or every report.
    pub state: ReportStateFilter,
    /// Only this client reason value.
    pub reason: Option<u32>,
    /// Only reports of this character.
    pub reported: Option<Uuid>,
    /// Only reports older than this id.
    pub before_id: Option<i64>,
    /// Most rows.
    pub limit: i64,
}

/// The staff state a list of reports holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportStateFilter {
    /// Reports staff did not close.
    #[default]
    Open,
    /// Reports staff closed.
    Closed,
    /// Every report.
    All,
}

/// The change of a character's coins and items that a rollback makes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GoodsChange {
    /// Coins to take, hundredths.
    pub take_coins: u64,
    /// Items to take: id and count.
    pub take_items: Vec<(String, u32)>,
    /// Coins to give back, hundredths.
    pub give_coins: u64,
    /// Stacks to give back: id, count and the stack's own values (gear score, perks, look), as
    /// the rows hold them (world migration 0053).
    pub give_items: Vec<(String, u32, SavedItemRolls)>,
}

impl GoodsChange {
    /// True when the rollback changes nothing.
    pub fn is_empty(&self) -> bool {
        self.take_coins == 0
            && self.give_coins == 0
            && self.take_items.is_empty()
            && self.give_items.is_empty()
    }

    /// The deliveries that give the coins and items back to `character`.
    fn deliveries(&self, character: Uuid) -> Vec<Delivery> {
        let delivery = |coins, item| Delivery {
            character,
            order: None,
            notice: DeliveryNotice::None,
            coins,
            item,
            completed_count: 0,
            request: None,
            rolls: SavedItemRolls::default(),
        };
        (self.give_coins > 0)
            .then(|| delivery(self.give_coins, None))
            .into_iter()
            .chain(
                self.give_items
                    .iter()
                    .map(|(item, quantity, rolls)| Delivery {
                        rolls: rolls.clone(),
                        ..delivery(0, Some((item.clone(), *quantity)))
                    }),
            )
            .collect()
    }
}

/// Why economy rows cannot be rolled back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RollbackError {
    /// A row changed another character's goods and the character got nothing from it.
    #[error("row {0} is not a change of this character's coins or items")]
    OtherCharacter(i64),
    /// The sum of the rows is too large to move.
    #[error("the rows add up to more coins or items than one move holds")]
    TooLarge,
}

/// The change that rolls back `rows` for `character`. A row of the character itself is undone
/// (what it got is taken, what it lost is given back). A player trade row of the giving side
/// with the character as the other side is what the character got in that trade: it is taken.
/// The changes of a stack (an item with its own values) add up over the rows; the sign of the
/// sum says take or give. A stack given back keeps its values (a weapon its gear score and
/// perks); the takes add up by item.
///
/// # Errors
///
/// Returns [`RollbackError`] for a row that is no change of the character's goods, and for
/// sums out of range.
pub fn rollback_change(rows: &[EconomyRow], character: Uuid) -> Result<GoodsChange, RollbackError> {
    let mut coins: i64 = 0;
    let mut items: BTreeMap<(&str, &SavedItemRolls), i64> = BTreeMap::new();
    for row in rows {
        let sign: i64 = if row.character == character {
            -1
        } else if row.other == Some(character) && row.kind == nw_db::ECONOMY_KIND_PLAYER_TRADE {
            1
        } else {
            return Err(RollbackError::OtherCharacter(row.id));
        };
        coins = row
            .coins
            .checked_mul(sign)
            .and_then(|change| coins.checked_add(change))
            .ok_or(RollbackError::TooLarge)?;
        if let Some(item) = row.item.as_deref().filter(|_| row.quantity != 0) {
            let sum = items.entry((item, &row.rolls)).or_default();
            *sum = sum
                .checked_add(sign * i64::from(row.quantity))
                .ok_or(RollbackError::TooLarge)?;
        }
    }
    let count = |sum: i64| u32::try_from(sum.unsigned_abs()).map_err(|_| RollbackError::TooLarge);
    let mut change = GoodsChange::default();
    if coins < 0 {
        change.take_coins = coins.unsigned_abs();
    } else {
        change.give_coins = coins.unsigned_abs();
    }
    let mut takes: BTreeMap<&str, u32> = BTreeMap::new();
    for ((item, rolls), sum) in items {
        match sum.signum() {
            -1 => {
                let taken = takes.entry(item).or_default();
                *taken = taken
                    .checked_add(count(sum)?)
                    .ok_or(RollbackError::TooLarge)?;
            }
            1 => change
                .give_items
                .push((item.to_owned(), count(sum)?, rolls.clone())),
            _ => {}
        }
    }
    change.take_items = takes
        .into_iter()
        .map(|(item, count)| (item.to_owned(), count))
        .collect();
    Ok(change)
}

/// The staff pages of one world: its id, where its rows are and the machine's contact key.
#[derive(Debug, Clone)]
pub struct Staff {
    world: Uuid,
    store: StaffStore,
    contact_keys: ContactKeys,
}

impl Staff {
    /// The staff pages of world `world` with the rows of `store`; `contact_keys` opens the
    /// sealed contact data.
    pub fn new(world: Uuid, store: StaffStore, contact_keys: ContactKeys) -> Self {
        Self {
            world,
            store,
            contact_keys,
        }
    }

    /// The machine's contact key.
    pub fn contact_keys(&self) -> &ContactKeys {
        &self.contact_keys
    }
}

/// Where the staff pages read and write: the global and the world database, or memory in
/// tests.
#[derive(Debug, Clone)]
pub enum StaffStore {
    /// The databases.
    Postgres {
        /// The global database: bans, holds, closed reports, rolled back rows.
        global: PgPool,
        /// The world database: reports, world audit, economy audit, saved characters.
        world: PgPool,
    },
    /// Memory, for tests.
    #[cfg(test)]
    Memory(std::sync::Arc<std::sync::Mutex<memory::MemoryStaff>>),
}

impl Staff {
    /// A read-only snapshot of the trading post of this staff world's database.
    ///
    /// # Errors
    ///
    /// Returns a database error if the snapshot cannot be read.
    pub async fn market_status(&self) -> Result<serde_json::Value, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => nw_db::market_admin_status(world).await,
            #[cfg(test)]
            StaffStore::Memory(_) => Ok(serde_json::json!({
                "totals": { "open_orders": 0, "sell_units": 0, "buy_units": 0, "buy_value_cents": 0 },
                "items": [], "orders": [], "merchants": []
            })),
        }
    }

    /// The reports of `filter`, newest first, each with its close.
    pub async fn reports(&self, filter: &ReportFilter) -> Result<Vec<ReportView>, DbError> {
        match &self.store {
            StaffStore::Postgres { global, world } => {
                let reviews = nw_db::report_reviews(global, self.world).await?;
                let closed: Vec<i64> = reviews.iter().map(|review| review.report_id).collect();
                let state = match filter.state {
                    ReportStateFilter::Open => ReportState::Open(closed),
                    ReportStateFilter::Closed => ReportState::Closed(closed),
                    ReportStateFilter::All => ReportState::All,
                };
                let rows = nw_db::player_reports(
                    world,
                    &ReportQuery {
                        state,
                        reason: filter.reason,
                        reported: filter.reported,
                        before_id: filter.before_id,
                        limit: filter.limit,
                    },
                )
                .await?;
                Ok(with_reviews(rows, &reviews))
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).reports(filter)),
        }
    }

    /// One report with its close.
    pub async fn report(&self, id: i64) -> Result<Option<ReportView>, DbError> {
        match &self.store {
            StaffStore::Postgres { global, world } => {
                let Some(row) = nw_db::player_report(world, id).await? else {
                    return Ok(None);
                };
                let reviews = nw_db::report_reviews(global, self.world).await?;
                Ok(with_reviews(vec![row], &reviews).pop())
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).report(id)),
        }
    }

    /// Closes report `id` with `outcome`; false when it was closed before.
    pub async fn close_report(
        &self,
        id: i64,
        by: Option<Uuid>,
        outcome: &str,
    ) -> Result<bool, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => {
                nw_db::close_report(global, self.world, id, by, outcome).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).close_report(id, by, outcome)),
        }
    }

    /// The world audit rows of `query`, newest first.
    pub async fn world_audit(
        &self,
        query: &WorldAuditQuery,
    ) -> Result<Vec<WorldAuditRow>, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => nw_db::world_audit_rows(world, query).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).world_audit(query)),
        }
    }

    /// One world audit row.
    pub async fn world_audit_row(&self, id: i64) -> Result<Option<WorldAuditRow>, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => nw_db::world_audit_row(world, id).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory)
                .world_audit
                .iter()
                .find(|row| row.id == id)
                .cloned()),
        }
    }

    /// The economy rows of `character`, newest first, each with its rollback state.
    pub async fn economy(
        &self,
        character: Uuid,
        before_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<EconomyView>, DbError> {
        let rows = match &self.store {
            StaffStore::Postgres { world, .. } => {
                nw_db::economy_rows(world, character, before_id, limit).await?
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                memory::lock(memory).economy_rows(character, before_id, limit)
            }
        };
        let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        let rolled = self.rolled_back(&ids).await?;
        Ok(rows
            .into_iter()
            .map(|row| EconomyView {
                rolled_back: rolled.contains(&row.id),
                row,
            })
            .collect())
    }

    /// The economy rows with the ids `ids`, ascending.
    pub async fn economy_by_id(&self, ids: &[i64]) -> Result<Vec<EconomyRow>, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => nw_db::economy_rows_by_id(world, ids).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).economy_by_id(ids)),
        }
    }

    async fn rolled_back(&self, ids: &[i64]) -> Result<Vec<i64>, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => {
                nw_db::rolled_back(global, self.world, ids).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(ids
                .iter()
                .copied()
                .filter(|id| memory::lock(memory).rolled_back.contains(id))
                .collect()),
        }
    }

    /// The account of `character`, when the world has the character.
    pub async fn account_of(&self, character: Uuid) -> Result<Option<Uuid>, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => Ok(nw_db::character_by_id(world, character)
                .await?
                .map(|found| found.account_id)),
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                Ok(memory::lock(memory).characters.get(&character).copied())
            }
        }
    }

    /// The world's characters whose name holds `search` (any case; every one for an empty
    /// text), by name, `limit` at most, each with its saved position
    /// ([`nw_db::saved_characters`]).
    pub async fn characters(
        &self,
        search: &str,
        limit: i64,
    ) -> Result<Vec<SavedCharacter>, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => {
                nw_db::saved_characters(world, search, limit).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).characters_named(search, limit)),
        }
    }

    /// The name and the saved position of `character`, when the world has the character.
    pub async fn saved_character(
        &self,
        character: Uuid,
    ) -> Result<Option<SavedCharacter>, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => {
                let Some(found) = nw_db::character_by_id(world, character).await? else {
                    return Ok(None);
                };
                Ok(Some(SavedCharacter {
                    character_id: found.id,
                    account_id: found.account_id,
                    name: found.name,
                    position: nw_db::character_position(world, character).await?,
                }))
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory)
                .places
                .iter()
                .find(|saved| saved.character_id == character)
                .cloned()),
        }
    }

    /// Saves `position` as the place of `character`, which is not in the game
    /// ([`nw_db::save_character_position`]: a newer stored position stays).
    pub async fn move_saved(
        &self,
        character: Uuid,
        position: &SavedPosition,
    ) -> Result<SaveOutcome, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => {
                nw_db::save_character_position(world, character, position).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => memory::lock(memory).move_saved(character, position),
        }
    }

    /// Bans `account` until `until_unix_ms`, or for good with `None`; false for an unknown
    /// account.
    pub async fn ban(&self, account: Uuid, until_unix_ms: Option<u64>) -> Result<bool, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => match until_unix_ms {
                Some(until) => nw_db::ban_account_until(global, account, until).await,
                None => nw_db::set_banned(global, account, true).await,
            },
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).ban(account, until_unix_ms)),
        }
    }

    /// Sets the end of `hold` on `account` (`None` lifts it); the holds of the account after
    /// the change, or `None` for an unknown account.
    pub async fn set_hold(
        &self,
        account: Uuid,
        hold: AccountHold,
        until_unix_ms: Option<u64>,
    ) -> Result<Option<AccountHolds>, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => {
                if !nw_db::set_account_hold(global, account, hold, until_unix_ms).await? {
                    return Ok(None);
                }
                nw_db::account_holds(global, account).await.map(Some)
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                Ok(memory::lock(memory).set_hold(account, hold, until_unix_ms))
            }
        }
    }

    /// Marks `ids` as rolled back for `character` by `by`, all or none; `Err` names the rows
    /// rolled back before.
    pub async fn claim_rollback(
        &self,
        character: Uuid,
        ids: &[i64],
        by: Option<Uuid>,
    ) -> Result<Result<(), Vec<i64>>, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => {
                nw_db::claim_rollback(global, self.world, character, ids, by).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).claim_rollback(ids)),
        }
    }

    /// Takes back the marks of [`Self::claim_rollback`] for `ids`.
    pub async fn release_rollback(&self, ids: &[i64]) -> Result<(), DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => {
                nw_db::release_rollback(global, self.world, ids).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                memory::lock(memory)
                    .rolled_back
                    .retain(|id| !ids.contains(id));
                Ok(())
            }
        }
    }

    /// Every login ban, newest first.
    pub async fn login_bans(&self) -> Result<Vec<LoginBanRow>, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => nw_db::login_bans(global).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory)
                .login_bans
                .iter()
                .rev()
                .cloned()
                .collect()),
        }
    }

    /// Adds a login ban; false when the value is banned already.
    pub async fn add_login_ban(
        &self,
        key: &BanKey,
        value_sealed: &[u8],
        reason: &str,
        by: Option<Uuid>,
    ) -> Result<bool, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => {
                nw_db::add_login_ban(global, key, value_sealed, reason, by).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                Ok(memory::lock(memory).add_login_ban(key, value_sealed, reason, by))
            }
        }
    }

    /// Removes a login ban; false when there was none.
    pub async fn remove_login_ban(&self, key: &BanKey) -> Result<bool, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => nw_db::remove_login_ban(global, key).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                let mut store = memory::lock(memory);
                let before = store.login_bans.len();
                store
                    .login_bans
                    .retain(|row| row.kind != key.kind || row.value_key != key.key);
                Ok(store.login_bans.len() < before)
            }
        }
    }

    /// The sealed contact data of `account`; `None` for an unknown account.
    pub async fn account_contact(&self, account: Uuid) -> Result<Option<AccountContact>, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => nw_db::account_contact(global, account).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                // As the database: a known account without contact data has an empty one.
                let store = memory::lock(memory);
                Ok(store.contacts.get(&account).cloned().or_else(|| {
                    store
                        .accounts
                        .contains_key(&account)
                        .then(AccountContact::default)
                }))
            }
        }
    }

    /// Clears the authenticator and the recovery codes of `account`; false when it had none.
    pub async fn clear_totp(&self, account: Uuid) -> Result<bool, DbError> {
        match &self.store {
            StaffStore::Postgres { global, .. } => nw_db::clear_totp(global, account).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => Ok(memory::lock(memory).totp.remove(&account)),
        }
    }

    /// Takes coins and items from `character` while it is offline ([`nw_db::take_saved_goods`]).
    pub async fn take_saved(
        &self,
        character: Uuid,
        coins: u64,
        items: &[(String, u32)],
    ) -> Result<SavedTake, DbError> {
        match &self.store {
            StaffStore::Postgres { world, .. } => {
                nw_db::take_saved_goods(world, character, coins, items).await
            }
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                Ok(memory::lock(memory).take_saved(character, coins, items))
            }
        }
    }

    /// Owes the give-back of `change` to `character` ([`nw_db::owe_deliveries`]).
    pub async fn give_back(&self, character: Uuid, change: &GoodsChange) -> Result<(), DbError> {
        let deliveries = change.deliveries(character);
        if deliveries.is_empty() {
            return Ok(());
        }
        match &self.store {
            StaffStore::Postgres { world, .. } => nw_db::owe_deliveries(world, &deliveries).await,
            #[cfg(test)]
            StaffStore::Memory(memory) => {
                memory::lock(memory).owed.extend(deliveries);
                Ok(())
            }
        }
    }
}

/// `rows` with the close of each from `reviews`.
fn with_reviews(rows: Vec<PlayerReportRow>, reviews: &[ReportReview]) -> Vec<ReportView> {
    rows.into_iter()
        .map(|report| ReportView {
            review: reviews
                .iter()
                .find(|review| review.report_id == report.id)
                .cloned(),
            report,
        })
        .collect()
}

#[cfg(test)]
pub mod memory {
    //! The in-memory staff store of the tests: one world.

    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use super::*;

    /// An account's ban and holds.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct AccountState {
        /// Banned for good.
        pub banned: bool,
        /// The end of a temporary ban.
        pub banned_until: Option<u64>,
        /// The holds.
        pub holds: AccountHolds,
    }

    /// The coins and bag of an offline character.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct SavedGoods {
        /// Coins, hundredths.
        pub coins: u64,
        /// Item counts by id.
        pub items: HashMap<String, u32>,
    }

    /// The rows and accounts of one world.
    #[derive(Debug, Default)]
    pub struct MemoryStaff {
        /// The reports in id order.
        pub reports: Vec<PlayerReportRow>,
        /// The closes.
        pub reviews: Vec<ReportReview>,
        /// The world audit rows in id order.
        pub world_audit: Vec<WorldAuditRow>,
        /// The economy rows in id order.
        pub economy: Vec<EconomyRow>,
        /// The account of each character.
        pub characters: HashMap<Uuid, Uuid>,
        /// The known accounts.
        pub accounts: HashMap<Uuid, AccountState>,
        /// The rolled back rows.
        pub rolled_back: HashSet<i64>,
        /// The offline characters' goods.
        pub saved: HashMap<Uuid, SavedGoods>,
        /// The deliveries owed.
        pub owed: Vec<Delivery>,
        /// The world's characters with their saved positions.
        pub places: Vec<SavedCharacter>,
        /// The login bans, oldest first.
        pub login_bans: Vec<LoginBanRow>,
        /// The sealed contact data of each account.
        pub contacts: HashMap<Uuid, AccountContact>,
        /// The accounts with an authenticator.
        pub totp: HashSet<Uuid>,
    }

    impl MemoryStaff {
        pub(super) fn add_login_ban(
            &mut self,
            key: &BanKey,
            value_sealed: &[u8],
            reason: &str,
            by: Option<Uuid>,
        ) -> bool {
            if self
                .login_bans
                .iter()
                .any(|row| row.kind == key.kind && row.value_key == key.key)
            {
                return false;
            }
            self.login_bans.push(LoginBanRow {
                kind: key.kind,
                value_key: key.key.clone(),
                value_sealed: value_sealed.to_vec(),
                reason: reason.to_owned(),
                banned_by: by,
                banned_at_unix_ms: 0,
            });
            true
        }

        pub(super) fn characters_named(&self, search: &str, limit: i64) -> Vec<SavedCharacter> {
            let wanted = search.to_lowercase();
            let mut found: Vec<SavedCharacter> = self
                .places
                .iter()
                .filter(|saved| saved.name.to_lowercase().contains(&wanted))
                .cloned()
                .collect();
            found.sort_by_key(|saved| saved.name.to_lowercase());
            found.truncate(usize::try_from(limit).unwrap_or_default());
            found
        }

        pub(super) fn move_saved(
            &mut self,
            character: Uuid,
            position: &SavedPosition,
        ) -> Result<SaveOutcome, DbError> {
            let saved = self
                .places
                .iter_mut()
                .find(|saved| saved.character_id == character)
                .ok_or(DbError::NoSuchCharacter)?;
            let newer = saved
                .position
                .as_ref()
                .is_some_and(|stored| stored.saved_at_ms >= position.saved_at_ms);
            if newer {
                return Ok(SaveOutcome::Older);
            }
            saved.position = Some(position.clone());
            Ok(SaveOutcome::Saved)
        }

        pub(super) fn reports(&self, filter: &ReportFilter) -> Vec<ReportView> {
            let closed = |id: i64| self.reviews.iter().any(|review| review.report_id == id);
            let rows: Vec<PlayerReportRow> = self
                .reports
                .iter()
                .rev()
                .filter(|row| match filter.state {
                    ReportStateFilter::Open => !closed(row.id),
                    ReportStateFilter::Closed => closed(row.id),
                    ReportStateFilter::All => true,
                })
                .filter(|row| {
                    filter
                        .reason
                        .is_none_or(|reason| row.reason == i64::from(reason))
                })
                .filter(|row| {
                    filter
                        .reported
                        .is_none_or(|reported| row.reported == reported)
                })
                .filter(|row| filter.before_id.is_none_or(|before| row.id < before))
                .take(usize::try_from(filter.limit).unwrap_or(0))
                .cloned()
                .collect();
            with_reviews(rows, &self.reviews)
        }

        pub(super) fn report(&self, id: i64) -> Option<ReportView> {
            let row = self.reports.iter().find(|row| row.id == id)?.clone();
            with_reviews(vec![row], &self.reviews).pop()
        }

        pub(super) fn close_report(&mut self, id: i64, by: Option<Uuid>, outcome: &str) -> bool {
            if self.reviews.iter().any(|review| review.report_id == id) {
                return false;
            }
            self.reviews.push(ReportReview {
                report_id: id,
                closed_by: by,
                closed_at_unix_ms: 0,
                outcome: outcome.to_owned(),
            });
            true
        }

        pub(super) fn world_audit(&self, query: &WorldAuditQuery) -> Vec<WorldAuditRow> {
            self.world_audit
                .iter()
                .rev()
                .filter(|row| query.kind.is_none_or(|kind| row.kind == kind.name()))
                .filter(|row| {
                    query
                        .character
                        .is_none_or(|character| row.character == Some(character))
                })
                .filter(|row| {
                    query
                        .account
                        .is_none_or(|account| row.account == Some(account))
                })
                .filter(|row| query.before_id.is_none_or(|before| row.id < before))
                .take(usize::try_from(query.limit).unwrap_or(0))
                .cloned()
                .collect()
        }

        pub(super) fn economy_rows(
            &self,
            character: Uuid,
            before_id: Option<i64>,
            limit: i64,
        ) -> Vec<EconomyRow> {
            self.economy
                .iter()
                .rev()
                .filter(|row| row.character == character || row.other == Some(character))
                .filter(|row| before_id.is_none_or(|before| row.id < before))
                .take(usize::try_from(limit).unwrap_or(0))
                .cloned()
                .collect()
        }

        pub(super) fn economy_by_id(&self, ids: &[i64]) -> Vec<EconomyRow> {
            self.economy
                .iter()
                .filter(|row| ids.contains(&row.id))
                .cloned()
                .collect()
        }

        pub(super) fn ban(&mut self, account: Uuid, until: Option<u64>) -> bool {
            let Some(state) = self.accounts.get_mut(&account) else {
                return false;
            };
            match until {
                Some(until) => state.banned_until = Some(until),
                None => state.banned = true,
            }
            true
        }

        pub(super) fn set_hold(
            &mut self,
            account: Uuid,
            hold: AccountHold,
            until: Option<u64>,
        ) -> Option<AccountHolds> {
            let state = self.accounts.get_mut(&account)?;
            match hold {
                AccountHold::ChatMute => state.holds.chat_muted_until_unix_ms = until,
                AccountHold::Jail => state.holds.jailed_until_unix_ms = until,
            }
            Some(state.holds)
        }

        pub(super) fn claim_rollback(&mut self, ids: &[i64]) -> Result<(), Vec<i64>> {
            let before: Vec<i64> = ids
                .iter()
                .copied()
                .filter(|id| self.rolled_back.contains(id))
                .collect();
            if !before.is_empty() {
                return Err(before);
            }
            self.rolled_back.extend(ids);
            Ok(())
        }

        pub(super) fn take_saved(
            &mut self,
            character: Uuid,
            coins: u64,
            items: &[(String, u32)],
        ) -> SavedTake {
            let Some(goods) = self.saved.get_mut(&character) else {
                return SavedTake::NoSuchCharacter;
            };
            if goods.coins < coins {
                return SavedTake::TooFewCoins { held: goods.coins };
            }
            if let Some((item, _)) = items
                .iter()
                .find(|(item, quantity)| goods.items.get(item).copied().unwrap_or(0) < *quantity)
            {
                return SavedTake::TooFewItems {
                    item: item.clone(),
                    held: goods.items.get(item).copied().unwrap_or(0),
                };
            }
            goods.coins -= coins;
            for (item, quantity) in items {
                if let Some(held) = goods.items.get_mut(item) {
                    *held -= quantity;
                }
            }
            SavedTake::Taken
        }
    }

    /// The store, also after a panicked test thread.
    pub fn lock(memory: &Arc<Mutex<MemoryStaff>>) -> MutexGuard<'_, MemoryStaff> {
        memory.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHARACTER: Uuid = Uuid::from_u128(1);
    const OTHER: Uuid = Uuid::from_u128(2);
    const ORE: &str = "OreT1";
    const HIDE: &str = "RawhideT1";

    fn row(id: i64, kind: &str, character: Uuid, other: Option<Uuid>) -> EconomyRow {
        EconomyRow {
            id,
            at_unix_ms: 0,
            kind: kind.to_owned(),
            character,
            other,
            contract: None,
            coins: 0,
            item: None,
            quantity: 0,
            rolls: SavedItemRolls::default(),
        }
    }

    #[test]
    fn roles_are_ordered_and_named_as_in_the_notes() {
        assert!(MODERATOR < GAME_MASTER && GAME_MASTER < ADMIN);
        assert_eq!(
            [MODERATOR, GAME_MASTER, ADMIN].map(role_name),
            ["moderator", "game master", "admin"]
        );
        let actions: std::collections::HashSet<&str> =
            ACTION_ROLES.iter().map(|role| role.action).collect();
        assert_eq!(actions.len(), ACTION_ROLES.len(), "one row per action");
    }

    #[test]
    fn a_rollback_undoes_own_rows_and_takes_what_a_trade_gave() {
        let rows = [
            EconomyRow {
                coins: 300,
                item: Some(ORE.to_owned()),
                quantity: 5,
                ..row(1, "trading_post_delivered", CHARACTER, None)
            },
            EconomyRow {
                coins: -1_000,
                item: Some(HIDE.to_owned()),
                quantity: -2,
                ..row(2, nw_db::ECONOMY_KIND_PLAYER_TRADE, OTHER, Some(CHARACTER))
            },
            EconomyRow {
                coins: -100,
                item: Some(HIDE.to_owned()),
                quantity: -7,
                ..row(3, nw_db::ECONOMY_KIND_PLAYER_TRADE, CHARACTER, Some(OTHER))
            },
        ];
        let change = rollback_change(&rows, CHARACTER).expect("change");
        assert_eq!(
            change,
            GoodsChange {
                take_coins: 1_200,
                take_items: vec![(ORE.to_owned(), 5)],
                give_coins: 0,
                give_items: vec![(HIDE.to_owned(), 5, SavedItemRolls::default())],
            },
            "300 + 1000 - 100 coins taken, 5 ore taken, 7 - 2 hides given back"
        );
        let deliveries = change.deliveries(CHARACTER);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].item, Some((HIDE.to_owned(), 5)));
    }

    /// Anti-cheat check "a rolled-back item comes back as a base item": the rows hold the
    /// stack's own values (world migration 0053), and the give-back keeps them.
    #[test]
    fn a_rolled_back_weapon_comes_back_with_its_gear_score_and_perks() {
        const SWORD: &str = "1hSwordT5";
        const GEAR_SCORE: u32 = 600;
        let rolled = SavedItemRolls {
            gear_score: Some(GEAR_SCORE),
            perks: Some(vec!["PerkID_Weapon_Test".to_owned()]),
            ..SavedItemRolls::default()
        };
        let plain = EconomyRow {
            item: Some(SWORD.to_owned()),
            quantity: -1,
            ..row(20, nw_db::ECONOMY_KIND_PLAYER_TRADE, OTHER, Some(CHARACTER))
        };
        let rows = [
            EconomyRow {
                item: Some(SWORD.to_owned()),
                quantity: -1,
                rolls: rolled.clone(),
                ..row(21, nw_db::ECONOMY_KIND_PLAYER_TRADE, CHARACTER, Some(OTHER))
            },
            plain,
        ];
        let change = rollback_change(&rows, CHARACTER).expect("change");
        assert_eq!(change.give_items, [(SWORD.to_owned(), 1, rolled.clone())]);
        assert_eq!(
            change.take_items,
            [(SWORD.to_owned(), 1)],
            "the plain sword it got"
        );
        assert_eq!(change.deliveries(CHARACTER)[0].rolls, rolled);
    }

    #[test]
    fn a_row_of_another_character_cannot_be_rolled_back_for_this_one() {
        let sale = row(9, "trading_post_buy", OTHER, Some(CHARACTER));
        assert_eq!(
            rollback_change(&[sale], CHARACTER),
            Err(RollbackError::OtherCharacter(9))
        );
        let unrelated = row(10, nw_db::ECONOMY_KIND_PLAYER_TRADE, OTHER, None);
        assert_eq!(
            rollback_change(&[unrelated], CHARACTER),
            Err(RollbackError::OtherCharacter(10))
        );
        let huge = EconomyRow {
            coins: i64::MIN,
            ..row(11, "trading_post_sell", CHARACTER, None)
        };
        assert_eq!(
            rollback_change(&[huge], CHARACTER),
            Err(RollbackError::TooLarge)
        );
    }

    #[test]
    fn a_give_back_owes_the_coins_and_each_item() {
        let change = GoodsChange {
            give_coins: 50,
            give_items: vec![
                (ORE.to_owned(), 2, SavedItemRolls::default()),
                (HIDE.to_owned(), 1, SavedItemRolls::default()),
            ],
            ..GoodsChange::default()
        };
        let deliveries = change.deliveries(CHARACTER);
        assert_eq!(deliveries.len(), 3);
        assert_eq!(
            (deliveries[0].coins, deliveries[0].item.clone()),
            (50, None)
        );
        assert!(
            deliveries
                .iter()
                .all(|delivery| delivery.character == CHARACTER)
        );
        assert!(GoodsChange::default().is_empty());
        assert!(!change.is_empty());
    }
}
