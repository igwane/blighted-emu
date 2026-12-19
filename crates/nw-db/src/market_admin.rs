// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only IGW market snapshots shared by the CLI and the staff web tools.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::error::DbError;
use crate::account::{create_market_service_account, market_service_account_is_locked};
use crate::{NewCharacter, character_by_id, insert_character, release_character_name};
use uuid::Uuid;

const MERCHANT: &str = "IGWMarket";

/// Reads the active market totals, up to 500 open orders and item aggregates, and
/// candidates for the virtual merchant. This never updates the database.
///
/// # Errors
///
/// Returns a database error if a query fails.
pub async fn market_admin_status(db: &PgPool) -> Result<Value, DbError> {
    let totals: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('open_orders', count(*),
         'sell_units', COALESCE(sum(quantity_open) FILTER (WHERE kind=1),0),
         'buy_units', COALESCE(sum(quantity_open) FILTER (WHERE kind=0),0),
         'buy_value_cents', COALESCE(sum(price::numeric*quantity_open) FILTER (WHERE kind=0),0))
         FROM trading_post_contract WHERE status=0 AND expires_at>now()"
    ).fetch_one(db).await?;
    let candidates: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v), '[]'::jsonb) FROM
         (SELECT character_id::text AS id, name, (level_name IS NULL AND position_saved_at IS NULL) AS never_played,
          ((SELECT count(*) FROM player_character q WHERE q.account_id=p.account_id)=1) AS sole_character
          FROM player_character p WHERE p.name=$1) v"
    ).bind(MERCHANT).fetch_one(db).await?;
    let orders: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v ORDER BY v.created_at DESC), '[]'::jsonb) FROM
         (SELECT c.contract_id::text AS id, c.kind, c.status, c.outpost::text AS outpost, c.item_id,
          c.quantity_open, c.quantity_posted, c.price AS price_cents, c.created_at, c.expires_at,
          COALESCE(p.name=$1,false) AS virtual_merchant
          FROM trading_post_contract c LEFT JOIN player_character p ON p.character_id=c.creator_id
          WHERE c.status=0 AND c.expires_at>now() ORDER BY c.created_at DESC LIMIT 500) v"
    ).bind(MERCHANT).fetch_one(db).await?;
    let rollup: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v ORDER BY v.item_id), '[]'::jsonb) FROM
         (SELECT item_id, COALESCE(sum(quantity_open) FILTER (WHERE kind=1),0) AS sell_units,
         COALESCE(sum(quantity_open) FILTER (WHERE kind=0),0) AS buy_units,
         min(price) FILTER (WHERE kind=1) AS lowest_sell_cents,
         max(price) FILTER (WHERE kind=0) AS highest_buy_cents
         FROM trading_post_contract WHERE status=0 AND expires_at>now()
         GROUP BY item_id ORDER BY item_id LIMIT 500) v"
    ).fetch_one(db).await?;
    let purchases: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v ORDER BY v.at DESC),'[]'::jsonb) FROM
         (SELECT a.at, a.contract_id::text AS order_id, a.item_id, a.quantity,
          -a.coins::numeric AS cost_cents, COALESCE(s.name,'Unknown') AS seller
          FROM economy_audit a JOIN player_character m ON m.character_id=a.character_id
          LEFT JOIN player_character s ON s.character_id=a.other_character_id
          WHERE m.name=$1 AND a.kind='trading_post_buy' AND a.coins<0
          ORDER BY a.at DESC LIMIT 100) v"
    ).bind(MERCHANT).fetch_one(db).await?;
    Ok(json!({"totals": totals, "merchants": candidates, "orders": orders, "items": rollup, "purchases": purchases}))
}

/// The active, world-wide orders of exactly one item. Values are smallest coin units;
/// null prices mean that no open order exists on that side. No personal data is returned.
///
/// # Errors
///
/// Returns a database error if the read fails.
pub async fn market_item_summary(db: &PgPool, item: &str) -> Result<Value, DbError> {
    let value: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'sell_units', COALESCE(sum(quantity_open) FILTER (WHERE kind=1),0),
            'buy_units', COALESCE(sum(quantity_open) FILTER (WHERE kind=0),0),
            'lowest_sell_cents', min(price) FILTER (WHERE kind=1),
            'highest_buy_cents', max(price) FILTER (WHERE kind=0),
            'open_orders', count(*))
         FROM trading_post_contract
         WHERE status=0 AND expires_at>now() AND quantity_open>0 AND lower(item_id)=lower($1)"
    ).bind(item).fetch_one(db).await?;
    Ok(value)
}

/// Checks that a selected merchant is a never-played character of the permanently
/// banned account without credentials, created for the virtual market.
///
/// # Errors
///
/// Returns a database error if either database cannot be reached.
pub async fn market_merchant_is_locked(global: &PgPool, world: &PgPool, id: Uuid) -> Result<bool, DbError> {
    let account: Option<Uuid> = sqlx::query_scalar(
        "SELECT p.account_id FROM player_character p WHERE p.character_id=$1 AND p.name=$2
          AND p.level_name IS NULL AND p.position_saved_at IS NULL
          AND (SELECT count(*) FROM player_character q WHERE q.account_id=p.account_id)=1"
    ).bind(id).bind(MERCHANT).fetch_optional(world).await?;
    match account {
        Some(id) => market_service_account_is_locked(global,id).await,
        None => Ok(false),
    }
}

/// Provisions the virtual merchant with an account that has no login credentials and
/// a permanent ban. Reuses it only when the existing character passes the same check.
/// Global name reservation and account creation are atomic; the world insert follows.
/// A failed world insert may leave a disabled account, but never a usable login.
///
/// # Errors
///
/// Returns a duplicate-name error if an existing character is not the locked merchant,
/// or a database error if provisioning fails.
pub async fn provision_market_merchant(global: &PgPool, world: &PgPool, world_id: Uuid) -> Result<Uuid, DbError> {
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT character_id FROM player_character WHERE name=$1"
    ).bind(MERCHANT).fetch_optional(world).await?;
    if let Some(id) = existing {
        return if market_merchant_is_locked(global,world,id).await? { Ok(id) }
            else { Err(DbError::DuplicateCharacterName) };
    }
    let id = Uuid::new_v4();
    let account_id = create_market_service_account(global,world_id,id).await?;
    let new = NewCharacter { id, account_id, name: MERCHANT.to_owned(), appearance: json!({}) };
    match insert_character(world,&new).await {
        Ok(saved) => Ok(saved.id),
        Err(error) => {
            // If the failure happened after committing, retain the global reservation.
            // If the world is unreachable, keep it too rather than risk another owner.
            if matches!(character_by_id(world,id).await, Ok(None)) {
                let _ = release_character_name(global,id).await;
            }
            Err(error)
        }
    }
}

/// Lists player characters for the virtual merchant's optional direct purchase filter.
/// Only names and UUIDs are returned, never account credentials.
///
/// # Errors
///
/// Returns a database error if the query fails.
pub async fn market_player_choices(db: &PgPool) -> Result<Value, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v ORDER BY v.name),'[]'::jsonb) FROM
         (SELECT character_id::text AS id, name FROM player_character WHERE name<>$1 ORDER BY name LIMIT 5000) v"
    ).bind(MERCHANT).fetch_one(db).await?)
}
