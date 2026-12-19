# IGW persistent Social dictionary cache

Social uses the existing chat moderation parser. It caches the local input dictionary bytes,
preserving their order and original encodings, in a versioned file. No dictionary contents are
included in this repository, and the default path is under the ignored `local-data/` directory.

## Prepare before restarting

Run from the actual server working directory, as the service user, using the same game path and
Social configuration as the service:

```sh
target/release/social --config config/social.toml --prepare-profanity-cache
```

This command uses neither the database nor NATS. It checks the archive list and metadata, and
extracts the cached lists only when required. On an unchanged game install the second run should
report `profanity cache hit` and exit successfully. First preparation can still take several
minutes; archive scan progress is logged. Use `time` to compare the two runs.

Normal startup automatically uses the same cache and rebuilds it when needed. The default cache
path is `local-data/cache/social/profanity-v1.json`. An optional `profanity_cache` setting in
`config/social.toml`, or `NW_SOCIAL_PROFANITY_CACHE`, can override the default. Existing configs
do not need a change.

The manifest includes the canonical game directory, sorted archive paths, file sizes and
modification times, plus device/inode/change times on Unix. This is a fast filesystem metadata
check, not a byte-for-byte hash of every archive. An archive added, removed or changed invalidates
the cache. A malformed cache is discarded and rebuilt. Atomic writes protect readers from
partially written caches. If a normal startup cannot write the cache, it still uses the extracted
filter and reports the error; the explicit preparation command returns failure instead. If the
archives change during extraction, Social reports an error instead of caching an inconsistent
snapshot. To force a fresh extraction, remove the configured cache file and run preparation again.

The cache contains local game input, not player data or secrets; keep it on the server and never
commit it. No game files are modified and no database migration is required.
