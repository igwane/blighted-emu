// SPDX-License-Identifier: AGPL-3.0-or-later
//! The start-up data of the service: the profanity lists of the game paks and the icons of the
//! stored characters.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use nw_content::layout::write_atomic;
use nw_db::SocialCharacter;
use nw_formats::pak::{PakArchive, PakError, find_paks};
use nw_login::look::saved_look;
use nw_messages::appearance::PlayerIconData;
use nw_messages::social::{ICON_LEN, icon_bytes};
use nw_oodle::KrakenDecompressor;
use nw_social::ProfanityFilter;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The folder of the language dictionaries in the paks.
const DICTIONARY_PREFIX: &str = "dictionary/";
/// The file name of a profanity list.
const PROFANITY_FILE: &str = "/profanity.csv";

/// Cache format version. Change when the list extraction rules or the format change.
const CACHE_VERSION: u32 = 1;
/// Bound the size of a JSON cache read, including its manifest and raw byte arrays.
const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PakStamp {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    // Detect replacement or an in-place update with a preserved modification time on Unix.
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SourceManifest {
    game_dir: PathBuf,
    paks: Vec<PakStamp>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Cache {
    version: u32,
    source: SourceManifest,
    // Keep the original bytes, order, comments and encodings; the existing parser is unchanged.
    lists: Vec<Vec<u8>>,
}

/// Result of loading the filter, including whether a reusable cache exists on disk.
pub(crate) struct CachedFilter {
    /// The same filter the original archive scan would build.
    pub(crate) filter: ProfanityFilter,
    /// True on a cache hit or after a successful atomic write.
    pub(crate) persisted: bool,
}

fn pak_io(path: &Path, source: io::Error) -> PakError {
    PakError::Io { path: path.to_path_buf(), source }
}

fn source_manifest(game_dir: &Path) -> Result<SourceManifest, PakError> {
    let game_dir = fs::canonicalize(game_dir).map_err(|error| pak_io(game_dir, error))?;
    let paths = find_paks(&game_dir)?;
    let mut paks = Vec::with_capacity(paths.len());
    for path in paths {
        let metadata = fs::metadata(&path).map_err(|error| pak_io(&path, error))?;
        let modified = metadata.modified().map_err(|error| pak_io(&path, error))?;
        paks.push(PakStamp {
            path,
            size: metadata.len(),
            modified,
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        });
    }
    Ok(SourceManifest { game_dir, paks })
}

fn json_error(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn cache_size_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "profanity cache exceeds 64 MiB")
}

fn load_cache(path: &Path, source: &SourceManifest) -> io::Result<Option<Vec<Vec<u8>>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES {
        return Err(cache_size_error());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return Err(cache_size_error());
    }
    let cache: Cache = serde_json::from_slice(&bytes).map_err(json_error)?;
    if cache.version != CACHE_VERSION || &cache.source != source {
        return Ok(None);
    }
    Ok(Some(cache.lists))
}

fn save_cache(path: &Path, cache: &Cache) -> io::Result<()> {
    let bytes = serde_json::to_vec(cache).map_err(json_error)?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return Err(cache_size_error());
    }
    write_atomic(path, &bytes)
}

fn filter_of(lists: &[Vec<u8>]) -> ProfanityFilter {
    ProfanityFilter::of_lists(lists.iter().map(Vec::as_slice))
}

fn extract_lists(paks: &[PathBuf]) -> Result<Vec<Vec<u8>>, PakError> {
    let mut lists = Vec::new();
    let started = Instant::now();
    for (index, pak) in paks.iter().enumerate() {
        let mut archive = PakArchive::open(pak)?;
        let mut entries: Vec<_> = archive
            .entries()?
            .into_iter()
            .filter(|entry| {
                let path = entry.path.to_lowercase();
                path.starts_with(DICTIONARY_PREFIX) && path.ends_with(PROFANITY_FILE)
            })
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        for entry in entries {
            lists.push(archive.read(&entry, &KrakenDecompressor)?);
        }
        let scanned = index + 1;
        if scanned % 10 == 0 || scanned == paks.len() {
            tracing::info!(scanned, total = paks.len(), lists = lists.len(),
                elapsed_s = started.elapsed().as_secs(), "profanity archive scan");
        }
    }
    Ok(lists)
}

/// The profanity filter of every `dictionary/<locale>/profanity.csv` of the paks of
/// `game_dir`, in pak and path order, without using a cache.
///
/// # Errors
///
/// Returns [`PakError`] when the paks cannot be listed or a list cannot be read.
pub fn profanity_filter(game_dir: &Path) -> Result<ProfanityFilter, PakError> {
    let lists = extract_lists(&find_paks(game_dir)?)?;
    Ok(filter_of(&lists))
}

/// Load from an unchanged archive manifest, or extract and atomically replace the local cache.
/// Cache I/O failures do not disable moderation: the full original filter is still used.
pub(crate) fn cached_profanity_filter(game_dir: &Path, path: &Path) -> Result<CachedFilter, PakError> {
    cached_filter_with(game_dir, path, extract_lists)
}

fn cached_filter_with(
    game_dir: &Path,
    path: &Path,
    extract: impl FnOnce(&[PathBuf]) -> Result<Vec<Vec<u8>>, PakError>,
) -> Result<CachedFilter, PakError> {
    let started = Instant::now();
    let source = source_manifest(game_dir)?;
    match load_cache(path, &source) {
        Ok(Some(lists)) => {
            let filter = filter_of(&lists);
            // Do not accept a cache if its sources changed while we read it.
            if source_manifest(game_dir)? == source {
                tracing::info!(cache = %path.display(), archives = source.paks.len(),
                    lists = lists.len(), words = filter.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64, "profanity cache hit");
                return Ok(CachedFilter { filter, persisted: true });
            }
            return Err(pak_io(game_dir, io::Error::new(io::ErrorKind::InvalidData,
                "game archives changed while checking profanity cache; retry after updating")));
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(cache = %path.display(), %error,
            "profanity cache unreadable; extracting dictionaries again"),
    }

    tracing::info!(cache = %path.display(), archives = source.paks.len(),
        "profanity cache miss; extracting dictionaries");
    let paths: Vec<_> = source.paks.iter().map(|pak| pak.path.clone()).collect();
    let lists = extract(&paths)?;
    let filter = filter_of(&lists);

    // Re-list as well as re-stat so new, deleted and modified archives all invalidate the cache.
    if source_manifest(game_dir)? != source {
        return Err(pak_io(game_dir, io::Error::new(io::ErrorKind::InvalidData,
            "game archives changed during profanity extraction; retry after updating")));
    }
    let cache = Cache { version: CACHE_VERSION, source, lists };
    let persisted = match save_cache(path, &cache) {
        Ok(()) => {
            tracing::info!(cache = %path.display(), archives = cache.source.paks.len(),
                lists = cache.lists.len(), words = filter.len(),
                elapsed_ms = started.elapsed().as_millis() as u64, "profanity cache written");
            true
        }
        Err(error) => {
            tracing::warn!(cache = %path.display(), %error,
                "could not save profanity cache; using extracted dictionaries");
            false
        }
    };
    Ok(CachedFilter { filter, persisted })
}

/// The icon of each character whose saved look reads.
pub fn saved_icons(characters: &[SocialCharacter]) -> HashMap<Uuid, [u8; ICON_LEN]> {
    characters
        .iter()
        .filter_map(|character| {
            saved_look(&character.appearance)
                .map(|look| (character.id, icon_bytes(&PlayerIconData::of(&look))))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("social-cache-{}", Uuid::new_v4()));
            fs::create_dir_all(root.join("assets")).unwrap();
            fs::write(root.join("assets/first.pak"), b"synthetic archive stamp").unwrap();
            Self { root }
        }

        fn cache(&self) -> PathBuf {
            self.root.join("cache/dictionaries.json")
        }

        fn sample_lists() -> Vec<Vec<u8>> {
            vec![b"# comment\n_demo_\n".to_vec(), vec![b'm', 0xfc, b'l', b'l', b'\n']]
        }

        fn seed(&self) -> CachedFilter {
            cached_filter_with(&self.root, &self.cache(), |_| Ok(Self::sample_lists())).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn cache_hit_does_not_open_archives_and_preserves_filter() {
        let fixture = Fixture::new();
        let first = fixture.seed();
        assert!(first.persisted);
        assert!(fixture.cache().is_file());
        let next = cached_filter_with(&fixture.root, &fixture.cache(), |_| {
            panic!("a matching cache must not open the archives");
        }).unwrap();
        assert!(next.persisted);
        assert_eq!(first.filter, next.filter);
        assert_eq!(next.filter.filter("a demo day"), Some("a **** day".to_owned()));
        assert_eq!(next.filter.filter("Müll"), Some("****".to_owned()));
    }

    #[test]
    fn cache_invalidates_when_archives_change_are_added_or_removed() {
        let fixture = Fixture::new();
        fixture.seed();
        let first = fixture.root.join("assets/first.pak");
        let second = fixture.root.join("assets/second.pak");
        fs::write(&first, b"changed archive with another size").unwrap();
        let updated = cached_filter_with(&fixture.root, &fixture.cache(), |paks| {
            assert_eq!(paks.len(), 1);
            Ok(vec![b"replacement".to_vec()])
        }).unwrap();
        assert!(updated.persisted);
        assert_eq!(updated.filter.filter("replacement"), Some("***********".to_owned()));
        fs::write(&second, b"new archive").unwrap();
        let added = cached_filter_with(&fixture.root, &fixture.cache(), |paks| {
            assert_eq!(paks.len(), 2);
            Ok(Fixture::sample_lists())
        }).unwrap();
        assert!(added.persisted);
        fs::remove_file(first).unwrap();
        let removed = cached_filter_with(&fixture.root, &fixture.cache(), |paks| {
            assert_eq!(paks, &[second]);
            Ok(Fixture::sample_lists())
        }).unwrap();
        assert!(removed.persisted);
    }

    #[test]
    fn corrupt_or_old_cache_is_rebuilt() {
        let fixture = Fixture::new();
        fixture.seed();
        fs::write(fixture.cache(), b"broken json").unwrap();
        let rebuilt = fixture.seed();
        assert!(rebuilt.persisted);
        let mut old: Cache = serde_json::from_slice(&fs::read(fixture.cache()).unwrap()).unwrap();
        old.version = CACHE_VERSION + 1;
        save_cache(&fixture.cache(), &old).unwrap();
        let new = cached_filter_with(&fixture.root, &fixture.cache(), |_| {
            Ok(vec![b"fresh".to_vec()])
        }).unwrap();
        assert!(new.persisted);
        assert_eq!(new.filter.filter("fresh"), Some("*****".to_owned()));
    }

    #[test]
    fn failed_cache_write_keeps_the_extracted_filter() {
        let fixture = Fixture::new();
        let blocker = fixture.root.join("file-not-directory");
        fs::write(&blocker, b"block cache directory").unwrap();
        let result = cached_filter_with(&fixture.root, &blocker.join("cache.json"), |_| {
            Ok(Fixture::sample_lists())
        }).unwrap();
        assert!(!result.persisted);
        assert_eq!(result.filter, filter_of(&Fixture::sample_lists()));
    }

    #[test]
    fn changed_archive_during_extraction_does_not_publish_a_cache() {
        let fixture = Fixture::new();
        let result = cached_filter_with(&fixture.root, &fixture.cache(), |paks| {
            fs::write(&paks[0], b"changed while reading").unwrap();
            Ok(Fixture::sample_lists())
        });
        assert!(result.is_err());
        assert!(!fixture.cache().exists());
    }

    #[test]
    fn extraction_error_does_not_overwrite_previous_cache() {
        let fixture = Fixture::new();
        fixture.seed();
        let before = fs::read(fixture.cache()).unwrap();
        fs::write(fixture.root.join("assets/first.pak"), b"changed").unwrap();
        let result = cached_filter_with(&fixture.root, &fixture.cache(), |paks| {
            Err(pak_io(&paks[0], io::Error::other("synthetic read failure")))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(fixture.cache()).unwrap(), before);
    }

    #[test]
    fn a_character_without_a_saved_look_has_no_icon() {
        let characters = [SocialCharacter {
            id: Uuid::from_u128(1),
            account: Uuid::from_u128(2),
            name: "Ann".to_owned(),
            appearance: serde_json::json!({}),
        }];
        assert!(saved_icons(&characters).is_empty());
    }
}
