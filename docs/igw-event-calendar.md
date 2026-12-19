# IGW live event calendar

In **Settings → World events**, a head administrator can save a UTC start/end window,
start an event for a duration, force it closed, or remove the override to restore its
existing game schedule. A reason is required and changes use the existing admin audit
log and a compare-before-write guard.

The persisted file is `local-data/igw-event-schedules/<world UUID>/events.json`, with
consumer reports in its `status/` sibling. These are local files, not Git files or
database migrations. All components must run with the same shared working directory as
the existing live gathering settings. Existing remote-config files remain unchanged.
Only the explicitly supported IDs can be changed; unrelated schedule strings and
world configuration are preserved.

Edge overlays the full effective calendar array on the selected world's
`publicGameplay/WorldId/.../versionless` object, with an updated ETag.
Sims read the same overrides outside the tick, using them in the schedule gates (even
if a local GM opening would otherwise keep the event open). An explicit stop uses a
valid closed window for the client and a closed override in the sim. Removing an
override restores normal base/GM scheduling. Updates are checked every two seconds;
read errors retain the last valid settings and are shown in the acknowledgements.
The UI shows the saved calendar and acknowledgements from Edge and sims separately.
Base dates not present in the remote calendar are marked as game-data defaults.

An acknowledgement is **not** a confirmation that a client loaded the configuration or
that seasonal decorations were rendered. Clients must poll the remote config, or
reconnect. Some existing encounter runs can finish naturally after a schedule closes;
some event-specific visuals and activities may still be unimplemented. This feature
does not extract, generate, or alter any game models, textures or client files.

## Deploy and test

Build and deploy all three updated programs together (`edge-http`, `sim`,
`blighted-admin`) before saving event overrides. No database migration or changes to
the configuration templates are needed. First test an event with a short window, check
both Edge and the running sims acknowledge, and verify the actual WorldId response.
Use "Use base schedule" to remove the override. Keep the existing CognitoId layer;
it contains other event settings that the WorldId overlay must preserve.
