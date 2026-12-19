# The admin site

`blighted-admin` is the team's web tool for the game servers: it shows the live world, acts on
players, edits the game data, and reads capture files.

## Start it

```bash
cargo build --release -p blighted-admin
target/release/blighted-admin serve
```

It reads `config/blighted-admin.toml` (another file with `--config`) and serves
http://127.0.0.1:9180. On this PC there is no login (local mode). On a server, `[access]` turns on
the login (Discord when `[access.discord]` is set), and `[access.relay]` serves the site through a
relay on another machine.

The pages read the files that `just content` (or `just bundle`, `just world`, `just design` and
`just collision`) writes into the build folder `<content folder>/<build>/`, the map tiles
that `just map-tiles` writes into `<content folder>/map/`, and the item icons that
`just item-icons` writes into `<content folder>/item-icons/`. The content folder is
`NW_CONTENT_DIR`, default `local-data/content` (README, "Where the content folder lives"). Live,
Live 3D, GM and the gives of Gear need the game servers running (`[live]` in the configuration).

## The pages

The tab bar at the top opens each page. The button at its right end switches night and day.

### Home

- World: the level, the world size, the ocean level and the map tiles.
- Server: the machine the admin runs on (the game machine when the site is served through the
  relay): memory used of the total, memory use, processor cores and processor use (all cores
  together), with a bar for each. It reads them again every 3 seconds, from Linux's `/proc`; on
  another system they show Unknown.
- A card for each page.

### Live

The world map with every sim, player, bot and mob, live.

- Server standings (top right): each sim with its state and player count, then the main figures.
- The tool column (left): Selected, Events, Players, GM tools, Server and Key. One opens at a time.
- Click a player, bot or mob on the map (or a row of Players) to select it. Selected then shows it
  and the GM controls for it.
- Players has two tabs. "In the game" shows the players on the sims now. "All characters" shows
  every character of the world, in the game or not, 25 to a page (Previous and Next under
  the list): type a part of a name to find one. A search reads up to 500 characters; type more of
  the name for the rest. It needs `[staff]` in the configuration (the VM's agent config too: a
  deploy does not copy that file). Pick a character that is not in the game to move it: the move
  form opens above the list; click a place (or type x, y and z), give a reason and press Move.
  The character starts at that place at its next login. Use it for a player whose game cannot
  load its place. A character in the game is selected as on "In the game", with its GM controls.
  The move needs the game master role and writes an audit row.
- Right-click the map to put that point in the GM mob spawn fields.
- Bots (bottom): start test bots in batches of 1, 10, 100 or 1000, or stop them all.

### Live 3D

The world as a low-poly wire model: the ground, rocks, cliffs, buildings and props, trees and
bushes, the sea, and the players and mobs near the camera.

- The ground is coloured by height over the sea and by slope: seabed, shore, grass, highland, bare
  peaks and cliffs (our choice of bands). Fine 6 m faces cover 1 km around the camera; coarse
  32 m faces go on for 8 km to the horizon, into the fog.

- Trees and bushes are the tree and bush gatherables of the world file (the ones players can
  chop or pick), drawn as green cones. Their height comes from the size word of the name (Tiny 5 m
  to Huge 24 m for a tree): the game data read here has no plant size, so these heights are our
  choice. Trees that cannot be chopped are not shown.

- Follow: pick a player to follow. With no one online, the page looks at the middle of the world.
- Go to: type x (metres east) and y (metres north) to look at any place.
- Map colours on the ground: paints the map on the ground in place of the wire.
- Left-drag turns, right-drag moves, the wheel zooms, `R` puts the camera behind the player.
- The first load after a start takes several seconds: the site reads the level collision file
  (about 100 MB) once.

### GM

- Players online: everyone in the game now, on every sim. Pick one to get their controls:
  teleport, heal, god mode, send out of instance (back to where the player entered an expedition
  or other instance from), kill, kick, give or take items, start a quest, set the level, give
  experience, set weapon mastery, set coins.
- Teleport (also in GM tools on the Live page), for the picked player:
  - Type x, y and z and press Move.
  - Other players: each one's position and distance, with Bring here (moves that player to the
    picked one) and Go to (moves the picked one to that player). Bring everyone here moves every
    other player to the picked one; bots are left where they are.
  - Places: every settlement, outpost, fort, spirit shrine, expedition, raid and trial entrance of
    the world, by region, with its name from the game data. Type a name or region, or pick a kind,
    to find one. Click a place and the player goes there at once. A fort is named after its
    region. An entrance whose dungeon the game server cannot name is not in the list (the same
    entrances cannot open their dungeon in the game either).
  - Only players who are online can be moved.
- Ban an account: by login name, Discord user id or Discord username. A banned account cannot log
  in.
- Maintenance (game master): type the minutes and press Start. The notice goes to the world
  director. From then until Cancel or the stop of the servers, the director refuses every login
  and resume and gives the login queue no free place, as when the servers are not there, and
  each sim refuses every handoff. Each cell table carries the time left, so every sim follows
  the countdown, also a sim that starts during it. The players get a system chat line with the
  time left at the start and at each mark of `maintenance_marks_s` (`config/sim.toml`). At the
  end each sim saves each player and ends its connection with no message, as at a stop of the
  servers: the client keeps its own reconnect. Cancel stops the countdown, the players get a
  line that says so, and logins open again. A new Start replaces a running countdown. A restart
  of the director during a countdown ends the countdown.
- Admin ranks (head admin only): who may use the site. A CSR (the moderator role) may kick, and
  on the Staff page see the reports, warn and mute. A game master may do every other GM command,
  bans and jails. A head admin (the admin role) may also set ranks and roll back coins and items.
- Audit log: every GM command, every staff action and every admin login.

### Gear

Every item of the game, given to a player in the game. It needs the game master rank.

- The list holds every item the game servers can give: weapons, armour, jewellery, tools,
  potions and food, recipes and schematics, resources and ingredients, ammunition, dyes, quest
  and event items, and the housing items (furniture). Each shows its English name, its id, its
  group, tier, gear score, rarity and stack size, and its icon when `just item-icons` wrote it.
- Find items: type a part of a name or an id, or pick a category and a family (the trading
  groups of the game data; an item with none is in the group of its item type), a tier, a
  rarity, or a gear score range. 60 items show on a page (Previous and Next).
- Player: pick a player in the game. Only players in the game can get items (the server puts
  them in the bag). Show bots adds the bots.
- Click an item, type the quantity and press Give. The line under the form shows the answer of
  the server (for example a full bag). The give is a GM command and writes an audit row. The
  item gets its gear score and perks from the game data.

### Staff

The player reports, the world audit log and the staff actions. It needs `[staff]` in the
configuration (the world database of the `[live]` world and this machine's contact key file,
the one of `[auth] contact_key_file` of `edge-http`) and the global database of `[access]`.

- Reports: the reports players made, newest first. Show the open ones, the closed ones or all,
  by reason value or by the reported character. Pick one to see its proof (what the servers
  saved at the report) and to put the reported character into the act form. Close it with what
  staff did.
- Act on a player: a character id (from a report, a world audit row, or typed) and a reason.
  Every action writes an audit row with who did it, the target and the reason.
  - Warn: the player reads the warning as a system chat line. It must be in the game.
  - Kick: the sims save and close every player of the account.
  - Mute: for some minutes the account's chat lines go to nobody; the player reads how long the
    mute runs. 0 minutes lifts it.
  - Jail: for some minutes the account's players are held at the jail, a point of the open sea
    far from every coast (our choice). A player that leaves it (fast travel, respawn, swim) goes
    back at once. A player in a dungeon goes to the jail when it is back in the open world.
    0 minutes lifts it; the player then leaves by fast travel or the inn.
  - Ban: for some hours, or for good with no hours. The account's players leave the game and
    the account cannot log in until the ban ends. The GM page's Unban ends both kinds.
  - A mute, a jail and a ban stay over a log out: the servers read them at each join.
  - Show email and address (admin): the Discord email and the last login address of the
    account, opened with the contact key. The database keeps both sealed. Each read writes an
    audit row; the row never holds the values.
  - Clear the authenticator (admin): for a player who lost the app and the recovery codes. The
    next login needs no code.
- Login bans (game master): a ban of an address (an IPv6 address bans its /64 block), an email
  (Discord logins) or a Discord user id. Type the value, or leave it empty to take it from the
  account of the character in the act form. `edge-http` refuses a banned value at sign-up,
  login, the Discord login and Play, and ends the game sessions it matches. The list shows the
  opened values; Remove ends a ban. The audit row keeps the kind and a keyed hash, never the
  value.
- World audit log (game master): the GM commands the sims ran and the players they flagged. Pick
  a row to see its values.
- Coins and items (game master to see, admin to roll back): the coin and item changes of the
  character. Tick rows and roll them back: what the character got is taken (through its sim
  when it is in the game, from its saved coins and bag when not), and what it lost is given back
  at its next delivery round. A take of more than the character holds is refused and changes
  nothing. A row is rolled back once only. A give-back has the item's base values (the rows do
  not keep perks or gear score).
- Roles: the lowest role of each action. A higher role does all a lower one does.

### Studio

Changes the game world with no code. Each change is one small design file in `content/`.

1. Pick a kind in the Editor: AI profile (how a mob acts), Path (a patrol route) or Spawn group
   (new mobs at points you pick).
2. Fill in the fields. For a path or a spawn group, right-click the map to add a point.
3. Save. The file shows in Design files. The game does not change yet.
4. Apply (top right). It checks every design file, writes the merged game data and restarts the
   local world. If a check fails, Problems lists it and Apply writes nothing. On Windows, Apply
   writes the game data but cannot restart the world: restart the sims yourself.

Every file format is in `content/README.md`.

### Records

Find a game data record (items, weapons, armor, consumables, perks, loot tables, mobs, NPCs,
quests, quest tasks) and change its fields. A change is saved as a design file; Apply on Studio
puts it in the game. Mobs with no loot lists the mobs that drop nothing.

### Scripts

Block scripts: a trigger (a player enters an area, a mob dies, a timer), conditions and actions
(spawn mobs, give an item, start a quest). Click a block in the list to add it, click an output dot
then a block to link them, click a link to remove it. Save writes the script as a design file. The
run log shows the blocks a script passed on the local world.

### To-do

The team's task list (`content/todo.toml`). Add a task or import a GitHub issue, set its state and
who has it, and link the design files that belong to it before you commit.

### Map

The world map with its layers: map tiles, relief, or both. Mob spawns, Gatherables and Landmarks
show where those points are; zoomed out, each 256 m square is coloured by how many it holds, and
zoomed in, each point shows. Click a mob spawn to see its design key (the id a `spawn_point` design
file uses).

### Captures

Reads capture files (`ledger.bin`) from `local-data/captures`: the session's paths on the map, a
time slider, the message types, each message, its bytes, where the decoder stopped, and a compare
of two sessions. A site behind a relay serves no capture data.
