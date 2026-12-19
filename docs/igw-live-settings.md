# IGW live settings

Deploy once with `cargo build --locked --release -p sim -p blighted-admin`, then restart the stack.
The authenticated head-admin page is **Settings** (`/settings`). It has independent logging
and mining duration overrides in the same 100–200% range as the existing TOML calibration.
An empty input uses that sim's original `logging_mining_duration_percent` from its configuration.
The settings only affect new ordinary tool gathers (no herb harvesting, skinning, encounters,
single swings, or group nodes). In-progress gathers retain their original duration.

The admin and sims must use the same working directory on the same host, as in the
IGW systemd stack. The atomic override file is `local-data/igw-live-settings/<world-uuid>/settings.json`.
Both open world and tutorial sims poll it every two seconds, outside the tick thread.
Each sim acknowledges the effective values in its own status file. A missing file uses TOML;
an unreadable or invalid file retains the last valid settings and reports a read error.
The values persist over service restarts. On startup with an invalid file, the sim uses TOML.
The page checks the staff world, requires HeadAdmin and an audit reason, and rejects stale edits.

Only reviewed allowlisted gameplay settings belong in this editor; do not expose secrets,
connection strings, network listeners, world identity or arbitrary configuration-file editing.
Other settings can be added with their own runtime validation and appropriate reload semantics.
