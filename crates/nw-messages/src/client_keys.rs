// SPDX-License-Identifier: AGPL-3.0-or-later
//! The client's key sets: the inputs (action numbers of the client's input actions, the
//! `inputs` of `player-abilities.json`; input `n` is record slot value `n / 64`, bit `n % 64`,
//! [`crate::InputRecord::input_on`]) that the game client sets in its input records for each key
//! of each device, in the record of the key's press, in each record it stays down and in the
//! record of its release, and the set every record holds besides (at rest, or in an interaction).
//!
//! The client sets every action bound to the physical key in all enabled action maps of its
//! profile (`libs/config/defaultprofile.xml` and its includes; the maps with `enable="0"`, such as
//! housing, fishing and the debug camera, and the `inventory` map, on only with the inventory
//! window, set none), plus virtual actions of its own (`includes/virtual.xml`). The action lists
//! read the inputs by name, so a record with one bit per key is not a client's record: the test
//! records and the bots build theirs here.
//!
//! The sets are Observed in the live replays with input words of 2026-12-04 to 2026-12-06
//! (`play-20261204`, `play-20261205g`, `play-20261206c`, `rubber1`, `runner1-a`, `runner1-b`,
//! `trace6`, `trace7`: one keyboard player and one pad player; the checker `check_key_sets.py`
//! of the slayer engine scratch work gives each count below), else read from the profile. A
//! key event's device is told by an input only that device's binding sets in the press record:
//! the stick bytes do not tell it (a pad press with the stick at rest is a pad press).

use crate::client_input::InputSlots;

/// The record flags (the prefix integer, mask bit 0) of a keyboard player's records. Observed:
/// the flags of 250,936 of the 366,519 newest records of the five shared retail captures of the
/// [`crate::client_input`] module text, the most frequent value; the meaning of its bits 4 to 7
/// and 25 is Unknown, bit 10 is the flag the action lists' `IfCameraStickyLockActive` reads
/// (findings `2026-12-03-player-settings.md`, section 5).
pub const KEYBOARD_FLAGS: u64 = 0x0200_04f0;
/// The record flag of a client whose last input device is a game pad. Observed: the record
/// builder `FUN_142a24660` sets `0x4000000` when the camera lock component's device byte says so
/// (findings `2026-12-03-player-settings.md`, section 4).
pub const GAMEPAD_FLAG_BIT: u32 = 26;

/// The device whose input a client sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InputDevice {
    /// The keyboard and the mouse.
    #[default]
    Keys,
    /// A game pad.
    Pad,
}

impl InputDevice {
    /// The record flags of the device's records: a keyboard's [`KEYBOARD_FLAGS`]; a game pad's
    /// with [`GAMEPAD_FLAG_BIT`] too, as the client's record builder sets it for a pad
    /// (Observed in the client code; no retail capture of a pad player was checked: Unknown
    /// whether its other bits differ).
    pub const fn record_flags(self) -> u64 {
        match self {
            Self::Keys => KEYBOARD_FLAGS,
            Self::Pad => KEYBOARD_FLAGS | 1 << GAMEPAD_FLAG_BIT,
        }
    }
}

/// When a key's inputs come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyPhase {
    /// The record in which the key goes down.
    Press,
    /// Each later record in which it stays down.
    Hold,
    /// The first record without it.
    Release,
}

/// The inputs of one key of one device, by phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySets {
    /// The record of its press.
    pub press: &'static [u32],
    /// Each later record while it is down.
    pub hold: &'static [u32],
    /// The record of its release.
    pub release: &'static [u32],
}

impl KeySets {
    /// The inputs of `phase`.
    pub const fn phase(self, phase: KeyPhase) -> &'static [u32] {
        match phase {
            KeyPhase::Press => self.press,
            KeyPhase::Hold => self.hold,
            KeyPhase::Release => self.release,
        }
    }
}

/// The attack key, `mouse1` (`attack_primary`, `attack_shoot`, `fishing_primary`, `ui_click`,
/// ... on its press; `attack_primary_hold`, `aim_shoot_hold`, `fishing_primary_hold` held;
/// `attack_primary_release`, ... let go). Observed: the press set in 999 of 999 keyboard
/// presses, the release set in 999 of 999; the hold set is the profile's: of 10,356 held
/// records `fishing_primary_hold` was in all, `aim_shoot_hold` and `aim_shoot_depressed` in
/// 9,446, `attack_primary_hold` in 8,046 (the client clears it while some lists run: life
/// staff, live 2026-12-03).
pub const ATTACK_KEYS: KeySets = KeySets {
    press: &[59, 168, 221, 359, 408, 442, ATTACK_PRESS_INPUT],
    hold: &[191, 315, 359, 536],
    release: &[59, 159, 567, 590],
};
/// The attack key of a pad, the right trigger (`az_triggerr_btn`; `attack_primary_pad`,
/// `attack_alternate`, `mount_dash`, ... on its press). Observed: the press set in 33 of 33 pad
/// presses, the hold set in 381 of 391 held records (`flycam_moveup`, `attack_alternate_hold`,
/// `mount_dash_depressed` and `fishing_primary_hold` in all), the release set in 33 of 33. The
/// press holds no `musicnote_chord_1` (input 168), which a keyboard's press holds.
pub const PAD_ATTACK_KEYS: KeySets = KeySets {
    press: &[
        11,
        169,
        192,
        221,
        268,
        359,
        363,
        370,
        408,
        491,
        544,
        547,
        ATTACK_PRESS_INPUT,
    ],
    hold: &[3, 169, 191, 315, 359, 504, 536, 544],
    release: &[159, 341, 567, 590],
};
/// `attack_primary`, the input of the attack key's press on both devices: in the press set of
/// each ([`ATTACK_KEYS`], [`PAD_ATTACK_KEYS`]) and in no hold or release set, so a record holds
/// it only in the press of the key (Observed: 999 of 999 keyboard presses, 33 of 33 pad
/// presses). No block press sets it ([`BLOCK_KEYS`], [`PAD_BLOCK_KEYS`]). The action lists
/// read it by this name. A keyboard's press also holds `musicnote_chord_1` (168), a pad's not.
pub const ATTACK_PRESS_INPUT: u32 = 555;
/// `attack_primary_virtual`: the client adds it to the record of an attack press of either
/// device that holds no block ([`BLOCK_KEYS`]). Observed: in 928 of the 932 keyboard presses
/// without block and in 4 of the 67 with block held; in 33 of the 33 pad presses (none with
/// block).
pub const ATTACK_PRESS_VIRTUAL: u32 = 203;
/// The block key, `mouse2` (`block`, `block_depressed`, `aim_draw`, ... on its press; the
/// virtuals `aim_draw_press_virtual`, `aim_draw_active_virtual`, `aim_draw_release_virtual`,
/// `block_active_virtual`, `block_press_virtual` with it; held: `block_depressed`, `aim_draw`,
/// `mount_stop` with `mount_stop_virtual`, and the two active virtuals; let go: `aim_draw_release`,
/// ...). Observed: the press set in 38 of 38 presses, the release set in 38 of 38; of 5,286 held
/// records all held the hold set but the active virtuals 135 and 307, which 5,093 held (the
/// client clears them while an ability runs, play-20261204 records 6870 to 6873).
pub const BLOCK_KEYS: KeySets = KeySets {
    press: &[
        68, 126, 135, 199, 214, 263, 286, 307, 376, 466, 471, 484, 490, 491,
    ],
    hold: &[126, 135, 307, 466, 468, 490, 586],
    release: &[183, 202, 562],
};
/// The block key of a pad, the left trigger (`az_triggerl_btn`; `block`, `musicnote_chord_1`,
/// `ui_debugKey`, ... and the block virtuals on its press). Observed: one pad press (the press
/// set), its 53 held records (the hold set) and its release (the release set).
pub const PAD_BLOCK_KEYS: KeySets = KeySets {
    press: &[
        68, 99, 126, 135, 168, 174, 214, 244, 263, 286, 307, 466, 484, 548, 551, 572, 584,
    ],
    hold: &[126, 135, 307, 466, 468, 586],
    release: &[548, 562],
};
/// `block_depressed`, the input the block key holds from its press to its release on both
/// devices: in the press and hold sets of [`BLOCK_KEYS`] and [`PAD_BLOCK_KEYS`] and in no
/// release set. The client's profile (`libs/config/defaultprofile.xml`) binds it apart from
/// `aim_draw` ([`AIM_HELD_INPUT`]), on the same key by default (`mouse2`, the pad's left
/// trigger), so a player who rebinds block moves it alone. Observed: a player who rebound block
/// and not aim could not block while the server read `aim_draw` as the block (report
/// 2026-12-15). The action lists read the block by this name too.
pub const BLOCK_HELD_INPUT: u32 = 466;
/// `aim_draw`, the input the aim key holds from its press to its release on both devices: in
/// the press and hold sets of [`BLOCK_KEYS`] and [`PAD_BLOCK_KEYS`] (the default binds put aim
/// and block on one key) and in no release set. A weapon that aims (a bow, a gun) draws by it.
pub const AIM_HELD_INPUT: u32 = 126;
/// The jump key, `space` (`jump`, `sprint`, `mount_jump`, `shift_mod`, ... on its press;
/// `jump_hold`, `sprint_hold`, `sprint_held_delay` held, from the second record). Observed: the
/// press set in 12 of 12 keyboard presses, the hold set in 104 of 104 held records, the release
/// set in 12 of 12.
pub const JUMP_KEYS: KeySets = KeySets {
    press: &[32, 54, 184, 255, 352, 391, 405, 420, 462, 502, 554, 556],
    hold: &[54, 73, 102, 352, 411],
    release: &[32],
};
/// The jump key of a pad, `az_a`. Observed: the press set in 28 of 28 pad presses, the hold set
/// in 84 of 84 held records, the release set in 28 of 28.
pub const PAD_JUMP_KEYS: KeySets = KeySets {
    press: &[32, 53, 95, 123, 127, 187, 285, 391, 456, 502, 556],
    hold: &[73, 411, 430],
    release: &[32, 170],
};
/// The dodge key, `lshift` (`dodge`, `dodge_depressed`, `mount_dash`, ...). Observed: the press
/// set in 43 of 43 keyboard presses, the hold set in 364 of 364 held records, the release set
/// in 43 of 43.
pub const DODGE_KEYS: KeySets = KeySets {
    press: &[24, 67, 322, 541, 547],
    hold: &[67, 504],
    release: &[24, 131],
};
/// The dodge key of a pad, `az_b` (`dodge`, `ui_cancel`, `mount_dismount`, ...). Observed: the
/// press set in 8 of 8 pad presses, the hold set in 23 of 23 held records, the release set in 8
/// of 8.
pub const PAD_DODGE_KEYS: KeySets = KeySets {
    press: &[42, 67, 76, 152, 173, 239, 320, 322, 340, 376, 377, 528, 566],
    hold: &[67],
    release: &[587],
};
/// The forward key, `w` (`moveforward`, `move_forward`, `moveforward_onpress`, ...), with the
/// virtual `ForwardNav` (input 14) on its press and while it is held. Observed: the press set in
/// 367 of 367 presses, the hold set in 14,356 of 14,356 held records, the release set
/// (`move_forward`) in 345 of 367 releases.
pub const FORWARD_KEYS: KeySets = KeySets {
    press: &[14, 43, 133, 416, 434, 542],
    hold: &[14, 43, 416, 542],
    release: &[43],
};
/// The back key, `s`. Observed: the press set in 200 of 200 presses, the hold set in 4,881 of
/// 4,881 held records, the release set (`move_backward`) in 184 of 200 releases.
pub const BACK_KEYS: KeySets = KeySets {
    press: &[4, 187, 250, 327, 389],
    hold: &[250, 327, 389],
    release: &[389],
};
/// The left key, `a`. Observed: the press set in 264 of 264 presses, the hold set in 3,994 of
/// 3,994 held records, the release set (`move_left`) in 248 of 264 releases.
pub const LEFT_KEYS: KeySets = KeySets {
    press: &[96, 113, 215, 248, 288, 482],
    hold: &[215, 248, 288],
    release: &[248],
};
/// The right key, `d`. Observed: the press set in 322 of 322 presses, the hold set in 4,835 of
/// 4,835 held records, the release set (`move_right`) in 307 of 322 releases.
pub const RIGHT_KEYS: KeySets = KeySets {
    press: &[109, 173, 257, 390, 540, 568],
    hold: &[257, 540, 568],
    release: &[257],
};
/// The walk key, `lctrl` (`walk`, `ui_lctrl`, ...). Observed: one press, its 5 held records and
/// its release, each with its set.
pub const WALK_KEYS: KeySets = KeySets {
    press: &[1, 57, 313, 455, 546],
    hold: &[313, 430, 546],
    release: &[1, 57, 455, 546],
};
/// The first ability key, `q` (`ability1`, `attack_special`, ... and the virtuals
/// `Ability1_Virtual`, `Q_Ability_Virtual` on its press). Observed: the press set in 79 of 79
/// presses, the hold set in 286 of 286 held records; the release set is the profile's, in 65
/// of 79 releases.
pub const ABILITY_1_KEYS: KeySets = KeySets {
    press: &[16, 38, 99, 402, 432, 459, 479, 573],
    hold: &[38, 39, 266],
    release: &[38, 104, 211, 264, 537],
};
/// The second ability key, `r` (with the virtuals `R_Ability_Virtual`, `Ability2_Virtual`).
/// Observed: the press set in 47 of 47 presses, the hold set in 193 of 193 held records, the
/// release set in 47 of 47.
pub const ABILITY_2_KEYS: KeySets = KeySets {
    press: &[115, 180, 188, 228, 324, 378, 381, 566, 571],
    hold: &[282, 332],
    release: &[167, 196],
};
/// The third ability key, `f` (with the virtuals `attack_blockbreaker_virtual`,
/// `Ability3_Virtual`). Observed: the press set in 59 of 59 presses, the hold set in 254 of 254
/// held records, the release set in 58 of 59.
pub const ABILITY_3_KEYS: KeySets = KeySets {
    press: &[28, 139, 285, 287, 386, 500, 523],
    hold: &[86, 207],
    release: &[172, 258],
};
/// The first weapon key, `1` (`quickslot-weapon1`, `dialogueOption1`, `mode_follow` and the
/// virtual `Use_MainHandSlot_1`). Observed: the press set in 22 of 22 presses.
pub const WEAPON_1_KEYS: KeySets = KeySets {
    press: &[9, 40, 150, 456],
    hold: &[],
    release: &[],
};
/// The second weapon key, `2` (with the virtual `Use_MainHandSlot_2`). Observed: the press set
/// in 27 of 27 presses.
pub const WEAPON_2_KEYS: KeySets = KeySets {
    press: &[205, 306, 355, 559],
    hold: &[],
    release: &[],
};
/// The weapon swap of a pad, a short press of `az_y`: the press sets its own actions, the
/// release `quickslot-weaponSwap` (`releaseTriggerThreshold`) with the virtual `swap_weapon`.
/// Observed: one pad swap (runner1-b records 2556 to 2559), each phase with its set. The
/// keyboard has no default binding for it (`quickslot-weaponSwap` binds no key).
pub const PAD_SWAP_WEAPON_KEYS: KeySets = KeySets {
    press: &[
        28, 87, 137, 188, 233, 265, 294, 324, 338, 368, 372, 374, 433, 434, 441, 488,
    ],
    hold: &[],
    release: &[85, 124, 217, 218, 563],
};
/// The sheathe key, `tilde` (`sheathe`; `sheathe_hold` held). Observed: the press set in 18 of
/// 18 presses and the hold set in the record after each.
pub const SHEATHE_KEYS: KeySets = KeySets {
    press: &[428],
    hold: &[560],
    release: &[],
};
/// The crouch key, `c` (`crouch_toggle`, ... and the virtual `crouch_toggle_virtual`).
/// Observed: the press set in 4 of 4 presses (`movedown`, which the profile binds too, in 2) and
/// the hold set in the record after each; the release set is the profile's.
pub const CROUCH_KEYS: KeySets = KeySets {
    press: &[56, 119, 157, 238, 277, 543],
    hold: &[157],
    release: &[157, 238],
};
/// The crouch of a pad: `crouch_toggle_pad` with the virtual `crouch_toggle_virtual`, on the
/// release of a short click of the left stick with the left shoulder held (the profile's
/// `shiftModifier1`). Observed: live 2026-11-20, each of 5 pad crouch presses held both; the
/// other inputs of the pad's record are Unknown (no live pad crouch with input words).
pub const PAD_CROUCH_KEYS: KeySets = KeySets {
    press: &[298, 543],
    hold: &[],
    release: &[],
};
/// The prone key, `z` (`prone_toggle`, ... and the virtual `prone_toggle_virtual`). Observed:
/// the press set in 6 of 6 presses and the hold set in the record after each; the release set
/// is the profile's.
pub const PRONE_KEYS: KeySets = KeySets {
    press: &[182, 251, 331, 433, 467],
    hold: &[467],
    release: &[467],
};
/// The prone of a pad: `prone_toggle_pad` with the virtual `prone_toggle_virtual`, on a hold of
/// the left stick's click with the left shoulder held. Observed: live 2026-11-20, one pad prone
/// press held both; its other inputs are Unknown.
pub const PAD_PRONE_KEYS: KeySets = KeySets {
    press: &[251, 521],
    hold: &[],
    release: &[],
};
/// The summon mount key, `x` (`mount_summon`, `mount_dismount`, `mount_cancel_summon`, ...).
/// The profile's set; Observed: in the 20 retail mount ledgers each summon press set
/// `mount_summon` in one record.
pub const SUMMON_MOUNT_KEYS: KeySets = KeySets {
    press: &[26, 42, 129, 445, 528],
    hold: &[],
    release: &[],
};
/// The summon mount key of a pad, a short press of `az_dpad_right`: `mount_summon` comes on the
/// release (`releaseTriggerThreshold="short"`). The profile's sets; no live pad summon was
/// recorded (Unknown beyond the profile).
pub const PAD_SUMMON_MOUNT_KEYS: KeySets = KeySets {
    press: &[34, 58, 92, 106, 200, 253, 422, 427, 464, 487],
    hold: &[6, 74, 84, 365, 464],
    release: &[26, 385, 464, 532],
};
/// The fishing key, `f3` (`fishing_activate` only). The profile's set; Observed (fishing study,
/// run 15): each press set it in one record with no other key. The pad binds
/// `fishing_activate` to `az_dpad_up` with `onPress="0"` and no other phase: how a pad player
/// starts fishing is Unknown, so a pad presses this key ([`ClientKey::sets`]).
pub const FISHING_KEYS: KeySets = KeySets {
    press: &[305],
    hold: &[],
    release: &[],
};
/// The quick slot keys `3` to `6`: each `quickslot-consumable-N`, `dialogueOption`, a hotspot or
/// mode action, and the virtual `Use_Quickslot_N` ([`crate::QUICK_SLOT_KEYS`]). Observed for
/// the third: the retail mount food press of `9401_tutorialfood` (67.12 s) set the four inputs
/// of its set; the other three are the profile's sets with their virtual (Inferred alike).
pub const QUICK_SLOT_KEY_SETS: [KeySets; 4] = [
    KeySets {
        press: &[87, 404, 418, 435],
        hold: &[],
        release: &[],
    },
    KeySets {
        press: &[100, 117, 399, 427],
        hold: &[],
        release: &[],
    },
    KeySets {
        press: &[140, 194, 453, 515],
        hold: &[],
        release: &[],
    },
    KeySets {
        press: &[145, 201, 460, 513],
        hold: &[],
        release: &[],
    },
];

/// A key whose sets the bots and the tests press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientKey {
    /// [`ATTACK_KEYS`], [`PAD_ATTACK_KEYS`].
    Attack,
    /// [`BLOCK_KEYS`], [`PAD_BLOCK_KEYS`].
    Block,
    /// [`JUMP_KEYS`], [`PAD_JUMP_KEYS`].
    Jump,
    /// [`DODGE_KEYS`], [`PAD_DODGE_KEYS`].
    Dodge,
    /// [`FORWARD_KEYS`].
    Forward,
    /// [`BACK_KEYS`].
    Back,
    /// [`LEFT_KEYS`].
    Left,
    /// [`RIGHT_KEYS`].
    Right,
    /// [`WALK_KEYS`].
    Walk,
    /// [`ABILITY_1_KEYS`].
    Ability1,
    /// [`ABILITY_2_KEYS`].
    Ability2,
    /// [`ABILITY_3_KEYS`].
    Ability3,
    /// [`WEAPON_1_KEYS`].
    Weapon1,
    /// [`WEAPON_2_KEYS`].
    Weapon2,
    /// [`PAD_SWAP_WEAPON_KEYS`].
    SwapWeapon,
    /// [`SHEATHE_KEYS`].
    Sheathe,
    /// [`CROUCH_KEYS`], [`PAD_CROUCH_KEYS`].
    Crouch,
    /// [`PRONE_KEYS`], [`PAD_PRONE_KEYS`].
    Prone,
    /// [`SUMMON_MOUNT_KEYS`], [`PAD_SUMMON_MOUNT_KEYS`].
    SummonMount,
    /// [`FISHING_KEYS`].
    Fishing,
    /// [`QUICK_SLOT_KEY_SETS`]`[0]`.
    QuickSlot1,
    /// [`QUICK_SLOT_KEY_SETS`]`[1]`.
    QuickSlot2,
    /// [`QUICK_SLOT_KEY_SETS`]`[2]`.
    QuickSlot3,
    /// [`QUICK_SLOT_KEY_SETS`]`[3]`.
    QuickSlot4,
}

impl ClientKey {
    /// The sets of the key on `device`. A key the device does not bind is pressed on the device
    /// that does: a pad player presses the keyboard's move, walk, ability, weapon, sheathe,
    /// fishing and quick slot keys (a pad moves by its stick, [`stick_inputs`]; the pad's own
    /// bindings of the abilities, the sheathe and the quick slots are shoulder and button
    /// combinations with hold and release thresholds, not recorded live: Unknown), and a
    /// keyboard player the pad's weapon swap.
    pub const fn sets(self, device: InputDevice) -> KeySets {
        match (self, device) {
            (Self::Attack, InputDevice::Keys) => ATTACK_KEYS,
            (Self::Attack, InputDevice::Pad) => PAD_ATTACK_KEYS,
            (Self::Block, InputDevice::Keys) => BLOCK_KEYS,
            (Self::Block, InputDevice::Pad) => PAD_BLOCK_KEYS,
            (Self::Jump, InputDevice::Keys) => JUMP_KEYS,
            (Self::Jump, InputDevice::Pad) => PAD_JUMP_KEYS,
            (Self::Dodge, InputDevice::Keys) => DODGE_KEYS,
            (Self::Dodge, InputDevice::Pad) => PAD_DODGE_KEYS,
            (Self::Forward, _) => FORWARD_KEYS,
            (Self::Back, _) => BACK_KEYS,
            (Self::Left, _) => LEFT_KEYS,
            (Self::Right, _) => RIGHT_KEYS,
            (Self::Walk, _) => WALK_KEYS,
            (Self::Ability1, _) => ABILITY_1_KEYS,
            (Self::Ability2, _) => ABILITY_2_KEYS,
            (Self::Ability3, _) => ABILITY_3_KEYS,
            (Self::Weapon1, _) => WEAPON_1_KEYS,
            (Self::Weapon2, _) => WEAPON_2_KEYS,
            (Self::SwapWeapon, _) => PAD_SWAP_WEAPON_KEYS,
            (Self::Sheathe, _) => SHEATHE_KEYS,
            (Self::Crouch, InputDevice::Keys) => CROUCH_KEYS,
            (Self::Crouch, InputDevice::Pad) => PAD_CROUCH_KEYS,
            (Self::Prone, InputDevice::Keys) => PRONE_KEYS,
            (Self::Prone, InputDevice::Pad) => PAD_PRONE_KEYS,
            (Self::SummonMount, InputDevice::Keys) => SUMMON_MOUNT_KEYS,
            (Self::SummonMount, InputDevice::Pad) => PAD_SUMMON_MOUNT_KEYS,
            (Self::Fishing, _) => FISHING_KEYS,
            (Self::QuickSlot1, _) => QUICK_SLOT_KEY_SETS[0],
            (Self::QuickSlot2, _) => QUICK_SLOT_KEY_SETS[1],
            (Self::QuickSlot3, _) => QUICK_SLOT_KEY_SETS[2],
            (Self::QuickSlot4, _) => QUICK_SLOT_KEY_SETS[3],
        }
    }
}

/// The inputs of a record with no activity: `Stop_Crafting`, `Stop_Committed_Interaction`,
/// `Test_AlwaysTrue`, `Stop_Gathering`. Observed: in 19,255 of the 19,263 live records with
/// action slots (the 8 without were the first 4 records of each session, with no action slots).
pub const AT_REST: [u32; 4] = [475, 497, 506, 569];
/// The inputs of a record of an interaction: `Start_Committed_Interaction` instead of its stop.
/// Observed (helper G's `gather-inputs`, retail ledgers): the first record of each of 10 gathers
/// (Amrine Excavation) and the records of each station use (two town crafting ledgers,
/// 2026-10-05 and 2026-10-08) and of each talk while the client sent the interaction.
pub const INTERACTION_INPUTS: [u32; 4] = [21, 475, 506, 569];
/// The inputs of each later record of a gather: `Start_Gathering` instead of its stop.
/// Observed: 10 of 10 gathers (Amrine Excavation).
pub const GATHERING_INPUTS: [u32; 4] = [20, 21, 475, 506];
/// The inputs of a record while a station crafts: `Start_Crafting` instead of its stop.
/// Observed: each run of `Start_Crafting` in the station uses of the two town crafting ledgers.
pub const CRAFTING_INPUTS: [u32; 4] = [2, 21, 506, 569];
/// The records of one run of [`CRAFTING_INPUTS`] after a craft starts. Observed: each run in
/// the two town crafting ledgers lasted 22 records (for example records 5206 to 5227 of the
/// 2026-10-05 ledger).
pub const CRAFT_RECORDS: u32 = 22;

/// What a client does besides its keys, which sets the inputs every record holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ClientActivity {
    /// Nothing: [`AT_REST`].
    #[default]
    Idle,
    /// An interaction (a talk, a use, a station open, a gather's first record):
    /// [`INTERACTION_INPUTS`].
    Interaction,
    /// A gather after its first record: [`GATHERING_INPUTS`].
    Gathering,
    /// A station crafts: [`CRAFTING_INPUTS`].
    Crafting,
}

impl ClientActivity {
    /// The inputs every record of the activity holds.
    pub const fn inputs(self) -> [u32; 4] {
        match self {
            Self::Idle => AT_REST,
            Self::Interaction => INTERACTION_INPUTS,
            Self::Gathering => GATHERING_INPUTS,
            Self::Crafting => CRAFTING_INPUTS,
        }
    }
}

/// The inputs of a pad record whose left stick is off its rest: `move_character_start`,
/// `walk_mount_description`, `ui_binding_movement`, `navigateMap`. Observed: in each of the
/// 1,729 records of runner1-b with a stick byte off its rest (and in 31 with both at rest, whose
/// tilt the byte rounds away).
pub const STICK_TILT_INPUTS: [u32; 4] = [30, 41, 425, 581];
/// The inputs of a stick tilt along its forward axis: `ui_virtual_cursor_movey`,
/// `flycam_movey`. Observed: in each runner1-b record with a forward byte off its rest.
pub const STICK_FORWARD_AXIS_INPUTS: [u32; 2] = [8, 526];
/// The inputs of a stick tilt along its right axis: `ui_virtual_cursor_movex`, `flycam_movex`.
/// Observed: in each runner1-b record with a right byte off its rest.
pub const STICK_RIGHT_AXIS_INPUTS: [u32; 2] = [247, 343];
/// The input of a stick tilt forward, back, right and left: `debug_moveforward`,
/// `debug_moveback`, `debug_moveright`, `debug_moveleft` (the profile's `az_thumbl_up`, ...).
/// Observed: each in every runner1-b record whose byte of that axis lies on its side of the
/// rest. The stick sets no `moveforward`, `ForwardNav` or other move key input.
pub const STICK_DIRECTION_INPUTS: [u32; 4] = [542, 250, 568, 215];

/// The inputs of a pad record with the left stick at `axes` (right, forward; -1 to 1): none at
/// rest; else [`STICK_TILT_INPUTS`], each axis off zero its [`STICK_RIGHT_AXIS_INPUTS`] or
/// [`STICK_FORWARD_AXIS_INPUTS`] and its side's [`STICK_DIRECTION_INPUTS`].
pub fn stick_inputs([right, forward]: [f32; 2]) -> Vec<u32> {
    let [ahead, behind, to_right, to_left] = STICK_DIRECTION_INPUTS;
    let mut inputs = Vec::new();
    if right == 0.0 && forward == 0.0 {
        return inputs;
    }
    inputs.extend(STICK_TILT_INPUTS);
    if forward != 0.0 {
        inputs.extend(STICK_FORWARD_AXIS_INPUTS);
        inputs.push(if forward > 0.0 { ahead } else { behind });
    }
    if right != 0.0 {
        inputs.extend(STICK_RIGHT_AXIS_INPUTS);
        inputs.push(if right > 0.0 { to_right } else { to_left });
    }
    inputs
}

/// What a client's controls hold in one record: its device, the keys down, the left stick and
/// its activity.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClientControls {
    /// The device.
    pub device: InputDevice,
    /// The keys down in the record.
    pub keys: Vec<ClientKey>,
    /// The left stick (right, forward; -1 to 1); `None` at rest.
    pub stick: Option<[f32; 2]>,
    /// The activity.
    pub activity: ClientActivity,
    /// Inputs written as one retail record held them, besides the keys, the stick and the
    /// activity (numbers of the client's input list, for example 107 `rotate_yaw_mouse` while
    /// the mouse turns the view).
    pub recorded: Vec<u32>,
    /// Inputs left out as one retail record left them out, though the keys, the stick or the
    /// activity give them (for example the at-rest inputs in the records after a respawn).
    pub left_out: Vec<u32>,
}

impl ClientControls {
    /// No key down on `device`, the stick at rest, no activity.
    pub fn new(device: InputDevice) -> Self {
        Self {
            device,
            ..Self::default()
        }
    }

    /// The same controls with `keys` down.
    #[must_use]
    pub fn with_keys(mut self, keys: &[ClientKey]) -> Self {
        self.keys = keys.to_vec();
        self
    }

    /// The same controls with the left stick at `axes`.
    #[must_use]
    pub const fn with_stick(mut self, axes: [f32; 2]) -> Self {
        self.stick = Some(axes);
        self
    }

    /// The same controls in `activity`.
    #[must_use]
    pub const fn with_activity(mut self, activity: ClientActivity) -> Self {
        self.activity = activity;
        self
    }

    /// The same controls with the inputs `recorded` written besides the keys.
    #[must_use]
    pub fn with_recorded(mut self, recorded: &[u32]) -> Self {
        self.recorded = recorded.to_vec();
        self
    }

    /// The same controls with the inputs `left_out` left out of the record.
    #[must_use]
    pub fn with_left_out(mut self, left_out: &[u32]) -> Self {
        self.left_out = left_out.to_vec();
        self
    }

    /// Whether `key` goes down in this record after `before`.
    pub fn presses(&self, key: ClientKey, before: &Self) -> bool {
        self.keys.contains(&key) && !before.keys.contains(&key)
    }

    /// The action slots the client writes for this record after the record `before`: the
    /// activity's inputs; each key down here its press set (down in `before` too: its hold
    /// set) and [`ATTACK_PRESS_VIRTUAL`] with an attack press without block; each key down in
    /// `before` only its release set (of `before`'s device); the stick's bytes and inputs; the
    /// recorded inputs; then the left-out inputs turned off.
    pub fn slots_after(&self, before: &Self) -> InputSlots {
        let mut slots = InputSlots::no_action();
        let mut set = |inputs: &[u32]| inputs.iter().for_each(|&input| slots.set_input(input));
        set(&self.activity.inputs());
        set(&self.recorded);
        for &key in &self.keys {
            let phase = if before.keys.contains(&key) {
                KeyPhase::Hold
            } else {
                KeyPhase::Press
            };
            set(key.sets(self.device).phase(phase));
            if key == ClientKey::Attack
                && phase == KeyPhase::Press
                && !self.keys.contains(&ClientKey::Block)
            {
                set(&[ATTACK_PRESS_VIRTUAL]);
            }
        }
        for key in before.keys.iter().filter(|key| !self.keys.contains(key)) {
            set(key.sets(before.device).release);
        }
        if let Some(axes) = self.stick {
            set(&stick_inputs(axes));
            slots.set_left_stick(axes);
        }
        for &input in &self.left_out {
            slots.clear_input(input);
        }
        slots
    }

    /// The action slots of a record that holds the same as the record before it: each key's
    /// hold set (a key held on, a still player).
    pub fn steady_slots(&self) -> InputSlots {
        self.slots_after(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InputRecord;

    /// The inputs a record of `slots` holds, in order.
    fn inputs_of(slots: InputSlots) -> Vec<u32> {
        let bits = u32::try_from(slots.values.len()).expect("values") * u64::BITS;
        let record = InputRecord {
            slots,
            ..InputRecord::default()
        };
        (0..bits)
            .filter(|number| record.input_on(*number))
            .collect()
    }

    /// `inputs` in order without repeats.
    fn sorted(inputs: impl IntoIterator<Item = u32>) -> Vec<u32> {
        let mut inputs: Vec<u32> = inputs.into_iter().collect();
        inputs.sort_unstable();
        inputs.dedup();
        inputs
    }

    #[test]
    fn a_held_key_sends_its_press_then_its_hold_then_its_release() {
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let rest = ClientControls::new(device);
            let jumping = rest.clone().with_keys(&[ClientKey::Jump]);
            let sets = ClientKey::Jump.sets(device);
            let phases = [
                (jumping.slots_after(&rest), sets.press),
                (jumping.slots_after(&jumping), sets.hold),
                (rest.slots_after(&jumping), sets.release),
            ];
            for (slots, set) in phases {
                assert_eq!(
                    inputs_of(slots),
                    sorted(AT_REST.into_iter().chain(set.iter().copied())),
                    "{device:?}"
                );
            }
            assert_eq!(
                inputs_of(rest.steady_slots()),
                AT_REST,
                "{device:?} at rest"
            );
        }
    }

    #[test]
    fn an_attack_press_has_its_virtual_only_without_block() {
        let rest = ClientControls::new(InputDevice::Keys);
        let attack = rest.clone().with_keys(&[ClientKey::Attack]);
        let blocking = rest.clone().with_keys(&[ClientKey::Block]);
        let attack_in_block = rest
            .clone()
            .with_keys(&[ClientKey::Block, ClientKey::Attack]);
        assert!(inputs_of(attack.slots_after(&rest)).contains(&ATTACK_PRESS_VIRTUAL));
        let in_block = inputs_of(attack_in_block.slots_after(&blocking));
        assert!(!in_block.contains(&ATTACK_PRESS_VIRTUAL));
        assert!(
            ATTACK_KEYS
                .press
                .iter()
                .all(|input| in_block.contains(input))
        );
        assert!(
            !inputs_of(attack.steady_slots()).contains(&ATTACK_PRESS_VIRTUAL),
            "a held attack"
        );
    }

    #[test]
    fn recorded_inputs_are_written_besides_the_keys() {
        /// The client's inputs 107 `rotate_yaw_mouse` and 171 `rotate_pitch_mouse`.
        const TURNING: [u32; 2] = [107, 171];
        let rest = ClientControls::new(InputDevice::Keys);
        let turning = rest.clone().with_recorded(&TURNING);
        assert_eq!(
            inputs_of(turning.slots_after(&rest)),
            sorted(AT_REST.into_iter().chain(TURNING))
        );
        assert_eq!(
            inputs_of(rest.slots_after(&turning)),
            AT_REST,
            "no release set"
        );
    }

    #[test]
    fn left_out_inputs_are_turned_off_after_the_others() {
        let after_respawn = ClientControls::new(InputDevice::Keys).with_left_out(&AT_REST);
        assert!(inputs_of(after_respawn.steady_slots()).is_empty());
    }

    #[test]
    fn an_activity_replaces_the_at_rest_inputs() {
        for (activity, set) in [
            (ClientActivity::Idle, AT_REST),
            (ClientActivity::Interaction, INTERACTION_INPUTS),
            (ClientActivity::Gathering, GATHERING_INPUTS),
            (ClientActivity::Crafting, CRAFTING_INPUTS),
        ] {
            let controls = ClientControls::new(InputDevice::Keys).with_activity(activity);
            assert_eq!(inputs_of(controls.steady_slots()), set, "{activity:?}");
        }
    }

    #[test]
    fn a_stick_sets_its_bytes_and_the_inputs_of_its_axes() {
        const FORWARD: [f32; 2] = [0.0, 1.0];
        const BACK_LEFT: [f32; 2] = [-0.5, -0.5];
        let [ahead, behind, _, to_left] = STICK_DIRECTION_INPUTS;
        let forward = ClientControls::new(InputDevice::Pad).with_stick(FORWARD);
        let inputs = inputs_of(forward.steady_slots());
        let expected = sorted(
            AT_REST
                .into_iter()
                .chain(STICK_TILT_INPUTS)
                .chain(STICK_FORWARD_AXIS_INPUTS)
                .chain([ahead]),
        );
        assert_eq!(inputs, expected);
        let record = InputRecord {
            slots: forward.steady_slots(),
            ..InputRecord::default()
        };
        assert_eq!(record.left_stick().map(|[right, _]| right), Some(0.0));
        let back_left = sorted(stick_inputs(BACK_LEFT));
        assert_eq!(
            back_left,
            sorted(
                STICK_TILT_INPUTS
                    .into_iter()
                    .chain(STICK_FORWARD_AXIS_INPUTS)
                    .chain(STICK_RIGHT_AXIS_INPUTS)
                    .chain([behind, to_left])
            )
        );
        assert!(stick_inputs([0.0; 2]).is_empty());
    }

    /// The attack press input is in the press set of both devices and in no other set of the
    /// attack or the block key: a record holds it only in the press of the attack key.
    #[test]
    fn the_attack_press_input_is_in_the_press_sets_only() {
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let attack = ClientKey::Attack.sets(device);
            let block = ClientKey::Block.sets(device);
            assert!(attack.press.contains(&ATTACK_PRESS_INPUT), "{device:?}");
            let others = [
                attack.hold,
                attack.release,
                block.press,
                block.hold,
                block.release,
            ];
            assert!(
                others.iter().all(|set| !set.contains(&ATTACK_PRESS_INPUT)),
                "{device:?}"
            );
        }
    }

    /// Each reader of the server reads a bit of its key's set: the record of the key's press
    /// (or the record that holds it, or lets it go) reads as the key, on each device that binds
    /// it.
    #[test]
    fn each_readers_bit_is_in_its_keys_set() {
        type Reads = fn(&InputRecord) -> bool;
        let rest = |device| ClientControls::new(device);
        let record = |slots| InputRecord {
            slots,
            ..InputRecord::default()
        };
        let pressed = |device, key| {
            let down = rest(device).with_keys(&[key]);
            record(down.slots_after(&rest(device)))
        };
        let held = |device, key| record(rest(device).with_keys(&[key]).steady_slots());
        let released =
            |device, key| record(rest(device).slots_after(&rest(device).with_keys(&[key])));
        let both = [InputDevice::Keys, InputDevice::Pad];
        let presses: [(ClientKey, &[InputDevice], Reads); 17] = [
            (ClientKey::Block, &both, InputRecord::block_held),
            (ClientKey::Dodge, &both, InputRecord::dodging),
            (ClientKey::Attack, &both, InputRecord::attack_pressed),
            (ClientKey::Jump, &both, |record| record.move_keys().jump),
            (ClientKey::Forward, &both, |record| {
                record.move_keys().forward
            }),
            (ClientKey::Back, &both, |record| record.move_keys().back),
            (ClientKey::Left, &both, |record| record.move_keys().left),
            (ClientKey::Right, &both, |record| record.move_keys().right),
            (ClientKey::Walk, &both, InputRecord::walk_held),
            (
                ClientKey::Fishing,
                &both,
                InputRecord::fishing_toggle_pressed,
            ),
            (ClientKey::Sheathe, &both, InputRecord::sheathe_pressed),
            (ClientKey::Crouch, &both, InputRecord::crouch_toggle_pressed),
            (ClientKey::Prone, &both, InputRecord::prone_toggle_pressed),
            (
                ClientKey::SummonMount,
                &[InputDevice::Keys],
                InputRecord::summon_mount_pressed,
            ),
            (ClientKey::Weapon1, &both, |record| {
                record.weapon_key_pressed() == Some(0)
            }),
            (ClientKey::Weapon2, &both, |record| {
                record.weapon_key_pressed() == Some(1)
            }),
            (ClientKey::Ability1, &both, |record| {
                record.ability_key() == Some(0)
            }),
        ];
        for (key, devices, reads) in presses {
            for &device in devices {
                assert!(reads(&pressed(device, key)), "{key:?} {device:?}");
            }
        }
        for (key, index) in [(ClientKey::Ability2, 1), (ClientKey::Ability3, 2)] {
            assert_eq!(pressed(InputDevice::Keys, key).ability_key(), Some(index));
            assert_eq!(held(InputDevice::Keys, key).ability_key_down(), Some(index));
        }
        let slots = [
            ClientKey::QuickSlot1,
            ClientKey::QuickSlot2,
            ClientKey::QuickSlot3,
            ClientKey::QuickSlot4,
        ];
        for (index, key) in slots.into_iter().enumerate() {
            assert_eq!(
                pressed(InputDevice::Keys, key).quick_slot_key(),
                Some(index)
            );
        }
        for device in both {
            assert!(held(device, ClientKey::Attack).attack_held(), "{device:?}");
            assert!(
                released(device, ClientKey::Attack).attack_released(),
                "{device:?}"
            );
            assert!(held(device, ClientKey::Block).block_held(), "{device:?}");
            assert!(held(device, ClientKey::Block).aim_held(), "{device:?}");
            assert!(held(device, ClientKey::Jump).move_keys().jump, "{device:?}");
        }
        assert!(
            held(InputDevice::Keys, ClientKey::Forward)
                .move_keys()
                .forward
        );
        // The pad's summon and weapon swap come on the release of a short press.
        assert!(released(InputDevice::Pad, ClientKey::SummonMount).summon_mount_pressed());
        assert!(released(InputDevice::Pad, ClientKey::SwapWeapon).weapon_swap_pressed());
    }
}
