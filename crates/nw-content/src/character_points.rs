// SPDX-License-Identifier: AGPL-3.0-or-later
//! The rules of a character's points (progression note, section 6): the attribute points each
//! level gives, the attributes' smallest and largest values, the weapon progression points and
//! the ability tables a character maps abilities in.

use std::collections::{BTreeMap, BTreeSet};

use nw_formats::objectstream::lowercase_crc32;

use crate::Tables;
use crate::fill::parse_bool;
use crate::progression::LEVEL_TABLE;

/// The attributes, by their id: the client enum `CharacterAttributeType` (`FUN_142797540`:
/// Constitution 0, Focus 1, Strength 2, Dexterity 3, Intelligence 4). Each names its
/// `AttributeDefinition` table.
pub const ATTRIBUTE_NAMES: [&str; ATTRIBUTE_COUNT] = [
    "Constitution",
    "Focus",
    "Strength",
    "Dexterity",
    "Intelligence",
];
/// How many attributes there are.
pub const ATTRIBUTE_COUNT: usize = 5;
/// The attribute id of Constitution.
pub const CONSTITUTION: u32 = 0;
/// The attribute id of Focus.
pub const FOCUS: u32 = 1;
/// The attribute id of Strength.
pub const STRENGTH: u32 = 2;
/// The attribute id of Dexterity.
pub const DEXTERITY: u32 = 3;
/// The attribute id of Intelligence.
pub const INTELLIGENCE: u32 = 4;
/// The `IsAbility` cell of a progression point that is an ability-tree point.
const IS_ABILITY: &str = "1";
/// The `Category` of a territory standing bonus pool (`ProgressionPoolData`) and the
/// `PoolCategory` of a territory standing bonus (`ProgressionPointData`).
pub const TERRITORY_CATEGORY: &str = "Territory";
/// The ability tables (CRC-32 of the lowercase `AbilityData` table id) in the client's order: the
/// order of the tables in retail's ability state (type 185, general-other-01, the own card at
/// 501 ms). The client names a table by its position in this order in its slot changes (2701)
/// and respecs (186): retail's sword table is position 27. The bundle's table order differs, so
/// with it every slot change named the wrong table (live 2026-11-09: every 2701 refused, the
/// ability bar empty). No rule was found for the order (not by name, pak entry, or CRC bucket).
const CLIENT_ABILITY_TABLE_ORDER: [u32; 29] = [
    0x2915_fb5d,
    0x6020_b33f,
    0x6e4f_d87a,
    0xaf42_a7f2,
    0x5553_e699,
    0x7c2b_b2c5,
    0x180b_9a9f,
    0x7a04_f0ce,
    0xb8c4_187d,
    0x4a36_6e22,
    0x2ee6_a42e,
    0x05e2_fc0c,
    0xae40_fe40,
    0xf94c_464f,
    0x0c20_c4de,
    0xac45_7988,
    0x5725_62b8,
    0x9e46_1eef,
    0x1c79_c0c7,
    0xe7aa_c3fb,
    0x8157_5cbb,
    0x3273_3382,
    0x2a11_b501,
    0x1c6a_ea69,
    0x630d_9982,
    0xc7ea_8ff8,
    0x359c_b911,
    0xe8ec_5716,
    0xff59_aef3,
];
/// The start of a territory standing bonus pool id; the territory id follows
/// (`TerritoryRankBonus_2`).
const TERRITORY_POOL_PREFIX: &str = "TerritoryRankBonus_";
/// The `CategoricalProgressionRankData` table of every territory standing (`RankTableId` of each
/// territory's `CategoricalProgressionData` row, build 25810808).
const TERRITORY_STANDING_RANK_TABLE: &str = "Territory_Standing";
/// The territory standing bonus that raises the character experience gained in its territory
/// (`ProgressionPointData` `TerritoryBonusCategory` `GainXP`).
pub const TERRITORY_EXPERIENCE_BONUS: &str = "TB_GainXP";
/// The experience share of the first [`TERRITORY_EXPERIENCE_BONUS`] point (Observed: 129
/// retail kills at 1 point fit only shares in [0.02941, 0.03030)).
const FIRST_EXPERIENCE_POINT_SHARE: f64 = 0.03;
/// What each later [`TERRITORY_EXPERIENCE_BONUS`] point is worth of the one before (Inferred,
/// fitted: [`territory_experience_share`]).
const NEXT_EXPERIENCE_POINT_WORTH: f64 = 0.9;

/// The CRC-32 of the territory standing bonus pool of territory `territory` (`2` gives
/// `TerritoryRankBonus_2`), as the 4040 call and the point list name it.
pub fn territory_pool_crc(territory: &str) -> u32 {
    lowercase_crc32(&format!("{TERRITORY_POOL_PREFIX}{territory}"))
}

/// The CRC-32 of [`TERRITORY_EXPERIENCE_BONUS`].
pub fn territory_experience_point_crc() -> u32 {
    lowercase_crc32(TERRITORY_EXPERIENCE_BONUS)
}

/// The share of character experience that `points` points of [`TERRITORY_EXPERIENCE_BONUS`]
/// add in their territory: 3 % for the first point and each later point 0.9 of the one before,
/// 0.3 x (1 - 0.9^points). Observed for 0 to 5 points (findings
/// `2026-11-13-kill-xp-rounding.md`, the share intervals of 2,213 retail kills: 1 point
/// [0.02941, 0.03030), 2 [0.05128, 0.06410), 3 [0.08088, 0.08209), 4 [0.10256, 0.10345), 5
/// [0.12000, 0.12500); this curve gives 0.03, 0.057, 0.0813, 0.10317, 0.12285); the curve for 6
/// and more points is Inferred (no ledger holds more than 5).
pub fn territory_experience_share(points: u16) -> f64 {
    let kept = NEXT_EXPERIENCE_POINT_WORTH.powi(i32::from(points));
    FIRST_EXPERIENCE_POINT_SHARE * (1.0 - kept) / (1.0 - NEXT_EXPERIENCE_POINT_WORTH)
}

/// The values one attribute may take: the `Level` rows of its `AttributeDefinition` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttributeRange {
    /// Its value without spent points (retail: 5 for every attribute of a new character).
    pub base: u32,
    /// Its largest value.
    pub max: u32,
}

/// One weapon progression point (`ProgressionPointData`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointRule {
    /// `ProgressionPointId`.
    pub id: String,
    /// The CRC-32 of the lowercase id: its id on the wire.
    pub crc: u32,
    /// The CRC-32 of the lowercase `PointPoolId`.
    pub pool: u32,
    /// `MaxLevel`.
    pub max_level: u16,
    /// `RequiredProgressionPointId` (its CRC) and `RequiredProgressionPointLevel`.
    pub requires: Option<(u32, u16)>,
    /// Whether it is an active ability (`IsActiveAbility` of its `AbilityData` row): an active
    /// ability goes into a mapped slot when it is applied.
    pub active: bool,
}

/// One territory's standing bonus pool (`ProgressionPoolData` of `Category` `Territory`): the
/// territory standing points a player spends there (4040).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerritoryPool {
    /// The territory id, the categorical progression of its standing (`2` of
    /// `TerritoryRankBonus_2`).
    pub territory: String,
    /// `PointCap`: the most points the pool holds.
    pub cap: u32,
    /// `InitialPoints`: the points it holds before any standing rank.
    pub initial: u32,
}

impl TerritoryPool {
    /// The points the pool holds at standing rank `rank` (zero-based): its `InitialPoints` and
    /// one per rank, at most its `PointCap`. Observed (retail `MSQ10-lv40` at 1,789,576,112 s):
    /// territory 2 at rank 8, a pool without `InitialPoints`, held 8 unspent points and took 8
    /// paid bonuses down to 0.
    pub fn points_at(&self, rank: u16) -> u32 {
        self.initial.saturating_add(u32::from(rank)).min(self.cap)
    }
}

/// One territory standing bonus (`ProgressionPointData` of `PoolCategory` `Territory`: every
/// `TB_` row; no row names a `PointPoolId`, so each is a bonus of every territory pool).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerritoryBonus {
    /// `MaxLevel`.
    pub max_level: u16,
    /// Whether taking it uses a point of the pool: `DoNotSpendPoint` is off. Observed (retail
    /// `MSQ10-lv40` at 1,789,576,112 s): `TB_PurchaseHouse` (`DoNotSpendPoint` `TRUE`) left the
    /// pool's unspent count as it was, each paid bonus after it lowered the count by one.
    pub spends_point: bool,
    /// `RequiredCategoricalProgressionLevel`: the standing rank it needs (0 for none).
    pub required_rank: u16,
}

/// One `ProgressionPointData` row, as [`CharacterPoints::with_territory_pools`] takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerritoryBonusRow<'a> {
    /// `ProgressionPointId`.
    pub id: &'a str,
    /// `PoolCategory`.
    pub category: Option<&'a str>,
    /// `MaxLevel`.
    pub max_level: i64,
    /// `DoNotSpendPoint`.
    pub do_not_spend_point: Option<&'a str>,
    /// `RequiredCategoricalProgressionLevel`.
    pub required_rank: Option<i64>,
}

/// The rules of a character's points.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CharacterPoints {
    /// `AttributePoints` of each level, level 0 first.
    level_points: Vec<u32>,
    /// `AttributeRespecCost` of each level, by level: the coins a refund of the spent
    /// attribute points (2409) costs (Observed, retail 2026-08-26 at level 69: the coins fell
    /// by 5,000 at each of 38 refunds, the level row's cost).
    respec_costs: BTreeMap<u32, u64>,
    /// The range of each attribute, by attribute id; empty when a table is missing.
    attributes: Vec<AttributeRange>,
    /// The ability-tree points of the weapon pools, by CRC.
    points: BTreeMap<u32, PointRule>,
    /// The CRC of each `AbilityData` table id, in table order.
    ability_tables: Vec<u32>,
    /// Each weapon pool (CRC) and its `VersionNumber`, in table order.
    pool_versions: Vec<(u32, u32)>,
    /// The `Health` of each Constitution `Level` row, by value.
    constitution_health: BTreeMap<u32, u32>,
    /// The territory standing bonus pools, by CRC.
    territory_pools: BTreeMap<u32, TerritoryPool>,
    /// The territory standing bonuses, by CRC.
    territory_bonuses: BTreeMap<u32, TerritoryBonus>,
    /// The bonuses each territory standing rank offers (`AvailableProgressionPoint1` to `4`), by
    /// rank: a pool's next point picks one bonus of the row of its next unclaimed level.
    territory_offers: BTreeMap<u16, BTreeSet<u32>>,
}

/// One `ProgressionPointData` row, as [`CharacterPoints::build`] takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointRow<'a> {
    /// `ProgressionPointId`.
    pub id: &'a str,
    /// `PointPoolId`.
    pub pool: &'a str,
    /// `MaxLevel`.
    pub max_level: i64,
    /// `RequiredProgressionPointId` and `RequiredProgressionPointLevel`, when both are set.
    pub requires: Option<(&'a str, i64)>,
}

impl CharacterPoints {
    /// The rules of `tables`; a missing table leaves its part empty.
    pub fn of_tables(tables: &Tables) -> Self {
        let levels = tables
            .experience_data
            .iter()
            .filter(|table| table.unique_id.eq_ignore_ascii_case(LEVEL_TABLE))
            .flat_map(|table| &table.rows)
            .map(|row| (row.level_number, row.attribute_points));
        let attribute_levels = tables.attribute_definition.iter().flat_map(|table| {
            table
                .rows
                .iter()
                .map(move |row| (table.unique_id.as_str(), row.level))
        });
        let active = tables
            .ability_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter(|row| row.is_active_ability == Some(true))
            .map(|row| row.ability_id.as_str());
        let pools = tables
            .progression_pool_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| Some((row.progression_pool_id.as_str(), row.version_number?)));
        let points = tables
            .progression_point_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter(|row| row.is_ability == IS_ABILITY)
            .filter_map(|row| {
                Some(PointRow {
                    id: &row.progression_point_id,
                    pool: row.point_pool_id.as_deref()?,
                    max_level: row.max_level,
                    requires: row
                        .required_progression_point_id
                        .as_deref()
                        .zip(row.required_progression_point_level),
                })
            });
        let respec_costs = tables
            .experience_data
            .iter()
            .filter(|table| table.unique_id.eq_ignore_ascii_case(LEVEL_TABLE))
            .flat_map(|table| &table.rows)
            .map(|row| (row.level_number, row.attribute_respec_cost));
        let constitution_health = tables
            .attribute_definition
            .iter()
            .filter(|table| {
                table
                    .unique_id
                    .eq_ignore_ascii_case(ATTRIBUTE_NAMES[CONSTITUTION as usize])
            })
            .flat_map(|table| &table.rows)
            .map(|row| (row.level, row.health));
        Self::build(
            levels,
            attribute_levels,
            tables
                .ability_data
                .iter()
                .map(|table| table.unique_id.as_str()),
            active,
            pools,
            points,
        )
        .with_respec_costs(respec_costs)
        .with_constitution_health(constitution_health)
        .with_territory_pools(
            tables
                .progression_pool_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter(|row| row.category == TERRITORY_CATEGORY)
                .map(|row| {
                    (
                        row.progression_pool_id.as_str(),
                        row.point_cap,
                        row.initial_points.as_deref(),
                    )
                }),
            tables
                .progression_point_data
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| TerritoryBonusRow {
                    id: &row.progression_point_id,
                    category: row.pool_category.as_deref(),
                    max_level: row.max_level,
                    do_not_spend_point: row.do_not_spend_point.as_deref(),
                    required_rank: row.required_categorical_progression_level,
                }),
        )
        .with_territory_offers(
            tables
                .categorical_progression_rank_data
                .iter()
                .filter(|table| {
                    table
                        .unique_id
                        .eq_ignore_ascii_case(TERRITORY_STANDING_RANK_TABLE)
                })
                .flat_map(|table| &table.rows)
                .map(|row| {
                    (
                        row.rank,
                        [
                            row.available_progression_point1.as_deref(),
                            row.available_progression_point2.as_deref(),
                            row.available_progression_point3.as_deref(),
                            row.available_progression_point4.as_deref(),
                        ],
                    )
                }),
        )
    }

    /// These rules with the territory standing bonus `pools` (`ProgressionPoolId`, `PointCap`,
    /// `InitialPoints`) and the territory bonuses among `points` (the rows of `PoolCategory`
    /// `Territory`); a pool id without the territory prefix, or an `InitialPoints` cell that is
    /// no number, is skipped or 0.
    #[must_use]
    pub fn with_territory_pools<'a>(
        mut self,
        pools: impl IntoIterator<Item = (&'a str, i64, Option<&'a str>)>,
        points: impl IntoIterator<Item = TerritoryBonusRow<'a>>,
    ) -> Self {
        for (id, cap, initial) in pools {
            let Some(territory) = id.strip_prefix(TERRITORY_POOL_PREFIX) else {
                continue;
            };
            self.territory_pools.insert(
                lowercase_crc32(id),
                TerritoryPool {
                    territory: territory.to_owned(),
                    cap: clamp(cap),
                    initial: initial
                        .and_then(|cell| cell.trim().parse().ok())
                        .unwrap_or_default(),
                },
            );
        }
        for row in points
            .into_iter()
            .filter(|row| row.category == Some(TERRITORY_CATEGORY))
        {
            self.territory_bonuses.insert(
                lowercase_crc32(row.id),
                TerritoryBonus {
                    max_level: small(row.max_level),
                    spends_point: !row.do_not_spend_point.and_then(parse_bool).unwrap_or(false),
                    required_rank: row.required_rank.map_or(0, small),
                },
            );
        }
        self
    }

    /// The territory standing bonus pool whose wire id is `crc`.
    pub fn territory_pool(&self, crc: u32) -> Option<&TerritoryPool> {
        self.territory_pools.get(&crc)
    }

    /// The territory standing bonus whose wire id is `crc`.
    pub fn territory_bonus(&self, crc: u32) -> Option<&TerritoryBonus> {
        self.territory_bonuses.get(&crc)
    }

    /// Whether territory standing rank `rank` offers bonus `crc`. Observed (retail `MSQ10-lv40`
    /// at 1,289 s): territory 2 at rank 8 spent its 8 points on `TB_GainXP`, `TB_GainStorage`,
    /// `TB_GainGatherRate`, `TB_GainXP`, `TB_GainGatherRate`, `TB_GainXP`, `TB_GainGatherRate`
    /// and `TB_GainXP`: one bonus of each of the rows 0 to 7 in turn, where rank 8's own row
    /// offers neither `TB_GainXP` nor `TB_GainStorage`.
    pub fn territory_rank_offers(&self, rank: u16, crc: u32) -> bool {
        self.territory_offers
            .get(&rank)
            .is_some_and(|offers| offers.contains(&crc))
    }

    /// These rules with the bonuses each territory standing rank offers: `rows` are the `Rank`
    /// and the `AvailableProgressionPoint1` to `4` cells of the territory standing rank table.
    #[must_use]
    pub fn with_territory_offers<'a>(
        mut self,
        rows: impl IntoIterator<Item = (i64, [Option<&'a str>; 4])>,
    ) -> Self {
        self.territory_offers = rows
            .into_iter()
            .map(|(rank, offers)| {
                (
                    small(rank),
                    offers.into_iter().flatten().map(lowercase_crc32).collect(),
                )
            })
            .collect();
        self
    }

    /// These rules with the Constitution `rows` (`Level`, `Health`); a negative cell is 0.
    #[must_use]
    pub fn with_constitution_health(mut self, rows: impl IntoIterator<Item = (i64, i64)>) -> Self {
        self.constitution_health = rows
            .into_iter()
            .map(|(level, health)| (clamp(level), clamp(health)))
            .collect();
        self
    }

    /// The max health that Constitution `value` gives: its row's `Health`, else the row below
    /// it; 0 below the first row or without the table.
    pub fn constitution_health(&self, value: u32) -> u32 {
        self.constitution_health
            .range(..=value)
            .next_back()
            .map_or(0, |(_, health)| *health)
    }

    /// These rules with the attribute refund cost `costs` of each level (level number,
    /// `AttributeRespecCost`); a negative cost is 0.
    #[must_use]
    pub fn with_respec_costs(mut self, costs: impl IntoIterator<Item = (i64, i64)>) -> Self {
        self.respec_costs = costs
            .into_iter()
            .filter_map(|(level, cost)| {
                Some((u32::try_from(level).ok()?, u64::try_from(cost.max(0)).ok()?))
            })
            .collect();
        self
    }

    /// The coins a refund of the spent attribute points costs a character of `level`; 0 for a
    /// level the table does not list.
    pub fn attribute_respec_cost(&self, level: u32) -> u64 {
        self.respec_costs.get(&level).copied().unwrap_or_default()
    }

    /// The rules of the level rows `levels` (level number, `AttributePoints`), the attribute
    /// rows `attribute_levels` (`AttributeDefinition` table id, `Level`), the ability tables
    /// `ability_tables` (ids, in table order), the ids of the `active` abilities, the weapon
    /// `pools` (id, `VersionNumber`) and the ability-tree `points` of every pool; the points
    /// of a pool without a version are not weapon points and are left out.
    pub fn build<'a>(
        levels: impl IntoIterator<Item = (i64, i64)>,
        attribute_levels: impl IntoIterator<Item = (&'a str, i64)> + Clone,
        ability_tables: impl IntoIterator<Item = &'a str>,
        active: impl IntoIterator<Item = &'a str>,
        pools: impl IntoIterator<Item = (&'a str, i64)>,
        points: impl IntoIterator<Item = PointRow<'a>>,
    ) -> Self {
        let mut levels: Vec<(i64, i64)> = levels.into_iter().collect();
        levels.sort_unstable();
        let ranges: Option<Vec<AttributeRange>> = ATTRIBUTE_NAMES
            .iter()
            .map(|name| {
                let levels: Vec<u32> = attribute_levels
                    .clone()
                    .into_iter()
                    .filter(|(table, _)| table.eq_ignore_ascii_case(name))
                    .map(|(_, level)| clamp(level))
                    .collect();
                Some(AttributeRange {
                    base: *levels.iter().min()?,
                    max: *levels.iter().max()?,
                })
            })
            .collect();
        let active: BTreeSet<u32> = active.into_iter().map(lowercase_crc32).collect();
        let pool_versions: Vec<(u32, u32)> = pools
            .into_iter()
            .map(|(pool, version)| (lowercase_crc32(pool), clamp(version)))
            .collect();
        let points = points
            .into_iter()
            .filter_map(|row| {
                let pool = lowercase_crc32(row.pool);
                pool_versions
                    .iter()
                    .any(|(weapon, _)| *weapon == pool)
                    .then(|| {
                        let crc = lowercase_crc32(row.id);
                        let rule = PointRule {
                            id: row.id.to_owned(),
                            crc,
                            pool,
                            max_level: small(row.max_level),
                            requires: row
                                .requires
                                .map(|(id, level)| (lowercase_crc32(id), small(level))),
                            active: active.contains(&crc),
                        };
                        (crc, rule)
                    })
            })
            .collect();
        Self {
            level_points: levels
                .into_iter()
                .map(|(_, points)| clamp(points))
                .collect(),
            attributes: ranges.unwrap_or_default(),
            points,
            ability_tables: client_table_order(ability_tables.into_iter().map(lowercase_crc32)),
            pool_versions,
            respec_costs: BTreeMap::new(),
            constitution_health: BTreeMap::new(),
            territory_pools: BTreeMap::new(),
            territory_bonuses: BTreeMap::new(),
            territory_offers: BTreeMap::new(),
        }
    }

    /// The attribute points a character of `level` (zero-based) has been given: the
    /// `AttributePoints` of every level up to it (retail: 10 at level 2, 480 at level 66).
    pub fn attribute_points_at(&self, level: u32) -> u32 {
        let levels = usize::try_from(level).map_or(usize::MAX, |level| level.saturating_add(1));
        self.level_points
            .iter()
            .take(levels)
            .fold(0, |sum, points| sum.saturating_add(*points))
    }

    /// The range of attribute `id`; `None` for an id the client does not have, or without the
    /// attribute tables.
    pub fn attribute(&self, id: u32) -> Option<AttributeRange> {
        self.attributes.get(usize::try_from(id).ok()?).copied()
    }

    /// The weapon progression point whose wire id is `crc`.
    pub fn point(&self, crc: u32) -> Option<&PointRule> {
        self.points.get(&crc)
    }

    /// The weapon progression point `id` (any case).
    pub fn point_by_id(&self, id: &str) -> Option<&PointRule> {
        self.points.get(&lowercase_crc32(id))
    }

    /// Every weapon progression point, by CRC.
    pub fn points(&self) -> impl Iterator<Item = &PointRule> {
        self.points.values()
    }

    /// The CRC of every ability table, in table order.
    pub fn ability_tables(&self) -> &[u32] {
        &self.ability_tables
    }

    /// Each weapon pool (CRC) and its `VersionNumber`.
    pub fn pool_versions(&self) -> &[(u32, u32)] {
        &self.pool_versions
    }
}

/// `tables` in the client's order ([`CLIENT_ABILITY_TABLE_ORDER`]); a table the order does not
/// name goes after those, in the bundle's order.
fn client_table_order(tables: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut tables: Vec<u32> = tables.into_iter().collect();
    tables.sort_by_key(|table| {
        CLIENT_ABILITY_TABLE_ORDER
            .iter()
            .position(|known| known == table)
            .unwrap_or(CLIENT_ABILITY_TABLE_ORDER.len())
    });
    tables
}

/// A table number as a count: negative is 0, above `u32::MAX` is `u32::MAX`.
fn clamp(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

/// A table number as a small count: negative is 0, above `u16::MAX` is `u16::MAX`.
fn small(value: i64) -> u16 {
    u16::try_from(value.max(0)).unwrap_or(u16::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn territory_experience_points_give_the_retail_shares() {
        /// The Observed share interval of 1 to 5 points (findings).
        const INTERVALS: [(f64, f64); 5] = [
            (0.029_41, 0.030_30),
            (0.051_28, 0.064_10),
            (0.080_88, 0.082_09),
            (0.102_56, 0.103_45),
            (0.120_00, 0.125_00),
        ];
        assert!(territory_experience_share(0).abs() < f64::EPSILON);
        for (points, (low, high)) in (1..).zip(INTERVALS) {
            let share = territory_experience_share(points);
            assert!(share >= low && share < high, "{points} points: {share}");
        }
        assert_eq!(
            territory_pool_crc("12"),
            lowercase_crc32("TerritoryRankBonus_12")
        );
        assert_eq!(territory_experience_point_crc(), 238_159_249);
    }

    #[test]
    fn the_ability_tables_go_in_the_clients_order() {
        let sword = lowercase_crc32("SwordAbilityTable");
        let flail = lowercase_crc32("FlailAbilityTable");
        let unknown = lowercase_crc32("NotARetailTable");
        let ordered = client_table_order([unknown, sword, flail]);
        assert_eq!(ordered, [flail, sword, unknown]);
        assert_eq!(
            CLIENT_ABILITY_TABLE_ORDER
                .iter()
                .position(|table| *table == sword),
            Some(27),
            "retail's 2701 named the sword table 27"
        );
    }

    /// Retail `AttributePoints` of levels 0 to 3 (`javelindata_xpamountsbylevel`).
    const LEVEL_POINTS: [i64; 4] = [0, 5, 5, 5];
    /// Retail `AttributeDefinition` levels run 5 to 500.
    const BASE: i64 = 5;
    const MAX: i64 = 500;
    const POOL: &str = "GreatSwordAbilityTable";
    /// The ability table of the pool (another case of the same id).
    const TABLE: &str = "GreatswordAbilityTable";
    const COMBO: &str = "Ability_Greatsword_Combo";
    const UPGRADE: &str = "Upgrade_Greatsword_Combo_1";
    /// Its retail `VersionNumber`.
    const POOL_VERSION: i64 = 1;
    const MAX_LEVEL: i64 = 10;
    /// A territory pool: no version.
    const TERRITORY_POINT: &str = "Territory_Standing_Point";

    /// The retail rows of a new character's greatsword tree start.
    pub(crate) fn rules() -> CharacterPoints {
        let attribute_levels: Vec<(&str, i64)> = ATTRIBUTE_NAMES
            .iter()
            .flat_map(|name| [(*name, MAX), (*name, BASE)])
            .collect();
        let point = |id, requires| PointRow {
            id,
            pool: POOL,
            max_level: MAX_LEVEL,
            requires,
        };
        CharacterPoints::build(
            (0..)
                .zip(LEVEL_POINTS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev(),
            attribute_levels,
            [TABLE],
            [COMBO],
            [(POOL, POOL_VERSION)],
            [
                point(COMBO, None),
                point(UPGRADE, Some((COMBO, 1))),
                PointRow {
                    id: TERRITORY_POINT,
                    pool: "TerritoryRankBonus_2",
                    max_level: MAX_LEVEL,
                    requires: None,
                },
            ],
        )
    }

    #[test]
    fn the_rules_come_from_the_rows() {
        let rules = rules();
        assert_eq!(rules.attribute_points_at(0), 0);
        // Retail: 10 unspent points after the first level up (level 0 to 2).
        assert_eq!(rules.attribute_points_at(2), 10);
        assert_eq!(rules.attribute_points_at(u32::MAX), 15);
        assert_eq!(
            rules.attribute(2),
            Some(AttributeRange {
                base: clamp(BASE),
                max: clamp(MAX)
            })
        );
        assert_eq!(rules.attribute(5), None);
        let combo = rules.point_by_id(COMBO).expect("combo");
        assert!(combo.active);
        assert_eq!(combo.pool, lowercase_crc32(POOL));
        assert_eq!(combo.requires, None);
        let upgrade = rules.point(lowercase_crc32(UPGRADE)).expect("upgrade");
        assert!(!upgrade.active);
        assert_eq!(upgrade.requires, Some((combo.crc, 1)));
        assert_eq!(upgrade.max_level, 10);
        assert!(rules.point_by_id(TERRITORY_POINT).is_none());
        assert_eq!(rules.ability_tables(), [lowercase_crc32(POOL)]);
        assert_eq!(rules.pool_versions(), [(lowercase_crc32(POOL), 1)]);
    }

    /// Retail `AttributeRespecCost` of levels 58 and 59 (content bundle 25810808).
    const RESPEC_COSTS: [(i64, i64); 3] = [(59, 5_000), (58, 0), (-1, 7)];

    #[test]
    fn a_refund_costs_the_level_rows_coins() {
        let rules = rules().with_respec_costs(RESPEC_COSTS);
        assert_eq!(rules.attribute_respec_cost(59), 5_000);
        assert_eq!(rules.attribute_respec_cost(58), 0);
        assert_eq!(
            rules.attribute_respec_cost(60),
            0,
            "a level the table does not list"
        );
        assert_eq!(rules.attribute_points_at(2), 10, "the other rules stay");
    }

    /// Retail Constitution `Health` of a few `Level` rows (content bundle 25810808).
    const CONSTITUTION_ROWS: [(i64, i64); 4] = [(5, 0), (10, 200), (200, 6_419), (-1, 9)];

    #[test]
    fn constitution_gives_its_rows_health() {
        let rules = rules().with_constitution_health(CONSTITUTION_ROWS);
        assert_eq!(rules.constitution_health(5), 0);
        assert_eq!(rules.constitution_health(10), 200);
        assert_eq!(rules.constitution_health(200), 6_419);
        assert_eq!(rules.constitution_health(150), 200, "the row below");
        assert_eq!(rules.constitution_health(0), 9, "a negative level is 0");
        assert_eq!(CharacterPoints::default().constitution_health(200), 0);
    }

    #[test]
    fn tables_without_the_rows_give_no_rules() {
        let rules = CharacterPoints::of_tables(&Tables::default());
        assert_eq!(rules.attribute_points_at(10), 0);
        assert_eq!(rules.attribute(0), None);
        assert!(rules.point_by_id(COMBO).is_none());
        assert!(rules.ability_tables().is_empty());
    }

    /// The retail rows (content bundle 25810808) of `TB_GainStanding` and `TB_PurchaseHouse`:
    /// no `PointPoolId`, `PoolCategory` `Territory`.
    const GAIN_STANDING: TerritoryBonusRow<'static> = TerritoryBonusRow {
        id: "TB_GainStanding",
        category: Some(TERRITORY_CATEGORY),
        max_level: 102,
        do_not_spend_point: None,
        required_rank: None,
    };
    const PURCHASE_HOUSE: TerritoryBonusRow<'static> = TerritoryBonusRow {
        id: "TB_PurchaseHouse",
        category: Some(TERRITORY_CATEGORY),
        max_level: 1,
        do_not_spend_point: Some("TRUE"),
        required_rank: Some(1),
    };

    #[test]
    fn territory_bonuses_are_the_territory_rows() {
        const POOL: &str = "TerritoryRankBonus_2";
        let weapon_upgrade = TerritoryBonusRow {
            id: UPGRADE,
            category: None,
            max_level: 1,
            do_not_spend_point: None,
            required_rank: None,
        };
        let rules = CharacterPoints::default().with_territory_pools(
            [(POOL, 300, None), (TABLE, 18, None)],
            [GAIN_STANDING, PURCHASE_HOUSE, weapon_upgrade],
        );
        let pool = rules
            .territory_pool(lowercase_crc32(POOL))
            .expect("the pool");
        assert_eq!(
            pool,
            &TerritoryPool {
                territory: "2".to_owned(),
                cap: 300,
                initial: 0,
            }
        );
        assert_eq!(pool.points_at(8), 8, "retail: rank 8, 8 points");
        assert_eq!(
            rules.territory_bonus(lowercase_crc32(GAIN_STANDING.id)),
            Some(&TerritoryBonus {
                max_level: 102,
                spends_point: true,
                required_rank: 0,
            })
        );
        assert_eq!(
            rules.territory_bonus(lowercase_crc32(PURCHASE_HOUSE.id)),
            Some(&TerritoryBonus {
                max_level: 1,
                spends_point: false,
                required_rank: 1,
            })
        );
        assert_eq!(
            rules.territory_pool(lowercase_crc32(TABLE)),
            None,
            "a weapon pool"
        );
        assert_eq!(rules.territory_bonus(lowercase_crc32(UPGRADE)), None);
    }

    #[test]
    fn each_standing_rank_offers_the_bonuses_of_its_row() {
        /// The retail rows (build 25810808) of ranks 0 and 1 of `Territory_Standing`.
        const RANK_0: [Option<&str>; 4] = [
            Some("TB_GainStanding"),
            Some("TB_GainXP"),
            Some("TB_GainGatherRate"),
            Some("TB_PurchaseHouse"),
        ];
        const RANK_1: [Option<&str>; 4] = [
            Some("TB_TaxStations"),
            Some("TB_TaxTradingPost"),
            Some("TB_GainStorage"),
            Some("TB_PurchaseHouse"),
        ];
        /// The last rank (300) offers nothing.
        const TOP_RANK: i64 = 300;
        let rules = CharacterPoints::default().with_territory_offers([
            (0, RANK_0),
            (1, RANK_1),
            (TOP_RANK, [None; 4]),
        ]);
        let storage = lowercase_crc32("TB_GainStorage");
        let house = lowercase_crc32("TB_PurchaseHouse");
        assert!(
            !rules.territory_rank_offers(0, storage),
            "rank 0 has no storage"
        );
        assert!(rules.territory_rank_offers(1, storage));
        assert!(rules.territory_rank_offers(0, house));
        assert!(rules.territory_rank_offers(1, house));
        assert!(!rules.territory_rank_offers(300, house), "the last rank");
        assert!(
            !rules.territory_rank_offers(2, house),
            "a rank without a row"
        );
    }

    /// The content bundle's `Territory_Standing` rows reach the rules.
    #[test]
    fn the_bundle_s_standing_ranks_offer_their_retail_rows() {
        const LAST_RANK: u16 = 300;
        let bundle = crate::ContentBundle::load(&crate::layout::repo_layout()).expect("bundle");
        let rules = CharacterPoints::of_tables(&bundle.tables);
        let offers = |rank, id: &str| rules.territory_rank_offers(rank, lowercase_crc32(id));
        assert!(offers(0, "TB_GainXP"));
        assert!(!offers(0, "TB_GainStorage"));
        assert!(offers(1, "TB_GainStorage"));
        assert!(!offers(1, "TB_GainXP"));
        assert!(offers(LAST_RANK - 1, "TB_PurchaseHouse"));
        assert!(
            !offers(LAST_RANK, "TB_PurchaseHouse"),
            "the last rank offers nothing"
        );
    }

    #[test]
    fn a_pool_holds_its_initial_points_and_one_per_rank_up_to_its_cap() {
        let pool = TerritoryPool {
            territory: "2".to_owned(),
            cap: 10,
            initial: 1,
        };
        assert_eq!(pool.points_at(0), 1);
        assert_eq!(pool.points_at(4), 5);
        assert_eq!(pool.points_at(u16::MAX), 10, "at most the cap");
    }
}
