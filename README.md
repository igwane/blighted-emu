# Blighted New World emulator

A preservation server emulator for New World: Aeternum. The official servers shut down on 2027-01-31.

- Players use their own legal copy of the final PC client. This project never distributes Amazon game files.
- The emulator runs on standard dedicated servers, with no AWS dependency.
- It is non-commercial.

Design: the architecture spec is kept locally (not in git).
Research: [docs/NEW_WORLD_EMULATOR_RESEARCH.md](docs/NEW_WORLD_EMULATOR_RESEARCH.md)
Progress: [docs/progress.json](docs/progress.json) holds what is done, what is missing, and what comes next. [docs/progress.html](docs/progress.html) shows it: serve `docs/` with a web server (for example `python3 -m http.server -d docs`) and open the page.
Client patch: [docs/client-patch.md](docs/client-patch.md) tells how to make `BlightedNewWorld.exe` (cert bypass) so that the real client can enter the emulator, and how to make it again after a game update.

## Licences

| Part | Licence |
|---|---|
| Server programs and core crates | AGPL-3.0-or-later ([LICENSE](LICENSE)) |
| `launcher` | GPL-3.0-or-later |
| `nw-formats` | MIT OR Apache-2.0 |
| `nw-oodle` | GPL-3.0-or-later |

Each crate states its licence in its `Cargo.toml`. `cargo deny check` enforces the policy in `deny.toml`.

## Requirements

- Rust (the version in `rust-toolchain.toml` is installed automatically by rustup)
- Docker with Compose v2
- Node.js (`just test-web` uses its built-in test runner; no npm packages)
- Python 3 (`scripts/patch-client.py` and its test)
- `cargo install --locked cargo-deny cargo-sweep just`
- Windows builds also need: Visual Studio with the C++ workload (the MSVC toolchain) and
  Strawberry Perl — the vendored OpenSSL build runs `perl ./Configure`, and the Perl bundled
  with Git lacks required modules such as `ExtUtils::MakeMaker`. `nasm` is optional (it enables
  the OpenSSL assembly routines; without it the build uses `no-asm`).
- On Windows, run the commands of this README in Git Bash: `just` and the scripts in `scripts/`
  run under bash. `just test-sim-fast` and `just test-sim-slow` need `flock` and `ionice`, so they
  run on Linux only.

## Quick start

```bash
cp deploy/.env.example deploy/.env
```

Edit `deploy/.env` and set new passwords. Then:

```bash
just check
just infra-up
just infra-test
```

## Start a server

This is the full order to start one world that players can enter. Each step names the section that holds its details. Run every command from the repository folder.

### Set up once

1. Start the databases and the message bus: `just infra-up` (see "Quick start").
2. Make the environment file. Copy `config/servers.env.example` to `local-data/m3-test.env` and set the secrets: `NW_SECRET_SIGNING_KEY` (`openssl rand -hex 32`), and the two database passwords (the `POSTGRES_PASSWORD` of `deploy/.env`). Set `NW_GAME_DIR` to your New World install.
3. Build the content files: `just content`, then `just realm-data <pack.zip>` (see "Content data"). Some tables, and the tutorial's entities, come only from the realm data pack. `just content-status` shows each file and what is missing.
4. Set your domain in `config/edge.toml` and put the certificate of `login.<domain>` and `game.<domain>` where `[tls]` points (see "Login server and launcher"). Run `cargo run -p edge-http -- aws-mirror-certificate` once.
5. Make the gateway's certificate: `cargo run -p rep-gateway -- generate-certificate` (see "World gateway and test client").
6. Check that `world_id` is the same in `config/world-director.toml`, `config/sim.toml`, `config/rep-gateway.toml` and `config/social.toml`, and that it is the `[[world]] id` of `config/edge.toml`. The example files match.
7. Set `game_dir` in `config/social.toml` to your New World install.

### Build and start

Build the servers, then load the environment file into your shell:

```bash
cargo build --release -p edge-http -p world-director -p social -p sim -p rep-gateway
set -a; . local-data/m3-test.env; set +a
```

Apply the database migrations. Do this again after every update:

```bash
target/release/edge-http migrate
```

On Linux, the login server needs the right to use ports 443 and 80. Give it once to every program of the PC:

```bash
echo 'net.ipv4.ip_unprivileged_port_start=80' | sudo tee /etc/sysctl.d/60-blighted-ports.conf && sudo sysctl -p /etc/sysctl.d/60-blighted-ports.conf
```

Or give it to the login server only. Do this again after every build:

```bash
sudo setcap 'cap_net_bind_service=+ep' target/release/edge-http
```

Windows needs neither: it has no such limit on ports.

Start the servers in this order, each in its own terminal (or as its own service) with the environment file loaded:

```bash
target/release/edge-http serve
target/release/world-director
target/release/social
NW_SIM_SIM_ID=sim-1 NW_SIM_METRICS_LISTEN=127.0.0.1:9102 target/release/sim
NW_SIM_SIM_ID=tut-1 NW_SIM_LEVEL=ftue_v2 NW_SIM_METRICS_LISTEN=127.0.0.1:9106 target/release/sim
target/release/rep-gateway serve
```

| Order | Program | What it is | It is ready when |
|---|---|---|---|
| 1 | `edge-http serve` | The login server and the game's web routes | Ports 443 and 80 listen |
| 2 | `world-director` | Puts each player on a sim | Its log says `serving` |
| 3 | `social` | Chat, friends, groups, companies | Its log says `serving`. It reads every character and the game files first, so this can take more than a minute |
| 4 | `sim` (`sim-1`) | The open world | Its log says `serving`, and the director's log says `cells assigned` |
| 5 | `sim` (`tut-1`, level `ftue_v2`) | The tutorial: the ship and the shipwreck | Its log says `serving` |
| 6 | `rep-gateway serve` | The UDP entry point of the world | Its log says `serving UDP` (port 33435) |

Start the gateway last, after the sims have their cells. Let players log in only after `social` serves: a login before that gets no chat and no friends.

The tutorial sim is a part of a normal server. While one runs, the director puts each new character there, and the character goes to the open world when the tutorial ends. Without one, a new character starts in the open world at the next of the director's `start_positions`. The tutorial sim needs the level files of `ftue_v2` in the content folder: `collision.bin` and `water.bin`, and `entities.json` from the realm data pack.

Each more open-world sim needs its own `NW_SIM_SIM_ID` and `NW_SIM_METRICS_LISTEN` (see "World simulation"). Expeditions, raids and trials need instance sims: remove the `#` marks of `[instances.launch]` in `config/world-director.toml`, and the director starts and stops them itself. Voice chat needs `voice-server` and the `[voice]` section of `config/social.toml`; without them the game keeps its voice chat off.

To stop a server, press Ctrl-C or send it SIGTERM. A sim saves its players before it ends.

### Play

Players use the launcher (see "Login server and launcher" and [docs/launcher.md](docs/launcher.md)). It starts the patched game executable (see [docs/client-patch.md](docs/client-patch.md)).

## Commands

| Command | What it does |
|---|---|
| `just check` | Game-data guard, format, lint, test, dependency policy, script tests, web tests |
| `just test-scripts` | Tests of the shell and Python scripts in `scripts/` (tests needing Linux-only tools skip on other platforms) |
| `just test-web` | Tests of the admin page code (`bins/blighted-admin/web/*.test.mjs`) |
| `just size` | Prints the build folder size; fails above 10 GiB |
| `just clean-old` | Deletes build files older than 7 days |
| `just infra-up` / `just infra-down` | Starts / stops PostgreSQL, Valkey, NATS, Prometheus, Grafana |
| `just infra-test` | Infrastructure smoke test |
| `just test-infra` | Tests that need PostgreSQL, Valkey and NATS, with the login, gateway and world walk (run `just infra-up` first) |
| `just test-local` | Tests that read your New World install (`NW_GAME_DIR`) |
| `just codegen` | Regenerates the table structs in `crates/nw-content/src/generated` |
| `just content` | Builds every content file into `local-data/content/<build>/` in order and keeps the fresh ones (`--rebuild` builds all again; see "Content data") |
| `just content-status` | Prints every content file with its topic, source, state and build time |
| `just content-migrate` | Moves an old flat `local-data/content/` folder into the layout (`--dry-run` prints the moves only) |
| `just bundle` | Builds the retail content bundle into `local-data/content/<build>/retail/` |
| `just world` | Builds one retail world file per level into `local-data/content/<build>/retail/levels/` (run `just bundle` first) |
| `just design` | Merges the design files of `content/` over the retail files into `local-data/content/<build>/` (run `just bundle` and `just world` first) |
| `just check-design` | Checks the design files against the retail files; writes nothing |
| `just collision` | Builds the collision files of the tutorial, the open world, the 12 expeditions and the 13 trial and raid levels into `local-data/content/<build>/levels/` |
| `just realm-data <pack.zip>` | Installs the realm data pack and builds the tables made from it (see "Realm data pack") |
| `just live <sims>` | Starts a local test world and the live panel (see "Live panel") |
| `just capture-check` | Decodes every capture ledger under `local-data/captures/` and prints counts |
| `just map-tiles` | Writes the open world map tiles into `local-data/content/map/` from your install |
| `just item-icons` | Writes the item icons of the admin gear page into `local-data/content/item-icons/` from your install |

## Content data

The server reads game rules from your own New World install. Nothing from the game is stored in this repository. Only the table shapes (names and types) are generated into `crates/nw-content/src/generated`.

```bash
export NW_GAME_DIR="/path/to/steamapps/common/New World"
just content
just content-status
```

`just content` runs every step of `content-tool` in order (`content-tool content build`). A file that exists, is in the manifest and is newer than all its inputs is kept, so a second run builds only what changed. `--rebuild` builds every file again. A step that reads the install is skipped with a line when `NW_GAME_DIR` is not set and its files exist, and stops the build when they are missing. The capture-made files are never built: when one is missing, the build names it and skips the steps that read it (install the realm data pack, below). `just content-status` (`content-tool content status`) prints every file with its topic, source, state (`ok`, `old` or `missing`) and build time. A pack file that a capture tool writes again (for example `slayer-states/` of the private tools repository) is `old` until `content-tool content record <name>` records it as it is now.

The content folder holds one folder per client build: `local-data/content/<build>/`, the build of `config/client-build.toml`. In it, each file has a topic folder, and the file names hold no build number. `manifest.json` holds the build and, for each file, its source, the `content-tool` commit that made it (with `-dirty` for a build with changes that are not committed), when, the files it was made from, and its size and file time. A file that is written again with the same bytes keeps its time, so the files made from it stay fresh. A file whose size or file time differs from its manifest entry counts as changed (a copy back from a backup), and so do the design files of the design step when one is added, changed or removed. A program that opens the folder refuses a manifest of another build, and reads a manifest of a newer `content-tool`. `README.md` of the build folder lists the folders and the capture-made files. `manifest.lock` is the lock of the manifest: a copy of the build folder to another machine leaves it out (`rsync -a --exclude manifest.lock`); `rsync -t` and `cp -a` keep the file times, so the copy stays fresh. The admin map tiles stay in `local-data/content/map/`. Every file is written under a temporary name and renamed, so a reader never sees half a file. One list in `nw-content` (`nw_content::layout`) names every file, its folder, its source and the step that makes it; the table below and the build order come from it.

`just bundle` (`content-tool build`) writes the retail bundle `retail/bundle.bin`, then reloads it and checks every table and row.

`just world` (`content-tool world`) writes the retail world files `retail/levels/<level>/world.bin` for each of the 41 levels (about 700 MB in all), reloads each file, and prints the record counts, the skipped metadata fields, and the spawn IDs that no datasheet row has. The gather points of a level come from its region metadata and from the trees, bushes and stones that its regions' plant files (`region.distribution`) place: each plant takes the gatherable that its variant names in the slice's variation table, or else the slice's own. The open world has about 2.5 million of these plant nodes.

`just design` reads the retail files, merges the team's design files from `content/` over them (see [content/README.md](content/README.md)), and writes `game-data/bundle.bin`, `levels/<level>/world.bin` and `game-data/design.json`. The servers and the admin tools read these files. It does not read the game install. A merged file that equals its retail file (a level that no design file changes, and the bundle when no design file changes a table) is a hard link to the retail file, so it takes no room twice. When a design file has a problem, it prints each one and writes nothing.

`just collision` writes the level collision files `levels/<level>/collision.bin` of the tutorial, the open world, the 12 expedition levels (`nw_dungeon_*`) and the 13 trial and raid levels (`nw_ori_*`, `nw_trial_*`, `nw_raid_*`; about 180 MB in all). A collision file holds the solid shapes of the placed slices of a level, read from the game's physics assets (`.rnr`). It includes the variant capitals as their variation data shows them, and the slices that encounters spawn later. The sims stand the players and mobs on these shapes. A sim does not start without the collision file of its level. See `docs/re/2026-09-20-level-collision.md`.

A sim needs only the bundle, the world file and the collision file of its level. It also reads the other files below when they exist. When one is missing, the sim logs a warning and runs without that part. The paths are in the build folder; `<level>` is a level folder name. The sources: `retail` and `install` come from your install, `merged` from `just design`, `pack` from the realm data pack (capture-made), `derived` from other content files.

| File | Source | Made by | Without it |
|---|---|---|---|
| `retail/bundle.bin` | retail | `content-tool build` (`just bundle`) | No design merge |
| `retail/levels/<level>/world.bin` | retail | `content-tool world` (`just world`) | No design merge |
| `game-data/bundle.bin` | merged | `content-tool design` (`just design`) | No sim starts |
| `game-data/design.json` | merged | `content-tool design` (`just design`) | No scripts or events |
| `levels/<level>/world.bin` | merged | `content-tool design` (`just design`) | No sim of the level starts |
| `levels/<level>/water.bin` | install | `content-tool water [levels]` (default `ftue_v2` and `newworld_vitaeeterna`) | The sea level is the only water |
| `levels/<level>/collision.bin` | install | `content-tool collision [levels]` (`just collision`; default `ftue_v2`, `newworld_vitaeeterna`, the 12 `nw_dungeon_*` levels and the 13 `nw_ori_*`, `nw_trial_*` and `nw_raid_*` levels; reads the level's world and water files). The catacombs file (`nw_catacomb_00`) comes from `content-tool catacomb-tiles` | No sim of the level starts |
| `levels/<level>/roads.bin` | install | `content-tool roads [levels]` (default `newworld_vitaeeterna`) | No road sprint boost |
| `levels/<level>/doors.json` | install | `content-tool level-doors [levels]` (default `newworld_vitaeeterna`; reads the level's world file) | No door capital of the level is shown |
| `levels/<level>/quest-volumes.json` | install | `content-tool quest-volumes [levels]` (default: every level with a collision file) | Each quest trigger area step of the level waits 18 m around its map place, not in its volume |
| `levels/<level>/territory-areas.json` | install | `content-tool territory-areas` (the open world) | No player is in any zone, area or point of interest: area-bound quest steps, charts, discoveries and town home points do not start |
| `levels/ftue_v2/entities.json` | pack | The realm data pack (`just realm-data`), or: `content-tool ftue-entities <ledger.bin>` (a capture of a new character's tutorial) | The tutorial's level entities are not sent |
| `combat/player-attacks.json` | install | `content-tool player-attacks` | Players cannot attack |
| `combat/player-abilities.json` | install | `content-tool player-abilities` | The sim does not start: the player script runner reads its input names |
| `combat/player-builds.json` | derived | `content-tool player-builds` (reads the merged bundle; needs no install). Read by the light client bot, not by the sim | The bots have no build (`builds_file` of `config/client-bot.toml`) |
| `combat/player-sequences.json` | pack | The realm data pack (`just realm-data`), or: No tool. It was mined from capture ledgers. A copy of the table of the pinned build is `bins/sim/src/world/testdata/player-sequences-25810808.json` | The server starts no attack, block, aim, dodge or jump |
| `combat/ability-instances.json` | install | `content-tool ability-instances` | No placed ability is tracked |
| `combat/spell-slices.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`cardsurvey` and `spellslices.py` of the capture tools) | A cast spell shows nothing |
| `combat/slayer-recipes.json` | install | `content-tool slayer-recipes` (reads the game program `Bin64/NewWorld.exe` of the install: the player's compiled Slayer script; and the clip names and entries of the animation databases) | `content-tool player-slayer` cannot run |
| `combat/player-slayer.json` | install | `content-tool player-slayer` | The server takes the player's animation numbers from the capture-made table only |
| `combat/fragment-states.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is measured in the retail captures (`slayer-states/` of the private tools repository): the client picks the state with compiled code. Record a new copy with `content-tool content record fragment-states` | The sim does not start: the player script runner needs it |
| `combat/player-cage.json` | install | `content-tool player-cage` | The sim does not start: the player script runner needs it |
| `combat/shot-entities.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures with the capture tools | No player sees a shot fly |
| `combat/effect-areas.json` | derived | `content-tool effect-areas` (reads the dungeon scripts) | No level area or spell gas gives an affliction |
| `mobs/mob-prefabs.json` | pack | The realm data pack (`just realm-data`), or: `content-tool mob-prefabs [folders]` (reads the ledgers in `local-data/captures` and `local-data/open world captures`) | Mobs are not shown to clients |
| `mobs/creature-animations.json` | derived | `content-tool creature-animations` (reads the mob prefab table) | Mobs move without animations |
| `mobs/ai-data.bin` | derived | `content-tool ai-data` (reads `local-data/server-pak/Server.pak` and the creature animation table) | Every mob stands at its spawn |
| `instances/dungeon-scripts.json` | derived | `content-tool dungeon-scripts` (reads the breach tiers and the mob prefab table) | Instances run without encounters |
| `instances/dungeon-gates.json` | install | `content-tool dungeon-gates` | An instance shows no gate or door |
| `instances/dungeon-gate-rules.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`gaterules.py` of the capture tools) | Every gate is open from the start |
| `instances/dungeon-entrances.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`entrancetable` of the capture tools) | No entrance shows its runs |
| `instances/breach-tiers.json` | pack | The realm data pack (`just realm-data`), or: `content-tool breach-tiers <ledger.bin>...` (the world map points of the retail ledgers) | `dungeon-scripts` gives the open world breaches no observed difficulty |
| `instances/catacomb-tiles.json` | derived | `content-tool catacomb-tiles` (reads the mob prefab table; also writes the catacombs collision file) | A catacombs run has no tile entities |
| `open-world/town-props.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`cardsurvey` and `townprops.py` of the capture tools) | Station buildings, lights and house plots do not show |
| `open-world/town-stations.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`townstations`, `stationslices`, `claimtiers` and `townstations.py` of the capture tools) | The settlements have no crafting or refining station |
| `open-world/encounter-roots.json` | pack | The realm data pack (`just realm-data`), or: Mined with `town-props` | The world events show no encounter states |
| `open-world/encounter-objects.json` | pack | The realm data pack (`just realm-data`), or: Mined with `town-props` | World events that wait for a start object do not go on |
| `open-world/claim-plots.json` | install | `content-tool claim-plots` | No land claim entity is shown |
| `open-world/camp-slices.json` | install | `content-tool camp-slices` | No camp can be placed |
| `open-world/interaction-animations.json` | install | `content-tool interaction-animations` (reads the open world file) | The sim does not start: the player script runner needs it |
| `open-world/alias-spawners.json` | install | `content-tool alias-spawners` (reads the open world file) | An alias point spawner spawns one mob per alias entry on one place (two axe throwers where retail has one), all with the row's most seen look |
| `open-world/random-encounters.json` | install | `content-tool random-encounters` | A random encounter master stands the mobs of all its scenes at once (20 to 69 mobs where retail shows one scene), and world boss props and shrine rabbits stand at load |
| `open-world/seasonal-spawns.json` | install | `content-tool seasonal-spawns` | No seasonal spawn group (the Winter Convergence lost presents) spawns |
| `open-world/structure-boxes.json` | install | `content-tool structure-boxes` | A damageable structure (the Demon Storm veil) takes hits on a small body at its spawn point only, not on its own box |
| `open-world/quest-guide.json` | derived | `content-tool quest-guide` (reads the merged bundle and the open world's world and quest volume files; needs no install). Read by the light client bot, not by the sim | The bots have no quest guide |
| `wars/war-forts.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`warforts` of the capture tools) | No war instance runs on this sim |
| `wars/invasion-forts.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`invasionforts` of the capture tools) | No invasion runs on this sim |
| `wars/outpost-structures.json` | pack | The realm data pack (`just realm-data`), or: No tool here. It is mined from the retail captures (`oprstructures/mine.py` of the capture tools) | Outpost Rush has no structures |
| `activities/music-charts.json` | install | `content-tool music-charts` | Each played note counts as missed |
| `activities/quick-courses.json` | install | `content-tool quick-courses` | No course can be ridden |
| `services/store.json` | derived | `content-tool store` (reads the merged bundle; for `edge-http`) | The game's store sells nothing (the sims build the same table from the bundle themselves) |
| `services/leaderboards.json` | derived | `content-tool leaderboards` (reads the merged bundle; for `status-reporter`) | `status-reporter` does not start |
| `services/territory-names.json` | derived | `content-tool territory-names` (reads the merged bundle; for `social`) | `social` does not start |

`content-tool` (`cargo run --release -p content-tool -- <command>`) writes each file at its path in the build folder and records it in the manifest; `just content` runs the commands of the table in this order. The tools that take a bundle read the merged bundle, so run `just design` first. The tools that read ledgers (`mob-prefabs`, `ftue-entities`) use a lot of memory. Run them under a limit, for example `ulimit -v 4000000`. `cargo run -p content-tool -- --help` lists every subcommand.

An older checkout wrote one flat folder (`local-data/content/<table>-<build>.json`, `<kind>-<build>-<level>.bin`, `retail/`). `just content-migrate` moves it into the layout: renames only, and a merged file that equals its retail file becomes a hard link to it. It refuses when a target holds other bytes, prints every move, writes the manifest and removes the empty old `retail/` folder. It never deletes a file that has no equal copy. It can run again after a run that stopped half-way: an old file whose new path holds the same bytes is removed, a merged file still becomes a hard link to a retail file already moved, and every file in place that the manifest does not have is recorded. `just content-migrate --dry-run` prints the moves only.

### Where the content folder lives

One setting names the content folder: the environment variable `NW_CONTENT_DIR`. When it is not set, the folder is `local-data/content`. A relative value starts at the folder the program runs in; an absolute value works from anywhere. Every server (sim, world-director, edge-http, status-reporter, blighted-admin, old-client-bot), `content-tool` (its `--content-dir` option reads the variable), every `just` recipe and `scripts/realm-data.sh` read it, so no config file names the folder. Set it in your shell (`export NW_CONTENT_DIR=/srv/blighted/content`), or in `local-data/m3-test.env`: `scripts/live-stack.sh` loads that file with `set -a` before it starts each server, and so do the real-client stack scripts of the tools repo. A server that you start another way (a systemd unit, for example) needs the variable in its own environment. `content-tool` finds `Server.pak` the same way: `NW_SERVER_PAK` (or `--server-pak`), default `local-data/server-pak/Server.pak`. Its design files are `--design-dir`, default `content`.

### Realm data pack

A few tables come only from retail captures, so no game install can make them: the rows above that start with "The realm data pack". The realm data pack holds those tables, and `breach-tiers`, for the pinned build. It has no captures and no player data. Before the tool writes a pack, it sets every owner state to that of a structure no one owns (no company name, company ID, crest, owner or raid), clears the player at every turret, zeroes the capturing player's IDs in the tutorial table, and drops capture file names, tool notes and capture times.

```bash
just realm-data realm-data-25810808.zip
```

Build the install tables first (`just content`). The recipe checks the pack (client build, pack format, checksums, and that every table loads), writes its tables into the build folder of the content folder (`NW_CONTENT_DIR`, default `local-data/content/`) and records them in its manifest. Then it builds the derived tables (`content-tool content build --derived`, the `derived` rows of the table; they read the game install, so set `NW_GAME_DIR` as for `just content`), `ai-data` only if `Server.pak` is there (`NW_SERVER_PAK`, default `local-data/server-pak/Server.pak`; get it with a depot download of the pinned build). A relative zip path starts at the folder you run the command in. The recipe keeps the tables you already have: `--rebuild` builds the derived tables again, and `--replace` replaces pack tables that differ from yours. The zip names its tables `<table>-<build>.json`.

You get the pack from the project's community; it is not on GitHub. The tables come from New World game data and belong to its owners (see "What our licence does not cover").

To make a pack (maintainers): `cargo run --release -p content-tool -- realm-pack make --pack-version <n> --source-commit "$(git rev-parse HEAD)"` writes `realm-data-<build>.zip`, `SHA256SUMS` and `scan-report.txt` into `local-data/realm-pack/` (`--out-dir local-data/realm-pack/v<n>` keeps each version in its own folder; the zip name is the same for every version). The make stops when its privacy scan finds an owner state that still names someone, a war roster with players, the capturing player's IDs anywhere, a Steam ID, an email, an ID written as text or a name-shaped run of words in the binary fields, a field named for a player or an account, or a capture name. A one-word name in binary data looks the same as random bytes, so the scan lists such words in `scan-report.txt`. Read it before you share the pack.

### Recovery

`content-tool` links `nw-content`, so it cannot run while the generated code does not compile. Removing the `generated` module lines from `crates/nw-content/src/lib.rs` is not enough, because `bundle.rs` and `content-tool build` use `Tables`. Instead:

1. Restore the committed generated files: `git checkout -- crates/nw-content/src/generated`.
2. Fix the cause (usually a change to `bins/content-tool/src/codegen`).
3. Run `just codegen` again.

Codegen stops with an error when a table type name would give an invalid Rust name or a name that the generated code already uses, so a new client build cannot write code that does not compile for that reason.

## Capture check

`content-tool capture-check` reads capture ledgers (`ledger.bin`, decrypted carrier datagrams) with `nw-capture`, decodes them with `nw-carrier` and `nw-reflect`, and prints counts only: datagrams, messages per type index, registration response values, and decode failures. It exits with an error when any datagram or message does not decode. It also decodes the server messages of the M4 types, the client input (type 1589) and the client respawn request (type 1938) with `nw-messages`, encodes them again, and counts those that give the same bytes. A difference is a failure. Inside each replication bundle, it does the same for the members at the front of the payload whose class has a reader in `nw-messages`. The facts it checks are in `docs/re/2026-09-02-carrier-captures.md`.

`content-tool combat-check` checks the combat data of `sim` (M6-A spec section 11.2) without the install. Every vitals spawn of a level (default `newworld_vitaeeterna`) must find its mob type and level rows. The tool compares our mob max health with the max health of each creature record saved from nwdb.info (`--nwdb-dir`, default `local-data/nwdb.info/records/creature`). A health matches within a thousandth. A health that matches ours at another level is counted apart. It prints counts and datasheet ids only.

Ledgers hold data of other players. Keep them in the git-ignored `local-data/captures/`. Never commit them or paste message contents.

```bash
export NW_GAME_DIR="/path/to/steamapps/common/New World"
just capture-check
```

To print class names next to type indexes, add `--names local-data/Aeternum-World-main/Catalog/uuid_to_class.json` (Aeternum-World, AGPL-3.0). The tool joins it to `typeindex.json` in your install by UUID.

## Login server and launcher

`edge-http` is the HTTPS login server. Players log in with the `launcher` program, by username and password or with Discord (one mode per server, `[auth] mode` in `config/edge.toml`).

The server needs a domain name of your own with two host names that point to the server:

- `login.<domain>`: the launcher API and the channel document that the game downloads first.
- `game.<domain>`: the game routes. Every game request carries the game session key in its path (`/s/<session>/...`).

Get one normal public certificate that covers both names (for example from Let's Encrypt with `certbot` or `lego`). The DNS challenge also works when the names point to a LAN address. Put the PEM files where `[tls]` points. The default ports are 443 (`https_listen`) and 80 (`ping_listen`). On Linux, give the program the right to use them once after each build: `sudo setcap 'cap_net_bind_service=+ep' target/debug/edge-http`. To use other ports, set `public_https_port` and `public_ping_port` in `config/edge.toml` to the ports that players reach. Players then type the HTTPS port after the domain in the launcher (`example.org:8443`), and need a client patched with `--aws-proxy`. See "Servers on other ports" in [docs/client-patch.md](docs/client-patch.md).

Every server reads its file in `config/`, and `--config <file>` picks another. An environment variable can override any key. Its name is the program's prefix, then the key, with nested keys joined by `__` (for example `NW_EDGE_AUTH__LOGIN_FAIL_LIMIT=5000`).

| Program | Config file | Prefix |
|---|---|---|
| `edge-http` | `config/edge.toml` | `NW_EDGE_` |
| `rep-gateway` | `config/rep-gateway.toml` | `NW_GATEWAY_` |
| `world-director` | `config/world-director.toml` | `NW_DIRECTOR_` |
| `sim` | `config/sim.toml` | `NW_SIM_` |
| `social` | `config/social.toml` | `NW_SOCIAL_` |
| `voice-server` | `config/voice-server.toml` | `NW_VOICE_` |
| `status-reporter` | `config/status-reporter.toml` | `NW_REPORTER_` |
| `client-bot` | `config/client-bot.toml` | `NW_BOT_` |
| `old-client-bot` | `config/old-client-bot.toml` | `NW_BOT_` |
| `blighted-admin` | `config/blighted-admin.toml` | `BLIGHTED_ADMIN_` |
| `blighted-admin relay` | `config/blighted-admin-relay.toml` | `BLIGHTED_ADMIN_RELAY_` |
| every server but `rep-gateway` and `voice-server` (client build) | `config/client-build.toml` | `NW_CLIENT_` |

A variable with a program's prefix that names no key of its file stops that program at its start, so a typo shows at once. Two variables are left to another program: `blighted-admin` skips the relay's `BLIGHTED_ADMIN_RELAY_` variables, and the bots skip `NW_BOT_LINK_FAULTS`. So one environment file can hold the variables of every program.

A comment above each key of these files says what the key does and which values it takes. [`config/servers.env.example`](config/servers.env.example) lists every environment variable that the servers read: the secrets, the content and game folders, and the debug switches. Copy it to `local-data/m3-test.env` and set your own values. A server that you start with systemd needs the file as its `EnvironmentFile=`.

Secrets come from environment variables, never from the config file:

| Variable | Value |
|---|---|
| `NW_SECRET_SIGNING_KEY` | Entry ticket key: `openssl rand -hex 32` |
| `NW_SECRET_GLOBAL_DATABASE_PASSWORD` | Password of `[global_database]` |
| `NW_SECRET_WORLD_1_DATABASE_PASSWORD` | Password of the first world database (the name is set by `database_password_env`) |
| `NW_SECRET_DISCORD_CLIENT_SECRET` | Discord client secret, Discord mode only |

```bash
cargo run -p edge-http -- migrate   # creates missing databases and applies migrations
cargo run -p edge-http -- serve
cargo run -p launcher
```

`edge-http aws-mirror-certificate` makes the self-signed certificate of the `[aws_mirror]` hosts in `config/edge.toml`. It never replaces a file. When the host list changes, move the two old files away and make the certificate again. The launcher maps those Amazon host names to this server for the game process only (see [docs/client-patch.md](docs/client-patch.md)). The two news hosts serve the files in `config/cms/` (`[cms]` in `config/edge.toml`): the message of the day, the news stories and the menu tiles, and their images. The tracked files have no news. `ping_listen` (port 80, plain HTTP) answers the client's region ping on `dynamodb.us-east-1.amazonaws.com`; the `setcap` right covers it too.

The game's store sells the store mounts of the game data. `[shop]` in `config/edge.toml` turns it on or off (`enabled`). Each mount costs its retail price in Marks of Fortune (`mount_price`, `[shop.mount_prices]`), paid from the account's wallet; `free = true` makes every mount cost 0, as retail did in its last weeks. Every account holds the Rise of the Angry Earth expansion. `blighted-admin give-marks <login name> <amount>` gives an account Marks of Fortune. `edge-http` serves the catalog, each account's unlocks and its wallet from the store table (`services/store.json` of the build folder of the content folder); a purchase in the game unlocks the mount for the account (global migration 0005; run `edge-http migrate` after this update). Each `sim` also sends the game what the account holds (the expansion, its store mounts, its Marks of Fortune and its tokens) on the game connection, at login and after each purchase; an account that gets Marks of Fortune from `give-marks` while it plays sees them after its next login. Each store call is logged (`store call`).

Experience is normal by default: 1.0 for every gain, as retail without an event. The `[experience]` section of `config/edge.toml` sets each kind on its own: `character`, `umbral_crystals`, one value per trade skill (`[experience.trade_skills]`), per weapon mastery (`[experience.weapon_masteries]`) and per territory's standing (`[experience.territory_standing]`). A comment above each setting says what it changes. The server sends these values to the game, and the sims use the same values. Restart `edge-http` and the sims after a change.

Fast travel costs azoth by default, as on retail (20 azoth to a settlement or a shrine, 10 within your own territory). Set `free = true` in the `[fast_travel]` section of `config/edge.toml` to make every fast travel free. The server sends this setting to the game (`javelin.playtest-disable-fast-travel-costs`), and the sims use the same value. Restart `edge-http` and the sims after a change.

For a release build, `setcap` takes `target/release/edge-http`. Run `setcap` again after each build, because a new file loses the right.

In Discord mode, add `https://login.<domain>/launcher/discord/callback` as a redirect URL of your Discord application. The server asks Discord for the scopes `identify email`, and saves the Discord username and email of each Discord login (written again at every login) so staff can help a player get an account back. To let in only the members of one Discord server, set `[discord] guild_id` to its server id; the login then also asks for `guilds.members.read` and refuses users outside that server.

To let in only chosen people, set `[discord] allow_list = true` and put their Discord user ids in `allowed_user_ids` (Discord: Developer Mode on, right-click a name, Copy User ID). The list is off by default. While it is on, only those users can log in and make accounts, and a user taken off the list can no longer press Play, even with an older launcher login (like a ban, a game session that is already open runs on until it ends). The server check and the list can be on together. Restart `edge-http` after a change. Every new account is a normal player; staff ranks are given on the admin site.

To keep the characters of a password account when a server moves to Discord mode, run `edge-http link-discord --username <name> --discord-user-id <id>` before the first Discord login (Discord: Settings, Advanced, Developer Mode on; then right-click your name, Copy User ID). Discord login then opens that account with its characters, ranks and account items; nothing is copied. The password login stays, and the admin site still uses it. When that Discord user already made a new account without characters, the login moves over; when that account has characters, the command refuses.

To remove an account for good, run `edge-http delete-account --account <name> --confirm <name>` (`<name>` is the login name, the Discord user id or the Discord username; `--confirm` repeats it). It removes the account's characters from every world with all they own (items, quests, homes, storage, company memberships, skins and titles), then the account with its logins, admin rank, store mounts, Marks of Fortune and character names. A company that loses its last member is removed too; a company that loses its governor gets its highest member as governor. The audit rows stay, and one new audit row records the removal. It cannot be undone, so make a database dump first. Run it while the account is not in the game, and start the `social` service again after it: `social` keeps the characters it read at its start.

The launcher keeps a list of saved servers (the same on Windows and Linux). Type a domain and click Connect: once it connects, the server is saved under the server's own name. Click a saved server to connect to it. Each saved server keeps its own login, so a switch does not log you out of the other one. "Saved as" renames the selected server; Remove forgets it and its login. The list is in `settings.json` (Settings, "Saved in"); the one server of an older launcher's file becomes the first saved server. On Linux the logins are in `settings.json` too, a file that only its owner can read. On Windows each saved server's login is in the Windows Credential Manager instead: a generic credential of `blighted-launcher`, with the server's launcher address as its user name.

`edge-http` logs every request that no route serves (`request for an unknown route`, with the session key masked). These lines show what the client asks for that the server does not answer yet.

### M2 exit test (manual)

Do this once in password mode and once in Discord mode (`[auth] mode`).

1. Start the services (`just infra-up`), set the secrets, then run `edge-http migrate` and `edge-http serve`.
2. Start Steam. Start the launcher, type your domain, and log in (or make an account).
3. Click Play. The launcher starts the patched game executable directly, never through the Steam launcher. On Linux it runs the game under Proton inside `bwrap`. On Windows it runs the game behind a loopback proxy. The game gets `-ChannelService https://login.<domain>`, `-LoginChannelOverride <game session key>`, `-AuthBackend nw` and `-CognitoPool <id>`. `-AuthBackend nw` makes the game call our `/steam` route. The patched client sends an empty ticket, so Steam may be offline, but a Steam user must be logged in. In `Game.log`, `Persona failed to initialize!` or `Omni metadata is NOT present` means that the game took another auth path.
4. The game must reach the character select screen. Make a character.
5. Close the game. Click Play again. The new character must be in the list.
6. Save the `Game.log` lines of the login steps and the `edge-http` log lines of the run in a new note in `docs/re/` as evidence. Remove your account name, Steam ids and IP addresses first.

If the game stops before character select, keep the `Game.log` lines and the `request for an unknown route` lines. They show the next step to build.

## World gateway and test client

`rep-gateway` is the UDP entry point of a world. The game connects to the `rep_address` in `config/edge.toml` after the login queue. The gateway runs DTLS 1.2 and the GridMate carrier, checks the entry ticket in the registration message, answers with a status, and keeps the connection alive with pings. Each ticket works one time only.

`old-client-bot` does what the game does up to that point. It logs in over HTTPS, makes a character when the account has none, waits in the queue, and registers with the gateway.

The stock game client cannot connect to the gateway. It trusts only one certificate that is built into the game. The patched copy `BlightedNewWorld.exe` does not verify the server certificate, so it can connect (see [docs/client-patch.md](docs/client-patch.md)). The test client trusts the gateway's own certificate instead.

Set up the gateway once:

1. In `config/rep-gateway.toml`, set `world_id` to the `[[world]] id` in `config/edge.toml`. The `rep_address` of that `[[world]]` must reach `udp_listen` (the example files match). Each world has its own gateway, so each `[[world]]` has its own `rep_address`.
2. Make the gateway's certificate and key. The files go to `local-data/rep-gateway/` and are never replaced:

```bash
cargo run -p rep-gateway -- generate-certificate
```

Secrets come from environment variables:

| Variable | Value |
|---|---|
| `NW_SECRET_SIGNING_KEY` | The same entry ticket key as `edge-http` |
| `NW_SECRET_BOT_PASSWORD` | Password of the test account (`old-client-bot` only) |

```bash
cargo run -p rep-gateway -- serve
cargo run -p old-client-bot
```

`old-client-bot` reads `config/old-client-bot.toml`. Set `login_url` and `game_url` to your domain. The account is made on the first run.

The gateway serves Prometheus metrics on `metrics_listen` (`rep_gateway_*`, among them datagrams and UDP payload bytes in and out, and the player round trip). Keep that address internal.

### M3 exit test

1. `cargo test --workspace` passes.
2. `just capture-check` reads every local ledger with 0 decode errors.
3. Start the services (`just infra-up`), set the secrets, then start `edge-http serve` and `rep-gateway serve`.
4. Run `cargo run -p old-client-bot`. It must print `registration status 0`, then about 60 echoed pings (at least half of one per second of hold) with `closed by server: false`, then a non-zero status for the second registration with the same ticket. The exit code must be 0.

`just test-infra` runs the same walk without the network. The test client logs in through the `edge-http` routes on the Docker PostgreSQL and Valkey, then registers with a gateway on a loopback port.

## Light client bot

`client-bot` is the light client bot. It acts as the retail game client acts and uses no server code (`bins/client-bot/tests/no_server_code.rs`). The old test client is `old-client-bot`; the next sections describe it.

- `client-bot scan <ledger> [context:number]` prints the client side of a retail capture: each input frame with its keys by the client's key sets, the inputs those keys do not explain, and the other client messages. It refuses a capture that is not retail.
- `client-bot recipes draft <name> <action> <ledger> <context:number> <from-ms> <to-ms>` prints the draft recipe of a retail stretch. A recipe (`bins/client-bot/recipes/*.toml`) is the exact message stream of one player action, with its proof: the capture, the stretch and the client functions. `client-bot recipes check` is the gate of every recipe: each built recipe must equal its retail stretch frame by frame. An action with an Unknown part has a recipe with `status = "unknown"`, and the bot never plays it.
- `client-bot fleet [--bots <n>]` runs `[fleet]` of `config/client-bot.toml`: many bots in one process. Each bot logs in, enters the world, plays the recipes of `course` in order and then walks to `walk_to`, or goes after its `goals` again and again (quest POIs, spawned gather nodes, the players of another team, or enemies, each read from its own world as retail sends it) and plays a recipe of the goal's action at each one. It sends one input a frame at the client's rate (20 a second while the server throttles it), the answers the client owes the server, and each recipe message as recorded in its retail capture. Bots 0 and 1, 2 and 3, and so on are pairs: a duel challenge or a group invite names the partner's character id from its login, a group accept names the invite of the bot's own groups state, and the second bot of each pair plays `partner_course` when it is set. It reads its own place back from the server and never moves itself. It prints each bot error, the sim checks, and the memory and CPU time of the process. With `duration_seconds = 0` it runs until the standard input closes. The bot password comes from `NW_SECRET_BOT_SWARM_PASSWORD`.
- `client-bot recipes played --course <a,b,...> [--partner-course <a,b,...>] <ledgers...>` is the live gate of a fleet run: with `client_ledger_dir` of `config/rep-gateway.toml` set, the gateway writes each bot connection to a ledger, and each one must hold its course (or the partner course), recipe after recipe, frame by frame as the recipe gate checks it.
- `client-bot activities` prints each activity of the plan (main story to dungeon bosses) with the recipes and facts it still lacks.

The recipes read their messages from the retail captures in `captures_dir` at start (`NW_BOT_CAPTURES_DIR`); no capture byte is in the repository.

## World simulation

The open map (`newworld_vitaeeterna`) runs on one or more `sim` processes at 30 ticks per second. `world-director` cuts the map into square cells of `cell_size_m` and gives each live `sim` a stripe of cell columns. Every second it publishes this cell table and writes the free player slots of the world to Valkey. The login queue admits players only while there are free slots.

After the gateway checks a ticket, it asks the director to place the character. The director loads the saved position (or, the first time, the next of its `start_positions` in turn, on the ground of the world file), takes a new entity number, and asks the `sim` that owns that cell to take the player. The `sim` sends the login messages. Only then does the gateway send registration status 0.

Every tick, each player gets its own state first, then the players, mobs and ghosts inside `interest_radius_m`. Ghosts are the players of other `sim` processes near a border. A player sees at most `max_visible_players` other players: those that fight it first, then the nearest. Players that are near or in a fight go every tick, and players farther away go less often.

A client moves by sending its input (type 1589). The `sim` checks the position. It must be finite and inside the level. It must not be faster than `run_speed_mps` x (1 + `speed_margin`), which is 13 m/s in the committed config, over a budget of `burst_seconds`. For a rider, the limit grows with the top speed of its mount. It must not be under the ground or more than `max_height_above_ground_m` above it. A refused move keeps the last good position. When the moves of a player stay refused for 1 s, the `sim` moves the player back to its last good position, because the client does not see a refused move.

A player who walks `handoff_margin_m` into a cell of another `sim` moves to that `sim` (handoff). The player keeps its entity number and does not notice. The gateway sends the player's input to the new `sim` from then on. When a `sim` stops, the director gives its cells to the others. Its players stay connected and continue on another `sim` at their last saved position. The gateway tells a `sim` to drop a player when that `sim` keeps sending for the connection for more than 2 s after the gateway routes it to another `sim`. Each `sim` saves every player every `save_interval_ms` and when the player leaves. Each save carries the time of the player's last accepted move, and the database keeps only the newest.

When no `sim` heartbeat reaches the director for a whole silence window, the director most likely lost its own NATS link. It keeps its table, and the players continue. So a world whose every `sim` stops at the same time waits until a `sim` comes back.

NATS carries the messages between the gateway, the director and the `sim` processes. NATS has no login in this setup, so keep it on an internal address.

Keep every `sim`, the director, the gateway, NATS and the database of one world in one data center: on one machine, or on several machines on the same fast local network. The `sim` processes talk to each other all the time (handoffs, ghosts near a border, hits across a border), and each of these waits for the network between them. Inside one data center that takes well under 1 ms; between two regions it takes tens of milliseconds, and the players feel it at every sim border. Never put the `sim` processes of one world in two regions or two data centers. Players can be far away: only the gateway talks to them.

Set up once:

1. Build the content files from your install: `just content` (or `just bundle`, then `just world`, then `just design`). The director reads the ground height for `start_positions`. Each `sim` reads it for the move checks.
2. `world_id` in `config/world-director.toml`, `config/sim.toml` and `config/rep-gateway.toml` must be the `[[world]] id` in `config/edge.toml` (the example files match).
3. Run the world database migrations with `edge-http migrate` after an update (M5 adds the entity numbers).

Secrets:

| Variable | Value |
|---|---|
| `NW_SECRET_WORLD_1_DATABASE_PASSWORD` | Password of the world database (the director, `sim` and `social` use the variable named by `world_database_password_env`) |
| `NW_SECRET_GLOBAL_DATABASE_PASSWORD` | Password of the global database (`sim` uses the variable named by `global_database_password_env`; the director uses the one named by `global_database.password_env`) |
| `NW_SECRET_BOT_PASSWORD_B` | Password of the second test account (`old-client-bot pair` only) |
| `NW_SECRET_BOT_SWARM_PASSWORD` | Password of every bot account (`old-client-bot swarm`, `hunt` and `gather` only) |

Start the director and the social service, then the `sim` processes, then the gateway. Each `sim` needs its own `sim_id` and `metrics_listen`. Override them with environment variables:

```bash
cargo run -p world-director
NW_SOCIAL_GAME_DIR="$NW_GAME_DIR" cargo run -p social
NW_SIM_SIM_ID=sim-1 NW_SIM_METRICS_LISTEN=127.0.0.1:9102 cargo run -p sim
NW_SIM_SIM_ID=sim-2 NW_SIM_METRICS_LISTEN=127.0.0.1:9104 cargo run -p sim
cargo run -p rep-gateway -- serve
cargo run -p old-client-bot -- pair
```

The director logs the x range of each `sim` (`cells assigned`). The same ids always give the same stripes.

The tutorial (the ship and the shipwreck, level `ftue_v2`) runs on its own `sim`: "Start a server" has its command and what it needs.

`old-client-bot pair` logs in two accounts (`account` and `second_account`) and keeps both in the world for `hold_seconds`. Each client must see the other. The first walks `route_m` (points east and north of where it stands) with key records (`--input pad` walks with a game pad's stick), and the second must see it where its own body walked, within `path_tolerance_m`. Then the first sends one move `jump_m` east, which `sim` must refuse. Then the first account logs in again and must appear at its saved position, within `position_tolerance_m`. It prints `pass` or `FAIL` for each check. The exit code is 0 only when every check passed. `hold_seconds` must be longer than the walk.

`old-client-bot swarm` runs `[swarm] bots` bots (`--bots <n>` sets another count). Each bot takes the entry of `starts_m` nearest to where it appears. It walks to its own lane north or south of that start, then east and west across the line through it for `duration_seconds`, with input records over the level's ground. Set `starts_m` to the director's `start_positions` and put each on a `sim` border, so that every crossing is a handoff. New characters appear at the director's starts; a character that played before logs in where it stood, so use new swarm names for a run on new starts. A bot that dies waits 2.5 s (the retail wait), sends a 1938 and walks back to its lane from the respawn point. Each bot also changes its block every `block_toggle_ms`. The swarm checks that every bot registered, began within `lane_spread_m + swing_m` of a start, crossed its line at least `min_crossings` times, stayed on its route and was not closed. It checks that every bot got its bundles with no gap above `max_bundle_gap_ms` and got at least 99 % of its bundles (one per tick). It checks that 99 % of the block changes of the other bots were seen within `max_sync_latency_ms`. From the metrics of every `sim` in `metrics_urls`, it checks the handoffs (enough, and none refused or late) and that no move was refused. It also checks that 99 % of the handoffs and of the ticks took at most one tick (33 ms), and that every metrics page was read. It also prints the UDP receive buffer errors of the PC during the step. With `duration_seconds = 0` (also in `[hunt]`), the bots stay until Ctrl-C or until standard input reaches its end. Then every bot closes and the report is printed.

Every bot walks as the game client walks (`old_client_bot::record_walk`). It sends one input record a frame, about 30 a second, with a rising counter, the frame time, the view, the camera on a boom behind the place the server last gave it, and the keys or the pad's stick. The bot does not move its own body: the server moves it from the keys, and the bot takes each place the server sends. The bot uses no server code (`bins/old-client-bot/tests/no_server_code.rs`): from the sim core it reads only the level's ground (terrain, level collision, water and roads) and the way search over it. Where the straight way is closed, it asks the way search for a way around, at most once a second. When it still gets no nearer, it reads the ground in 16 directions and walks the open one that ends nearest the goal, as a player tries another side. A walk is stuck after 15 s with no progress. It jumps onto a rise that is higher than a step and lower than a jump. Attacks, the block, the summon key, the fishing key and the interactions go in these records. No bot sends a bare point any more.

The quest, expedition and arena runs (`play`, `expedition`, `arena`) are in retail mode by default. After the setup at the start (the level, the gear, the tools, and the quests that `--gm-start` starts), the bot gets no game master help. It does not use god mode, heals, teleports, items or spawned mobs. It walks where the old mode teleported, takes real damage, and asks to respawn after it dies. A step that needs a help line stops as not played, and the report names that line. A line that only takes help away (`!god off`) is no help, and an activity's leading game master lines and teleports are its setup. A kill step fights the mobs that the map places, not a spawned mob. A walk that gets stuck more than 15 m short of its place fails its step. A lone bot does not play a quest whose instance needs a group (`NotEnoughMembers`); `expedition` runs groups. A queued match run first leaves a match that the bot came back into at its login, and the war, invasion and social checks keep the company that their bots made in an earlier run. The lines that only ask (`!queststate`, `!questplan`, `!state`, `!where`, `!help`) are the bot's planner and go in every mode. Add `--game-master` for the old mode. `systems` keeps the game master mode.

Each play report has three more sections:

- Findings: a walk that pressed forward with no move (stuck), a server place under the ground or inside a solid, a door, gate, unstuck or teleport landing that is not where the server's own rule puts it (a door lands 3.00 m past the door plane, in the door's frame), and a move that did not come. Each one has its place and its time.
- Game master lines: each command that the run used, in the setup and after it.
- Against retail: the server's answers to the bot's door passes, gathers, quest takes, turn-ins, unstucks and fast travels, against retail recordings of the same actions (`old_client_bot::retail_compare`, with the capture of each). An answer that is missing, later than retail's latest, out of retail's order, or an error that retail never sent is a difference. Each card that the bot sees of a slice in the content's retail tables (town props, encounter roots and objects) must hold every member of retail's card.

Two activities check the landings: `--activities door-pass` passes the level's first teleport door and back, and `--activities unstuck` walks three legs and then asks for an unstuck.

For many players on one PC (M5 load spec), do these steps. Give the gateway one `workers` per core that you can spare (the workers share `udp_listen` through `SO_REUSEPORT`, so on Windows `workers` must be 1). Keep `udp_buffer_bytes` at 4 MiB (Linux caps it at `net.core.rmem_max`). Set `tick_threads` of each `sim` so that the sims together do not ask for more cores than the PC has.

The bots register their accounts on the first run. `edge-http` counts every registration per IP address against `auth.login_fail_limit`, so raise it for that run, for example `NW_EDGE_AUTH__LOGIN_FAIL_LIMIT=5000`. The gateway also counts new connections per IP address. Raise `limits.handshakes_per_ip_per_second`, for example `NW_GATEWAY_LIMITS__HANDSHAKES_PER_IP_PER_SECOND=200`. It also counts the open connections per IP address when `limits.max_connections_per_ip` is above 0: keep it at 0 (no limit) or above the number of bots, for example `NW_GATEWAY_LIMITS__MAX_CONNECTIONS_PER_IP=0`.

The director serves Prometheus metrics on `metrics_listen` (`director_*`). Each `sim` serves them on its own `metrics_listen` (`sim_*`). Among them is `sim_bundle_members_total`, the members put in bundles. Keep those addresses internal. When `[admin] snapshot_interval_ms` is above 0, each `sim` publishes a snapshot of its players and awake mobs on `nw.<world id>.sim.<id>.snapshot` for the admin live panel, and times it in `sim_snapshot_seconds`. The value must be 0 or at least 100. The committed value is 0, which is off.

### Social service

`social` runs once per world. It keeps the social state of the world (chat, friends, blocks, groups, companies, voice setup). It takes the social calls and the presence that the sims send, and it sends each sim the messages for its players. It reads `config/social.toml`: `world_id`, `nats_url`, the world database, `game_dir` and `client_build_config`. `game_dir` is the game install, because the profanity lists come from its paks. `client_build_config` names the pinned build, whose `services/territory-names.json` (`content-tool territory-names`) gives the territory names of the system chat lines: a war declared (to every online player) and the start and end of an influence race (to the players in that territory). It serves metrics on `metrics_listen` (`127.0.0.1:9111`).

```bash
NW_SOCIAL_GAME_DIR="$NW_GAME_DIR" cargo run -p social
```

Voice chat needs a Vivox-compatible voice service and the `[voice]` section. Its token key comes from the variable named by `voice.key_env` (`NW_SECRET_VOICE_KEY` in the example). Without that section, the client keeps its voice chat off.

Expeditions, raids and trials run on `sim` processes with `role = "instance"` in `config/sim.toml`. The `[instances]` section of `config/world-director.toml` sets their waits. With `[instances.launch]`, the director starts and stops instance sims itself.

The `[resets]` section of `config/sim.toml` names the server's region (`us-east`, `us-west`, `eu-central`, `sa-east` or `ap-southeast`). Daily loot limits, recipe cooldowns, instance refreshes and gather locks end each day at 05:00 local time in that region, with its daylight saving time, as on retail. The weekly ones end on Tuesday at the same hour. Keep the region the same as the edge world's region. A config that still has the old `[loot_limits]` section does not start.

Known gaps:

- The parts of the client input (type 1589) whose meaning is Unknown are kept as raw bytes.
- The client's reaction to the jump back of a resumed player is Unknown.
- How the retail server removes an entity from a client is Unknown. A player who leaves the interest radius is not in the next bundles.
- The retail interest range is Unknown, and `interest_radius_m` is our own choice. `max_visible_players` is our own choice too. In a retail 45-vs-45 war, one client saw 180 other players.
- Cells are shared by count, not by player load. `edge-http` gives one `rep_address` per world.

### M4 exit test

1. `cargo test --workspace` and `just test-infra` pass.
2. `just capture-check` reads every local ledger with 0 decode errors.
3. Start the services (`just infra-up`), set the secrets, then start `edge-http serve`, `world-director`, `sim`, and `rep-gateway serve`.
4. Run `cargo run -p old-client-bot -- pair`. Every check must print `pass`, and the exit code must be 0.

`just test-infra` runs the same pair check without the network, on the Docker PostgreSQL, Valkey and NATS, with a level without height data and two `sim` processes. The walk crosses their border and back. It also writes a saved position to the database and checks that the next login appears there. It also stops one `sim` while a client is on it. On the real level, the walk of `pair` must stay inside the ground band. Keep `route_m` short and on flat ground near the start position.

### M5 load test

1. Start `edge-http serve`, `world-director` with `cell_size_m = 1024` and a list of `start_positions` on the `sim` borders, eight `sim` processes, and `rep-gateway serve` with several `workers`, all release builds.
   The gateway refuses connections above `limits.max_connections` (2,000 in the committed config). Raise it above the largest step, for example `NW_GATEWAY_LIMITS__MAX_CONNECTIONS=12000`.
2. Run `old-client-bot swarm --bots 1000`, then 2,500, 5,000 and 10,000, with `mpstat 5` beside it. A step passes when every check prints `pass`. A step that fails while the PC has less than 5 % idle CPU shows the limit of the PC.

### M5 exit test

1. `cargo test --workspace` and `just test-infra` pass.
2. Start the services, set the secrets, then start `edge-http serve`, `world-director`, four `sim` processes, and `rep-gateway serve` on one PC, with the director's `start_positions` on a `sim` border.
3. `cargo run -p old-client-bot -- pair` passes every check.
4. `cargo run -p old-client-bot -- swarm` with 1,000 bots and the `metrics_urls` of the four `sim` processes passes every check.

## Mobs and combat (M6-A, M6-B)

Each `sim` loads the content bundle at start (the content folder, the pinned build), keeps only the combat rows and the player content, and spawns the vitals spawns of the world file that lie in its cells. Each mob belongs to the `sim` of its spawn. Its leash keeps it near the spawn, so it never hands off. A mob sleeps until a player comes within `wake_radius_m` (default: `interest_radius_m`). An awake mob runs the behavior tree of its creature slice from the AI data file. Three tutorial mobs have no tree and fight with the paces measured from the retail tutorial. Any other mob with no tree stands at its spawn. An awake mob with no target and no player within the wake radius for `sleep_after_ms` falls asleep again. A mob that dies respawns after `mob_respawn_ms`. Mob health and damage come from `VitalsLevelData` (by level) times the mods of the mob type and the category mods of its creature type (`VitalsModifierData`).

Players have health (the `Player` row of `VitalsBaseData`). A mob that kills a player makes it dead. A dead player cannot move or attack, and the character is saved at once. When its client sends a respawn request (type 1938) at least `min_respawn_ms` after the death, the player lives again with full health where it died. A handoff keeps the player's health. Awake mobs near a border are ghosts in the next `sim`. A hit on a ghost goes to the owner `sim` as a bus message.

Combat on the wire (M6-B): the `sim` sends a mob that comes into the view of a player once with its spawn card (type 10) and vitals block (type 15), then its position. The attack bits of the input records start the basic attacks of the weapon's stance from the player attack table. A press during the combo link of an attack starts the next step of the link, and the hold picks the light, heavy or charged attack. A melee attack sweeps its damage shapes through their time windows against every target. A projectile or a hit scan fires. The attacker gets a 2071 for each hit it makes. A player hit by a mob gets a 3601, a player hit by a mob's melee attack also gets a 2218, and a killed player gets a 4299. The numbers marked Unknown in `config/sim.toml` section `[combat]` are not in the game files or the captures.

Checks:

- `content-tool combat-check` (local data, see "Capture check") checks that every spawn finds its rows, and compares our mob health with nwdb.info.
- The fight stress test is `cargo test --release -p sim fight_stress -- --ignored --nocapture`. It runs 1,000 players in one `sim`, each fighting one mob, and the tick p99 must be under 33 ms.
- `old-client-bot chat` logs in the first account (`account`) and waits until it knows its own entity. Then it says one line in area chat (`--line`, default `!help`) and stays for `hold_seconds`. It checks that the session registered, that the line went out, and that an answer came back after it. For a GM command of an account with the `game_master` rank, the answer is system chat lines. For any other line, the answer is the line itself as area chat, through `social`. It prints each system line.
- `old-client-bot gather` runs `[gather] bots` bots with accounts of their own (`account_prefix`) and the sockets of `[swarm]`. Each bot wears the start tools of `tradeskills`, looks for nodes of those tradeskills within `search_m`, walks within `reach_m` of the nearest and gathers it. It checks that every bot found nodes near it, gathered, and got an answer to each gather, and it prints how many nodes of each kind the bots gathered and how many gathers the server refused.
- `old-client-bot voice` logs in the first account and sets up its voice chat as the client does: the voice service, a login token, the positional channels and a join token for the first channel.
- `old-client-bot hunt` runs `[hunt] bots` bots (`--bots <n>` sets another count) with their own accounts and with the sockets, walking speed and ground of `[swarm]`. Each bot walks to the nearest mob it sees, stops within `reach_m`, and attacks every `attack_interval_ms`. With no mob in view, bot `n` walks to its own point on an 8 m ring around entry `n` modulo the count of `starts_m`. Use at most 30 bots per start, because each player sees its 47 nearest entities, bots and mobs together. After a 4299, a bot waits `respawn_wait_ms`, sends a 1938, and steps 1 m to show that it lives again. The hunt checks that every bot began near a hunt start, registered, was not closed, hit a mob (a 2071), and lived again after each request. It checks that every bot got its bundles with no gap above `max_bundle_gap_ms`, and that every server message was read. From the metrics of every `sim` in `metrics_urls`, it checks that at least one mob died per 10 bots and that no move of a living player was refused. A move that arrives after a death, before the bot has its 4299, is counted apart. It also checks that 99 % of the ticks took at most one tick, and that every metrics page was read.

## Admin tools

### World map tiles

`content-tool map-tiles` reads the world map tiles of a level from your install (`lyshineui/worldtiles/<level>/map_l{L}_y{Y}_x{X}.dds`, default level `newworld_vitaeeterna`), decodes them (BC1 and BC3 in the pinned client), and writes `local-data/content/map/<level>/<L>/<row>_<column>.png` (the map folder beside the build folders) with an index `tiles.json`. Level 1 tiles are 256 m. Each level above halves the grid (8 levels). A tile row counts from the south edge (`--y-index south-up`, the default). Joined that way, the tiles of one level form the whole continent. The Oodle decoder cannot read 2 of the 3,031 tiles of the pinned client. The tool lists them and leaves them out. The tiles are game data. They stay in the git-ignored `local-data/`, and `scripts/no-game-data.sh` refuses `*.dds` files.

```bash
export NW_GAME_DIR="/path/to/steamapps/common/New World"
just map-tiles
```

### Item icons

`content-tool item-icons` reads the content bundle and lists every item a game master can give (the items of the sim's item index: the `MasterItemDefinitions` rows that are not housing rows, then the housing items). It finds the icon of each item in your install by the file name of its `IconPath` (`lyshineui/images/icons/**/<icon>.dds`: the folder of the item type first, then the other item folders, then the other icon folders; never `items_hires`). It writes each one as `local-data/content/item-icons/<icon>.png` and prints the icon names it cannot find. The icons are game data. They stay in the git-ignored `local-data/`.

```bash
export NW_GAME_DIR="/path/to/steamapps/common/New World"
just item-icons
```

### blighted-admin

`blighted-admin serve` serves the admin pages on `http://127.0.0.1:9180/` (`config/blighted-admin.toml`, overrides `BLIGHTED_ADMIN_<KEY>`, nested keys joined by `__`). It reads the merged world file and content bundle of the build folder of the content folder (`NW_CONTENT_DIR`, `just content`). It reads the map tiles from `just map-tiles` when they exist. Without them, the map shows only the height relief. In local mode it listens on a loopback address only, because the tools have no login there. A request other than `GET` needs the header `X-Blighted-Admin: 1`. When the browser sends an `Origin`, it must be the origin of the admin pages. So another web site in your browser cannot use the tools.

```bash
cargo run --release -p blighted-admin -- serve
```

For the capture viewer, it lists every `ledger.bin` under `local-data/captures/` with the name of its `metadata.json`. For an open-world session, it also shows the title of the saved Discord post that holds its archive. Message type names come from the install's `typeindex.json` joined with the Aeternum-World names (set `NW_GAME_DIR`). Then they come from the local packet catalog archive (`local-data/packet-catalog/types.json`, saved by its `archive.py` from their public API).

The capture viewer page (`/web/captures.html`) opens a session and shows these items:

- The totals of the session.
- The message types, with names, packet catalog status, counts and rates. A click on a type draws its count per second.
- The entities with their paths on the map, and the player's own path.
- A time slider, and the messages near the slider time.
- The bytes of a message, with its bundle members marked.
- The member classes where the bundle walks stop (the readers that are still missing).
- A type rate comparison with a second session.

Capture data stays on this PC. The pages run on a loopback address and keep nothing.

`old-client-bot --ledger <file> <command>` writes the plain carrier datagrams of its first client as a capture ledger. Received datagrams are written after DTLS decryption, and sent datagrams before DTLS encryption. Put the ledger under `local-data/captures/`, and the capture viewer opens it like a recorded session. So you can compare a session with our servers to a session with the real game. The ledger holds the login token of the registration of the test account, so keep it in `local-data/`. `.gitignore` ignores every `ledger.bin`, and `scripts/no-game-data.sh` refuses any tracked file named `ledger.bin` or that starts with `NWDL`.

The world map page (`/web/map.html`) shows the map tiles, the relief, or the relief over the tiles at half strength (the check that both line up). Closer than 4 m per pixel, it also shows the mob spawns, gatherables and landmarks of the world file. The page code is plain JavaScript modules built into the program. `just test-web` runs their tests with the built-in test runner of Node.

### Live panel

The live page (`/live`) shows the running servers. It has tiles for the sims, players, bots, CPU per program, tick time per sim, packets and bandwidth of the gateway, bundle members, and awake and asleep mobs. It shows the map with the sim cells, the players and the awake mobs. It also shows the player list, the selected entity and the event log. Its buttons start and stop bot batches of 1, 10, 100 or 1,000. A batch is `client-bot fleet` (the light bot, `[fleet]` of its config) until stopped, and the batches start one after another. The page reads the bus (`[live] nats_url`: the heartbeats, the cell table and the sim snapshots), the metrics pages in `[live] metrics_urls`, and `/proc` for CPU (Linux only). Bot batches take the `NW_SECRET_*` lines of `[live] bot_env_file`. The page sends only a size and a batch number. A sim publishes snapshots only when `[admin] snapshot_interval_ms` is above 0.

`just live <sims>` starts a whole local test world for the panel, then the panel. The test world is edge-http on port 8443, the director, the social service, 1 to 8 sims with snapshots every 250 ms, and the gateway. Ctrl-C stops all of them. The default is 4 sims. Before you start it, do these steps:

1. Run `cargo build --release`. The script runs the programs in `target/release/`.
2. Set `NW_GAME_DIR`.
3. Make the three git-ignored local files. The script stops and names each file, program and variable that is missing:
   - `local-data/m3-test.env`: the `NW_SECRET_*` lines that the servers get.
   - `local-data/edge-http/edge.toml`: the edge-http config of the test world.
   - `local-data/world-director.toml`: the director config of the test world.
4. Build the content the sims read (`just content` → `just bundle` → `just world` → `just design` → `just collision`; see "Content data"). A sim does not start without its level's bundle, world and collision files, and the script does not check for them. The open-world collision is the slow one: about 143 MB and roughly 12 minutes.

In Git Bash on Windows the script starts one gateway worker, not 12 (more need `SO_REUSEPORT`).

Logs go to `local-data/logs/live/`. `LIVE_STACK_SNAPSHOT_MS=0 just live 8` runs it with snapshots off, to compare tick times. `LIVE_STACK_TICK_THREADS` sets the `tick_threads` of each sim (default 4; 0 is every core). The exit test is in `docs/re/2026-09-06-admin-live-panel.md`.

### Studio

The studio page (`/studio`) shows the team's design files in `content/` (see [content/README.md](content/README.md)) with their problems. **Check** runs the full check against the retail files and writes nothing. **Apply** does the check and writes the merged files into the build folder of the content folder, as `just design` does. Then it restarts the world-director, the social service and the sims through the control FIFO of `just live` (`local-data/logs/live/control`, line `restart-world`). It waits until every sim sends a heartbeat with a new start time, for at most `[studio] restart_timeout_s` (600 s), because a spinning disk with a cold cache needs minutes. A design problem stops Apply before anything is written. Without `just live` (no FIFO), Apply writes the files and tells you to restart the sims yourself. The restart disconnects the players on the local world.

To find the design key of a mob spawn, turn on "Mob spawns" on the Map page and click a spawn.

The **Editors** on the studio page write one design file each, through `/api/studio/file`. That route runs the schema check first and refuses a file with a problem. One editor is an AI profile form. The other is a map for patrol paths and spawn groups. On that map, a right-click adds a point, the terrain gives the height of the point, and **Go** moves the map to an x, y. Click a row of the design file list to open the file again.

The records page (`/records`) searches the client records of the table kinds by id or English name. The table kinds are items, weapon, armor and consumable stats, perks, loot tables, mobs, NPCs, quests and quest tasks. A record shows every field with its client value. **Save** writes an `override` file with only the fields that you changed. **Save as new record** writes an `add` file with `base` set to the open record (the item creator). Use Apply on the studio page to use the files.

On a loot table, the records page also has the **drop simulator**. It rolls the table up to 100,000 times with the server's own roll code over the client data and the design files, and shows the chance of each item. It writes nothing. For tables with a tag condition, give the loot tags of the mob (`Common`, ...). **Mobs with no loot** lists the mob types without a loot table. A mob killed by a player rolls its table for the killer and drops a loot bag at its corpse. The killer takes the items from the bag.

The script editor (`/scripts`) builds visual block scripts for the level of the admin tools. Pick blocks (triggers, conditions, actions, `wait`) and drag them. Click an output dot and then a block to link them. Set the values of each block, and click Save. Apply runs the scripts on the sims. The run log under the canvas shows each block that a script passes. Events are waves of mobs (see [content/README.md](content/README.md)). A game master starts and stops them on the live page under "GM events", at the point picked with a right-click on the map.

The to-do page (`/todo`) keeps the team's tasks in `content/todo.toml`. You can add a task, or import a GitHub issue as a one-time copy. For a private repository, set `[studio] github_token_env`. You can mark who took a task and when it is done, and link the design files that it touches. "Changed design files" lists what differs from the last commit, so you can link those files before you commit.

Quests: a game master starts any objective for the selected player with **Start quest** on the live page. A player runs many quests at one time, up to the journal limit of each quest kind. A finished quest gives its item reward (`ItemRewardName`, `ItemRewardQty`). It starts again only when it is repeatable. The world database keeps the active runs and the finished quests (`character_quest`). On the records page, an objective shows its task tree.

Items are saved. The world database keeps the items of every character (`character_item`). The director sends them with each join, and a sim saves them when they change and when the player leaves. A character that never saved items gets its starter kit. The tutorial always starts from the kit and saves nothing. Items and quests are tables of the world database (migrations 0004 and 0005). Run `edge-http migrate` after an update, because updates add world database migrations.

### Server mode, ranks and GM commands

By default (`[access] mode = "local"`), the admin site listens on a loopback address and has no login. The user on this PC has every right. For the community server, set `mode = "server"` with these keys:

- `hosts`: the names that the site is reached by.
- `global_database` and `global_database_password_env`: the account database of the game.
- `tls`: the certificate and the key.

The site then serves HTTPS only. It refuses to start when one of these keys or a TLS file is missing. Run `edge-http migrate` after an update, because the ranks and the audit log are tables of the global database.

Users log in with their game account and need an admin rank: `csr`, `game_master` or `head_admin`. Give or remove a rank from the server shell. Name the account by its login name, or a Discord account by its Discord username or Discord user id:

```bash
blighted-admin grant-rank ada game_master
blighted-admin revoke-rank ada
```

A server in Discord mode adds `[access.discord]` with the `client_id` of the game login's Discord app and `client_secret_env`, the variable with its secret. The login page then shows only **Log in with Discord**: a site has one login method, and name and password login is off. Add `https://<first [access] host>/login/discord/callback` as a redirect of that app. Only a Discord user who has logged in to the game, with an admin rank, gets in. The ban and rank forms of the GM page also take a Discord username or Discord user id.

Five wrong passwords in 10 minutes lock a name for 15 minutes. The session cookie is `HttpOnly`, `Secure` and `SameSite=Strict`, and lasts 12 hours. In server mode, the site refuses the design routes (Check, Apply), the bot batches and the to-do routes. Design work happens on the PC of a team member and reaches the server through git.

#### Admin site on another machine (relay)

The admin site reads the files, the bus and the processes of the game machine, so it runs there. With a relay, the browsers reach it through another machine, and no port opens into the game machine. The site connects out to the relay over TLS, and each side checks the other's certificate. The relay keeps no game data and no password. A site behind a relay serves no capture data. The admin relay spec (`2026-11-04-admin-relay-design.md`) is kept locally.

1. Make the certificates once. Use the name by which the game machine reaches the relay:

   ```bash
   blighted-admin relay-keys --relay-name admin-relay.example.org
   ```

   This writes `relay.pem`, `relay-key.pem`, `agent.pem` and `agent-key.pem` into `local-data/admin-relay/`. It never replaces a file.
2. On the relay machine, put `relay.pem`, `relay-key.pem` and `agent.pem` in `local-data/admin-relay/` and run `blighted-admin relay` (`config/blighted-admin-relay.toml`). `listen` takes the browsers. Without `tls` it serves plain HTTP, so put a TLS proxy in front (the session cookie is `Secure`). `agent_listen` takes the game machine; open it to the game machine only.
3. On the game machine, put `agent.pem`, `agent-key.pem` and `relay.pem` in `local-data/admin-relay/`. In a copy of `config/blighted-admin.toml`, set server mode with `hosts` (the public admin name) and the global database, remove `listen`, and add:

   ```toml
   [access.relay]
   address = "admin-relay.example.org:9191"
   server_name = "admin-relay.example.org"
   relay_certificate_pem_path = "local-data/admin-relay/relay.pem"
   certificate_pem_path = "local-data/admin-relay/agent.pem"
   private_key_pem_path = "local-data/admin-relay/agent-key.pem"
   ```

   Then run `blighted-admin serve --config <that file>`. It connects again 5 s after a lost connection. While it is not connected, the relay answers 503.

GM commands go to the sim that owns the target, which the site finds from the sim snapshots and the cell table. A command waits up to 5 s for the answer of the sim. Every command and every login writes a row to the audit log. On the live page, select a player or a bot for these commands:

- Teleport to a point or to another player.
- Heal, Kill, and God on/off.
- Kick.
- Give/Take an item.
- Start a quest.
- Set level, and Give XP.
- Weapon mastery. It sets the rank of one weapon or of all weapons, or gives one weapon mastery experience. Levels and ranks are the ones that the game shows.
- Set coins.

Experience and coins are saved with the progression (world migration 0006). Weapon masteries are saved with it too (0007), and so are the attribute and weapon points that a player spends in the game (0008). The **GM mobs** form spawns up to 50 mobs of a vitals id at a point. A right-click on the map fills x and y. GM mobs stay awake and respawn until a GM despawns them. The GM page (`/gm`) shows the audit log. A head admin sees all rows, and other users see their own rows. The GM page also bans and unbans by login name, and shows the ranks to head admins. Kick needs the CSR rank, rank changes need the head admin rank, and all other commands need the game master rank. The admin tools have no mute command yet.

#### GM mode in the game client

An account with the `game_master` rank (or higher) gets the client's own GM mode at login. `world-director` reads the rank from the `[global_database]` of `config/world-director.toml`. Leave that section out to give no account GM rights. `rep-gateway` sets flag byte 1 of the registration response for that account. With `r_DisplayInfo 1`, the client shows "GM Client Enabled". The sim then takes the GM calls of the client (set level, set coins, change or set a weapon mastery rank, debug teleport) from that account only. It logs and refuses them from every other account. See `docs/re/2026-09-18-progression-and-gm-mode.md`.

#### GM chat commands

The client has no menu or console command for its GM calls, so a game master types commands in chat instead. A line that starts with `!`, on any channel, from an account with the `game_master` rank (or higher) goes to the sim and never reaches the other players. The sim runs it as the admin action of the same name. It answers in the System channel, which only the sender sees. From an account without the rank, the line is ordinary chat. A command acts on the sender, or on the player named by one more word at the end. That player must be on the same sim. Levels and ranks are the ones that the game shows. Coins are the raw number, as on the live page. Mastery ids are `CategoricalProgressionData` ids such as `GreatSwordAbilityTable`.

| Command | What it does |
|---|---|
| `!help` | Lists the commands |
| `!where [player]` | Says x, y and z |
| `!echo <text>` | Answers with the text and changes nothing; a bot that reads the chat panel uses it as a mark |
| `!level <level> [player]` | Sets the level |
| `!xp <amount> [player]` | Gives experience |
| `!coins <amount> [player]` | Sets the coins |
| `!azoth <amount> [player]` | Sets the azoth (at most the azoth cap) |
| `!mastery <progression id\|all> <rank> [player]` | Sets the rank of one weapon mastery, or of all of them |
| `!masteryxp <mastery id> <amount> [player]` | Gives weapon mastery experience |
| `!heal [player]` / `!kill [player]` | Fills or takes all health (heal also revives) |
| `!god <on\|off> [player]` | Turns damage off or on |
| `!kick <player>` | Saves the player and closes its connection |
| `!give <item id> <quantity> [player]` / `!take <item id> [player]` | Puts items in the bag, or takes every stack of one item |
| `!gearup [player]` | Wears, for each worn item, the best item of its kind (same item classes, no fixed gear score) at its highest gear score; the old item goes into the bag |
| `!wear <item id \| #item index> <slot id> <gear score> [player]` / `!takeoff <slot id> [player]` | Wears a new item in one paperdoll slot at a gear score (within the item's range), or takes the slot's item off into the bag; the retail bot's setup dresses its character with them |
| `!quest <objective id> [player]` | Starts a quest |
| `!questreset <objective id> [player]` | Resets a running or done quest so it can be taken again from its first step: its progress, its done mark and the achievements it set go (items and rewards stay; the journal shows it as done until the next login) |
| `!queststate <objective id> [player]` | Says whether the quest runs (and each step it waits on), waits for its turn-in, is done, or was not taken (and why no NPC offers it) |
| `!questplan <objective id> [player]` | Says what each waiting step of a running quest needs next, with its place (the plan the quest walk uses) |
| `!state [player]` | Says the level, experience, coins, faction, PvP flag, bound inn, mount phase and quest counts |
| `!tp <x> <y> <z> [player]` / `!tp <player>` | Teleports to a point, or the sender to a player |
| `!spawn <vitals id> <level> <count>` | Spawns GM mobs around the sender (at most 50) |
| `!despawn` | Removes every GM mob of the sim |
| `!event <start\|stop> <event id>` / `!events` | Starts an event at the sender, stops one, or lists the running ones |
| `!faction <syndicate\|marauder\|covenant> [player]` | Joins a faction by the rules of the game's own faction pick, and says when they refuse it |
| `!company <company name>` | Makes a company with the sender as its governor (the sender needs a faction and no company) |
| `!owner <territory id> <company name\|clear>` | Gives the land claim of a territory to a company, or clears its owner |
| `!war <territory id> <minutes to start> <company name>` / `!war <territory id> win <attacker\|defender>` / `!war <territory id> cancel` | Lets the named company declare a war on the territory's owner, sets the war's result, or takes the war back |
| `!invasion <territory id> <minutes to start>` / `!invasion <territory id> lose` / `!invasion <territory id> darkness <0-3>` / `!invasion <territory id> upgrade <upgrade id> <0-3>` | Schedules an invasion, loses the running one now, sets the territory's darkness level, or sets the tier of one of its upgrades |
| `!time [<hour>:<minute>]` | Says the world's time of day, or sets it for every sim |

`!owner`, `!war`, `!invasion` and `!time` change the world, not a player, so they take no player name. `!company` acts on the sender only. `!company`, `!owner`, `!war` and a set `!time` answer once the world database or the social service has the change.

When the server refuses a camp, the game client shows no reason (it only logs a code). A game master gets a System line with the reason instead, for example "Camp refused: camps are not allowed in this area."

Chat commands skip the admin site's audit log. The sim logs each line and its answer (`GM chat command`, `GM chat answer`).

#### Quest walk and play bot

`sim --config config/sim.toml quest-walk --report <file.md> [--only <id prefix>]` plays every quest of the sim's level with a test character in a world of its own (no database, no bus) and writes which quests end and, for each other one, the step it stops at and why. Talks, accepts, territory entries, topics, cinematics and turn-ins go through the client's calls; kills, gathers, crafts and catches go in as the server's game events, after a check that the level has the mob, the item source, the recipe or the place.

`old-client-bot play --account <name> --backstory <Archetype_X> --quests <ids> --activities <kinds> --report <file.md>` runs one bot on running servers through the client's calls. Its account needs the `game_master` rank (`blighted-admin grant-rank`). `--character <name>` names the character it plays; a name the account does not have makes a new character on that account. It leaves the tutorial, plays the quests in the order their requirements allow (it plays the quest that gives a missing achievement first), and then the activities: `level`, `pvp`, `harvest`, `craft`, `town-craft` (at a settlement station), `inn`, `shrine`, `dungeon`, `board`, `group`, `mount` (after the mount quest), `music`, `company` (a game master's company owns a town and the bot opens its war board), `enemy-company` (the bot makes a company of another faction, the attacker of a war test), `war-signup` and `invasion-signup` (the bot signs up at a war board for a game master's war or invasion, which ends with the run). Each step waits for the server's proof. It gathers a quest object or a gatherable for a step's item, and fights the placed mobs when a step counts only one spawn group; else a game master line spawns the mobs or gives the item. The bot logs in with a password, so it needs an edge in `password` mode.

`old-client-bot expedition --accounts <leader>,<member>,... --report <file.md> [--game-mode DungeonAmrine]` runs a group of such bots (each account with the `game_master` rank, all with the first account's password): an expedition opens only for at least its game mode's `MinGroupSize`. The leader invites the others once they are in the world, each accepts, the leader enters from afar and the others follow into the same instance. Each bot then walks a few metres around the entry with input records (the keyboard on even seats, a game pad on odd ones) and asks `!where` after each leg; the report sets each server place against the level's collision floor.

`LIVE_STACK_INSTANCE=2 just live` starts a second test world next to the first. Every port moves up by 100 (the admin site is on 9280). The second world has its own world id, bot names and log folder (`local-data/logs/live-2/`).

## Website status reporter

The public website is not in this repository. The game servers send it a small, signed summary;
the website opens no connection to the game machine and never reads a database or a metrics page.
[docs/website-integration.md](docs/website-integration.md) describes every request and format
between a website and this server.
`status-reporter` (`config/status-reporter.toml`) sends that summary, one per world, on the game
machine:

- Every 15 s, the status to `<site_url>/api/ingest/status`: each part (login, gateway, director,
  sims, social) up or down, the players online and the slowest gateway worker's p99 round trip.
  A part is up when each of its metrics pages in `[parts]` answers with a Prometheus text page (an
  empty one too: a server that just started has counted nothing yet). List every sim of the world.
- Every 5 minutes, the leaderboards to `<site_url>/api/ingest/leaderboards`: every board of the
  game data (with its sub-group, value kind, order, reset time and what it ranks) and the top 100
  rows of its current rotation, with the character, company or group member names. Equal values
  share a rank, as in the game.

Each report carries the headers `X-Blighted-World`, `X-Blighted-Timestamp` and
`X-Blighted-Signature` (lowercase hex HMAC-SHA256 of `<timestamp>.<body>` with the world's
secret). The secret is the same text as in the website's `WORLDS` entry for the world, at least
32 characters (`openssl rand -hex 32`). The game machine's clock must be within 60 s of the
website's.

Set up:

1. `content-tool leaderboards` writes the board table `local-data/content/<build>/services/leaderboards.json`
   from the content bundle (run it again after a new bundle).
2. Set `site_url`, `edge_config` (it gives the season end) and the `[parts]` pages in a copy of
   `config/status-reporter.toml`, and the
   secrets `NW_SECRET_STATUS_REPORT_SECRET`, `NW_SECRET_GLOBAL_DATABASE_PASSWORD` and the world
   database password.
3. `status-reporter --config <file>`. The log says `report accepted` for each kind when the
   website takes the reports.

With `[website] site_url` in the `edge-http` config, the launcher shows the website's news
(`GET /launcher/news-source` names the feed) and `edge-http` gets the message of the day for the
character select screen from the website once a minute.

## Rules for contributors

See [CONTRIBUTING.md](CONTRIBUTING.md) for the branch and commit rules.

- Never commit game files, captures, or `deploy/.env`. Put local game data in `local-data/` (ignored by git).
- Never connect a changed client to Amazon's servers.
- Every new copyleft crate must be added to `[licenses] exceptions` in `deny.toml`.

## Licence and trademarks

### Our code

Blighted Emu is free software. The code written for this project is under the GNU Affero General Public License, version 3 or later (`LICENSE`), unless the `Cargo.toml` of a crate names another licence. The launcher and `nw-oodle` are GPL-3.0-or-later, and `nw-formats` is MIT OR Apache-2.0. Third-party libraries keep their own licences, which you must respect. `deny.toml` lists the licences that this project accepts. OpenSSL 3 is under the Apache License 2.0, which is compatible with the GPL and AGPL version 3, so no extra linking exception is needed.

### What our licence does not cover

Our licence covers only the code and documents written for this project. It gives no rights to anything that belongs to the owners of New World, including:

- the New World game, its client, its files and data, its art, sound, text and other content;
- the names, logos and trademarks New World, New World: Aeternum, Amazon Games and Amazon;
- any value, table or byte sequence taken from the game or from captures of it, including the small extracts in test files (`testdata/`), which are here only so the tests can check this project against the real game.

Those remain the property of their respective owners and are used here only for interoperability. This repository ships no game files. The tools read game data only from a New World install that you own. Never connect a changed client to Amazon's servers.

### Not affiliated

Blighted Emu is not affiliated with, endorsed by, or connected to Amazon Games or Amazon.com, Inc. New World and New World: Aeternum are trademarks of their respective owners. This is an independent, community-built implementation based on reverse engineering and the work of the New World emulation and preservation community. It is provided for educational and game-preservation purposes only.

### Run your own server

You are welcome to run your own server, fork this project and change it. The AGPL-3.0-or-later (`LICENSE`) asks one thing in return: keep the code open.

- If you run a changed version as a server that players connect to, offer those players the full source of the version that runs, at no charge. A public fork with your changes does this.
- If you share a copy (source or programs), share the full source with it, under the same licence, and keep the copyright and licence notices.
- Say what you changed and when. A public git history does this.

Because your changes are open under the same licence, any fix you make can come back to this project and to every other server.

### Give back

Every server runs on the same code, so one fix helps all of them. Please:

- report the bugs you find: [open an issue](https://github.com/BlightedEmu/blighted-emu/issues);
- send your fixes as a pull request against the `dev` branch (see [CONTRIBUTING.md](CONTRIBUTING.md));
- link back to this project from your fork or server page.

The project comes with no warranty (see `LICENSE`).

## Thanks

Special thanks to ratbuddy and kyza for their guidance on player movement.

---

<sub>This project was moved from a private repository to GitHub. During the move, some of the commit history was changed, so some commit dates and the order of some commits are not exact.</sub>
