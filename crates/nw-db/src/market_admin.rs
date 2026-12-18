// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only IGW market snapshots shared by the CLI and the staff web tools.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::error::DbError;

const MERCHANT: &str = "IGWMarket";

/// Reads the active market totals, up to 200 open orders and item aggregates, and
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
          WHERE c.status=0 AND c.expires_at>now() ORDER BY c.created_at DESC LIMIT 200) v"
    ).bind(MERCHANT).fetch_one(db).await?;
    let rollup: Value = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(v ORDER BY v.item_id), '[]'::jsonb) FROM
         (SELECT item_id, COALESCE(sum(quantity_open) FILTER (WHERE kind=1),0) AS sell_units,
         COALESCE(sum(quantity_open) FILTER (WHERE kind=0),0) AS buy_units,
         min(price) FILTER (WHERE kind=1) AS lowest_sell_cents,
         max(price) FILTER (WHERE kind=0) AS highest_buy_cents
         FROM trading_post_contract WHERE status=0 AND expires_at>now()
         GROUP BY item_id ORDER BY item_id LIMIT 200) v"
    ).fetch_one(db).await?;
    Ok(json!({"totals": totals, "merchants": candidates, "orders": orders, "items": rollup}))
}
