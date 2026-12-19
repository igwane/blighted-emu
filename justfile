# Developer commands for the Blighted New World emulator.
set shell := ["bash", "-euo", "pipefail", "-c"]

sweep_age_days := "7"
# Longest run of `just test-infra`, seconds (the build and every test): a test that hangs on
# the bus ends the run instead of holding the build lock for hours.
test_infra_limit_s := "3600"
# Wait after the limit for the tests to stop before they are killed, seconds.
test_infra_kill_after_s := "30"

# Run every required check (spec 10.5) and the game-data guard (M1 spec section 6).
check:
    scripts/no-game-data.sh
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
    cargo deny check
    just test-scripts
    just test-web

# Run the shell script tests.
test-scripts:
    scripts/cargo-low.test.sh
    scripts/target-size.test.sh
    scripts/no-game-data.test.sh
    scripts/live-stack.test.sh
    scripts/patch-client.test.sh
    scripts/patch-client-lua.test.sh
    scripts/launcher-release-manifest.test.sh
    scripts/realm-data.test.sh
    scripts/sim-tests.test.sh

# Run the sim tests of the fast group (cargo-nextest, capped); a filter narrows it.
test-sim-fast filter="all()":
    scripts/sim-tests.sh fast '{{filter}}'

# Run the sim tests of the slow group (real level and retail data), walk map off and on.
test-sim-slow filter="all()":
    scripts/sim-tests.sh slow '{{filter}}'

# Start a local test world (edge-http on 8443, director, 1 to 8 sims, gateway) and the live
# panel; 4 sims hold 16,000 players. Ctrl-C stops all. Build with `cargo build --release` and
# set NW_GAME_DIR first.
live sims="4":
    scripts/live-stack.sh {{sims}}

# Run the tests of the admin page code (Node built-in test runner, no package).
test-web:
    node --test 'bins/blighted-admin/web/*.test.mjs'

# Print the build folder size; fails above 10 GiB (spec 10.6).
size:
    scripts/target-size.sh target

# Delete build files older than 7 days (spec 10.6).
clean-old:
    cargo sweep --time {{sweep_age_days}}

compose := "docker compose -f deploy/docker-compose.yml --env-file deploy/.env"

# Start the infrastructure and wait until every service is healthy.
infra-up:
    {{compose}} up -d --wait

# Stop the infrastructure. Data volumes are kept.
infra-down:
    {{compose}} down

# Run the infrastructure smoke test (M0 exit criterion).
infra-test:
    deploy/smoke-test.sh

# Tests that need the Docker Compose PostgreSQL, Valkey and NATS. Run `just infra-up` first.
test-infra:
    timeout --kill-after={{test_infra_kill_after_s}} {{test_infra_limit_s}} cargo test -p nw-db -p nw-login -p nw-bus -p sim -p rep-gateway -p world-director -p blighted-admin --features nw-db/infra,nw-login/infra,nw-bus/infra,sim/infra,rep-gateway/infra,world-director/infra,blighted-admin/infra

# Tests that read your own New World install. Set NW_GAME_DIR first.
test-local:
    cargo test -p nw-formats -p nw-oodle -p content-tool --features nw-formats/local-data,nw-oodle/local-data,content-tool/local-data

# Regenerate the table structs in crates/nw-content/src/generated from your install.
codegen:
    cargo run -p content-tool -- codegen

# Build every content file into local-data/content/<build>/ in order (README, "Content data"),
# keeping the fresh ones: `just content --rebuild` builds all again. Set NW_GAME_DIR first.
[positional-arguments]
content *args:
    cargo run --release -p content-tool -- content build "$@"

# Print every content file with its topic, source, state (ok, old, missing) and when it was made.
content-status:
    cargo run --release -p content-tool -- content status

# Move an old flat local-data/content folder into the layout (renames and hard links only):
# `just content-migrate --dry-run` prints the moves only.
[positional-arguments]
content-migrate *args:
    cargo run --release -p content-tool -- content migrate "$@"

# Build the retail content bundle into local-data/content/<build>/retail/ from your install.
bundle:
    cargo run -p content-tool -- build

# Build one retail world file per level into local-data/content/<build>/retail/levels/ from your
# install. Run `just bundle` first.
world:
    cargo run -p content-tool -- world

# Merge the design files of content/ over the retail files and write the bundle and world files
# the servers read into local-data/content/<build>/. Run `just bundle` and `just world` first.
design:
    cargo run --release -p content-tool -- design

# Build the level collision files the sims read (the tutorial, the open world, the
# expeditions and the trial and raid levels) into local-data/content/<build>/levels/ from your
# install.
collision:
    cargo run --release -p content-tool -- collision

# Check the design files of content/ against the retail files; writes nothing.
check-design:
    cargo run --release -p content-tool -- design --check

# Write the open world map tiles into local-data/content/map/ from your install (README "Admin tools").
map-tiles:
    cargo run --release -p content-tool -- map-tiles

# Write the item icons of the admin gear page into `local-data/content/item-icons/` from your
# install (NW_GAME_DIR). Run it after `just content`.
item-icons:
    cargo run --release -p content-tool -- item-icons

# Install the realm data pack zip (the capture-made tables) into the content folder
# (NW_CONTENT_DIR) and build the tables made from it: `just realm-data <zip>`. `--rebuild` builds
# the derived tables again, `--replace` replaces differing tables. Build the install tables first
# (README, "Content data").
[positional-arguments]
realm-data *args:
    scripts/realm-data.sh "$@"

# Decode every capture ledger under local-data/captures (unpack the capture archives there first).
capture-check:
    find -L local-data/captures -name ledger.bin -print0 | xargs -0 cargo run -p content-tool -- capture-check
