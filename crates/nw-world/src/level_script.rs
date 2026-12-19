// SPDX-License-Identifier: AGPL-3.0-or-later
//! The script slices of an instance level (dungeon2 study, run 15): the game mode's `SlicePath`
//! slice (`slices/dungeon/levelscripts/amrinedungeon.dynamicslice`), placed by a capital of the
//! level's `dungeon_script` layer, and the encounter slices its spawners spawn
//! (`slices/dungeon_eventmanager/encounters/dg_enc_windsward_00_boss.dynamicslice`).
//!
//! Every slice is an ObjectStream whose root holds a slice component with the slice's entities.
//! An entity has an `Id`, a `Name`, a transform component (`m_localTM` relative to `m_parentId`)
//! and the components this reader keeps (type UUIDs from the client's registrations, names from
//! the strings of the functions that use them, `local-data/re-sweep`):
//!
//! - spawners (`PrefabSpawnerComponent`, `PointSpawnerComponent`, `SpawnerComponent`): the slice
//!   or alias asset they spawn and when;
//! - `AIVariantProviderComponent`: the vitals row of a spawner slice's mob;
//! - `EncounterManagerComponent`: an encounter's top stages and its activation;
//! - `EncounterComponent`: one stage (a wave or a phase): its child stages, its spawn timeline
//!   (`SpawnDefinition`), its objectives and its start and end actions;
//! - the spawn rules of a spawner entity, on a component of its kind beside its spawner (the
//!   area spawner's `m_liveCount`, `m_minRespawnRange`, `m_maxRespawnRange`, `m_spawnOnEnable`,
//!   `m_respawnAfterDeath`, `m_maintainPopulation`; the point spawner's `m_minRespawnCooldown`,
//!   `m_maxRespawnCooldown`, `m_spawnOnInitialize`; the client's field names);
//! - `DetectionVolumeComponent`: the radius of an encounter's player volume;
//! - `GatherableControllerComponent`: a loot container's loot table;
//! - the replicated components of a level object (a gate, a door, a switch) and of an encounter
//!   slice's own entities: each one's replica index (field `m_replicationIndex`, CRC `81e598c5`, of its
//!   base class), which is its component number on the wire (Observed, dungeon gates note
//!   2026-11-11: every member of the Amrine, Starstone and Dynasty gates and of the Dynasty cave
//!   monolith fits it), and for a timeline its asset, for a delayed event its delay.
//!
//! An entity's place in its slice is its `m_worldTM` when it has one: retail places the
//! Starstone level script's encounters, doors and arena blockers by it, not by the chain of
//! their parents' `m_localTM` (Observed: the folder entities `Encounters` and `PortalStone` of
//! `shatteredobeliskdungeon` stand at (-576, -484, -342) while each child's own transform is
//! the place retail shows; the boss encounter, the boss door and both arena blockers, 4 of 4;
//! the entities of the Amrine and Starstone level scripts keep `m_worldTM` equal to `m_localTM`,
//! 436 of 436).
//!
//! An asset reference (`m_sliceAsset`, `m_aliasAsset`, `m_trackedSlice`) is the asset GUID
//! (16 bytes), its sub id and type, then the hint path as a big-endian `u64` length at byte 48
//! and the text (Observed: 9,821 of 9,821 references of the dungeon slices).

use nw_content::dungeon_gates::GateTimeline;
use nw_formats::objectstream::{Element, ObjectStreamError, UUID_SIZE, lowercase_crc32};
use serde::{Deserialize, Serialize};

use crate::collision::Geometry;
use crate::effect_areas::{POLYGON_PRISM_TYPE, PrismOutline, prism_outline};
use crate::slice_data::{Basis, GUID_LEN, IDENTITY, SliceDataError, transform_from_bytes};
use crate::slice_triggers::TriggerEvent;

/// `{418D3A41-A6F7-47BD-8F7D-33AE499CC523}` `ParticipantTrackerComponent` (the class name is in
/// `NewWorld.exe`, `FUN_1427282c0`; its server facet's fields in `FUN_142732050`). Observed: the
/// root of `enc_worldevent_99b_msq_yonasretreat` holds one ([`ParticipantTracker`]).
pub const PARTICIPANT_TRACKER_TYPE: [u8; UUID_SIZE] = [
    0x41, 0x8d, 0x3a, 0x41, 0xa6, 0xf7, 0x47, 0xbd, 0x8f, 0x7d, 0x33, 0xae, 0x49, 0x9c, 0xc5, 0x23,
];
/// The name CRC of a participant tracker's grace period, `m_gracePeriodSec` (Observed: 10).
pub const PARTICIPANT_GRACE_NAME: u32 = 0x7112_5b33;
/// The name CRC of a participant tracker's game event, `m_participantAddedGameEventId`
/// (Observed: `99B_MSQ_05_YonasRetreatProx_Added`).
pub const PARTICIPANT_ADDED_EVENT_NAME: u32 = 0xa80d_5483;
/// `{48866F1B-791B-4606-A20C-22153D1750FA}` `EncounterManagerComponent`.
pub const ENCOUNTER_MANAGER_TYPE: [u8; UUID_SIZE] = [
    0x48, 0x86, 0x6f, 0x1b, 0x79, 0x1b, 0x46, 0x06, 0xa2, 0x0c, 0x22, 0x15, 0x3d, 0x17, 0x50, 0xfa,
];
/// `{D1BC08CE-E244-4F31-84F4-DBD4D4BED1C8}` `EncounterComponent`.
pub const ENCOUNTER_STAGE_TYPE: [u8; UUID_SIZE] = [
    0xd1, 0xbc, 0x08, 0xce, 0xe2, 0x44, 0x4f, 0x31, 0x84, 0xf4, 0xdb, 0xd4, 0xd4, 0xbe, 0xd1, 0xc8,
];
/// `{B52D0D52-99CD-41BE-B6F7-D2519C15BF14}` `PrefabSpawnerComponent`.
pub const PREFAB_SPAWNER_TYPE: [u8; UUID_SIZE] = [
    0xb5, 0x2d, 0x0d, 0x52, 0x99, 0xcd, 0x41, 0xbe, 0xb6, 0xf7, 0xd2, 0x51, 0x9c, 0x15, 0xbf, 0x14,
];
/// `{D407E673-6F0B-4283-8C30-AE9A396F5822}` `PointSpawnerComponent`.
pub const POINT_SPAWNER_TYPE: [u8; UUID_SIZE] = [
    0xd4, 0x07, 0xe6, 0x73, 0x6f, 0x0b, 0x42, 0x83, 0x8c, 0x30, 0xae, 0x9a, 0x39, 0x6f, 0x58, 0x22,
];
/// `{55A5FED5-B91E-4CEC-B605-1BA0553735BD}`: the area spawner (class name Unknown; the client
/// registers the id in `FUN_142585540`). Observed in
/// `catacombs_extraction_sustainwave.dynamicslice`: the fields `m_sliceAsset`, `m_aliasAsset`,
/// `m_liveCount` (4), `m_minRespawnRange` (2 s), `m_maxRespawnRange` (7 s), `m_spawnOnEnable`
/// and `m_locations` (its nine spawn point entities).
pub const AREA_SPAWNER_TYPE: [u8; UUID_SIZE] = [
    0x55, 0xa5, 0xfe, 0xd5, 0xb9, 0x1e, 0x4c, 0xec, 0xb6, 0x05, 0x1b, 0xa0, 0x55, 0x37, 0x35, 0xbd,
];
/// `{1D3D6391-52BC-7703-563A-E2C7E674B255}`: a persistent area status effect (client field
/// lists `FUN_143ff0820`: `m_detectionEntity`, `m_addStatusEffects`, `m_removeStatusEffects`,
/// `m_removeOnExit`, `m_initialDelaySeconds`, `m_reapplicationDelaySeconds`, ..., and
/// `FUN_143ff0b20` `PersistentAreaStatusEffectData`). Observed on the catacomb falling debris's
/// `DamageVolumeStun` entity: it adds `Stunned_Afflict` to the characters in the entity's
/// 1.2 m detection sphere.
pub const AREA_STATUS_EFFECT_TYPE: [u8; UUID_SIZE] = [
    0x1d, 0x3d, 0x63, 0x91, 0x52, 0xbc, 0x77, 0x03, 0x56, 0x3a, 0xe2, 0xc7, 0xe6, 0x74, 0xb2, 0x55,
];
/// `{1FF7A74B-8C58-42F2-8A68-1706D75F57D0}`: the spawn settings next to a spawner component on
/// the same entity (class name Unknown; its field list is the client's `FUN_143c17190`:
/// `m_destroySpawnsOnDeactivate`, `m_destroySpawnsOnDeath`, `m_destroySpawnsOnDestroyed`,
/// `m_spawnCap`, `m_aggroDelayOverride`, ...). Observed on the holdout's and the corrupted
/// breaches' area spawner entities.
pub const SPAWNER_SETTINGS_TYPE: [u8; UUID_SIZE] = [
    0x1f, 0xf7, 0xa7, 0x4b, 0x8c, 0x58, 0x42, 0xf2, 0x8a, 0x68, 0x17, 0x06, 0xd7, 0x5f, 0x57, 0xd0,
];
/// `{0C848755-1F41-4408-B2BE-0A3627674F50}`: a creature slice's vitals component (class name
/// Unknown), whose field [`CREATURE_VITALS_NAME`] names the creature's vitals row.
pub const CREATURE_VITALS_TYPE: [u8; UUID_SIZE] = [
    0x0c, 0x84, 0x87, 0x55, 0x1f, 0x41, 0x44, 0x08, 0xb2, 0xbe, 0x0a, 0x36, 0x27, 0x67, 0x4f, 0x50,
];
/// The vitals row field of [`CREATURE_VITALS_TYPE`] (name Unknown, CRC `9304da38`). Observed:
/// `dg_catacombs_extraction_bloodbeast` holds `Lost_Bloodbeast_Catacombs_Extraction`, and the
/// retail mob of that slice has the vitals CRC `0d513e33` of that row (`CATACOMBS5` 1604.9 s).
pub const CREATURE_VITALS_NAME: u32 = 0x9304_da38;
/// `{8B86F1ED-3CA0-4E28-B816-4F5BA3267C13}` `AIVariantProviderComponent`.
pub const VARIANT_PROVIDER_TYPE: [u8; UUID_SIZE] = [
    0x8b, 0x86, 0xf1, 0xed, 0x3c, 0xa0, 0x4e, 0x28, 0xb8, 0x16, 0x4f, 0x5b, 0xa3, 0x26, 0x7c, 0x13,
];
/// `{41BC3BB3-EF30-41E4-B751-12C4EAB97C0E}` `DetectionVolumeComponent`.
pub const DETECTION_VOLUME_TYPE: [u8; UUID_SIZE] = [
    0x41, 0xbc, 0x3b, 0xb3, 0xef, 0x30, 0x41, 0xe4, 0xb7, 0x51, 0x12, 0xc4, 0xea, 0xb9, 0x7c, 0x0e,
];
/// `{7C7256B3-CAD2-4782-A5FD-7EDFE8D9E311}`: a damage volume of a spell slice (class name
/// Unknown): a query shape (`m_shape`), a cast type ([`DAMAGE_CAST_TYPE_NAME`]) and a damage
/// row ([`DAMAGE_TABLE_NAME`], [`DAMAGE_ROW_NAME`]). Observed: the great axe's
/// `greataxe_gravitywell_vortex` holds three, `VortexPull` (radius 4,
/// `GreatAxe_GravityWell_Vortex`), `VortexRoot` (no shape of its own, beside a detection
/// capsule of radius 0.5; `GreatAxe_GravityWell_Vortex_Root`) and `Burst` (4,
/// `GreatAxe_GravityWell_Burst`), all of cast type [`EXPLOSION_CAST`].
pub const DAMAGE_VOLUME_TYPE: [u8; UUID_SIZE] = [
    0x7c, 0x72, 0x56, 0xb3, 0xca, 0xd2, 0x47, 0x82, 0xa5, 0xfd, 0x7e, 0xdf, 0xe8, 0xd9, 0xe3, 0x11,
];
/// The cast type field of [`DAMAGE_VOLUME_TYPE`] (name Unknown, CRC `ec1de8d0`).
pub const DAMAGE_CAST_TYPE_NAME: u32 = 0xec1d_e8d0;
/// The damage table field of [`DAMAGE_VOLUME_TYPE`] (name Unknown, CRC `75d412f9`).
pub const DAMAGE_TABLE_NAME: u32 = 0x75d4_12f9;
/// The damage row field of [`DAMAGE_VOLUME_TYPE`] (name Unknown, CRC `a8dc00cf`).
pub const DAMAGE_ROW_NAME: u32 = 0xa8dc_00cf;
/// The cast type of the damage volumes of the spell slices (`ExplosionCast`): a volume that
/// takes each target inside it once while its entity is active (Inferred from the Gravity Well
/// slice: `VortexRoot` hits in a detection capsule that the slice turns off at 1.0 s).
pub const EXPLOSION_CAST: &str = "ExplosionCast";
/// How deep the fields of a [`DAMAGE_VOLUME_TYPE`] component lie under it.
const DAMAGE_VOLUME_DEPTH: usize = 4;
/// `{E3DF5790-F0AD-43AE-9FB2-0A37F873DECB}` `TriggerAreaComponent` (the client's type id
/// function `FUN_140d65c30`, called by the component's allocator `FUN_140964980`).
pub const TRIGGER_AREA_TYPE: [u8; UUID_SIZE] = [
    0xe3, 0xdf, 0x57, 0x90, 0xf0, 0xad, 0x43, 0xae, 0x9f, 0xb2, 0x0a, 0x37, 0xf8, 0x73, 0xde, 0xcb,
];
/// `{5EDF4B9E-0D3D-40B8-8C91-5142BCFC30A6}` the engine's `BoxShapeComponent` (`Dimensions`, the
/// full size).
pub const BOX_SHAPE_TYPE: [u8; UUID_SIZE] = [
    0x5e, 0xdf, 0x4b, 0x9e, 0x0d, 0x3d, 0x40, 0xb8, 0x8c, 0x91, 0x51, 0x42, 0xbc, 0xfc, 0x30, 0xa6,
];
/// `{E24CBFF0-2531-4F8D-A8AB-47AF4D54BCD2}` the engine's `SphereShapeComponent` (`Radius`).
pub const SPHERE_SHAPE_TYPE: [u8; UUID_SIZE] = [
    0xe2, 0x4c, 0xbf, 0xf0, 0x25, 0x31, 0x4f, 0x8d, 0xa8, 0xab, 0x47, 0xaf, 0x4d, 0x54, 0xbc, 0xd2,
];
/// `{B0C6AA97-E754-4E33-8D32-33E267DB622F}` the engine's `CylinderShapeComponent` (`Height`,
/// `Radius`).
pub const CYLINDER_SHAPE_TYPE: [u8; UUID_SIZE] = [
    0xb0, 0xc6, 0xaa, 0x97, 0xe7, 0x54, 0x4e, 0x33, 0x8d, 0x32, 0x33, 0xe2, 0x67, 0xdb, 0x62, 0x2f,
];
/// `{967EC13D-364D-4696-AB5C-C00CC05A2305}` the engine's `CapsuleShapeComponent` (`Height`,
/// `Radius`).
pub const CAPSULE_SHAPE_TYPE: [u8; UUID_SIZE] = [
    0x96, 0x7e, 0xc1, 0x3d, 0x36, 0x4d, 0x46, 0x96, 0xab, 0x5c, 0xc0, 0x0c, 0xc0, 0x5a, 0x23, 0x05,
];
/// `{5BA2D1FC-DB9D-4B81-88C9-89787D5C19F1}` the game's rigid body component: its
/// `m_configuration` holds a collision filter (`m_strFilter`), an own query shape
/// (`m_collisionShape`) and that shape's offset (`m_center`) (`content-tool` collision build).
pub const GAME_RIGID_BODY_TYPE: [u8; UUID_SIZE] = [
    0x5b, 0xa2, 0xd1, 0xfc, 0xdb, 0x9d, 0x4b, 0x81, 0x88, 0xc9, 0x89, 0x78, 0x7d, 0x5c, 0x19, 0xf1,
];
/// `{C6651A66-23D4-4508-B4AD-180C516655A8}` `QueryShapeBox`: `m_box`, its half size (the client
/// builds it from bounds as `(max - min) * 0.5`, `FUN_143534110`).
pub const QUERY_SHAPE_BOX_TYPE: [u8; UUID_SIZE] = [
    0xc6, 0x65, 0x1a, 0x66, 0x23, 0xd4, 0x45, 0x08, 0xb4, 0xad, 0x18, 0x0c, 0x51, 0x66, 0x55, 0xa8,
];
/// The collision filter of the rigid body that a damageable structure takes its hits on
/// (Observed: the `Collision` entity of `worldevent_destr_starterbeach_cave_veil_00`, the Demon
/// Storm veil).
pub const DAMAGEABLE_STRUCTURE_FILTER: &str = "DamageableStructure";
/// The full size field of [`BOX_SHAPE_TYPE`] (`Dimensions`).
pub const SHAPE_DIMENSIONS_NAME: u32 = 0xe27d_8ba5;
/// The radius field of the engine's round shapes (`Radius`).
pub const SHAPE_RADIUS_NAME: u32 = 0x3b7c_6e5a;
/// The end to end length field of the engine's cylinder and capsule (`Height`).
pub const SHAPE_HEIGHT_NAME: u32 = 0xf54d_e50f;
/// Half of a full size.
const HALF: f32 = 0.5;
/// `{0B382AF4-7946-4698-9223-206D1187B612}` `GatherableControllerComponent`.
pub const GATHERABLE_CONTROLLER_TYPE: [u8; UUID_SIZE] = [
    0x0b, 0x38, 0x2a, 0xf4, 0x79, 0x46, 0x46, 0x98, 0x92, 0x23, 0x20, 0x6d, 0x11, 0x87, 0xb6, 0x12,
];
/// `m_gatherableEntryId`: the field of a [`GATHERABLE_CONTROLLER_TYPE`] component that names its
/// gatherable (the lower-case CRC-32 of that client string).
pub const GATHERABLE_ENTRY_NAME: u32 = 0x2d69_6003;
/// `Javelin::VariationDataComponent` (`{4A2D9C0A-B147-4186-A9E0-5805B610D3CC}` in the client's
/// reflection, `FUN_1442dbfb0`): the variation table and variant of a slice.
pub const VARIATION_DATA_TYPE: [u8; UUID_SIZE] = [
    0x4a, 0x2d, 0x9c, 0x0a, 0xb1, 0x47, 0x41, 0x86, 0xa9, 0xe0, 0x58, 0x05, 0xb6, 0x10, 0xd3, 0xcc,
];
/// The field of a [`VARIATION_DATA_TYPE`] component that names its variation table (field name
/// Unknown; `Gatherable_Trees`, `Gatherable_Quest`).
pub const VARIATION_TABLE_NAME: u32 = 0x095a_1d04;
/// `m_selectedVariant`: the field of a [`VARIATION_DATA_TYPE`] component that names its variant
/// (the lower-case CRC-32 of that client string; `98_Syndicate_01_WolfLure`).
pub const SELECTED_VARIANT_NAME: u32 = 0xcd0e_5c71;
/// `{6C2FC842-F451-4B45-9D7D-A6EE954DF025}`: the component whose replica is the position state
/// (class 13) of a level object (Observed: its replica index is the position member's component
/// in the Amrine gates; its name is Unknown).
pub const NETWORK_POSITION_TYPE: [u8; UUID_SIZE] = [
    0x6c, 0x2f, 0xc8, 0x42, 0xf4, 0x51, 0x4b, 0x45, 0x9d, 0x7d, 0xa6, 0xee, 0x95, 0x4d, 0xf0, 0x25,
];
/// `{711F015C-C03B-4735-8C69-B21A224EF2DD}`: a timeline (its replica is a
/// `TimelineComponentReplicatedState`, class 1647; Observed in the Amrine gates and the Dynasty
/// cave monolith).
pub const TIMELINE_TYPE: [u8; UUID_SIZE] = [
    0x71, 0x1f, 0x01, 0x5c, 0xc0, 0x3b, 0x47, 0x35, 0x8c, 0x69, 0xb2, 0x1a, 0x22, 0x4e, 0xf2, 0xdd,
];
/// `{D353F7E8-4266-F749-19A1-AA2C3841FBCA}`: a delayed event (its replica is a
/// `DelayedEventComponentReplicatedState`, class 3139; Observed in the Dynasty cave monolith).
pub const DELAYED_EVENT_TYPE: [u8; UUID_SIZE] = [
    0xd3, 0x53, 0xf7, 0xe8, 0x42, 0x66, 0xf7, 0x49, 0x19, 0xa1, 0xaa, 0x2c, 0x38, 0x41, 0xfb, 0xca,
];
/// `{FECC8785-5D77-7138-0BDF-573DE220D90E}`: a placement obstruction (its replica is a
/// `PlacementObstructionComponentReplicatedState`, class 2187; Observed in the Dynasty cave
/// monolith).
pub const PLACEMENT_OBSTRUCTION_TYPE: [u8; UUID_SIZE] = [
    0xfe, 0xcc, 0x87, 0x85, 0x5d, 0x77, 0x71, 0x38, 0x0b, 0xdf, 0x57, 0x3d, 0xe2, 0x20, 0xd9, 0x0e,
];
/// `{B69045A3-A129-4334-BDFB-069C18CC84A2}`: an interact component (its replica is an
/// `InteractReplicatedState`, class 2930; the client's interact option handlers use the type,
/// `FUN_1428920f0` "Invalid interact option", `FUN_14288e630` `GatherWaterOption`). Observed:
/// replica 4 of the catacomb wall torch lever, which retail sent as an interact state at the
/// pull (`CATACOMBS2` 431.572 s `HasInteractors` 1, 433.574 s `Enabled` false).
pub const INTERACT_TYPE: [u8; UUID_SIZE] = [
    0xb6, 0x90, 0x45, 0xa3, 0xa1, 0x29, 0x43, 0x34, 0xbd, 0xfb, 0x06, 0x9c, 0x18, 0xcc, 0x84, 0xa2,
];
/// `{A42A47DB-4F14-41C6-81D1-19A95BA99F84}`: an encounter root's objectives component (its
/// replica is an objectives state, class 3857). Observed: its replica index is the component
/// number of the retail 3857 member of the root (stronghold siren 4 in `Playthrough_Part_18`,
/// morgaine 4 in `NH-MSQ-6.3`, the remnant 3).
pub const OBJECTIVES_TYPE: [u8; UUID_SIZE] = [
    0xa4, 0x2a, 0x47, 0xdb, 0x4f, 0x14, 0x41, 0xc6, 0x81, 0xd1, 0x19, 0xa9, 0x5b, 0xa9, 0x9f, 0x84,
];
/// The name CRC of a component's replica index, `m_replicationIndex` (a big-endian `u32` in its
/// base class; Observed: the lower-case CRC-32 of that client string in `NewWorld.exe`).
pub const REPLICA_INDEX_NAME: u32 = 0x81e5_98c5;
/// The name CRC of a timeline's asset reference, `TimelineAsset` (the `.timeline` file;
/// Observed: the lower-case CRC-32 of that client string in `NewWorld.exe`).
pub const TIMELINE_ASSET_NAME: u32 = 0x5e82_df32;
/// The name CRC of a delayed event's delay, `m_timeDelaySeconds`, seconds (a big-endian `f32`;
/// the name is the lower-case CRC-32 of that client string in `NewWorld.exe`;
/// Observed: 3.5 and 0.1 on the Dynasty `DeathEvent`, the `totalDelayDuration` retail sent).
pub const DELAY_NAME: u32 = 0x63bf_7cb0;
/// The name CRC of a delayed event's `m_startDelayOnInit` (the lower-case CRC-32 of that client
/// string, `FUN_143075ae0`).
pub const START_ON_INIT_NAME: u32 = 0x59e3_80bd;
/// `{28E4C1A4-B9B4-8675-59E8-A21527D9DA65}` `DestroyGDEComponent` (client `FUN_14338f3f0`): a
/// trigger of its entity removes the slice it stands in, with what the slice spawned. Observed:
/// the lightning hazard's `Destroy` entity, triggered 33 s after the slice started by its
/// `Delay` entity; the three tornadoes went together 31 s after the first one, which came 2 s
/// after the start (`CATACOMBS3` 449.6 to 480.6 s).
pub const DESTROY_GDE_TYPE: [u8; UUID_SIZE] = [
    0x28, 0xe4, 0xc1, 0xa4, 0xb9, 0xb4, 0x86, 0x75, 0x59, 0xe8, 0xa2, 0x15, 0x27, 0xd9, 0xda, 0x65,
];
/// `{AAE3B29E-A5FC-4892-BC4F-6E3AADE9CCF2}` the schedule constraint of a spawner entity (class
/// Inferred: `Javelin::Spawner::ScheduleConstraintComponent`, the one schedule class of the
/// client's spawner classes). Observed in each of the 57 world boss spawn group masters
/// (`coatgen/*/worldboss_spawngroup_master_*.dynamicslice`), inside a component of the entity of
/// its encounter spawner (an element of that type, not a component of its own): `m_scheduleId` (its `Value` is the CRC of the lower case schedule id), the schedule
/// id text ([`SCHEDULE_TEXT_NAME`]) and `m_invert` (false in all 57). Each master names the
/// schedule of its boss: `WorldBoss_SpawnGroup_BRIGHTWOOD_Admiral2` `Admiral2`,
/// `..._Crassus` `LegacyOfCrassus`, `..._Eggciting` `EggcitingDefense`, `..._Spriggan`
/// `FuryOfTheSpriggan`.
pub const SCHEDULE_CONSTRAINT_TYPE: [u8; UUID_SIZE] = [
    0xaa, 0xe3, 0xb2, 0x9e, 0xa5, 0xfc, 0x48, 0x92, 0xbc, 0x4f, 0x6e, 0x3a, 0xad, 0xe9, 0xcc, 0xf2,
];
/// The schedule id text field of [`SCHEDULE_CONSTRAINT_TYPE`] (name Unknown, CRC `0dff3914`).
/// Observed: `Admiral2` beside the `m_scheduleId` value `af6ea229`, the CRC of `admiral2`.
pub const SCHEDULE_TEXT_NAME: u32 = 0x0dff_3914;
/// `{1ADB6EF8-E043-FE2E-2351-E6E288346391}` `Javelin::PrefabSpawnRandomizer` (type name
/// `FUN_143bf2190`, field list `FUN_143bf01e0`: `m_minSpawnCount`, `m_maxSpawnCount`,
/// `m_normalSpawnTime`, `m_belowMinSpawnTime`, `m_spawnOnStartup`): it triggers some of the
/// spawners under its entity. Observed on the Reekwater skeleton closet
/// (`dungeon_reekwater_monster_closet_skeleton_randomizer`, counts 1 and 1, spawn on startup).
pub const PREFAB_SPAWN_RANDOMIZER_TYPE: [u8; UUID_SIZE] = [
    0x1a, 0xdb, 0x6e, 0xf8, 0xe0, 0x43, 0xfe, 0x2e, 0x23, 0x51, 0xe6, 0xe2, 0x88, 0x34, 0x63, 0x91,
];
/// `{1E6354A4-E970-4B41-B9E1-1BE15DDDC8DE}` `DetectableObjectComponent` (type id
/// `FUN_141799510`, type name `FUN_141777ce0`, fields `m_center`, `m_shape`, `m_strFilter`,
/// `FUN_1417613a0`): an object that detection volumes see. Observed on the Reekwater
/// `dungeon_reekwater_deactivate_closet` (a 1 m sphere, filter `DungeonScripted`).
pub const DETECTABLE_OBJECT_TYPE: [u8; UUID_SIZE] = [
    0x1e, 0x63, 0x54, 0xa4, 0xe9, 0x70, 0x4b, 0x41, 0xb9, 0xe1, 0x1b, 0xe1, 0x5d, 0xdd, 0xc8, 0xde,
];
/// `{DEE3F31F-BD45-481B-B8E4-F18F57465DA8}`: the territory component. Its `Territory Id` is a
/// `TerritoryID` as text. Observed on the territory shape entities (`poi_<id>_<name>` of the open
/// world's `slices/pois/territories/` slices and the areas and zones of `slices/pois/zones/`,
/// `"40102"`) and on the root entity of each corrupted breach slice, whose id is the kind of its
/// world map point (`8001` in `enc_darkness_minor_monolith_00`, `8006` in
/// `enc_darkness_major_portal_00`).
pub const TERRITORY_TYPE: [u8; UUID_SIZE] = [
    0xde, 0xe3, 0xf3, 0x1f, 0xbd, 0x45, 0x48, 0x1b, 0xb8, 0xe4, 0xf1, 0x8f, 0x57, 0x46, 0x5d, 0xa8,
];
/// The territory id field of [`TERRITORY_TYPE`] (`Territory Id`).
pub const TERRITORY_ID_NAME: u32 = 0x2c5a_65b9;
/// `{22B10178-39B6-4C12-BB37-77DB45FDD3B6}`: the engine's own `TransformComponent` (fields
/// `Transform`, `LocalTransform` and `Parent`), not the game's transform with `m_localTM`.
/// Observed: the territory shape entities of the open world's `slices/pois/` slices carry it.
pub const ENGINE_TRANSFORM_TYPE: [u8; UUID_SIZE] = [
    0x22, 0xb1, 0x01, 0x78, 0x39, 0xb6, 0x4c, 0x12, 0xbb, 0x37, 0x77, 0xdb, 0x45, 0xfd, 0xd3, 0xb6,
];
/// The place field of [`ENGINE_TRANSFORM_TYPE`] in its slice (`Transform`).
const ENGINE_TRANSFORM_NAME: u32 = 0x77b2_81ad;
/// The name CRC of a timeline component's layer bindings, `LayerEntityAssignments` (the
/// lower-case CRC-32 of the name; Observed in `io_worldevent_1624_diskatumshield`).
pub const LAYER_ASSIGNMENTS_NAME: u32 = 0xf5ad_439c;
/// The name CRC of a layer binding's layer id, `layerId` (a 16 byte UUID).
pub const LAYER_ID_NAME: u32 = 0x437d_690e;
/// The name CRC of a timeline asset's layer list, `Layers`.
pub const TIMELINE_LAYERS_NAME: u32 = 0xe688_ed50;
/// The name CRC of a timeline layer's clip list, `Clips`.
pub const TIMELINE_CLIPS_NAME: u32 = 0xc875_1be4;
/// The name CRC of a clip's start, `starttime` (seconds on the timeline, a big-endian `f32`).
pub const CLIP_START_NAME: u32 = 0x2e94_9e19;
/// How many levels under its clip entry a clip's start lies (the clip, its base, the start).
const CLIP_START_DEPTH: usize = 3;
/// Objective classes (`m_objectives` entries).
pub mod objective_type {
    use super::UUID_SIZE;
    /// `{632E9ECE-F80C-48C0-9922-711537743873}` `SliceDestroyedObjective`.
    pub const SLICE_DESTROYED: [u8; UUID_SIZE] = [
        0x63, 0x2e, 0x9e, 0xce, 0xf8, 0x0c, 0x48, 0xc0, 0x99, 0x22, 0x71, 0x15, 0x37, 0x74, 0x38,
        0x73,
    ];
    /// `{EE96E3A8-FA5E-4264-BB76-066EAF740A7E}` `BossPhaseObjective`.
    pub const BOSS_PHASE: [u8; UUID_SIZE] = [
        0xee, 0x96, 0xe3, 0xa8, 0xfa, 0x5e, 0x42, 0x64, 0xbb, 0x76, 0x06, 0x6e, 0xaf, 0x74, 0x0a,
        0x7e,
    ];
    /// `{EAD831AA-836B-4BA5-8E24-4E5BB8119559}` `EncounterEventObjective`.
    pub const ENCOUNTER_EVENT: [u8; UUID_SIZE] = [
        0xea, 0xd8, 0x31, 0xaa, 0x83, 0x6b, 0x4b, 0xa5, 0x8e, 0x24, 0x4e, 0x5b, 0xb8, 0x11, 0x95,
        0x59,
    ];
    /// `{40ACDA82-8B8C-4BCE-83D4-AB03140CA04A}` `EntityActiveStateChangedObjective`.
    pub const ENTITY_ACTIVE_STATE: [u8; UUID_SIZE] = [
        0x40, 0xac, 0xda, 0x82, 0x8b, 0x8c, 0x4b, 0xce, 0x83, 0xd4, 0xab, 0x03, 0x14, 0x0c, 0xa0,
        0x4a,
    ];
    /// `{BFBD6466-7738-4378-B22D-402C00F27AB0}` `WaitForParentObjective`.
    pub const WAIT_FOR_PARENT: [u8; UUID_SIZE] = [
        0xbf, 0xbd, 0x64, 0x66, 0x77, 0x38, 0x43, 0x78, 0xb2, 0x2d, 0x40, 0x2c, 0x00, 0xf2, 0x7a,
        0xb0,
    ];
    /// `{CDDD161A-9A85-4B81-9F7F-18845C6560C9}` `InvasionWaveObjective`.
    pub const INVASION_WAVE: [u8; UUID_SIZE] = [
        0xcd, 0xdd, 0x16, 0x1a, 0x9a, 0x85, 0x4b, 0x81, 0x9f, 0x7f, 0x18, 0x84, 0x5c, 0x65, 0x60,
        0xc9,
    ];
    /// `{3FB4F4AF-5840-4FB0-AE8A-BD72A3F03AC7}` `SliceSpawnedObjective` (client reflection
    /// `FUN_142728d00`; Observed in the stronghold siren's `Wave_02 - Objective: Stop Cannons`
    /// with the tracked slice, alias and count fields of `SliceDestroyedObjective`).
    pub const SLICE_SPAWNED: [u8; UUID_SIZE] = [
        0x3f, 0xb4, 0xf4, 0xaf, 0x58, 0x40, 0x4f, 0xb0, 0xae, 0x8a, 0xbd, 0x72, 0xa3, 0xf0, 0x3a,
        0xc7,
    ];
}
/// Action classes (`m_startActions`, `m_endActions` entries).
pub mod action_type {
    use super::UUID_SIZE;
    /// `{1C5389F4-C99E-4362-B225-65AB588A8984}` `EntityEventAction`.
    pub const ENTITY_EVENT: [u8; UUID_SIZE] = [
        0x1c, 0x53, 0x89, 0xf4, 0xc9, 0x9e, 0x43, 0x62, 0xb2, 0x25, 0x65, 0xab, 0x58, 0x8a, 0x89,
        0x84,
    ];
    /// `{8BE430F9-E0E5-4453-80AA-4CFDF64E78F4}` `DestroySliceAction`.
    pub const DESTROY_SLICE: [u8; UUID_SIZE] = [
        0x8b, 0xe4, 0x30, 0xf9, 0xe0, 0xe5, 0x44, 0x53, 0x80, 0xaa, 0x4c, 0xfd, 0xf6, 0x4e, 0x78,
        0xf4,
    ];
    /// `{BA5688E3-0802-428A-B94C-D726B8564ADD}` `KillSpawnsAction`.
    pub const KILL_SPAWNS: [u8; UUID_SIZE] = [
        0xba, 0x56, 0x88, 0xe3, 0x08, 0x02, 0x42, 0x8a, 0xb9, 0x4c, 0xd7, 0x26, 0xb8, 0x56, 0x4a,
        0xdd,
    ];
}

/// Byte of an asset reference where the hint path's length starts (a big-endian `u64`).
const ASSET_HINT_LENGTH_AT: usize = 48;
/// Byte of an asset reference where the hint path starts.
const ASSET_HINT_AT: usize = ASSET_HINT_LENGTH_AT + size_of::<u64>();
/// The suffix of a dynamic slice; an editor slice (`.slice`) is shipped as one.
pub const DYNAMIC_SLICE_SUFFIX: &str = ".dynamicslice";
const EDITOR_SLICE_SUFFIX: &str = ".slice";
/// The path separator of a hint written on Windows.
const WINDOWS_SEPARATOR: char = '\\';
/// The path separator of a pak path.
const PAK_SEPARATOR: char = '/';
/// An entity id that names no entity (`m_parentId` of a root entity).
pub(crate) const NO_ENTITY: u64 = 0xffff_ffff;
/// Deepest descendant searched for a component field: a component keeps its fields in itself,
/// its server facet or its base class (Observed: at most 3 levels).
pub(crate) const FIELD_DEPTH: usize = 3;
/// Deepest descendant searched for a loot table id (`GatherableController` → instanced loot
/// entry → `m_lootTableId`).
const LOOT_TABLE_DEPTH: usize = 4;

/// A script slice that cannot be read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LevelScriptError {
    /// A value has another size or text form than its field needs.
    #[error("level script: {0}")]
    Value(#[from] ObjectStreamError),
    /// A transform is not 12 floats.
    #[error("level script: {0}")]
    Transform(#[from] SliceDataError),
    /// The root has no slice component with an entity list.
    #[error("level script: the root holds no slice entities")]
    NoEntities,
    /// An entity or component lacks a field the reader needs.
    #[error("level script: a {0} has no {1}")]
    Missing(&'static str, &'static str),
    /// An asset reference is shorter than its hint length says.
    #[error("level script: an asset reference of {0} bytes")]
    Asset(usize),
    /// A territory component names a territory id that is not a number.
    #[error("level script: territory id {0:?} is not a number")]
    TerritoryId(String),
}

/// An asset a slice names: its GUID and its pak path (lower case, `/`, `.dynamicslice` for a
/// slice).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AssetRef {
    /// The asset GUID as stored.
    pub guid: [u8; GUID_LEN],
    /// The pak path.
    pub path: String,
}

/// When a spawner spawns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spawner {
    /// `m_sliceAsset`.
    pub slice: Option<AssetRef>,
    /// `m_aliasAsset`.
    pub alias: Option<AssetRef>,
    /// `m_spawnOnInitialize`.
    pub on_initialize: bool,
    /// `m_spawnOnTrigger`.
    pub on_trigger: bool,
    /// `m_locations`: the entities an area spawner spawns at (empty for other spawners).
    pub locations: Vec<u64>,
    /// `m_destroySpawnsOnDeactivate` of the entity's [`SPAWNER_SETTINGS_TYPE`] component (client
    /// field list `FUN_143c17190`). Observed: the only
    /// spawner field that tells the holdout's area spawners (set; `99a_msq_01b_learnsoulwardens`
    /// 246.0 to 305.6 s: nine swordsmen in three spawns of three, none came back in its 5 to
    /// 10 s respawn range after the deaths at 253.2, 265.8 and 270.4 s) from the area spawners
    /// that brought their dead back (unset: the festering hive's swarmer 7.1 s after its death,
    /// `Corrupted-Breaches-Festering-Hive-lvl45` 58.0 -> 65.1 s and `-lvl55` 30.4 -> 37.5 s; the
    /// catacomb survive waves, `CATACOMBS5` 1604.9 s).
    pub destroys_spawns_on_deactivate: bool,
}

/// The kind of a spawner entity's spawn rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpawnerKind {
    /// An area spawner (`m_liveCount`).
    Area,
    /// A point spawner (`m_minRespawnCooldown`).
    Point,
}

/// The spawn rules of a spawner entity: how many it keeps alive, when it spawns again, and
/// whether it spawns when it is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpawnerRules {
    /// The kind of spawner.
    pub kind: SpawnerKind,
    /// `m_liveCount`: how many spawns it keeps alive (an area spawner; 0 for a point spawner).
    pub live_count: u32,
    /// The time to its next spawn after one ends, seconds: `m_minRespawnRange` and
    /// `m_maxRespawnRange` of an area spawner, the cooldowns of a point spawner.
    pub respawn_s: [f32; 2],
    /// It spawns when it is enabled (`m_spawnOnEnable` of an area spawner,
    /// `m_spawnOnInitialize` of a point spawner).
    pub spawn_on_enable: bool,
    /// `m_respawnAfterDeath`: it spawns again after its spawn died.
    pub respawn_after_death: bool,
    /// `m_maintainPopulation`.
    pub maintain_population: bool,
}

/// The vitals row of a spawner slice's mob (`AIVariantProviderComponent`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VitalsVariant {
    /// `m_vitalsTableRowId`.
    pub vitals_id: String,
    /// `m_vitalsCategoryTableRowId`.
    pub category_id: String,
    /// `m_vitalsLevel`; 0 takes the level of the vitals row.
    pub level: u32,
}

/// An encounter's activation (`EncounterManagerComponent`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncounterManager {
    /// `m_autoActivate`.
    pub auto_activate: bool,
    /// `m_autoActivateDelayMS`.
    pub auto_activate_delay_ms: u32,
    /// `m_gracePeriod`, seconds.
    pub grace_period_s: u32,
    /// `m_resetEncounterEventId`; empty for none.
    pub reset_event: String,
    /// `m_stages`: its top stages, in order.
    pub stages: Vec<u64>,
}

/// One `SpawnDefinition` of a stage's spawn timeline.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnDefinition {
    /// `m_sliceAsset`.
    pub slice: Option<AssetRef>,
    /// `m_aliasAsset`.
    pub alias: Option<AssetRef>,
    /// `m_spawnDelay`, seconds after the stage starts.
    pub delay_s: u32,
    /// `m_count`.
    pub count: u32,
    /// `m_spawnLocations`: entities of the slice.
    pub locations: Vec<u64>,
}

/// What an objective waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectiveKind {
    /// `SliceDestroyedObjective`: `required` deaths of the tracked slice or alias.
    SliceDestroyed {
        /// `m_trackedSlice`.
        slice: Option<AssetRef>,
        /// `m_trackedAlias`.
        alias: Option<AssetRef>,
        /// `m_requiredCount`.
        required: u32,
    },
    /// `BossPhaseObjective`: the tracked boss reaches `phase`.
    BossPhase {
        /// `m_trackedSlice`.
        slice: Option<AssetRef>,
        /// `m_trackedAlias`.
        alias: Option<AssetRef>,
        /// `m_trackedPhase`.
        phase: u32,
    },
    /// `EncounterEventObjective`: a tree of the encounter sends `event`.
    EncounterEvent {
        /// `m_eventId`.
        event: String,
    },
    /// `EntityActiveStateChangedObjective`: an entity of the slice changes state.
    EntityActiveState {
        /// `m_targetEntityId`; the id of no entity when the slice names none (Observed:
        /// `dg_enc_edengrove_00_arboretum_02`): no entity event completes the objective, its
        /// time limit ends it.
        entity: u64,
        /// `m_completeOnActivated`.
        on_activated: bool,
        /// `m_completeOnDeactivated`.
        on_deactivated: bool,
    },
    /// `WaitForParentObjective`.
    WaitForParent,
    /// `InvasionWaveObjective`.
    InvasionWave,
    /// `SliceSpawnedObjective`: `required` slices spawned by the spawners of the tracked slice
    /// or alias.
    SliceSpawned {
        /// `m_trackedSlice`.
        slice: Option<AssetRef>,
        /// `m_trackedAlias`.
        alias: Option<AssetRef>,
        /// `m_requiredCount`.
        required: u32,
    },
}

/// One objective of a stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Objective {
    /// `m_timeLimit`, seconds; 0 for none.
    pub time_limit_s: u32,
    /// `m_succeedOnTimeout`.
    pub succeed_on_timeout: bool,
    /// `m_failureCondition`: its completion fails the stage.
    pub failure: bool,
    /// What it waits for.
    pub kind: ObjectiveKind,
}

/// One start or end action of a stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `EntityEventAction`: an event on an entity of the slice.
    EntityEvent {
        /// `m_entityRef`.
        entity: u64,
        /// `m_type`.
        event: TriggerEvent,
        /// `m_applyRecursively`.
        recursive: bool,
        /// `m_localPlayerOnly`.
        local_player_only: bool,
    },
    /// `DestroySliceAction`: the encounter's spawns of a slice or alias go.
    DestroySlice {
        /// `m_sliceAsset`.
        slice: Option<AssetRef>,
        /// `m_aliasAsset`.
        alias: Option<AssetRef>,
    },
    /// `KillSpawnsAction`: every spawn of the stage dies.
    KillSpawns,
}

/// One stage of an encounter (`EncounterComponent`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncounterStage {
    /// `m_childStagesOptional`.
    pub child_stages_optional: bool,
    /// `m_userWave`.
    pub user_wave: bool,
    /// `m_stages`: its child stages, in order.
    pub stages: Vec<u64>,
    /// `m_spawnTimeline`.
    pub spawns: Vec<SpawnDefinition>,
    /// `m_objectives`.
    pub objectives: Vec<Objective>,
    /// `m_startActions`.
    pub start_actions: Vec<Action>,
    /// `m_endActions`.
    pub end_actions: Vec<Action>,
}

/// A rigid transform: a basis by rows and a translation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    /// The basis, by rows.
    pub basis: Basis,
    /// The translation.
    pub translation: [f64; 3],
}

impl Default for Transform {
    fn default() -> Self {
        Self {
            basis: IDENTITY,
            translation: [0.0; 3],
        }
    }
}

impl Transform {
    /// `self` after `child`: `child` is relative to `self`.
    pub fn then(&self, child: &Self) -> Self {
        let offset = crate::slice_data::apply(&self.basis, &child.translation);
        Self {
            basis: crate::slice_data::multiply(&self.basis, &child.basis),
            translation: [
                self.translation[0] + offset[0],
                self.translation[1] + offset[1],
                self.translation[2] + offset[2],
            ],
        }
    }

    /// The transform of a placement at `position` turned by quaternion `rotation` and scaled
    /// by `scale`.
    pub fn placed(position: [f32; 3], rotation: [f32; 4], scale: f32) -> Self {
        Self {
            basis: crate::slice_data::scaled(&crate::slice_data::quaternion_basis(rotation), scale),
            translation: position.map(f64::from),
        }
    }

    /// The yaw, degrees counter-clockwise from the x axis.
    pub fn yaw_degrees(&self) -> f64 {
        self.basis[1][0].atan2(self.basis[0][0]).to_degrees()
    }
}

/// What a replicated component of an entity is.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplicatedKind {
    /// Its position ([`NETWORK_POSITION_TYPE`]).
    Position,
    /// `GatherableControllerComponent`.
    Gatherable,
    /// A timeline and its `.timeline` asset.
    Timeline {
        /// The asset (`None` when the component names none).
        asset: Option<AssetRef>,
    },
    /// A delayed event: after its delay it sends its event to its entity.
    DelayedEvent {
        /// The delay ([`DELAY_NAME`]).
        delay_s: f32,
        /// The entity of its event (`m_eventData.m_entityRef`) and the event (`m_type`);
        /// `None` when it names no entity.
        event: Option<(u64, TriggerEvent)>,
        /// Its delay starts when the slice starts (`m_startDelayOnInit`, [`START_ON_INIT_NAME`]).
        starts_on_init: bool,
    },
    /// A placement obstruction.
    PlacementObstruction,
    /// An interact component ([`INTERACT_TYPE`]).
    Interact,
}

/// One replicated component of an entity: its kind and its replica index (its component number
/// on the wire).
#[derive(Debug, Clone, PartialEq)]
pub struct ReplicatedComponent {
    /// Its kind.
    pub kind: ReplicatedKind,
    /// Its replica index ([`REPLICA_INDEX_NAME`]).
    pub index: u32,
}

/// One entity of a script slice with the components this reader keeps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScriptEntity {
    /// `Id`.
    pub id: u64,
    /// `Name`.
    pub name: String,
    /// `m_parentId`; `None` for a root entity.
    pub parent: Option<u64>,
    /// `m_localTM`.
    pub local: Transform,
    /// `m_worldTM`: its place in the slice, when the slice holds it.
    pub world: Option<Transform>,
    /// Its replicated components of the kinds this reader keeps, with a replica index above 0.
    pub replicated: Vec<ReplicatedComponent>,
    /// Its spawner.
    pub spawner: Option<Spawner>,
    /// Its vitals row.
    pub variant: Option<VitalsVariant>,
    /// Its encounter activation.
    pub manager: Option<EncounterManager>,
    /// Its stage.
    pub stage: Option<EncounterStage>,
    /// The radius of its detection volume's sphere, metres.
    pub detection_radius_m: Option<f32>,
    /// Its detection volume's first query shape (`m_shape`) and that volume's offset.
    pub detection_shape: Option<(Element, [f32; 3])>,
    /// The shape of its engine shape component, centred on it ([`engine_shape`]).
    pub shape: Option<Geometry>,
    /// It holds a [`TRIGGER_AREA_TYPE`] component.
    pub trigger_area: bool,
    /// Its loot container's loot table (`m_lootTableId`).
    pub loot_table: Option<String>,
    /// The spawn rules of its spawner.
    pub rules: Option<SpawnerRules>,
    /// Its rewards by difficulty.
    pub rewards: Option<DifficultyRewards>,
    /// Its participant tracker.
    pub participant_tracker: Option<ParticipantTracker>,
    /// Its creature vitals row ([`CREATURE_VITALS_TYPE`]): a creature slice's own mob.
    pub creature_vitals: Option<String>,
    /// It holds a [`CREATURE_VITALS_TYPE`] component, with or without a row.
    pub has_vitals: bool,
    /// The status effects its [`AREA_STATUS_EFFECT_TYPE`] component adds (`m_addStatusEffects`,
    /// each `m_effectId`); empty without one.
    pub area_effects: Vec<String>,
    /// It holds a [`DESTROY_GDE_TYPE`] component: its trigger removes its slice.
    pub destroys_slice: bool,
    /// Its [`PREFAB_SPAWN_RANDOMIZER_TYPE`] component's counts; `None` without one.
    pub randomizer: Option<RandomizerRules>,
    /// The radius of its [`DETECTABLE_OBJECT_TYPE`] component's sphere, metres; `None` without
    /// one.
    pub detectable_radius_m: Option<f32>,
    /// The entity and event its gatherable controller sends when a gather starts
    /// (`m_gatheringStartEvent`); `None` when it names no entity.
    pub gathering_start: Option<(u64, TriggerEvent)>,
    /// The layers of its timeline component (`LayerEntityAssignments`): each layer id with the
    /// entity it drives.
    pub timeline_layers: Vec<([u8; UUID_SIZE], u64)>,
    /// The replica index of its [`OBJECTIVES_TYPE`] component; `None` without one.
    pub objectives_component: Option<u32>,
    /// The [`SCHEDULE_CONSTRAINT_TYPE`] element inside one of its components; `None` without
    /// one.
    pub schedule: Option<ScheduleConstraint>,
    /// The box its [`GAME_RIGID_BODY_TYPE`] of filter [`DAMAGEABLE_STRUCTURE_FILTER`] takes hits
    /// on; `None` without one.
    pub damage_box: Option<DamageBox>,
    /// The gatherable its gatherable controller names ([`GATHERABLE_ENTRY_NAME`]); `None`
    /// without one, or when it names none.
    pub gatherable: Option<String>,
    /// The variation table and selected variant its [`VARIATION_DATA_TYPE`] component names;
    /// `None` without one, or when it names no table or no variant.
    pub variation: Option<(String, String)>,
    /// Its `IsRuntimeActive` is false: it does not activate as the level loads.
    pub inactive_at_load: bool,
    /// Its [`DAMAGE_VOLUME_TYPE`] components of cast type [`EXPLOSION_CAST`], in stream order.
    pub explosions: Vec<Explosion>,
    /// The `TerritoryID` its [`TERRITORY_TYPE`] component names; `None` without one or with an
    /// empty id.
    pub territory: Option<u16>,
    /// The outline of its [`POLYGON_PRISM_TYPE`] component; `None` without one.
    pub prism: Option<PrismOutline>,
    /// The place in its slice of its [`ENGINE_TRANSFORM_TYPE`] component (`Transform`); `None`
    /// without one. [`SliceScript::placement_of`] does not read it.
    pub engine_place: Option<Transform>,
}

/// A damage volume of cast type [`EXPLOSION_CAST`] ([`DAMAGE_VOLUME_TYPE`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Explosion {
    /// The radius of its own query shape (`m_shape` `m_radius`), metres; `None`: it hits in its
    /// entity's detection volume (Gravity Well's `VortexRoot`, a capsule of radius 0.5).
    pub radius_m: Option<f32>,
    /// Its damage table ([`DAMAGE_TABLE_NAME`]).
    pub table: String,
    /// Its damage row ([`DAMAGE_ROW_NAME`]).
    pub row: String,
}

/// The hit box of a damageable structure, in its entity's frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DamageBox {
    /// Its middle (`m_center`), metres.
    pub centre: [f32; 3],
    /// Its half size along its x, y and z (`m_box`), metres.
    pub half_extents: [f32; 3],
}

/// The schedule a spawner spawns in ([`SCHEDULE_CONSTRAINT_TYPE`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleConstraint {
    /// The schedule id, as the `ScheduleId` column of the game data's `ScheduleData` names it.
    pub schedule: String,
    /// `m_invert`: it spawns while the schedule is closed.
    pub invert: bool,
}

/// The counts of a [`PREFAB_SPAWN_RANDOMIZER_TYPE`] component.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RandomizerRules {
    /// `m_minSpawnCount` and `m_maxSpawnCount`: how many of its spawners it triggers.
    pub picks: [u32; 2],
    /// `m_spawnOnStartup`: it triggers them when its slice starts.
    pub on_startup: bool,
}

impl ScriptEntity {
    /// Whether its spawner spawns only when something triggers it: `m_spawnOnTrigger` without
    /// `m_spawnOnInitialize` (a point or prefab spawner) or `m_spawnOnEnable` (an area spawner).
    /// Observed: the soul harvester's `catacombs_soulharvester_boss_flightspawner` area
    /// spawners (`m_spawnOnEnable` 0, `m_spawnOnTrigger` 1) spawn the boss's flights only during
    /// its attack (`catacombshigh` 468.9 s, five flights for 1 s), and the lightning hazard's
    /// `Single_*` point spawners (`m_spawnOnInitialize` 0, `m_spawnOnTrigger` 1) never showed a
    /// spawn in the four retail hazard runs (`CATACOMBS3` 449.6 s, `CATACOMBS5` 823.6 s).
    pub fn waits_for_trigger(&self) -> bool {
        let Some(spawner) = &self.spawner else {
            return false;
        };
        let spawns_when_enabled = self.rules.is_some_and(|rules| rules.spawn_on_enable);
        spawner.on_trigger && !spawner.on_initialize && !spawns_when_enabled
    }
}

/// The entities of one script slice, in stream order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SliceScript {
    /// Its entities.
    pub entities: Vec<ScriptEntity>,
}

impl SliceScript {
    /// The entity `id`.
    pub fn entity(&self, id: u64) -> Option<&ScriptEntity> {
        self.entities.iter().find(|entity| entity.id == id)
    }

    /// The events its delayed event components send on their own after the slice starts
    /// (`m_startDelayOnInit`): (delay in seconds, entity, event), in stream order.
    pub fn timed_events(&self) -> impl Iterator<Item = (f32, u64, TriggerEvent)> + '_ {
        self.entities
            .iter()
            .flat_map(|entity| &entity.replicated)
            .filter_map(|component| match &component.kind {
                ReplicatedKind::DelayedEvent {
                    delay_s,
                    event: Some((entity, event)),
                    starts_on_init: true,
                } => Some((*delay_s, *entity, *event)),
                _ => None,
            })
    }

    /// The transform of entity `id` relative to the slice's placement: its `m_worldTM` when it
    /// has one (see the module text), else its local transform after its parents' (a parent
    /// chain longer than the slice is cut).
    pub fn placement_of(&self, id: u64) -> Transform {
        if let Some(world) = self.entity(id).and_then(|entity| entity.world) {
            return world;
        }
        let mut chain = Vec::new();
        let mut at = self.entity(id);
        while let Some(entity) = at {
            if chain.len() > self.entities.len() {
                break;
            }
            chain.push(entity.local);
            at = entity.parent.and_then(|parent| self.entity(parent));
        }
        chain
            .iter()
            .rev()
            .fold(Transform::default(), |placed, local| placed.then(local))
    }

    /// The entity with the encounter manager, when the slice is an encounter.
    pub fn manager(&self) -> Option<(&ScriptEntity, &EncounterManager)> {
        self.entities
            .iter()
            .find_map(|entity| entity.manager.as_ref().map(|manager| (entity, manager)))
    }

    /// The vitals row of the slice's mob, when the slice is a spawner slice.
    pub fn variant(&self) -> Option<&VitalsVariant> {
        self.entities
            .iter()
            .find_map(|entity| entity.variant.as_ref())
    }

    /// The creature vitals row of the slice, when it is a creature slice
    /// ([`CREATURE_VITALS_TYPE`]).
    pub fn creature_vitals(&self) -> Option<&str> {
        self.entities
            .iter()
            .find_map(|entity| entity.creature_vitals.as_deref())
    }

    /// Whether an entity of the slice holds a creature vitals component: a slice without one has
    /// no body (a place marker such as `stag_spawn_loc` or `isabella_dynastyshipyard_stage2_
    /// mark`: one entity with only its transform).
    pub fn has_vitals(&self) -> bool {
        self.entities.iter().any(|entity| entity.has_vitals)
    }

    /// The rewards by difficulty of the slice, when an entity holds them.
    pub fn rewards(&self) -> Option<&DifficultyRewards> {
        self.entities
            .iter()
            .find_map(|entity| entity.rewards.as_ref())
    }

    /// The participant tracker of the slice, when an entity holds one.
    pub fn participant_tracker(&self) -> Option<&ParticipantTracker> {
        self.entities
            .iter()
            .find_map(|entity| entity.participant_tracker.as_ref())
    }

    /// The component of the slice's first gatherable controller state, when it has one.
    pub fn gatherable_component(&self) -> Option<u64> {
        self.entities
            .iter()
            .flat_map(|entity| &entity.replicated)
            .find(|component| matches!(component.kind, ReplicatedKind::Gatherable))
            .map(|component| u64::from(component.index))
    }

    /// The component of the slice's first interact state, when it has one.
    pub fn interact_component(&self) -> Option<u64> {
        self.entities
            .iter()
            .flat_map(|entity| &entity.replicated)
            .find(|component| matches!(component.kind, ReplicatedKind::Interact))
            .map(|component| u64::from(component.index))
    }

    /// The timeline assets of the slice's timeline components.
    pub fn timeline_assets(&self) -> impl Iterator<Item = &AssetRef> {
        self.entities
            .iter()
            .flat_map(|entity| &entity.replicated)
            .filter_map(|component| match &component.kind {
                ReplicatedKind::Timeline { asset } => asset.as_ref(),
                _ => None,
            })
    }

    /// Every timeline component of the slice, named after its entity, with the length
    /// `length_of` gives its timeline asset's pak path (0 for a timeline without an asset).
    pub fn timelines(&self, length_of: impl Fn(&str) -> f32) -> Vec<GateTimeline> {
        self.entities
            .iter()
            .flat_map(|owner| {
                owner
                    .replicated
                    .iter()
                    .map(move |component| (owner, component))
            })
            .filter_map(|(owner, component)| match &component.kind {
                ReplicatedKind::Timeline { asset } => Some(GateTimeline {
                    name: owner.name.clone(),
                    component: u64::from(component.index),
                    length_s: asset.as_ref().map_or(0.0, |asset| length_of(&asset.path)),
                }),
                _ => None,
            })
            .collect()
    }

    /// The gatherable of the slice's first gatherable controller that names one.
    pub fn gatherable(&self) -> Option<&str> {
        self.entities
            .iter()
            .find_map(|entity| entity.gatherable.as_deref())
    }

    /// The variation table and selected variant of the slice's first variation data component
    /// that names both.
    pub fn selected_variant(&self) -> Option<(&str, &str)> {
        self.entities.iter().find_map(|entity| {
            entity
                .variation
                .as_ref()
                .map(|(table, variant)| (table.as_str(), variant.as_str()))
        })
    }

    /// The territory id of the slice's first territory component: for an encounter root, the
    /// kind of its world map point.
    pub fn territory(&self) -> Option<u16> {
        self.entities.iter().find_map(|entity| entity.territory)
    }

    /// The loot table of the slice's loot container, when it is one.
    pub fn loot_table(&self) -> Option<&str> {
        self.entities
            .iter()
            .find_map(|entity| entity.loot_table.as_deref())
    }
}

/// The names of the fields read, as their name CRCs.
/// The name CRC of a `DetectionVolumeComponent`'s shape offset, `m_center` (a vector, 0 in the
/// volumes seen; the name is the lower-case CRC-32 of that client string in `NewWorld.exe`).
pub const DETECTION_OFFSET_NAME: u32 = 0x0a63_b9da;
/// The name CRC of the list of difficulty rewards of a corrupted breach's root (Observed in
/// `enc_darkness_minor_monolith_00`: a container of type `{B555F388-8F89-5380-AF27-467E63D18147}`
/// whose entries hold a number and a list of game events). The field is `m_successRewards` (the
/// lower-case CRC-32 of that client string in `NewWorld.exe`); the class name is Unknown.
pub const DIFFICULTY_REWARDS_NAME: u32 = 0x09ff_d3f2;
/// The name CRC of an entry's number, `m_requiredContribution` (Observed: 500.0; the name is
/// the lower-case CRC-32 of that client string in `NewWorld.exe`). By its name it is the
/// contribution a player needs for the reward, not a distance; the sim reads it as a radius in
/// metres ([`DifficultyRewards::radius_m`]) until the contribution state (1982) is built
/// (Inferred).
pub const REWARD_RADIUS_NAME: u32 = 0x103c_5ae1;
/// The name CRC of an entry's game events, one per difficulty from the first (Observed:
/// `Darkness_Minor_DT1_T1` to `Darkness_Minor_DT6_T1`): `m_rewardEventIdStrs`, the lower-case
/// CRC-32 of that client string in `NewWorld.exe`.
pub const REWARD_EVENTS_NAME: u32 = 0xc645_56e4;
/// The name CRC of the game event of any success, beside the rewards (Observed:
/// `Darkness_Any_GlobalSuccess`): `m_universalSuccessGameEventId`, the lower-case CRC-32 of
/// that client string in `NewWorld.exe`.
pub const GLOBAL_SUCCESS_EVENT_NAME: u32 = 0x83e0_84dc;

/// The rewards of an encounter by its difficulty (a corrupted breach's root): the game event
/// that difficulty `d` (from 1) fires for the players within the radius at its success, and the
/// event every success fires.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DifficultyRewards {
    /// The radius around the encounter, metres: the entry's `m_requiredContribution` (Inferred
    /// as a radius; see [`REWARD_RADIUS_NAME`]).
    pub radius_m: f32,
    /// The game event of each difficulty, from difficulty 1.
    pub events: Vec<String>,
    /// The game event of any success; empty for none.
    pub global_event: String,
}

/// The participants of an encounter ([`PARTICIPANT_TRACKER_TYPE`]): the game event a player
/// gets when it becomes one, and how long one stays one out of the encounter's volume.
///
/// Observed (`99b_msq_05_findingfort`, 127.894 s): the server sent the step
/// `99B_MSQ_05_d_02_01_02_GameEvent_DefendAdded` complete (event
/// `99B_MSQ_05_YonasRetreatProx_Added`, the yonas retreat root's event) when the player came
/// 29.9 m (horizontally) from the root, whose detection sphere is 30 m. The client sent no
/// interaction then.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipantTracker {
    /// `m_gracePeriodSec`.
    pub grace_period_s: u32,
    /// `m_participantAddedGameEventId`; empty for none.
    pub added_event: String,
}

struct Names {
    id: u32,
    name: u32,
    is_runtime_active: u32,
    components: u32,
    entities: u32,
    local_tm: u32,
    world_tm: u32,
    parent_id: u32,
    entity_id: u32,
    entity_ref: u32,
    base_class: u32,
    slice_asset: u32,
    alias_asset: u32,
    on_initialize: u32,
    on_trigger: u32,
    destroy_spawns_on_deactivate: u32,
    add_status_effects: u32,
    effect_id: u32,
    vitals_row: u32,
    category_row: u32,
    vitals_level: u32,
    auto_activate: u32,
    auto_activate_delay: u32,
    grace_period: u32,
    reset_event: u32,
    stages: u32,
    child_optional: u32,
    user_wave: u32,
    spawn_timeline: u32,
    spawn_delay: u32,
    count: u32,
    spawn_locations: u32,
    locations: u32,
    objectives: u32,
    start_actions: u32,
    end_actions: u32,
    time_limit: u32,
    succeed_on_timeout: u32,
    failure: u32,
    tracked_slice: u32,
    tracked_alias: u32,
    required: u32,
    tracked_phase: u32,
    event_id: u32,
    target_entity: u32,
    on_activated: u32,
    on_deactivated: u32,
    event_data: u32,
    event_type: u32,
    recursive: u32,
    local_player_only: u32,
    shape: u32,
    detection_offset: u32,
    radius: u32,
    loot_table: u32,
    live_count: u32,
    min_respawn_range: u32,
    max_respawn_range: u32,
    min_respawn_cooldown: u32,
    max_respawn_cooldown: u32,
    spawn_on_enable: u32,
    respawn_after_death: u32,
    maintain_population: u32,
    min_spawn_count: u32,
    max_spawn_count: u32,
    spawn_on_startup: u32,
    gathering_start_event: u32,
    schedule_id: u32,
    value: u32,
    invert: u32,
    rigid_configuration: u32,
    collision_shape: u32,
    collision_filter: u32,
    shape_centre: u32,
    half_box: u32,
}

impl Names {
    fn new() -> Self {
        Self {
            id: lowercase_crc32("Id"),
            name: lowercase_crc32("Name"),
            is_runtime_active: lowercase_crc32("IsRuntimeActive"),
            components: lowercase_crc32("Components"),
            entities: lowercase_crc32("Entities"),
            local_tm: lowercase_crc32("m_localTM"),
            world_tm: lowercase_crc32("m_worldTM"),
            parent_id: lowercase_crc32("m_parentId"),
            entity_id: lowercase_crc32("EntityId"),
            entity_ref: lowercase_crc32("m_entityRef"),
            base_class: lowercase_crc32("BaseClass1"),
            slice_asset: lowercase_crc32("m_sliceAsset"),
            alias_asset: lowercase_crc32("m_aliasAsset"),
            on_initialize: lowercase_crc32("m_spawnOnInitialize"),
            on_trigger: lowercase_crc32("m_spawnOnTrigger"),
            destroy_spawns_on_deactivate: lowercase_crc32("m_destroySpawnsOnDeactivate"),
            add_status_effects: lowercase_crc32("m_addStatusEffects"),
            effect_id: lowercase_crc32("m_effectId"),
            vitals_row: lowercase_crc32("m_vitalsTableRowId"),
            category_row: lowercase_crc32("m_vitalsCategoryTableRowId"),
            vitals_level: lowercase_crc32("m_vitalsLevel"),
            auto_activate: lowercase_crc32("m_autoActivate"),
            auto_activate_delay: lowercase_crc32("m_autoActivateDelayMS"),
            grace_period: lowercase_crc32("m_gracePeriod"),
            reset_event: lowercase_crc32("m_resetEncounterEventId"),
            stages: lowercase_crc32("m_stages"),
            child_optional: lowercase_crc32("m_childStagesOptional"),
            user_wave: lowercase_crc32("m_userWave"),
            spawn_timeline: lowercase_crc32("m_spawnTimeline"),
            spawn_delay: lowercase_crc32("m_spawnDelay"),
            count: lowercase_crc32("m_count"),
            spawn_locations: lowercase_crc32("m_spawnLocations"),
            locations: lowercase_crc32("m_locations"),
            objectives: lowercase_crc32("m_objectives"),
            start_actions: lowercase_crc32("m_startActions"),
            end_actions: lowercase_crc32("m_endActions"),
            time_limit: lowercase_crc32("m_timeLimit"),
            succeed_on_timeout: lowercase_crc32("m_succeedOnTimeout"),
            failure: lowercase_crc32("m_failureCondition"),
            tracked_slice: lowercase_crc32("m_trackedSlice"),
            tracked_alias: lowercase_crc32("m_trackedAlias"),
            required: lowercase_crc32("m_requiredCount"),
            tracked_phase: lowercase_crc32("m_trackedPhase"),
            event_id: lowercase_crc32("m_eventId"),
            target_entity: lowercase_crc32("m_targetEntityId"),
            on_activated: lowercase_crc32("m_completeOnActivated"),
            on_deactivated: lowercase_crc32("m_completeOnDeactivated"),
            event_data: lowercase_crc32("m_eventData"),
            event_type: lowercase_crc32("m_type"),
            recursive: lowercase_crc32("m_applyRecursively"),
            local_player_only: lowercase_crc32("m_localPlayerOnly"),
            shape: lowercase_crc32("m_shape"),
            detection_offset: DETECTION_OFFSET_NAME,
            radius: lowercase_crc32("m_radius"),
            loot_table: lowercase_crc32("m_lootTableId"),
            live_count: lowercase_crc32("m_liveCount"),
            min_respawn_range: lowercase_crc32("m_minRespawnRange"),
            max_respawn_range: lowercase_crc32("m_maxRespawnRange"),
            min_respawn_cooldown: lowercase_crc32("m_minRespawnCooldown"),
            max_respawn_cooldown: lowercase_crc32("m_maxRespawnCooldown"),
            spawn_on_enable: lowercase_crc32("m_spawnOnEnable"),
            respawn_after_death: lowercase_crc32("m_respawnAfterDeath"),
            maintain_population: lowercase_crc32("m_maintainPopulation"),
            min_spawn_count: lowercase_crc32("m_minSpawnCount"),
            max_spawn_count: lowercase_crc32("m_maxSpawnCount"),
            spawn_on_startup: lowercase_crc32("m_spawnOnStartup"),
            gathering_start_event: lowercase_crc32("m_gatheringStartEvent"),
            schedule_id: lowercase_crc32("m_scheduleId"),
            value: lowercase_crc32("Value"),
            invert: lowercase_crc32("m_invert"),
            rigid_configuration: lowercase_crc32("m_configuration"),
            collision_shape: lowercase_crc32("m_collisionShape"),
            collision_filter: lowercase_crc32("m_strFilter"),
            shape_centre: lowercase_crc32("m_center"),
            half_box: lowercase_crc32("m_box"),
        }
    }
}

/// The first descendant of `element` named `name_crc`, breadth first, at most `depth` levels
/// down. The effect areas ([`crate::effect_areas`]) read their component fields with it too.
pub(crate) fn find(element: &Element, name_crc: u32, depth: usize) -> Option<&Element> {
    let mut level: Vec<&Element> = vec![element];
    for _ in 0..depth {
        let mut next = Vec::new();
        for parent in level {
            if let Some(found) = parent.child(name_crc) {
                return Some(found);
            }
            next.extend(parent.children.iter());
        }
        level = next;
    }
    None
}

/// The pak path of hint `hint`: lower case, `/`, an editor slice as its dynamic slice.
pub fn pak_path(hint: &str) -> String {
    let path = hint
        .to_lowercase()
        .replace(WINDOWS_SEPARATOR, &PAK_SEPARATOR.to_string());
    match path.strip_suffix(EDITOR_SLICE_SUFFIX) {
        Some(bare) => format!("{bare}{DYNAMIC_SLICE_SUFFIX}"),
        None => path,
    }
}

/// The asset of reference `element`; `None` when it names none (no GUID and no path).
pub fn asset(element: Option<&Element>) -> Result<Option<AssetRef>, LevelScriptError> {
    let Some(value) = element.map(|element| element.value.as_slice()) else {
        return Ok(None);
    };
    let length = value
        .get(ASSET_HINT_LENGTH_AT..ASSET_HINT_AT)
        .and_then(|bytes| <[u8; size_of::<u64>()]>::try_from(bytes).ok())
        .map(u64::from_be_bytes)
        .and_then(|length| usize::try_from(length).ok())
        .ok_or(LevelScriptError::Asset(value.len()))?;
    let hint = value
        .get(ASSET_HINT_AT..ASSET_HINT_AT.saturating_add(length))
        .ok_or(LevelScriptError::Asset(value.len()))?;
    let mut guid = [0; GUID_LEN];
    guid.copy_from_slice(&value[..GUID_LEN]);
    let path = pak_path(&String::from_utf8_lossy(hint));
    Ok((guid != [0; GUID_LEN] || !path.is_empty()).then_some(AssetRef { guid, path }))
}

/// The shape of an engine shape component `component`, centred on its entity: a box of its
/// `Dimensions` (the full size), a sphere of its `Radius`, a cylinder or a capsule standing
/// along z, its `Height` from end to end (a capsule's with its round ends). `None` for another
/// component or one without its sizes.
///
/// # Errors
///
/// Returns [`LevelScriptError`] when a size has the wrong form.
pub fn engine_shape(component: &Element) -> Result<Option<Geometry>, LevelScriptError> {
    let float = |name: u32| {
        find(component, name, FIELD_DEPTH)
            .map(Element::as_f32)
            .transpose()
    };
    Ok(match component.type_id {
        BOX_SHAPE_TYPE => find(component, SHAPE_DIMENSIONS_NAME, FIELD_DEPTH)
            .map(Element::as_vec3)
            .transpose()?
            .map(|size| Geometry::Box {
                half_extents: size.map(|side| side * HALF),
            }),
        SPHERE_SHAPE_TYPE => float(SHAPE_RADIUS_NAME)?.map(|radius| Geometry::Sphere { radius }),
        CYLINDER_SHAPE_TYPE => match (float(SHAPE_HEIGHT_NAME)?, float(SHAPE_RADIUS_NAME)?) {
            (Some(height), Some(radius)) => {
                let half = height * HALF;
                Some(Geometry::Cylinder {
                    from: [0.0, 0.0, -half],
                    to: [0.0, 0.0, half],
                    radius,
                })
            }
            _ => None,
        },
        CAPSULE_SHAPE_TYPE => match (float(SHAPE_HEIGHT_NAME)?, float(SHAPE_RADIUS_NAME)?) {
            (Some(height), Some(radius)) => {
                let half = (height * HALF - radius).max(0.0);
                Some(Geometry::Capsule {
                    from: [0.0, 0.0, -half],
                    to: [0.0, 0.0, half],
                    radius,
                })
            }
            _ => None,
        },
        _ => None,
    })
}

/// The hit box of the rigid body `component`: its configuration's own query box when its
/// collision filter is [`DAMAGEABLE_STRUCTURE_FILTER`]; `None` for another filter or shape.
fn damage_box(component: &Element, names: &Names) -> Result<Option<DamageBox>, LevelScriptError> {
    let Some(config) = component.child(names.rigid_configuration) else {
        return Ok(None);
    };
    let filter = config
        .child(names.collision_filter)
        .map_or(Ok(""), Element::as_string)?;
    if filter != DAMAGEABLE_STRUCTURE_FILTER {
        return Ok(None);
    }
    let Some(shape) = config
        .child(names.collision_shape)
        .and_then(|shapes| shapes.children.first())
        .filter(|shape| shape.type_id == QUERY_SHAPE_BOX_TYPE)
    else {
        return Ok(None);
    };
    let Some(half_extents) = shape
        .child(names.half_box)
        .map(Element::as_vec3)
        .transpose()?
    else {
        return Ok(None);
    };
    let centre = config
        .child(names.shape_centre)
        .map(Element::as_vec3)
        .transpose()?
        .unwrap_or_default();
    Ok(Some(DamageBox {
        centre,
        half_extents,
    }))
}

fn flag(element: &Element, name_crc: u32) -> Result<bool, LevelScriptError> {
    find(element, name_crc, FIELD_DEPTH)
        .map_or(Ok(false), Element::as_bool)
        .map_err(LevelScriptError::from)
}

fn number(element: &Element, name_crc: u32) -> Result<u32, LevelScriptError> {
    find(element, name_crc, FIELD_DEPTH)
        .map_or(Ok(0), Element::as_u32)
        .map_err(LevelScriptError::from)
}

/// The first descendant of `element` (or `element` itself) of type `type_id`, depth first.
fn typed_descendant(element: &Element, type_id: [u8; UUID_SIZE]) -> Option<&Element> {
    if element.type_id == type_id {
        return Some(element);
    }
    element
        .children
        .iter()
        .find_map(|child| typed_descendant(child, type_id))
}

/// The schedule of a [`SCHEDULE_CONSTRAINT_TYPE`] element; `None` when it names none. Its id
/// text must be the one whose CRC `m_scheduleId` holds.
fn schedule_constraint(
    component: &Element,
    names: &Names,
) -> Result<Option<ScheduleConstraint>, LevelScriptError> {
    let schedule = text(component, SCHEDULE_TEXT_NAME, FIELD_DEPTH)?;
    if schedule.is_empty() {
        return Ok(None);
    }
    let crc = find(component, names.schedule_id, FIELD_DEPTH)
        .and_then(|id| id.child(names.value))
        .map(Element::as_u32)
        .transpose()?;
    if crc != Some(lowercase_crc32(&schedule)) {
        return Err(LevelScriptError::Missing(
            "schedule constraint",
            "the m_scheduleId of its id text",
        ));
    }
    Ok(Some(ScheduleConstraint {
        schedule,
        invert: flag(component, names.invert)?,
    }))
}

fn text(element: &Element, name_crc: u32, depth: usize) -> Result<String, LevelScriptError> {
    find(element, name_crc, depth)
        .map_or(Ok(""), Element::as_string)
        .map(str::to_owned)
        .map_err(LevelScriptError::from)
}

/// The difficulty rewards of `component`, when it holds the list of them: the first entry's
/// radius and events (none when the list is empty), and the global success event. Observed: the
/// quest encounter `enc_quest_04a_side02_obeliskdefenders_01` holds an empty list and the success
/// event `04A_Side02_02_Encounter_01_Success`, which its quest step waits for.
fn difficulty_rewards(component: &Element) -> Result<Option<DifficultyRewards>, LevelScriptError> {
    let Some(rewards) = find(component, DIFFICULTY_REWARDS_NAME, FIELD_DEPTH) else {
        return Ok(None);
    };
    let entry = rewards.children.first();
    let events = entry
        .and_then(|entry| entry.child(REWARD_EVENTS_NAME))
        .map(|list| {
            list.children
                .iter()
                .map(|event| event.as_string().map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    Ok(Some(DifficultyRewards {
        radius_m: entry
            .and_then(|entry| entry.child(REWARD_RADIUS_NAME))
            .map_or(Ok(0.0), Element::as_f32)?,
        events,
        global_event: text(component, GLOBAL_SUCCESS_EVENT_NAME, FIELD_DEPTH)?,
    }))
}

/// The map type of map point component `component`; `None` when it names none.
fn territory_id(component: &Element) -> Result<Option<u16>, LevelScriptError> {
    let text = text(component, TERRITORY_ID_NAME, FIELD_DEPTH)?;
    let id = text.trim();
    if id.is_empty() {
        return Ok(None);
    }
    id.parse()
        .map(Some)
        .map_err(|_| LevelScriptError::TerritoryId(text.clone()))
}

/// The id an entity reference holds: `EntityId` → `Id`, or the `Id` right in it.
fn reference(element: &Element, names: &Names) -> Result<Option<u64>, LevelScriptError> {
    let holder = element.child(names.entity_id).unwrap_or(element);
    let id = holder
        .child(names.id)
        .ok_or(LevelScriptError::Missing("entity reference", "Id"))?
        .as_u64()?;
    Ok((id != NO_ENTITY).then_some(id))
}

/// The ids of the entity references of list `list`.
fn references(list: Option<&Element>, names: &Names) -> Result<Vec<u64>, LevelScriptError> {
    let mut ids = Vec::new();
    for entry in list
        .map(|list| list.children.as_slice())
        .unwrap_or_default()
    {
        ids.extend(reference(entry, names)?);
    }
    Ok(ids)
}

/// The entity and event of delayed event component `component` (`m_eventData`: its
/// `m_entityRef` and `m_type`); `None` when it names no entity.
fn delayed_event(
    component: &Element,
    names: &Names,
) -> Result<Option<(u64, TriggerEvent)>, LevelScriptError> {
    match find(component, names.event_data, FIELD_DEPTH) {
        Some(data) => entity_event(data, names),
        None => Ok(None),
    }
}

/// The entity and event of event data `data` (an `m_entityRef` and an `m_type`); `None` when
/// it names no entity.
fn entity_event(
    data: &Element,
    names: &Names,
) -> Result<Option<(u64, TriggerEvent)>, LevelScriptError> {
    let Some(entity) = data
        .child(names.entity_ref)
        .map(|holder| reference(holder, names))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    Ok(Some((
        entity,
        TriggerEvent::from(number(data, names.event_type)?),
    )))
}

/// The class entries of a list of pointers (`m_objectives`, `m_startActions`): each entry
/// holds its class as its one child.
fn pointed(list: Option<&Element>) -> impl Iterator<Item = &Element> {
    list.into_iter()
        .flat_map(|list| &list.children)
        .filter_map(|entry| entry.children.first())
}

fn objective(class: &Element, names: &Names) -> Result<Option<Objective>, LevelScriptError> {
    let kind = match class.type_id {
        objective_type::SLICE_DESTROYED => ObjectiveKind::SliceDestroyed {
            slice: asset(class.child(names.tracked_slice))?,
            alias: asset(class.child(names.tracked_alias))?,
            required: number(class, names.required)?,
        },
        objective_type::BOSS_PHASE => ObjectiveKind::BossPhase {
            slice: asset(class.child(names.tracked_slice))?,
            alias: asset(class.child(names.tracked_alias))?,
            phase: number(class, names.tracked_phase)?,
        },
        objective_type::ENCOUNTER_EVENT => ObjectiveKind::EncounterEvent {
            event: text(class, names.event_id, FIELD_DEPTH)?,
        },
        objective_type::ENTITY_ACTIVE_STATE => ObjectiveKind::EntityActiveState {
            entity: class
                .child(names.target_entity)
                .map(|target| reference(target, names))
                .transpose()?
                .flatten()
                .unwrap_or(NO_ENTITY),
            on_activated: flag(class, names.on_activated)?,
            on_deactivated: flag(class, names.on_deactivated)?,
        },
        objective_type::WAIT_FOR_PARENT => ObjectiveKind::WaitForParent,
        objective_type::INVASION_WAVE => ObjectiveKind::InvasionWave,
        objective_type::SLICE_SPAWNED => ObjectiveKind::SliceSpawned {
            slice: asset(class.child(names.tracked_slice))?,
            alias: asset(class.child(names.tracked_alias))?,
            required: number(class, names.required)?,
        },
        _ => return Ok(None),
    };
    let base = class.child(names.base_class).unwrap_or(class);
    Ok(Some(Objective {
        time_limit_s: number(base, names.time_limit)?,
        succeed_on_timeout: flag(base, names.succeed_on_timeout)?,
        failure: flag(base, names.failure)?,
        kind,
    }))
}

fn action(class: &Element, names: &Names) -> Result<Option<Action>, LevelScriptError> {
    Ok(Some(match class.type_id {
        action_type::ENTITY_EVENT => {
            let data = class
                .child(names.event_data)
                .ok_or(LevelScriptError::Missing(
                    "entity event action",
                    "m_eventData",
                ))?;
            let Some(entity) = data
                .child(names.entity_ref)
                .map(|holder| reference(holder, names))
                .transpose()?
                .flatten()
            else {
                return Ok(None);
            };
            Action::EntityEvent {
                entity,
                event: TriggerEvent::from(number(data, names.event_type)?),
                recursive: flag(data, names.recursive)?,
                local_player_only: flag(data, names.local_player_only)?,
            }
        }
        action_type::DESTROY_SLICE => Action::DestroySlice {
            slice: asset(class.child(names.slice_asset))?,
            alias: asset(class.child(names.alias_asset))?,
        },
        action_type::KILL_SPAWNS => Action::KillSpawns,
        _ => return Ok(None),
    }))
}

fn actions(list: Option<&Element>, names: &Names) -> Result<Vec<Action>, LevelScriptError> {
    let mut read = Vec::new();
    for class in pointed(list) {
        read.extend(action(class, names)?);
    }
    Ok(read)
}

fn stage(component: &Element, names: &Names) -> Result<EncounterStage, LevelScriptError> {
    let mut spawns = Vec::new();
    for definition in component
        .child(names.spawn_timeline)
        .map(|list| list.children.as_slice())
        .unwrap_or_default()
    {
        spawns.push(SpawnDefinition {
            slice: asset(definition.child(names.slice_asset))?,
            alias: asset(definition.child(names.alias_asset))?,
            delay_s: number(definition, names.spawn_delay)?,
            count: number(definition, names.count)?,
            locations: references(definition.child(names.spawn_locations), names)?,
        });
    }
    let mut objectives = Vec::new();
    for class in pointed(component.child(names.objectives)) {
        objectives.extend(objective(class, names)?);
    }
    Ok(EncounterStage {
        child_stages_optional: flag(component, names.child_optional)?,
        user_wave: flag(component, names.user_wave)?,
        stages: references(component.child(names.stages), names)?,
        spawns,
        objectives,
        start_actions: actions(component.child(names.start_actions), names)?,
        end_actions: actions(component.child(names.end_actions), names)?,
    })
}

fn manager(component: &Element, names: &Names) -> Result<EncounterManager, LevelScriptError> {
    Ok(EncounterManager {
        auto_activate: flag(component, names.auto_activate)?,
        auto_activate_delay_ms: number(component, names.auto_activate_delay)?,
        grace_period_s: number(component, names.grace_period)?,
        reset_event: text(component, names.reset_event, FIELD_DEPTH)?,
        stages: references(component.child(names.stages), names)?,
    })
}

/// The spawn rules of a component of a spawner's kind: an area spawner holds `m_liveCount`, a
/// point spawner `m_minRespawnCooldown`; `None` for another component.
fn spawner_rules(
    component: &Element,
    names: &Names,
) -> Result<Option<SpawnerRules>, LevelScriptError> {
    // A time is a big-endian `f32`, or an `f64` (Observed: `m_minRespawnRange` of the build's
    // area spawners has 8 bytes).
    let seconds = |name: u32| -> Result<f32, LevelScriptError> {
        let Some(element) = find(component, name, FIELD_DEPTH) else {
            return Ok(0.0);
        };
        match <[u8; size_of::<f64>()]>::try_from(element.value.as_slice()) {
            // Seconds of a respawn time.
            #[allow(clippy::cast_possible_truncation, reason = "seconds of a respawn time")]
            Ok(bytes) => Ok(f64::from_be_bytes(bytes) as f32),
            Err(_) => element.as_f32().map_err(LevelScriptError::from),
        }
    };
    if find(component, names.live_count, FIELD_DEPTH).is_some() {
        return Ok(Some(SpawnerRules {
            kind: SpawnerKind::Area,
            live_count: number(component, names.live_count)?,
            respawn_s: [
                seconds(names.min_respawn_range)?,
                seconds(names.max_respawn_range)?,
            ],
            spawn_on_enable: flag(component, names.spawn_on_enable)?,
            respawn_after_death: flag(component, names.respawn_after_death)?,
            maintain_population: flag(component, names.maintain_population)?,
        }));
    }
    if find(component, names.min_respawn_cooldown, FIELD_DEPTH).is_some() {
        return Ok(Some(SpawnerRules {
            kind: SpawnerKind::Point,
            live_count: 0,
            respawn_s: [
                seconds(names.min_respawn_cooldown)?,
                seconds(names.max_respawn_cooldown)?,
            ],
            spawn_on_enable: flag(component, names.on_initialize)?,
            respawn_after_death: flag(component, names.respawn_after_death)?,
            maintain_population: flag(component, names.maintain_population)?,
        }));
    }
    Ok(None)
}

fn spawner(component: &Element, names: &Names) -> Result<Spawner, LevelScriptError> {
    Ok(Spawner {
        slice: asset(find(component, names.slice_asset, FIELD_DEPTH))?,
        alias: asset(find(component, names.alias_asset, FIELD_DEPTH))?,
        on_initialize: flag(component, names.on_initialize)?,
        on_trigger: flag(component, names.on_trigger)?,
        locations: references(find(component, names.locations, FIELD_DEPTH), names)?,
        destroys_spawns_on_deactivate: false,
    })
}

/// The replicated component `component` is, when it is of a kind this reader keeps and has a
/// replica index above 0 (0 is the card's, which no kind kept here has).
fn replicated(
    component: &Element,
    names: &Names,
) -> Result<Option<ReplicatedComponent>, LevelScriptError> {
    let kind = match component.type_id {
        NETWORK_POSITION_TYPE => ReplicatedKind::Position,
        GATHERABLE_CONTROLLER_TYPE => ReplicatedKind::Gatherable,
        TIMELINE_TYPE => ReplicatedKind::Timeline {
            asset: asset(find(component, TIMELINE_ASSET_NAME, FIELD_DEPTH))?,
        },
        DELAYED_EVENT_TYPE => ReplicatedKind::DelayedEvent {
            delay_s: find(component, DELAY_NAME, FIELD_DEPTH).map_or(Ok(0.0), Element::as_f32)?,
            event: delayed_event(component, names)?,
            starts_on_init: flag(component, START_ON_INIT_NAME)?,
        },
        PLACEMENT_OBSTRUCTION_TYPE => ReplicatedKind::PlacementObstruction,
        INTERACT_TYPE => ReplicatedKind::Interact,
        _ => return Ok(None),
    };
    let index = find(component, REPLICA_INDEX_NAME, FIELD_DEPTH).map_or(Ok(0), Element::as_u32)?;
    Ok((index > 0).then_some(ReplicatedComponent { kind, index }))
}

/// The 16 byte UUID value of `element`, when it holds one.
fn uuid(element: &Element) -> Option<[u8; UUID_SIZE]> {
    <[u8; UUID_SIZE]>::try_from(element.value.as_slice()).ok()
}

/// The layer bindings of timeline component `component` ([`ScriptEntity::timeline_layers`]):
/// each `LayerEntityAssignments` entry's `layerId` and entity.
fn timeline_layers(
    component: &Element,
    names: &Names,
) -> Result<Vec<([u8; UUID_SIZE], u64)>, LevelScriptError> {
    let mut layers = Vec::new();
    let Some(list) = find(component, LAYER_ASSIGNMENTS_NAME, FIELD_DEPTH) else {
        return Ok(layers);
    };
    for entry in &list.children {
        let Some(layer) = entry.child(LAYER_ID_NAME).and_then(uuid) else {
            continue;
        };
        if let Some(entity) = reference(entry, names)? {
            layers.push((layer, entity));
        }
    }
    Ok(layers)
}

/// One timeline layer's clip starts: its layer id and the seconds on the timeline at which its
/// clips start, in order.
pub type LayerClipStarts = ([u8; UUID_SIZE], Vec<f32>);

/// The clip starts of each layer of the timeline asset whose ObjectStream root is `root`:
/// (layer id, the seconds on the timeline at which its clips start, in order). Observed in
/// `libs/timeline/io/diskatumshield_ai_spawns.timeline`: four layers `Spawn1` to `Spawn4` of two
/// clips each, started 3.172 and 15.403 s (`Spawn1`) to 10.108 and 16.989 s (`Spawn4`).
///
/// # Errors
///
/// Returns [`LevelScriptError`] when a clip start is not a number.
pub fn timeline_clip_starts(root: &Element) -> Result<Vec<LayerClipStarts>, LevelScriptError> {
    let names = Names::new();
    let mut layers = Vec::new();
    let Some(list) = find(root, TIMELINE_LAYERS_NAME, FIELD_DEPTH) else {
        return Ok(layers);
    };
    for layer in &list.children {
        let Some(id) = layer.child(names.id).and_then(uuid) else {
            continue;
        };
        let mut starts = Vec::new();
        for clip in layer
            .child(TIMELINE_CLIPS_NAME)
            .map(|clips| clips.children.as_slice())
            .unwrap_or_default()
        {
            if let Some(start) = find(clip, CLIP_START_NAME, CLIP_START_DEPTH) {
                starts.push(start.as_f32()?);
            }
        }
        starts.sort_by(f32::total_cmp);
        layers.push((id, starts));
    }
    Ok(layers)
}

fn entity(element: &Element, names: &Names) -> Result<ScriptEntity, LevelScriptError> {
    let id = element
        .child(names.id)
        .and_then(|id| id.child(names.id))
        .ok_or(LevelScriptError::Missing("slice entity", "Id"))?
        .as_u64()?;
    let mut read = ScriptEntity {
        id,
        name: element
            .child(names.name)
            .map_or(Ok(""), Element::as_string)?
            .trim()
            .to_owned(),
        inactive_at_load: element
            .child(names.is_runtime_active)
            .map(Element::as_bool)
            .transpose()?
            == Some(false),
        ..ScriptEntity::default()
    };
    let mut destroys_spawns_on_deactivate = false;
    for component in element
        .child(names.components)
        .map(|list| list.children.as_slice())
        .unwrap_or_default()
    {
        if let Some(local) = component.child(names.local_tm) {
            let (basis, translation) = transform_from_bytes(&local.value)?;
            read.local = Transform { basis, translation };
            read.world = component
                .child(names.world_tm)
                .map(|world| transform_from_bytes(&world.value))
                .transpose()?
                .map(|(basis, translation)| Transform { basis, translation });
            read.parent = component
                .child(names.parent_id)
                .map(|parent| reference(parent, names))
                .transpose()?
                .flatten();
            continue;
        }
        if read.rules.is_none() {
            read.rules = spawner_rules(component, names)?;
        }
        if read.rewards.is_none() {
            read.rewards = difficulty_rewards(component)?;
        }
        if read.schedule.is_none()
            && let Some(constraint) = typed_descendant(component, SCHEDULE_CONSTRAINT_TYPE)
        {
            read.schedule = schedule_constraint(constraint, names)?;
        }
        read.replicated.extend(replicated(component, names)?);
        read.destroys_slice |= component.type_id == DESTROY_GDE_TYPE;
        read.trigger_area |= component.type_id == TRIGGER_AREA_TYPE;
        match component.type_id {
            ENCOUNTER_MANAGER_TYPE => read.manager = Some(manager(component, names)?),
            PARTICIPANT_TRACKER_TYPE => {
                read.participant_tracker = Some(ParticipantTracker {
                    grace_period_s: number(component, PARTICIPANT_GRACE_NAME)?,
                    added_event: text(component, PARTICIPANT_ADDED_EVENT_NAME, FIELD_DEPTH)?,
                });
            }
            ENCOUNTER_STAGE_TYPE => read.stage = Some(stage(component, names)?),
            OBJECTIVES_TYPE => {
                read.objectives_component = Some(
                    find(component, REPLICA_INDEX_NAME, FIELD_DEPTH)
                        .map_or(Ok(0), Element::as_u32)?,
                );
            }
            PREFAB_SPAWNER_TYPE | POINT_SPAWNER_TYPE | AREA_SPAWNER_TYPE => {
                read.spawner = Some(spawner(component, names)?);
            }
            AREA_STATUS_EFFECT_TYPE => {
                if let Some(list) = find(component, names.add_status_effects, FIELD_DEPTH) {
                    for entry in &list.children {
                        let effect = text(entry, names.effect_id, FIELD_DEPTH)?;
                        if !effect.is_empty() {
                            read.area_effects.push(effect);
                        }
                    }
                }
            }
            SPAWNER_SETTINGS_TYPE => {
                destroys_spawns_on_deactivate |=
                    flag(component, names.destroy_spawns_on_deactivate)?;
            }
            CREATURE_VITALS_TYPE => {
                let vitals = text(component, CREATURE_VITALS_NAME, FIELD_DEPTH)?;
                read.creature_vitals = (!vitals.is_empty()).then_some(vitals);
                read.has_vitals = true;
            }
            VARIANT_PROVIDER_TYPE => {
                read.variant = Some(VitalsVariant {
                    vitals_id: text(component, names.vitals_row, FIELD_DEPTH)?,
                    category_id: text(component, names.category_row, FIELD_DEPTH)?,
                    level: number(component, names.vitals_level)?,
                });
            }
            BOX_SHAPE_TYPE | SPHERE_SHAPE_TYPE | CYLINDER_SHAPE_TYPE | CAPSULE_SHAPE_TYPE => {
                read.shape = engine_shape(component)?;
            }
            DAMAGE_VOLUME_TYPE
                if text(component, DAMAGE_CAST_TYPE_NAME, DAMAGE_VOLUME_DEPTH)?
                    == EXPLOSION_CAST =>
            {
                let radius_m = find(component, names.shape, DAMAGE_VOLUME_DEPTH)
                    .and_then(|shape| find(shape, names.radius, FIELD_DEPTH))
                    .map(Element::as_f32)
                    .transpose()?;
                read.explosions.push(Explosion {
                    radius_m,
                    table: text(component, DAMAGE_TABLE_NAME, DAMAGE_VOLUME_DEPTH)?,
                    row: text(component, DAMAGE_ROW_NAME, DAMAGE_VOLUME_DEPTH)?,
                });
            }
            DETECTION_VOLUME_TYPE => {
                read.detection_radius_m = component
                    .child(names.shape)
                    .and_then(|shape| find(shape, names.radius, FIELD_DEPTH))
                    .map(Element::as_f32)
                    .transpose()?;
                read.detection_shape = component
                    .child(names.shape)
                    .and_then(|shapes| shapes.children.first())
                    .map(|shape| {
                        let offset = component
                            .child(names.detection_offset)
                            .and_then(|offset| offset.as_vec3().ok())
                            .unwrap_or_default();
                        (shape.clone(), offset)
                    });
            }
            GATHERABLE_CONTROLLER_TYPE => {
                let table = text(component, names.loot_table, LOOT_TABLE_DEPTH)?;
                read.loot_table = (!table.is_empty()).then_some(table);
                read.gathering_start = find(component, names.gathering_start_event, FIELD_DEPTH)
                    .map(|data| entity_event(data, names))
                    .transpose()?
                    .flatten();
                let gatherable = text(component, GATHERABLE_ENTRY_NAME, FIELD_DEPTH)?;
                read.gatherable = (!gatherable.is_empty()).then_some(gatherable);
            }
            VARIATION_DATA_TYPE => {
                let table = text(component, VARIATION_TABLE_NAME, FIELD_DEPTH)?;
                let variant = text(component, SELECTED_VARIANT_NAME, FIELD_DEPTH)?;
                read.variation =
                    (!table.is_empty() && !variant.is_empty()).then_some((table, variant));
            }
            TIMELINE_TYPE => read.timeline_layers = timeline_layers(component, names)?,
            GAME_RIGID_BODY_TYPE => read.damage_box = damage_box(component, names)?,
            TERRITORY_TYPE => read.territory = territory_id(component)?,
            POLYGON_PRISM_TYPE => read.prism = prism_outline(component)?,
            ENGINE_TRANSFORM_TYPE => {
                read.engine_place = component
                    .child(ENGINE_TRANSFORM_NAME)
                    .map(|place| transform_from_bytes(&place.value))
                    .transpose()?
                    .map(|(basis, translation)| Transform { basis, translation });
            }
            PREFAB_SPAWN_RANDOMIZER_TYPE => {
                read.randomizer = Some(RandomizerRules {
                    picks: [
                        number(component, names.min_spawn_count)?,
                        number(component, names.max_spawn_count)?,
                    ],
                    on_startup: flag(component, names.spawn_on_startup)?,
                });
            }
            DETECTABLE_OBJECT_TYPE => {
                read.detectable_radius_m = component
                    .child(names.shape)
                    .and_then(|shape| find(shape, names.radius, FIELD_DEPTH))
                    .map(Element::as_f32)
                    .transpose()?;
            }
            // A spawner of another class: a component that names a slice or alias asset spawns
            // it (Observed: the open world's `WorldEvent_SpawnGroup_Single_Master` names its
            // encounter slice in a component of neither spawner class; the corrupted breaches'
            // `Darkness_SpawnGroup_Minor_Master` and `_Major_Master` name an alias of breach
            // slices there, with an empty `m_sliceAsset`).
            _ if read.spawner.is_none() => {
                read.spawner = spawner(component, names)
                    .ok()
                    .filter(|found| found.slice.is_some() || found.alias.is_some());
            }
            _ => {}
        }
    }
    if let Some(spawner) = read.spawner.as_mut() {
        spawner.destroys_spawns_on_deactivate = destroys_spawns_on_deactivate;
    }
    Ok(read)
}

/// The entities of the script slice whose ObjectStream root is `root`.
///
/// # Errors
///
/// Returns [`LevelScriptError`] when the root holds no slice entities, or an entity, transform,
/// asset reference or kept component has the wrong form.
pub fn slice_script(root: &Element) -> Result<SliceScript, LevelScriptError> {
    let names = Names::new();
    let entities = root
        .child(names.components)
        .and_then(|components| {
            components
                .children
                .iter()
                .find_map(|component| component.child(names.entities))
        })
        .ok_or(LevelScriptError::NoEntities)?;
    Ok(SliceScript {
        entities: entities
            .children
            .iter()
            .map(|element| entity(element, &names))
            .collect::<Result<_, _>>()?,
    })
}

/// One slice of an alias asset with its weight (`Percent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasSlice {
    /// The slice.
    pub slice: AssetRef,
    /// `Percent`.
    pub percent: u32,
}

/// The slices of the alias asset whose ObjectStream root is `root` (an `.aliasasset`, AZCS
/// compressed in the paks): every `slices` entry's `slice` and `Percent`.
///
/// # Errors
///
/// Returns [`LevelScriptError`] when a reference or weight has the wrong form.
pub fn alias_slices(root: &Element) -> Result<Vec<AliasSlice>, LevelScriptError> {
    let slices_crc = lowercase_crc32("slices");
    let slice_crc = lowercase_crc32("slice");
    let percent_crc = lowercase_crc32("Percent");
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(element) = stack.pop() {
        if element.name_crc == Some(slices_crc) {
            for entry in &element.children {
                if let Some(slice) = asset(entry.child(slice_crc))? {
                    let percent = entry.child(percent_crc).map_or(Ok(0), Element::as_u32)?;
                    found.push(AliasSlice { slice, percent });
                }
            }
            continue;
        }
        stack.extend(element.children.iter().rev());
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENCOUNTER: u64 = 0xa6;
    const WAVE: u64 = 0x8e;
    const PHASE: u64 = 0x8f;
    const TIMELINE: u64 = 0xa8;
    const LOCATION: u64 = 0xb0;
    const BOSS_PATH: &str = "Slices/Dungeon_EventManager/Spawners/Boss.slice";
    const BOSS_PAK_PATH: &str = "slices/dungeon_eventmanager/spawners/boss.dynamicslice";
    const BOSS_GUID: [u8; GUID_LEN] = [7; GUID_LEN];
    const EVENT: &str = "Intro2_Complete";
    const TIME_LIMIT_S: u32 = 20;
    const GRACE_S: u32 = 20;
    const RADIUS_M: f32 = 30.0;
    const OFFSET: [f32; 3] = [106.1, 232.0, 7.0];
    const VITALS: &str = "Undead_Brute_DG_Windsward_00";
    const LOOT: &str = "ChestLootElite";

    /// Each field CRC read here is the lower-case CRC-32 of its client string in `NewWorld.exe`.
    #[test]
    fn the_field_crcs_are_the_client_field_names() {
        for (crc, name) in [
            (REPLICA_INDEX_NAME, "m_replicationIndex"),
            (TIMELINE_ASSET_NAME, "TimelineAsset"),
            (DELAY_NAME, "m_timeDelaySeconds"),
            (DETECTION_OFFSET_NAME, "m_center"),
            (DIFFICULTY_REWARDS_NAME, "m_successRewards"),
            (REWARD_RADIUS_NAME, "m_requiredContribution"),
            (REWARD_EVENTS_NAME, "m_rewardEventIdStrs"),
            (GLOBAL_SUCCESS_EVENT_NAME, "m_universalSuccessGameEventId"),
            (SHAPE_DIMENSIONS_NAME, "Dimensions"),
            (SHAPE_RADIUS_NAME, "Radius"),
            (SHAPE_HEIGHT_NAME, "Height"),
        ] {
            assert_eq!(crc, lowercase_crc32(name), "{name}");
        }
    }

    /// An entity whose `IsRuntimeActive` is 0 does not activate as the level loads; one without
    /// the field, or with 1, does.
    #[test]
    fn an_entity_of_is_runtime_active_0_is_inactive_at_load() {
        let mut off = entity(
            1,
            "WorldEvent_RandomEncounter_LuckyRabbit_Spawner",
            Vec::new(),
        );
        off.children.push(value("IsRuntimeActive", &[0]));
        let mut on = entity(2, "Teleporter", Vec::new());
        on.children.push(value("IsRuntimeActive", &[1]));
        let plain = entity(3, "Functionality", Vec::new());

        let script = slice_script(&slice(vec![off, on, plain])).expect("script");

        let inactive: Vec<bool> = script
            .entities
            .iter()
            .map(|entity| entity.inactive_at_load)
            .collect();
        assert_eq!(inactive, [true, false, false]);
    }

    /// The Starstone `AreaMutatorStart` holds a box of `Dimensions` 3 x 20 x 20 under its
    /// `Configuration`; the Empyrean one a sphere of `Radius` 30.
    #[test]
    fn an_engine_shape_component_gives_its_box_or_sphere() {
        let floats = |values: &[f32]| {
            values
                .iter()
                .flat_map(|v| v.to_be_bytes())
                .collect::<Vec<_>>()
        };
        let box_shape = typed(
            named(
                "element",
                vec![named(
                    "Configuration",
                    vec![value("Dimensions", &floats(&[3.0, 20.0, 20.0]))],
                )],
            ),
            BOX_SHAPE_TYPE,
        );
        assert_eq!(
            engine_shape(&box_shape),
            Ok(Some(Geometry::Box {
                half_extents: [1.5, 10.0, 10.0]
            }))
        );
        let sphere = typed(
            named(
                "element",
                vec![named(
                    "Configuration",
                    vec![value("Radius", &floats(&[30.0]))],
                )],
            ),
            SPHERE_SHAPE_TYPE,
        );
        assert_eq!(
            engine_shape(&sphere),
            Ok(Some(Geometry::Sphere { radius: 30.0 }))
        );
        let capsule = typed(
            named(
                "element",
                vec![
                    value("Height", &floats(&[4.0])),
                    value("Radius", &floats(&[0.5])),
                ],
            ),
            CAPSULE_SHAPE_TYPE,
        );
        assert_eq!(
            engine_shape(&capsule),
            Ok(Some(Geometry::Capsule {
                from: [0.0, 0.0, -1.5],
                to: [0.0, 0.0, 1.5],
                radius: 0.5
            }))
        );
        assert_eq!(engine_shape(&named("element", Vec::new())), Ok(None));
    }

    /// The Demon Storm veil's `Collision` entity
    /// (`worldevent_destr_starterbeach_cave_veil_00`): a rigid body whose own filter is
    /// `Structure` and whose `m_configuration` is a `DamageableStructure` box of half size
    /// 1.6 x 2.5 x 4 m, its middle at -1.6, 0.5, 4.
    #[test]
    fn a_damageable_structure_rigid_body_gives_its_hit_box() {
        let floats = |values: &[f32]| {
            values
                .iter()
                .flat_map(|v| v.to_be_bytes())
                .collect::<Vec<_>>()
        };
        let body = |filter: &str, shape_type: [u8; UUID_SIZE]| {
            typed(
                named(
                    "element",
                    vec![
                        value("m_strFilter", b"Structure"),
                        named(
                            "m_configuration",
                            vec![
                                value("m_center", &floats(&[-1.6, 0.5, 4.0])),
                                named(
                                    "m_collisionShape",
                                    vec![typed(
                                        named(
                                            "element",
                                            vec![value("m_box", &floats(&[1.6, 2.5, 4.0]))],
                                        ),
                                        shape_type,
                                    )],
                                ),
                                value("m_strFilter", filter.as_bytes()),
                            ],
                        ),
                    ],
                ),
                GAME_RIGID_BODY_TYPE,
            )
        };
        let script = slice_script(&slice(vec![entity(
            1,
            "Collision",
            vec![body(DAMAGEABLE_STRUCTURE_FILTER, QUERY_SHAPE_BOX_TYPE)],
        )]))
        .expect("script");
        assert_eq!(
            script.entities[0].damage_box,
            Some(DamageBox {
                centre: [-1.6, 0.5, 4.0],
                half_extents: [1.6, 2.5, 4.0],
            })
        );
        for other in [
            body("Structure", QUERY_SHAPE_BOX_TYPE),
            body(DAMAGEABLE_STRUCTURE_FILTER, BOX_SHAPE_TYPE),
        ] {
            let script =
                slice_script(&slice(vec![entity(1, "Collision", vec![other])])).expect("script");
            assert_eq!(script.entities[0].damage_box, None);
        }
    }

    /// The layout of the gravity well vortex's `VortexPull` damage volume (client data,
    /// `greataxe_gravitywell_vortex.dynamicslice`): its shape and cast type one level down, its
    /// damage row in a struct beside them.
    fn damage_volume(cast: &str, radius_m: f32, row: &str) -> Element {
        typed(
            named(
                "element",
                vec![
                    named(
                        "volume",
                        vec![
                            named(
                                "m_shape",
                                vec![named(
                                    "element",
                                    vec![value("m_radius", &radius_m.to_be_bytes())],
                                )],
                            ),
                            Element::with_value(DAMAGE_CAST_TYPE_NAME, cast.as_bytes().to_vec()),
                        ],
                    ),
                    named(
                        "damage",
                        vec![
                            Element::with_value(DAMAGE_TABLE_NAME, b"DamageTable".to_vec()),
                            Element::with_value(DAMAGE_ROW_NAME, row.as_bytes().to_vec()),
                        ],
                    ),
                ],
            ),
            DAMAGE_VOLUME_TYPE,
        )
    }

    #[test]
    fn an_explosion_cast_damage_volume_reads_its_radius_and_row() {
        const PULL_RADIUS_M: f32 = 4.0;
        let script = slice_script(&slice(vec![entity(
            1,
            "VortexPull",
            vec![
                damage_volume(EXPLOSION_CAST, PULL_RADIUS_M, "GreatAxe_GravityWell_Vortex"),
                damage_volume("OtherCast", PULL_RADIUS_M, "Other"),
            ],
        )]))
        .expect("script");
        assert_eq!(
            script.entities[0].explosions,
            vec![Explosion {
                radius_m: Some(PULL_RADIUS_M),
                table: "DamageTable".to_owned(),
                row: "GreatAxe_GravityWell_Vortex".to_owned(),
            }],
            "only the explosion cast"
        );
    }

    fn named(name: &str, children: Vec<Element>) -> Element {
        Element::with_children(lowercase_crc32(name), children)
    }

    fn value(name: &str, bytes: &[u8]) -> Element {
        Element::with_value(lowercase_crc32(name), bytes.to_vec())
    }

    fn typed(mut element: Element, type_id: [u8; UUID_SIZE]) -> Element {
        element.type_id = type_id;
        element
    }

    fn id_holder(name: &str, id: u64) -> Element {
        named(name, vec![value("Id", &id.to_be_bytes())])
    }

    fn reference(id: u64) -> Element {
        named("element", vec![id_holder("EntityId", id)])
    }

    fn asset_value(name: &str, guid: [u8; GUID_LEN], hint: &str) -> Element {
        let mut bytes = guid.to_vec();
        bytes.resize(ASSET_HINT_LENGTH_AT, 0);
        bytes.extend(
            u64::try_from(hint.len())
                .expect("hint length")
                .to_be_bytes(),
        );
        bytes.extend(hint.as_bytes());
        value(name, &bytes)
    }

    fn transform(parent: u64, translation: [f32; 3]) -> Element {
        let mut floats = Vec::new();
        for column in [
            [1.0_f32, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            translation,
        ] {
            for cell in column {
                floats.extend(cell.to_be_bytes());
            }
        }
        named(
            "element",
            vec![value("m_localTM", &floats), id_holder("m_parentId", parent)],
        )
    }

    fn entity(id: u64, name: &str, components: Vec<Element>) -> Element {
        named(
            "element",
            vec![
                id_holder("Id", id),
                value("Name", name.as_bytes()),
                named("Components", components),
            ],
        )
    }

    fn base(time_limit_s: u32, succeed: bool) -> Element {
        named(
            "BaseClass1",
            vec![
                value("m_timeLimit", &time_limit_s.to_be_bytes()),
                value("m_succeedOnTimeout", &[u8::from(succeed)]),
                value("m_failureCondition", &[0]),
            ],
        )
    }

    fn pointer(class: Element) -> Element {
        named("element", vec![class])
    }

    fn slice(entities: Vec<Element>) -> Element {
        named(
            "root",
            vec![named(
                "Components",
                vec![named("element", vec![named("Entities", entities)])],
            )],
        )
    }

    fn encounter_slice() -> Element {
        let manager = typed(
            named(
                "element",
                vec![
                    named(
                        "m_serverFacetPtr",
                        vec![
                            value("m_autoActivate", &[1]),
                            value("m_autoActivateDelayMS", &0_u32.to_be_bytes()),
                            value("m_gracePeriod", &GRACE_S.to_be_bytes()),
                            value("m_resetEncounterEventId", b"CleanupReset"),
                        ],
                    ),
                    named("m_stages", vec![reference(WAVE)]),
                ],
            ),
            ENCOUNTER_MANAGER_TYPE,
        );
        let volume = typed(
            named(
                "element",
                vec![named(
                    "m_shape",
                    vec![named(
                        "element",
                        vec![value("m_radius", &RADIUS_M.to_be_bytes())],
                    )],
                )],
            ),
            DETECTION_VOLUME_TYPE,
        );
        let wave = typed(
            named(
                "element",
                vec![
                    named(
                        "m_serverFacetPtr",
                        vec![value("m_childStagesOptional", &[1])],
                    ),
                    named("m_stages", vec![reference(PHASE)]),
                    named(
                        "m_spawnTimeline",
                        vec![named(
                            "element",
                            vec![
                                asset_value("m_sliceAsset", BOSS_GUID, BOSS_PATH),
                                asset_value("m_aliasAsset", [0; GUID_LEN], ""),
                                value("m_spawnDelay", &0_u32.to_be_bytes()),
                                value("m_count", &1_u32.to_be_bytes()),
                                named("m_spawnLocations", vec![reference(LOCATION)]),
                            ],
                        )],
                    ),
                    named(
                        "m_objectives",
                        vec![pointer(typed(
                            named(
                                "element",
                                vec![
                                    base(0, false),
                                    asset_value("m_trackedSlice", BOSS_GUID, BOSS_PATH),
                                    asset_value("m_trackedAlias", [0; GUID_LEN], ""),
                                    value("m_requiredCount", &1_u32.to_be_bytes()),
                                ],
                            ),
                            objective_type::SLICE_DESTROYED,
                        ))],
                    ),
                    named("m_startActions", Vec::new()),
                    named(
                        "m_endActions",
                        vec![pointer(typed(
                            named("element", vec![value("m_localOnly", &[0])]),
                            action_type::KILL_SPAWNS,
                        ))],
                    ),
                    value("m_userWave", &[0]),
                ],
            ),
            ENCOUNTER_STAGE_TYPE,
        );
        let phase = typed(
            named(
                "element",
                vec![
                    named("m_stages", Vec::new()),
                    named(
                        "m_objectives",
                        vec![pointer(typed(
                            named(
                                "element",
                                vec![
                                    base(TIME_LIMIT_S, true),
                                    value("m_eventId", EVENT.as_bytes()),
                                ],
                            ),
                            objective_type::ENCOUNTER_EVENT,
                        ))],
                    ),
                    named(
                        "m_startActions",
                        vec![pointer(typed(
                            named(
                                "element",
                                vec![named(
                                    "m_eventData",
                                    vec![
                                        named("m_entityRef", vec![id_holder("EntityId", TIMELINE)]),
                                        value("m_type", &1_u32.to_be_bytes()),
                                        value("m_applyRecursively", &[1]),
                                        value("m_localPlayerOnly", &[0]),
                                    ],
                                )],
                            ),
                            action_type::ENTITY_EVENT,
                        ))],
                    ),
                    value("m_userWave", &[1]),
                ],
            ),
            ENCOUNTER_STAGE_TYPE,
        );
        slice(vec![
            entity(
                ENCOUNTER,
                "DG_Enc_Test_Boss",
                vec![transform(NO_ENTITY, [0.0; 3]), manager, volume],
            ),
            entity(WAVE, "Wave_01", vec![transform(ENCOUNTER, [0.0; 3]), wave]),
            entity(
                PHASE,
                "Phase 1 Intro",
                vec![transform(WAVE, [0.0; 3]), phase],
            ),
            entity(LOCATION, "Location", vec![transform(ENCOUNTER, OFFSET)]),
        ])
    }

    #[test]
    fn an_encounter_reads_its_manager_stages_spawns_objectives_and_actions() {
        let script = slice_script(&encounter_slice()).expect("script");
        let (root, manager) = script.manager().expect("manager");
        assert_eq!(root.id, ENCOUNTER);
        assert_eq!(root.detection_radius_m, Some(RADIUS_M));
        assert_eq!(
            *manager,
            EncounterManager {
                auto_activate: true,
                auto_activate_delay_ms: 0,
                grace_period_s: GRACE_S,
                reset_event: "CleanupReset".to_owned(),
                stages: vec![WAVE],
            }
        );
        let wave = script
            .entity(WAVE)
            .and_then(|e| e.stage.clone())
            .expect("wave");
        assert!(wave.child_stages_optional && !wave.user_wave);
        assert_eq!(wave.stages, [PHASE]);
        let boss = AssetRef {
            guid: BOSS_GUID,
            path: BOSS_PAK_PATH.to_owned(),
        };
        assert_eq!(
            wave.spawns,
            [SpawnDefinition {
                slice: Some(boss.clone()),
                alias: None,
                delay_s: 0,
                count: 1,
                locations: vec![LOCATION],
            }]
        );
        assert_eq!(
            wave.objectives,
            [Objective {
                time_limit_s: 0,
                succeed_on_timeout: false,
                failure: false,
                kind: ObjectiveKind::SliceDestroyed {
                    slice: Some(boss),
                    alias: None,
                    required: 1,
                },
            }]
        );
        assert_eq!(wave.end_actions, [Action::KillSpawns]);
        let phase = script
            .entity(PHASE)
            .and_then(|e| e.stage.clone())
            .expect("phase");
        assert_eq!(
            phase.objectives[0],
            Objective {
                time_limit_s: TIME_LIMIT_S,
                succeed_on_timeout: true,
                failure: false,
                kind: ObjectiveKind::EncounterEvent {
                    event: EVENT.to_owned()
                },
            }
        );
        assert_eq!(
            phase.start_actions,
            [Action::EntityEvent {
                entity: TIMELINE,
                event: TriggerEvent::UnTrigger,
                recursive: true,
                local_player_only: false,
            }]
        );
    }

    /// The rules of a spawn group's area spawner component, and of a point spawner's, are read
    /// from the component of their kind on the spawner entity.
    #[test]
    fn a_spawner_entity_keeps_the_spawn_rules_of_its_kind() {
        let area = named(
            "element",
            vec![named(
                "m_serverFacetPtr",
                vec![
                    value("m_liveCount", &1_u32.to_be_bytes()),
                    value("m_minRespawnRange", &900.0_f32.to_be_bytes()),
                    value("m_maxRespawnRange", &1_200.0_f64.to_be_bytes()),
                    value("m_spawnOnEnable", &[1]),
                    value("m_respawnAfterDeath", &[1]),
                    value("m_maintainPopulation", &[0]),
                ],
            )],
        );
        let point = named(
            "element",
            vec![
                value("m_minRespawnCooldown", &30.0_f32.to_be_bytes()),
                value("m_maxRespawnCooldown", &60.0_f32.to_be_bytes()),
                value("m_spawnOnInitialize", &[0]),
            ],
        );
        let slice = |component: Element| {
            named(
                "root",
                vec![named(
                    "Components",
                    vec![named(
                        "element",
                        vec![named("Entities", vec![entity(1, "Group", vec![component])])],
                    )],
                )],
            )
        };
        let rules = |component| {
            slice_script(&slice(component)).expect("script").entities[0]
                .rules
                .expect("rules")
        };
        assert_eq!(
            rules(area),
            SpawnerRules {
                kind: SpawnerKind::Area,
                live_count: 1,
                respawn_s: [900.0, 1_200.0],
                spawn_on_enable: true,
                respawn_after_death: true,
                maintain_population: false,
            }
        );
        let point = rules(point);
        assert_eq!(point.kind, SpawnerKind::Point);
        assert_eq!(point.respawn_s, [30.0, 60.0]);
        assert!(!point.spawn_on_enable);
    }

    /// The schedule constraint beside a world boss spawner names the boss's schedule by its id
    /// text, which must match the CRC of `m_scheduleId` (the `BRIGHTWOOD_Admiral2` master).
    #[test]
    fn a_spawner_entity_keeps_the_schedule_of_its_constraint() {
        const SCHEDULE: &str = "Admiral2";
        let constraint = |id_crc: u32| {
            typed(
                named(
                    "element",
                    vec![
                        named("m_scheduleId", vec![value("Value", &id_crc.to_be_bytes())]),
                        Element::with_value(SCHEDULE_TEXT_NAME, SCHEDULE.as_bytes().to_vec()),
                        value("m_invert", &[0]),
                    ],
                ),
                SCHEDULE_CONSTRAINT_TYPE,
            )
        };
        let slice = |component: Element| {
            named(
                "root",
                vec![named(
                    "Components",
                    vec![named(
                        "element",
                        vec![named(
                            "Entities",
                            vec![entity(1, "WorldBoss_SpawnGroup_Test", vec![component])],
                        )],
                    )],
                )],
            )
        };
        // The constraint is an element inside one of the spawner entity's components.
        let holder = |id_crc: u32| {
            named(
                "element",
                vec![named("m_constraints", vec![constraint(id_crc)])],
            )
        };
        let script = slice_script(&slice(holder(lowercase_crc32(SCHEDULE)))).expect("script");
        assert_eq!(
            script.entities[0].schedule,
            Some(ScheduleConstraint {
                schedule: SCHEDULE.to_owned(),
                invert: false,
            })
        );
        assert!(
            slice_script(&slice(holder(lowercase_crc32("Mammoth")))).is_err(),
            "an id text of another CRC is refused"
        );
    }

    /// An area spawner component (`catacombs_extraction_sustainwave`) is a spawner: its alias,
    /// its area rules and the entities of its `m_locations` under its base class.
    #[test]
    fn an_area_spawner_names_its_alias_rules_and_locations() {
        const ALIAS: &str = "sharedassets/genericassets/aliasassets/catacombs/encounters/\
                             catacombs_extraction_sustainwave_fodder.aliasasset";
        let spawner = typed(
            named(
                "element",
                vec![named(
                    "BaseClass1",
                    vec![
                        asset_value("m_aliasAsset", [7; GUID_LEN], ALIAS),
                        value("m_liveCount", &4_u32.to_be_bytes()),
                        value("m_minRespawnRange", &2.0_f64.to_be_bytes()),
                        value("m_maxRespawnRange", &7.0_f64.to_be_bytes()),
                        value("m_spawnOnEnable", &[1]),
                        named("m_locations", vec![reference(2), reference(3)]),
                    ],
                )],
            ),
            AREA_SPAWNER_TYPE,
        );
        // The holdout's spawners name the flag on their spawn settings component.
        let settings = typed(
            named("element", vec![value("m_destroySpawnsOnDeactivate", &[1])]),
            SPAWNER_SETTINGS_TYPE,
        );
        let root = named(
            "root",
            vec![named(
                "Components",
                vec![named(
                    "element",
                    vec![named(
                        "Entities",
                        vec![
                            entity(
                                1,
                                "Catacombs_Extraction_SustainWave_Fodder",
                                vec![settings, spawner],
                            ),
                            entity(2, "EnemySp", Vec::new()),
                            entity(3, "EnemySp", Vec::new()),
                        ],
                    )],
                )],
            )],
        );
        let script = slice_script(&root).expect("script");
        let group = script.entity(1).expect("spawner entity");
        let read = group
            .spawner
            .as_ref()
            .expect("an area spawner is a spawner");
        assert_eq!(
            read.alias.as_ref().map(|alias| alias.path.as_str()),
            Some(ALIAS)
        );
        assert_eq!(read.locations, [2, 3]);
        assert!(read.destroys_spawns_on_deactivate);
        let rules = group.rules.expect("rules");
        assert_eq!(rules.kind, SpawnerKind::Area);
        assert_eq!(rules.live_count, 4);
        assert_eq!(rules.respawn_s, [2.0, 7.0]);
    }

    /// A creature slice's vitals component names its vitals row (`dg_catacombs_extraction_
    /// bloodbeast`); a slice without one names none.
    #[test]
    fn a_creature_slice_names_its_vitals_row() {
        let vitals = Element {
            type_id: CREATURE_VITALS_TYPE,
            ..named(
                "element",
                vec![Element::with_value(
                    CREATURE_VITALS_NAME,
                    b"Lost_Bloodbeast_Catacombs_Extraction".to_vec(),
                )],
            )
        };
        let slice = |components: Vec<Element>| {
            named(
                "root",
                vec![named(
                    "Components",
                    vec![named(
                        "element",
                        vec![named("Entities", vec![entity(1, "Bloodbeast", components)])],
                    )],
                )],
            )
        };
        let script = slice_script(&slice(vec![vitals])).expect("script");
        assert_eq!(
            script.creature_vitals(),
            Some("Lost_Bloodbeast_Catacombs_Extraction")
        );
        assert!(script.has_vitals());
        let rowless = Element {
            type_id: CREATURE_VITALS_TYPE,
            ..named("element", Vec::new())
        };
        let rowless = slice_script(&slice(vec![rowless])).expect("script");
        assert_eq!(rowless.creature_vitals(), None);
        assert!(rowless.has_vitals(), "a vitals component without a row");
        let none = slice_script(&slice(Vec::new())).expect("script");
        assert_eq!(none.creature_vitals(), None);
        assert!(!none.has_vitals(), "a place marker has no body");
    }

    /// The falling debris's `DamageVolumeStun` entity: its persistent area status effect names
    /// the effect it adds.
    #[test]
    fn an_area_status_effect_names_the_effects_it_adds() {
        let area = typed(
            named(
                "element",
                vec![named(
                    "m_addStatusEffects",
                    vec![named(
                        "element",
                        vec![value("m_effectId", b"Stunned_Afflict")],
                    )],
                )],
            ),
            AREA_STATUS_EFFECT_TYPE,
        );
        let root = named(
            "root",
            vec![named(
                "Components",
                vec![named(
                    "element",
                    vec![named(
                        "Entities",
                        vec![entity(1, "DamageVolumeStun", vec![area])],
                    )],
                )],
            )],
        );
        let script = slice_script(&root).expect("script");
        assert_eq!(
            script.entity(1).expect("entity").area_effects,
            ["Stunned_Afflict"]
        );
    }

    /// A transform component with `m_localTM` and `m_worldTM` at `translation` under `parent`.
    fn world_transform(parent: u64, translation: [f32; 3]) -> Element {
        let mut component = transform(parent, translation);
        let local = component.children[0].value.clone();
        component.children.push(value("m_worldTM", &local));
        component
    }

    #[test]
    fn a_saved_world_transform_places_an_entity_and_its_parents_do_not() {
        const FOLDER: u64 = 0x51;
        const DOOR: u64 = 0x52;
        const FOLDER_AT: [f32; 3] = [-576.0, -484.0, -342.0];
        const DOOR_AT: [f32; 3] = [-125.2, 63.4, -5.9];
        let script = slice_script(&slice(vec![
            entity(
                FOLDER,
                "InteractObjects",
                vec![world_transform(0, FOLDER_AT)],
            ),
            entity(DOOR, "DoorBoss", vec![world_transform(FOLDER, DOOR_AT)]),
        ]))
        .expect("script");
        let placed = script.placement_of(DOOR);
        for (got, want) in placed.translation.iter().zip(DOOR_AT) {
            assert!((got - f64::from(want)).abs() < 1e-3, "{got} {want}");
        }
    }

    /// The stronghold siren's `Wave_02` shape: a user wave whose `SliceSpawnedObjective` tracks
    /// three of a slice, on a root whose objectives component has replica index 4.
    #[test]
    fn a_user_wave_keeps_its_slice_spawned_objective_and_the_root_its_objectives_component() {
        const ROOT: u64 = 0x71;
        const STAGE: u64 = 0x72;
        const OBJECTIVES_INDEX: u32 = 4;
        const REQUIRED: u32 = 3;
        const GATHERABLE_GUID: [u8; GUID_LEN] = [7; GUID_LEN];
        const GATHERABLE_PATH: &str = "slices/worldevents/elite_stronghold_siege/siren/rw_siren_cannonball_complete_gatherable.dynamicslice";
        let objectives = typed(
            named(
                "element",
                vec![named(
                    "BaseClass1",
                    vec![Element::with_value(
                        REPLICA_INDEX_NAME,
                        OBJECTIVES_INDEX.to_be_bytes().to_vec(),
                    )],
                )],
            ),
            OBJECTIVES_TYPE,
        );
        let stage = typed(
            named(
                "element",
                vec![
                    named("m_serverFacetPtr", vec![value("m_userWave", &[1])]),
                    named(
                        "m_objectives",
                        vec![pointer(typed(
                            named(
                                "element",
                                vec![
                                    base(0, false),
                                    asset_value("m_trackedSlice", GATHERABLE_GUID, GATHERABLE_PATH),
                                    asset_value("m_trackedAlias", [0; GUID_LEN], ""),
                                    value("m_requiredCount", &REQUIRED.to_be_bytes()),
                                ],
                            ),
                            objective_type::SLICE_SPAWNED,
                        ))],
                    ),
                ],
            ),
            ENCOUNTER_STAGE_TYPE,
        );
        let script = slice_script(&slice(vec![
            entity(ROOT, "Enc_WorldEvent_Stronghold_Siren", vec![objectives]),
            entity(STAGE, "Wave_02 - Objective: Stop Cannons", vec![stage]),
        ]))
        .expect("script");
        assert_eq!(
            script
                .entity(ROOT)
                .and_then(|root| root.objectives_component),
            Some(OBJECTIVES_INDEX)
        );
        let wave = script
            .entity(STAGE)
            .and_then(|e| e.stage.clone())
            .expect("wave");
        assert!(wave.user_wave);
        assert_eq!(
            wave.objectives,
            [Objective {
                time_limit_s: 0,
                succeed_on_timeout: false,
                failure: false,
                kind: ObjectiveKind::SliceSpawned {
                    slice: Some(AssetRef {
                        guid: GATHERABLE_GUID,
                        path: GATHERABLE_PATH.to_owned(),
                    }),
                    alias: None,
                    required: REQUIRED,
                },
            }]
        );
    }

    #[test]
    fn replicated_components_keep_their_replica_index() {
        const GATE: u64 = 0x61;
        const TIMELINE_PATH: &str = "Timelines/Gate/Gate_Open.timeline";
        const OPEN_INDEX: u32 = 4;
        const DELAY_S: f32 = 3.5;
        const DESTROYER: u64 = 0x62;
        let indexed = |type_id, index: u32, mut fields: Vec<Element>| {
            fields.push(named(
                "BaseClass1",
                vec![Element::with_value(
                    REPLICA_INDEX_NAME,
                    index.to_be_bytes().to_vec(),
                )],
            ));
            typed(named("element", fields), type_id)
        };
        let timeline_asset = {
            let mut reference = asset_value("asset", [3; GUID_LEN], TIMELINE_PATH);
            reference.name_crc = Some(TIMELINE_ASSET_NAME);
            named("m_sequences", vec![named("element", vec![reference])])
        };
        let script = slice_script(&slice(vec![
            entity(
                GATE,
                "Timeline_Open",
                vec![
                    indexed(NETWORK_POSITION_TYPE, 0, Vec::new()),
                    indexed(TIMELINE_TYPE, OPEN_INDEX, vec![timeline_asset]),
                    indexed(
                        DELAYED_EVENT_TYPE,
                        OPEN_INDEX + 1,
                        vec![
                            Element::with_value(DELAY_NAME, DELAY_S.to_be_bytes().to_vec()),
                            value("m_startDelayOnInit", &[1]),
                            named(
                                "m_eventData",
                                vec![
                                    named("m_entityRef", vec![id_holder("EntityId", DESTROYER)]),
                                    value("m_type", &0_u32.to_be_bytes()),
                                ],
                            ),
                        ],
                    ),
                ],
            ),
            entity(
                DESTROYER,
                "Destroy",
                vec![typed(named("element", Vec::new()), DESTROY_GDE_TYPE)],
            ),
        ]))
        .expect("script");
        let replicated = &script.entities[0].replicated;
        assert_eq!(replicated.len(), 2, "index 0 is no replica of a kept kind");
        assert_eq!(replicated[0].index, OPEN_INDEX);
        assert!(matches!(
            &replicated[0].kind,
            ReplicatedKind::Timeline { asset: Some(asset) }
                if asset.path == "timelines/gate/gate_open.timeline"
        ));
        assert_eq!(
            replicated[1].kind,
            ReplicatedKind::DelayedEvent {
                delay_s: DELAY_S,
                event: Some((DESTROYER, TriggerEvent::Trigger)),
                starts_on_init: true,
            }
        );
        assert!(script.entities[1].destroys_slice && !script.entities[0].destroys_slice);
        assert_eq!(
            script.timed_events().collect::<Vec<_>>(),
            [(DELAY_S, DESTROYER, TriggerEvent::Trigger)]
        );
    }

    #[test]
    fn placements_follow_the_parent_chain() {
        let script = slice_script(&encounter_slice()).expect("script");
        let placed = Transform::placed([780.0, 674.0, 134.0], [0.0, 0.0, 0.0, 1.0], 1.0)
            .then(&script.placement_of(LOCATION));
        let expected = [780.0 + OFFSET[0], 674.0 + OFFSET[1], 134.0 + OFFSET[2]];
        for (got, want) in placed.translation.iter().zip(expected) {
            assert!((got - f64::from(want)).abs() < 1e-3, "{got} {want}");
        }
        assert!(script.entity(ENCOUNTER).is_some_and(|e| e.parent.is_none()));
    }

    #[test]
    fn a_spawner_slice_names_its_vitals_and_a_chest_its_loot_table() {
        let variant = typed(
            named(
                "element",
                vec![named(
                    "m_serverFacetPtr",
                    vec![
                        value("m_vitalsTableRowId", VITALS.as_bytes()),
                        value("m_vitalsCategoryTableRowId", VITALS.as_bytes()),
                        value("m_vitalsLevel", &0_u32.to_be_bytes()),
                    ],
                )],
            ),
            VARIANT_PROVIDER_TYPE,
        );
        let chest = typed(
            named(
                "element",
                vec![named(
                    "m_instancedLootEntityRef",
                    vec![named("loot", vec![value("m_lootTableId", LOOT.as_bytes())])],
                )],
            ),
            GATHERABLE_CONTROLLER_TYPE,
        );
        let script =
            slice_script(&slice(vec![entity(1, "Spawner", vec![variant, chest])])).expect("script");
        assert_eq!(
            script.variant(),
            Some(&VitalsVariant {
                vitals_id: VITALS.to_owned(),
                category_id: VITALS.to_owned(),
                level: 0,
            })
        );
        assert_eq!(script.loot_table(), Some(LOOT));
        assert!(script.manager().is_none());
    }

    #[test]
    fn hints_become_pak_paths_and_an_empty_reference_is_none() {
        assert_eq!(pak_path(BOSS_PATH), BOSS_PAK_PATH);
        assert_eq!(
            pak_path("Slices\\Characters\\Boss.dynamicslice"),
            "slices/characters/boss.dynamicslice"
        );
        let empty = asset_value("m_sliceAsset", [0; GUID_LEN], "");
        assert_eq!(asset(Some(&empty)), Ok(None));
        let short = value("m_sliceAsset", &[1; ASSET_HINT_LENGTH_AT]);
        assert_eq!(
            asset(Some(&short)),
            Err(LevelScriptError::Asset(ASSET_HINT_LENGTH_AT))
        );
    }

    #[test]
    fn an_alias_lists_its_slices_with_their_weights() {
        let entry = |guid: u8, percent: u32| {
            named(
                "element",
                vec![
                    asset_value("slice", [guid; GUID_LEN], "slices/a.dynamicslice"),
                    value("Percent", &percent.to_be_bytes()),
                ],
            )
        };
        let root = named(
            "root",
            vec![named(
                "list",
                vec![named(
                    "element",
                    vec![named("slices", vec![entry(1, 100), entry(2, 50)])],
                )],
            )],
        );
        let slices = alias_slices(&root).expect("alias");
        assert_eq!(slices.len(), 2);
        assert_eq!((slices[0].slice.guid[0], slices[0].percent), (1, 100));
        assert_eq!((slices[1].slice.guid[0], slices[1].percent), (2, 50));
    }

    #[test]
    fn a_slice_without_entities_is_an_error() {
        assert_eq!(
            slice_script(&named("root", Vec::new())),
            Err(LevelScriptError::NoEntities)
        );
    }

    /// The rewards component of `enc_darkness_minor_monolith_00` (Observed layout, its name CRCs):
    /// a holder with the rewards list (one entry: radius 500, six events) and the global event.
    #[test]
    fn a_breach_root_holds_its_rewards_by_difficulty() {
        const REWARD_RADIUS_M: f32 = 500.0;
        const EVENTS: [&str; 2] = ["Darkness_Minor_DT1_T1", "Darkness_Minor_DT2_T1"];
        let list = |name: u32, items: Vec<Element>| Element::with_children(name, items);
        let entry = named(
            "element",
            vec![
                Element::with_value(REWARD_RADIUS_NAME, REWARD_RADIUS_M.to_be_bytes().to_vec()),
                list(
                    REWARD_EVENTS_NAME,
                    EVENTS
                        .iter()
                        .map(|event| value("element", event.as_bytes()))
                        .collect(),
                ),
            ],
        );
        let holder = named(
            "m_data",
            vec![
                list(DIFFICULTY_REWARDS_NAME, vec![entry]),
                Element::with_value(
                    GLOBAL_SUCCESS_EVENT_NAME,
                    b"Darkness_Any_GlobalSuccess".to_vec(),
                ),
            ],
        );
        let script = slice_script(&slice(vec![entity(
            ENCOUNTER,
            "Enc_Darkness_Minor_Monolith_00",
            vec![named("element", vec![holder])],
        )]))
        .expect("script");
        let rewards = script.rewards().expect("rewards");
        assert!((rewards.radius_m - REWARD_RADIUS_M).abs() < f32::EPSILON);
        assert_eq!(rewards.events, EVENTS);
        assert_eq!(rewards.global_event, "Darkness_Any_GlobalSuccess");
        let plain =
            slice_script(&slice(vec![entity(ENCOUNTER, "Plain", Vec::new())])).expect("script");
        assert!(plain.rewards().is_none());
    }

    /// The lure of `io_worldevent_syndicate01_wolflure` (Observed layout): its gatherable
    /// controller names `98_Syndicate_01_WolfLure`, the gatherable the retail client gathered
    /// (`factionintro_syndicate_01` 101.407 s, kind 14 of CRC 1577925192); the breach root
    /// `enc_darkness_minor_monolith_00` names its map type `8001`.
    #[test]
    fn a_slice_names_its_gatherable_and_its_territory() {
        const LURE: &str = "98_Syndicate_01_WolfLure";
        const MINOR_MONOLITH_MAP_TYPE: u16 = 8001;
        let controller = typed(
            named(
                "element",
                vec![Element::with_value(
                    GATHERABLE_ENTRY_NAME,
                    LURE.as_bytes().to_vec(),
                )],
            ),
            GATHERABLE_CONTROLLER_TYPE,
        );
        let variation = typed(
            named(
                "element",
                vec![
                    Element::with_value(VARIATION_TABLE_NAME, b"Gatherable_Quest".to_vec()),
                    Element::with_value(SELECTED_VARIANT_NAME, LURE.as_bytes().to_vec()),
                ],
            ),
            VARIATION_DATA_TYPE,
        );
        let lure = slice_script(&slice(vec![entity(1, "Lure", vec![controller, variation])]))
            .expect("script");
        assert_eq!(lure.gatherable(), Some(LURE));
        assert_eq!(lure.selected_variant(), Some(("Gatherable_Quest", LURE)));
        assert_eq!(lure.territory(), None);
        let map_point = |text: &str| {
            typed(
                named(
                    "element",
                    vec![Element::with_value(
                        TERRITORY_ID_NAME,
                        text.as_bytes().to_vec(),
                    )],
                ),
                TERRITORY_TYPE,
            )
        };
        let breach = slice_script(&slice(vec![entity(1, "Breach", vec![map_point("8001")])]))
            .expect("script");
        assert_eq!(breach.territory(), Some(MINOR_MONOLITH_MAP_TYPE));
        assert_eq!(breach.gatherable(), None);
        assert_eq!(breach.selected_variant(), None);
        assert_eq!(
            slice_script(&slice(vec![entity(1, "Bad", vec![map_point("north")])])),
            Err(LevelScriptError::TerritoryId("north".to_owned()))
        );
    }

    /// The success event of the quest encounter `enc_quest_04a_side02_obeliskdefenders_01`
    /// (Observed layout): an empty rewards list beside the global event its quest waits for.
    #[test]
    fn a_quest_encounter_with_no_rewards_keeps_its_success_event() {
        let holder = named(
            "m_data",
            vec![
                Element::with_children(DIFFICULTY_REWARDS_NAME, Vec::new()),
                Element::with_value(
                    GLOBAL_SUCCESS_EVENT_NAME,
                    b"04A_Side02_02_Encounter_01_Success".to_vec(),
                ),
            ],
        );
        let script = slice_script(&slice(vec![entity(
            ENCOUNTER,
            "Enc_Quest_04A_Side02_ObeliskDefenders_01",
            vec![named("element", vec![holder])],
        )]))
        .expect("script");
        let rewards = script.rewards().expect("rewards");
        assert!(rewards.events.is_empty());
        assert_eq!(rewards.global_event, "04A_Side02_02_Encounter_01_Success");
    }

    /// The participant tracker of the yonas retreat root (Observed layout of
    /// `enc_worldevent_99b_msq_yonasretreat`: `BaseClass1` → `m_serverFacetPtr` → the grace
    /// period and the added event).
    #[test]
    fn an_encounter_root_names_its_participant_added_event() {
        const GRACE_S: u32 = 10;
        const ADDED: &str = "99B_MSQ_05_YonasRetreatProx_Added";
        let facet = named(
            "m_serverFacetPtr",
            vec![
                Element::with_value(PARTICIPANT_GRACE_NAME, GRACE_S.to_be_bytes().to_vec()),
                Element::with_value(PARTICIPANT_ADDED_EVENT_NAME, ADDED.as_bytes().to_vec()),
            ],
        );
        let tracker = typed(
            named("element", vec![named("BaseClass1", vec![facet])]),
            PARTICIPANT_TRACKER_TYPE,
        );
        let script = slice_script(&slice(vec![entity(
            ENCOUNTER,
            "Enc_WorldEvent_99B_MSQ_YonasRetreat",
            vec![tracker],
        )]))
        .expect("script");
        assert_eq!(
            script.participant_tracker(),
            Some(&ParticipantTracker {
                grace_period_s: GRACE_S,
                added_event: ADDED.to_owned(),
            })
        );
        let plain =
            slice_script(&slice(vec![entity(ENCOUNTER, "Plain", Vec::new())])).expect("script");
        assert!(plain.participant_tracker().is_none());
    }

    /// The trigger sources of the open world events: a prefab spawn randomizer's counts (the
    /// Reekwater closet), a detectable object's sphere (its deactivator), a gatherable's
    /// gathering start event and a timeline's layer bindings (the sun disk shield), and the
    /// clip starts of a timeline asset by layer.
    #[test]
    fn the_trigger_sources_read_their_counts_events_layers_and_clip_starts() {
        const CLOSET: u64 = 0xc1;
        const DEACTIVATOR: u64 = 0xc2;
        const SHIELD: u64 = 0xc3;
        const SPAWN: u64 = 0xc4;
        const DETECTABLE_RADIUS_M: f32 = 1.0;
        const LAYER: [u8; UUID_SIZE] = [0x1f; UUID_SIZE];
        const OTHER_LAYER: [u8; UUID_SIZE] = [0x85; UUID_SIZE];
        const STARTS: [f32; 2] = [3.172, 15.403];
        const OTHER_START: f32 = 10.108;
        let randomizer = typed(
            named(
                "element",
                vec![
                    value("m_minSpawnCount", &1_u32.to_be_bytes()),
                    value("m_maxSpawnCount", &2_u32.to_be_bytes()),
                    value("m_spawnOnStartup", &[1]),
                ],
            ),
            PREFAB_SPAWN_RANDOMIZER_TYPE,
        );
        let detectable = typed(
            named(
                "element",
                vec![named(
                    "m_shape",
                    vec![named(
                        "element",
                        vec![value("m_radius", &DETECTABLE_RADIUS_M.to_be_bytes())],
                    )],
                )],
            ),
            DETECTABLE_OBJECT_TYPE,
        );
        let gatherable = typed(
            named(
                "element",
                vec![named(
                    "m_gatheringStartEvent",
                    vec![
                        named("m_entityRef", vec![id_holder("EntityId", SPAWN)]),
                        value("m_type", &0_u32.to_be_bytes()),
                    ],
                )],
            ),
            GATHERABLE_CONTROLLER_TYPE,
        );
        let binding = named(
            "element",
            vec![
                id_holder("EntityId", SPAWN),
                Element::with_value(LAYER_ID_NAME, LAYER.to_vec()),
            ],
        );
        let timeline = typed(
            named(
                "element",
                vec![named(
                    "m_timelines",
                    vec![named(
                        "element",
                        vec![Element::with_children(
                            LAYER_ASSIGNMENTS_NAME,
                            vec![binding],
                        )],
                    )],
                )],
            ),
            TIMELINE_TYPE,
        );
        let script = slice_script(&slice(vec![
            entity(CLOSET, "Closet_Randomizer", vec![randomizer]),
            entity(DEACTIVATOR, "Deactivate_Closet", vec![detectable]),
            entity(SHIELD, "IO_Shield", vec![gatherable]),
            entity(SPAWN, "Timeline", vec![timeline]),
        ]))
        .expect("script");
        assert_eq!(
            script.entity(CLOSET).and_then(|entity| entity.randomizer),
            Some(RandomizerRules {
                picks: [1, 2],
                on_startup: true
            })
        );
        let radius = script
            .entity(DEACTIVATOR)
            .and_then(|entity| entity.detectable_radius_m)
            .expect("a detectable sphere");
        assert!((radius - DETECTABLE_RADIUS_M).abs() < f32::EPSILON);
        assert_eq!(
            script
                .entity(SHIELD)
                .and_then(|entity| entity.gathering_start),
            Some((SPAWN, TriggerEvent::Trigger))
        );
        assert_eq!(
            script
                .entity(SPAWN)
                .map(|entity| entity.timeline_layers.clone()),
            Some(vec![(LAYER, SPAWN)])
        );
        let clip = |start: f32| {
            named(
                "element",
                vec![named(
                    "element",
                    vec![named(
                        "BaseClass1",
                        vec![Element::with_value(
                            CLIP_START_NAME,
                            start.to_be_bytes().to_vec(),
                        )],
                    )],
                )],
            )
        };
        let layer = |id: [u8; UUID_SIZE], starts: &[f32]| {
            named(
                "element",
                vec![
                    Element::with_value(lowercase_crc32("Id"), id.to_vec()),
                    Element::with_children(
                        TIMELINE_CLIPS_NAME,
                        starts.iter().rev().map(|start| clip(*start)).collect(),
                    ),
                ],
            )
        };
        let asset = named(
            "root",
            vec![Element::with_children(
                TIMELINE_LAYERS_NAME,
                vec![layer(LAYER, &STARTS), layer(OTHER_LAYER, &[OTHER_START])],
            )],
        );
        assert_eq!(
            timeline_clip_starts(&asset).expect("clips"),
            vec![(LAYER, STARTS.to_vec()), (OTHER_LAYER, vec![OTHER_START])],
            "each layer's clip starts, in order"
        );
        for (crc, name) in [
            (LAYER_ASSIGNMENTS_NAME, "LayerEntityAssignments"),
            (LAYER_ID_NAME, "layerId"),
            (TIMELINE_LAYERS_NAME, "Layers"),
            (TIMELINE_CLIPS_NAME, "Clips"),
            (CLIP_START_NAME, "starttime"),
        ] {
            assert_eq!(crc, lowercase_crc32(name), "{name}");
        }
    }
}
