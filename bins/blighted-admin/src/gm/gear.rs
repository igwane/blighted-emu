// SPDX-License-Identifier: AGPL-3.0-or-later
//! The gear routes of the GM pages: every item a game master can give
//! ([`nw_content::item_catalog::ItemCatalog`]), found by name or id and filtered by category,
//! family, tier, rarity and gear score, a page at a time; the groups for the filters; and the
//! item icons that `content-tool item-icons` writes. A give goes through
//! [`crate::gm::api::GIVE_ITEM_ROUTE`]. Each route needs the game master rank (a read is not
//! audited).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use axum::{Extension, Router};
use nw_content::item_catalog::{CatalogItem, ItemCatalog, is_icon_stem};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::access::session::Actor;
use crate::gm::api::GM_RANK;
use crate::server::{AppState, png_response};

/// `GET`: one page of the items that match the query ([`ItemQuery`]).
pub const ITEMS_ROUTE: &str = "/api/gm/items";
/// `GET`: the categories, families, tiers, rarities and gear scores of every item.
pub const ITEM_GROUPS_ROUTE: &str = "/api/gm/item-groups";
/// `GET`: the PNG icon of one icon name (`/api/gm/item-icons/<icon>`).
pub const ITEM_ICON_ROUTE: &str = "/api/gm/item-icons/{icon}";
/// `GET`: exact item details, recipes, loot references, and a model URL when present.
pub const ITEM_PROFILE_ROUTE: &str = "/api/gm/item-profile/{id}";
/// `GET`: authorized, locally supplied GLB model for an exact catalog item.
pub const ITEM_MODEL_ROUTE: &str = "/api/gm/item-models/{id}";
const MAX_MODEL_BYTES: u64 = 32 * 1024 * 1024;
/// Items a page has when the query names no size.
pub const DEFAULT_PER_PAGE: usize = 60;
/// Most items one page has.
pub const MAX_PER_PAGE: usize = 240;
const PNG_EXTENSION: &str = "png";

/// The gear routes.
pub fn gear_routes() -> Router<AppState> {
    Router::new()
        .route(ITEMS_ROUTE, get(items))
        .route(ITEM_GROUPS_ROUTE, get(item_groups))
        .route(ITEM_ICON_ROUTE, get(item_icon))
        .route(ITEM_PROFILE_ROUTE, get(item_profile))
        .route(ITEM_MODEL_ROUTE, get(item_model))
}

/// What a page of items asks for; an empty or missing value does not filter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ItemQuery {
    /// A part of the name or the id, any case.
    #[serde(default)]
    pub text: Option<String>,
    /// The category ([`CatalogItem::category`]).
    #[serde(default)]
    pub category: Option<String>,
    /// The family ([`CatalogItem::family`]).
    #[serde(default)]
    pub family: Option<String>,
    /// The tier.
    #[serde(default)]
    pub tier: Option<u32>,
    /// The rarity.
    #[serde(default)]
    pub rarity: Option<u32>,
    /// The lowest gear score; an item with no gear score does not match.
    #[serde(default)]
    pub min_gear_score: Option<u32>,
    /// The highest gear score; an item with no gear score does not match.
    #[serde(default)]
    pub max_gear_score: Option<u32>,
    /// The page, from 0.
    #[serde(default)]
    pub page: Option<usize>,
    /// Items per page, from 1 to [`MAX_PER_PAGE`] ([`DEFAULT_PER_PAGE`] when missing).
    #[serde(default)]
    pub per_page: Option<usize>,
}

/// One page of the items that match a query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemPage {
    /// Items that match, on every page.
    pub total: usize,
    /// This page, from 0.
    pub page: usize,
    /// Items per page.
    pub per_page: usize,
    /// Pages in all (at least 1).
    pub pages: usize,
    /// The items of this page, in the sim's index order.
    pub items: Vec<CatalogItem>,
}

impl ItemPage {
    /// The same page, where an item whose icon file is not in `icons` (or with no icon folder)
    /// names no icon, so the page asks for no icon this host lacks. Each failed icon fetch is a
    /// `404`, and a page of them looks like a scan: on 2026-12-13 the outside firewall banned a
    /// game master for 24 hours (game connection too) after 13 icon `404`s in 16 s, on a host
    /// with no icon folder.
    pub async fn with_icons_on_disk(mut self, icons: Option<&Path>) -> Self {
        for item in &mut self.items {
            let on_disk = match (item.icon.as_deref(), icons) {
                (Some(icon), Some(dir)) => tokio::fs::try_exists(icon_file(dir, icon))
                    .await
                    .unwrap_or_default(),
                _ => false,
            };
            if !on_disk {
                item.icon = None;
            }
        }
        self
    }
}

/// The file of icon `icon` in icon folder `dir`.
fn icon_file(dir: &Path, icon: &str) -> PathBuf {
    dir.join(icon.to_ascii_lowercase())
        .with_extension(PNG_EXTENSION)
}

fn is_set(value: Option<&String>) -> Option<&str> {
    value
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

impl ItemQuery {
    /// Whether `item` matches every filter of the query.
    pub fn matches(&self, item: &CatalogItem) -> bool {
        let text = is_set(self.text.as_ref()).map(str::to_lowercase);
        let text_matches = text.is_none_or(|text| {
            item.name.to_lowercase().contains(&text) || item.id.to_lowercase().contains(&text)
        });
        let category = is_set(self.category.as_ref());
        let family = is_set(self.family.as_ref());
        let gear_score_bounded = self.min_gear_score.is_some() || self.max_gear_score.is_some();
        let gear_score_matches = !gear_score_bounded
            || item.gear_score.is_some_and(|score| {
                self.min_gear_score.is_none_or(|lowest| score >= lowest)
                    && self.max_gear_score.is_none_or(|highest| score <= highest)
            });
        text_matches
            && category.is_none_or(|category| item.category == category)
            && family.is_none_or(|family| item.family.as_deref() == Some(family))
            && self.tier.is_none_or(|tier| item.tier == Some(tier))
            && self.rarity.is_none_or(|rarity| item.rarity == rarity)
            && gear_score_matches
    }

    /// The page of `catalog` the query asks for; a page past the last gives the last one.
    pub fn page(&self, catalog: &ItemCatalog) -> ItemPage {
        let per_page = self
            .per_page
            .unwrap_or(DEFAULT_PER_PAGE)
            .clamp(1, MAX_PER_PAGE);
        let matching: Vec<&CatalogItem> = catalog
            .items()
            .iter()
            .filter(|item| self.matches(item))
            .collect();
        let total = matching.len();
        let pages = total.div_ceil(per_page).max(1);
        let page = self.page.unwrap_or_default().min(pages - 1);
        let items = matching
            .into_iter()
            .skip(page * per_page)
            .take(per_page)
            .cloned()
            .collect();
        ItemPage {
            total,
            page,
            per_page,
            pages,
            items,
        }
    }
}

/// A category and its item count, with its families.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CategoryGroup {
    /// The category.
    pub name: String,
    /// Its items.
    pub count: usize,
    /// Its families with their item counts, in name order.
    pub families: Vec<(String, usize)>,
}

/// The groups of every item, for the filters of the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemGroups {
    /// Every item.
    pub total: usize,
    /// The categories in name order.
    pub categories: Vec<CategoryGroup>,
    /// The tiers items have, lowest first.
    pub tiers: Vec<u32>,
    /// The rarities items have, lowest first.
    pub rarities: Vec<u32>,
    /// The lowest gear score of an item.
    pub min_gear_score: Option<u32>,
    /// The highest gear score of an item.
    pub max_gear_score: Option<u32>,
}

impl ItemGroups {
    /// The groups of `catalog`.
    pub fn of(catalog: &ItemCatalog) -> Self {
        let mut categories: BTreeMap<&str, (usize, BTreeMap<&str, usize>)> = BTreeMap::new();
        let mut tiers = BTreeSet::new();
        let mut rarities = BTreeSet::new();
        for item in catalog.items() {
            let (count, families) = categories.entry(item.category.as_str()).or_default();
            *count += 1;
            if let Some(family) = &item.family {
                *families.entry(family.as_str()).or_default() += 1;
            }
            tiers.extend(item.tier);
            rarities.insert(item.rarity);
        }
        let gear_scores = catalog.items().iter().filter_map(|item| item.gear_score);
        Self {
            total: catalog.items().len(),
            categories: categories
                .into_iter()
                .map(|(name, (count, families))| CategoryGroup {
                    name: name.to_owned(),
                    count,
                    families: families
                        .into_iter()
                        .map(|(family, count)| (family.to_owned(), count))
                        .collect(),
                })
                .collect(),
            tiers: tiers.into_iter().collect(),
            rarities: rarities.into_iter().collect(),
            min_gear_score: gear_scores.clone().min(),
            max_gear_score: gear_scores.max(),
        }
    }
}

/// 403 when `actor` is below the game master rank (a read is not audited).
fn refused(actor: &Actor) -> Option<Response> {
    (actor.rank < GM_RANK).then(|| {
        (
            StatusCode::FORBIDDEN,
            format!("this needs the {} rank", GM_RANK.name()),
        )
            .into_response()
    })
}

async fn items(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(query): Query<ItemQuery>,
) -> Response {
    if let Some(refused) = refused(&actor) {
        return refused;
    }
    let page = query.page(state.world.get().items());
    Json(
        page.with_icons_on_disk(state.item_icons.as_deref().map(PathBuf::as_path))
            .await,
    )
    .into_response()
}

async fn item_groups(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if let Some(refused) = refused(&actor) {
        return refused;
    }
    Json(ItemGroups::of(state.world.get().items())).into_response()
}

async fn item_icon(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    UrlPath(icon): UrlPath<String>,
) -> Response {
    if let Some(refused) = refused(&actor) {
        return refused;
    }
    let Some(dir) = state.item_icons.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_icon_stem(&icon) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(icon_file(dir, &icon)).await {
        Ok(bytes) => png_response(bytes),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Models are optional local files alongside the icon folder. Only simple, known item IDs
/// become filenames; neither arbitrary paths nor file extensions come from requests.
fn model_path(icons: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.len() > 160
        || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    Some(icons.parent()?.join("item-models").join(format!("{}.glb", id.to_ascii_lowercase())))
}

async fn valid_model_path(icons: Option<&Path>, id: &str) -> Option<PathBuf> {
    let path = model_path(icons?, id)?;
    let metadata = tokio::fs::symlink_metadata(&path).await.ok()?;
    (metadata.is_file() && (12..=MAX_MODEL_BYTES).contains(&metadata.len())).then_some(path)
}

async fn item_profile(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Some(refused) = refused(&actor) {
        return refused;
    }
    let layer = state.world.get();
    let Some(mut item) = layer.items().items().iter()
        .find(|item| item.id.eq_ignore_ascii_case(&id)).cloned()
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let icons = state.item_icons.as_deref().map(PathBuf::as_path);
    let exists = match (icons, item.icon.as_deref()) {
        (Some(dir), Some(icon)) if is_icon_stem(icon) => {
            tokio::fs::try_exists(icon_file(dir, icon)).await.unwrap_or_default()
        }
        _ => false,
    };
    if !exists {
        item.icon = None;
    }
    let model_url = valid_model_path(icons, &item.id).await
        .map(|_| format!("/api/gm/item-models/{}", item.id));
    let item_id = item.id.clone();
    let relationships = tokio::task::spawn_blocking(move || layer.item_profiles().relationships(&item_id)).await;
    match relationships {
        Ok(data) => ([(header::CACHE_CONTROL, "no-store")],
            Json(json!({"item": item, "relationships": data, "model_url": model_url}))).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn item_model(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Some(refused) = refused(&actor) {
        return refused;
    }
    let layer = state.world.get();
    let Some(item) = layer.items().items().iter().find(|item| item.id.eq_ignore_ascii_case(&id)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(path) = valid_model_path(state.item_icons.as_deref().map(PathBuf::as_path), &item.id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(path).await {
        Ok(bytes) if bytes.starts_with(b"glTF") && bytes.len() as u64 <= MAX_MODEL_BYTES => (
            [(header::CONTENT_TYPE, "model/gltf-binary"), (header::CACHE_CONTROL, "private, no-store")],
            bytes,
        ).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use tower::ServiceExt;

    use super::*;
    use crate::gm::api::tests::{LISTEN, fixture};
    use crate::guard::{ADMIN_HEADER, ADMIN_HEADER_VALUE};
    use crate::server::router;

    #[test]
    fn item_model_paths_are_local_and_reject_traversal() {
        let icons = Path::new("/content/item-icons");
        assert_eq!(model_path(icons, "Iron_SwordT2"), Some(PathBuf::from("/content/item-models/iron_swordt2.glb")));
        for id in ["../secret", "a/b", "a\\\\b", ".", "x.glb", ""] {
            assert!(model_path(icons, id).is_none());
        }
    }

    const SWORD: &str = "1hSwordT2";
    const POTION: &str = "HealthPotionT1";
    const CHAIR: &str = "House_HousingItem_Chair_A";
    const SWORD_ICON: &str = "1hswordt2";
    const MAX_BODY: usize = 1 << 20;
    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn item(id: &str, name: &str, category: &str) -> CatalogItem {
        CatalogItem {
            id: id.to_owned(),
            name: name.to_owned(),
            category: category.to_owned(),
            family: None,
            group: None,
            item_type: None,
            tier: None,
            gear_score: None,
            max_gear_score: None,
            rarity: 0,
            max_stack: None,
            icon: None,
            housing: false,
        }
    }

    /// A tier 2 sword of gear score 200 with one perk, a potion and a chair.
    fn catalog() -> ItemCatalog {
        ItemCatalog::of_items(vec![
            CatalogItem {
                family: Some("OneHandedWeapons".to_owned()),
                tier: Some(2),
                gear_score: Some(200),
                rarity: 1,
                icon: Some(SWORD_ICON.to_owned()),
                ..item(SWORD, "Iron Sword", "Weapons")
            },
            CatalogItem {
                tier: Some(1),
                max_stack: Some(100),
                ..item(POTION, "Minor Health Potion", "Consumables")
            },
            CatalogItem {
                housing: true,
                ..item(CHAIR, "Settler Chair", "Furniture")
            },
        ])
    }

    fn ids(page: &ItemPage) -> Vec<String> {
        page.items.iter().map(|item| item.id.clone()).collect()
    }

    fn query(value: serde_json::Value) -> ItemQuery {
        serde_json::from_value(value).expect("query")
    }

    #[test]
    fn a_query_finds_items_by_name_or_id_and_by_each_filter() {
        let catalog = catalog();
        let found = |value| ids(&query(value).page(&catalog));
        assert_eq!(found(serde_json::json!({})), [SWORD, POTION, CHAIR]);
        assert_eq!(found(serde_json::json!({ "text": " IRON " })), [SWORD]);
        assert_eq!(found(serde_json::json!({ "text": "potiont1" })), [POTION]);
        assert_eq!(
            found(serde_json::json!({ "category": "Furniture" })),
            [CHAIR]
        );
        assert_eq!(found(serde_json::json!({ "category": "" })).len(), 3);
        assert_eq!(
            found(serde_json::json!({ "family": "OneHandedWeapons" })),
            [SWORD]
        );
        assert_eq!(found(serde_json::json!({ "tier": 1 })), [POTION]);
        assert_eq!(found(serde_json::json!({ "rarity": 0 })), [POTION, CHAIR]);
        assert_eq!(found(serde_json::json!({ "min_gear_score": 150 })), [SWORD]);
        assert!(
            found(serde_json::json!({ "max_gear_score": 150 })).is_empty(),
            "no gear score: no match"
        );
    }

    #[test]
    fn pages_split_the_matches_and_a_page_past_the_end_gives_the_last() {
        let catalog = catalog();
        let page = query(serde_json::json!({ "per_page": 2, "page": 1 })).page(&catalog);
        assert_eq!((page.total, page.pages, page.page), (3, 2, 1));
        assert_eq!(ids(&page), [CHAIR]);
        let past = query(serde_json::json!({ "per_page": 2, "page": 9 })).page(&catalog);
        assert_eq!(past.page, 1);
        let none = query(serde_json::json!({ "text": "nothing" })).page(&catalog);
        assert_eq!((none.total, none.pages, none.page), (0, 1, 0));
        let huge = query(serde_json::json!({ "per_page": 100_000 })).page(&catalog);
        assert_eq!(huge.per_page, MAX_PER_PAGE);
        let zero = query(serde_json::json!({ "per_page": 0 })).page(&catalog);
        assert_eq!(zero.per_page, 1);
    }

    #[test]
    fn the_groups_count_every_category_family_tier_and_rarity() {
        let groups = ItemGroups::of(&catalog());
        assert_eq!(groups.total, 3);
        let names: Vec<&str> = groups
            .categories
            .iter()
            .map(|group| group.name.as_str())
            .collect();
        assert_eq!(names, ["Consumables", "Furniture", "Weapons"]);
        assert_eq!(
            groups.categories[2].families,
            [("OneHandedWeapons".to_owned(), 1)]
        );
        assert_eq!(groups.tiers, [1, 2]);
        assert_eq!(groups.rarities, [0, 1]);
        assert_eq!(
            (groups.min_gear_score, groups.max_gear_score),
            (Some(200), Some(200))
        );
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header(header::HOST, LISTEN)
            .header(ADMIN_HEADER, ADMIN_HEADER_VALUE)
            .body(Body::empty())
            .expect("request")
    }

    async fn send(state: AppState, uri: &str) -> (StatusCode, Vec<u8>) {
        let response = router(state).oneshot(get(uri)).await.expect("response");
        let status = response.status();
        let body = to_bytes(response.into_body(), MAX_BODY)
            .await
            .expect("body");
        (status, body.to_vec())
    }

    fn state_with_items(icons: Option<&std::path::Path>) -> AppState {
        let state = fixture().state;
        state
            .world
            .set(crate::world::tests::test_layer(1).with_items(catalog()));
        match icons {
            Some(dir) => state.with_item_icons(dir.to_path_buf()),
            None => state,
        }
    }

    #[tokio::test]
    async fn the_items_route_answers_a_page_of_the_query() {
        let (status, body) = send(
            state_with_items(None),
            &format!("{ITEMS_ROUTE}?text=chair&category=Furniture&per_page=10"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let page: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(page["total"], 1);
        assert_eq!(page["items"][0]["id"], CHAIR);
        assert_eq!(page["items"][0]["housing"], true);
    }

    /// The items route names an icon only when its file is in the icon folder.
    #[tokio::test]
    async fn the_items_route_names_only_the_icons_on_disk() {
        let sword_icon = |state| async move {
            let (status, body) = send(state, &format!("{ITEMS_ROUTE}?text=sword")).await;
            assert_eq!(status, StatusCode::OK);
            let page: serde_json::Value = serde_json::from_slice(&body).expect("json");
            page["items"][0]["icon"].clone()
        };
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(
            sword_icon(state_with_items(Some(dir.path()))).await,
            serde_json::Value::Null,
            "the file is missing"
        );
        assert_eq!(
            sword_icon(state_with_items(None)).await,
            serde_json::Value::Null,
            "no icon folder"
        );
        std::fs::write(dir.path().join(format!("{SWORD_ICON}.png")), PNG_BYTES).expect("icon");
        assert_eq!(
            sword_icon(state_with_items(Some(dir.path()))).await,
            SWORD_ICON
        );
    }

    #[tokio::test]
    async fn the_groups_route_answers_the_groups() {
        let (status, body) = send(state_with_items(None), ITEM_GROUPS_ROUTE).await;
        assert_eq!(status, StatusCode::OK);
        let groups: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(groups["total"], 3);
        assert_eq!(groups["categories"][0]["name"], "Consumables");
    }

    #[tokio::test]
    async fn an_icon_is_served_from_the_icon_folder_by_a_plain_name_only() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join(format!("{SWORD_ICON}.png")), PNG_BYTES).expect("icon");
        let state = state_with_items(Some(dir.path()));
        let (status, body) = send(state.clone(), "/api/gm/item-icons/1hSwordT2").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, PNG_BYTES);
        for missing in ["/api/gm/item-icons/other", "/api/gm/item-icons/..%2Fx"] {
            assert_eq!(send(state.clone(), missing).await.0, StatusCode::NOT_FOUND);
        }
        let without = state_with_items(None);
        assert_eq!(
            send(without, "/api/gm/item-icons/1hSwordT2").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn a_rank_below_game_master_is_refused() {
        let moderator = Actor {
            account: None,
            username: "mod".to_owned(),
            rank: crate::staff::MODERATOR,
        };
        let answer = refused(&moderator).expect("refused");
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        let game_master = Actor {
            rank: GM_RANK,
            ..moderator
        };
        assert!(refused(&game_master).is_none());
    }
}
