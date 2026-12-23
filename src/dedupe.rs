//! Re-upload de-duplication (Phase C6 / user-requested).
//!
//! When the same track exists in several encodings (for example you added an album, then re-added
//! it in higher quality), this keeps only the highest-quality copy in the catalog and moves the
//! lower-quality file(s) into a recoverable `superseded/` folder under the data dir. It is
//! deliberately conservative:
//!   * Match only on high confidence. Copies are grouped by library, album and recording (its
//!     MusicBrainz or AcoustID id, else disc, track and title from the tags), so two genuinely
//!     different recordings (a remix, a live take, a re-recording) are never merged.
//!   * Never take a song off an album. The same recording on an album and on a best-of is one copy of
//!     each, not a re-upload.
//!   * Never destroy data. The loser is moved to `superseded/`, not deleted. If the move can't be
//!     done safely the copy is left untouched and the catalog keeps both.
//!   * Move before de-indexing. We only drop a copy from the index after its file has left the
//!     scanned tree, so a half-done supersede can't leave a file that just gets re-indexed.
//!
//! Runs as a background pass (has `AppState`), gated by `[scan] dedupe_reuploads` (default on).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tracing::{info, warn};

use crate::config::{Config, MetadataStorage};
use crate::http::AppState;
use crate::index;

/// Wait between dedupe passes. Longer than a scan so it acts on a settled catalog.
const IDLE_SECS: u64 = 600;
/// Brief delay before the first pass so the initial scan can populate the catalog first.
const STARTUP_DELAY_SECS: u64 = 90;

/// One indexed copy of a track within a library.
#[derive(sqlx::FromRow)]
struct CopyRow {
    library_id: String,
    album_norm: String,
    disc_no: i64,
    track_no: i64,
    title_norm: String,
    /// MusicBrainz recording id, when tagged (Picard). The most reliable cross-encoding identity
    /// (identical for the same recording regardless of codec), so it's the preferred dedupe key.
    recording_mbid: Option<String>,
    /// AcoustID fingerprint id, when computed. A secondary cross-encoding signal, but note the stored
    /// id can differ between encodings of the same recording, so it only pairs copies that happened
    /// to fingerprint to the same id.
    acoustid: Option<String>,
    content_hash: String,
    path: String,
    lossless: i64,
    sample_rate_hz: i64,
    bit_depth: i64,
    channels: i64,
    /// Edition qualifier (NULL = standard). When a group spans editions, the surviving copy is reset
    /// to standard so a shared track doesn't keep a stray "Deluxe" tag after dedupe.
    edition: Option<String>,
}

/// What makes two copies the same track, or `None` for a copy that cannot be told apart safely.
///
/// The recording, most reliable first: its MusicBrainz id (stable across encodings), its AcoustID
/// (pairs copies that fingerprinted alike, even when their track numbers or titles differ), then an
/// exact match of the tags. Always within one album: an album and a best-of that share a recording
/// each keep theirs.
fn identity_key(r: &CopyRow) -> Option<String> {
    let recording = if let Some(mbid) = r.recording_mbid.as_deref().filter(|s| !s.is_empty()) {
        format!("mbid\u{1}{mbid}")
    } else if let Some(aid) = r.acoustid.as_deref().filter(|a| !a.is_empty()) {
        format!("aid\u{1}{aid}")
    } else if !r.album_norm.is_empty() {
        format!(
            "tag\u{1}{}\u{1}{}\u{1}{}",
            r.disc_no, r.track_no, r.title_norm
        )
    } else {
        return None;
    };
    Some(format!(
        "{}\u{1}{}\u{1}{recording}",
        r.library_id, r.album_norm
    ))
}

/// Comparable quality score: lossless beats lossy; then resolution (rate×depth×channels); then the
/// on-disk file size (a bitrate proxy that separates, say, 320 vs 256 kbps lossy copies). Higher is
/// better.
fn quality_rank(
    lossless: bool,
    sample_rate_hz: i64,
    bit_depth: i64,
    channels: i64,
    size_bytes: i64,
) -> (i64, i64, i64) {
    (
        i64::from(lossless),
        sample_rate_hz * bit_depth.max(1) * channels.max(1),
        size_bytes,
    )
}

/// Spawn the background re-upload dedupe pass. No-op while `[scan] dedupe_reuploads = false`.
pub fn start_dedupe(state: AppState) {
    let cfg: Arc<Config> = state.config.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(STARTUP_DELAY_SECS)).await;
        loop {
            if !cfg.scan.dedupe_reuploads {
                tokio::time::sleep(Duration::from_secs(IDLE_SECS)).await;
                continue;
            }
            match dedupe_pass(&state).await {
                Ok(0) => {}
                Ok(n) => info!(superseded = n, "dedupe: superseded lower-quality copies"),
                Err(e) => warn!(error = %e, "dedupe pass failed"),
            }
            tokio::time::sleep(Duration::from_secs(IDLE_SECS)).await;
        }
    });
}

/// Run one dedupe pass. Returns how many copies were superseded (moved to trash + de-indexed).
async fn dedupe_pass(state: &AppState) -> anyhow::Result<u32> {
    // When identification is available, only act on tracks that have been identified, because we
    // want the authoritative recording id (and track metadata) in hand before deduping, not a guess
    // off half-read tags. Un-identified tracks are skipped this pass and picked up once the
    // identification worker resolves them.
    //
    // "Available" is partly a runtime fact now, not purely a config one, because a paired library
    // gets identification from its Hub and only learns whether that Hub has a key by asking. So the
    // question is whether an `acoustid` is actually on its way from EITHER route — the Hub, or this
    // library's own key. Get it wrong in one direction and a library whose Hub has no key waits
    // forever on a value that is never coming and never dedupes at all; wrong in the other and a
    // standalone library stops waiting for the identification it is perfectly capable of doing, and
    // collapses copies off half-read tags while the answer was seconds away.
    let hub_identifies = state.config.metadata_storage == MetadataStorage::Hub
        && state
            .identify_available
            .load(std::sync::atomic::Ordering::Relaxed);
    let self_identifies = state
        .config
        .acoustid
        .api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    let require_identified = hub_identifies || self_identifies;
    let identified_filter = if require_identified {
        " AND t.acoustid IS NOT NULL"
    } else {
        ""
    };
    // album_norm now lives on the albums table (catalog normalization); join for it.
    let rows: Vec<CopyRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT lt.library_id, COALESCE(al.title_normalized, '') AS album_norm, \
                COALESCE(t.disc_no, 0) AS disc_no, COALESCE(t.track_no, 0) AS track_no, \
                t.title_norm, t.recording_mbid, t.acoustid, t.content_hash, \
                fp.path, f.lossless, f.sample_rate_hz, f.bit_depth, f.channels, t.edition \
         FROM library_tracks lt \
         JOIN tracks t ON t.id = lt.track_id \
         JOIN files f ON f.content_hash = t.content_hash \
         JOIN file_paths fp ON fp.content_hash = t.content_hash AND fp.library_id = lt.library_id \
         LEFT JOIN albums al ON al.id = t.album_id \
         WHERE t.title_norm <> ''{identified_filter}"
    )))
    .fetch_all(&state.db)
    .await?;

    // Group by [`identity_key`]. Within a group, collapse to one entry per content_hash (a hash may
    // have multiple paths) and track each copy's best quality and paths.
    struct Entry {
        rank: (i64, i64, i64),
        paths: Vec<String>,
    }
    let mut groups: HashMap<String, HashMap<String, Entry>> = HashMap::new();
    // Whether each group includes a standard-edition (NULL) copy, so the survivor can be reset.
    let mut group_has_standard: HashMap<String, bool> = HashMap::new();

    for r in rows {
        let Some(key) = identity_key(&r) else {
            continue;
        };
        let size = tokio::fs::metadata(&r.path)
            .await
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        let rank = quality_rank(
            r.lossless != 0,
            r.sample_rate_hz,
            r.bit_depth,
            r.channels,
            size,
        );
        if r.edition.is_none() {
            group_has_standard.insert(key.clone(), true);
        }
        let by_hash = groups.entry(key).or_default();
        let entry = by_hash.entry(r.content_hash).or_insert(Entry {
            rank,
            paths: Vec::new(),
        });
        entry.rank = entry.rank.max(rank);
        entry.paths.push(r.path);
    }

    let trash_dir = state.config.data_dir.join("superseded");
    let mut superseded = 0u32;

    for (key, by_hash) in groups {
        if by_hash.len() < 2 {
            continue; // a single encoding, nothing to dedupe
        }
        // The library id is the first segment of the composite key.
        let library_id = key.split('\u{1}').next().unwrap_or_default();
        // Keep the highest-ranked copy; supersede the rest.
        let keep = by_hash
            .iter()
            .max_by_key(|(_, e)| e.rank)
            .map(|(h, _)| h.clone())
            .expect("non-empty");
        // The kept copy is a SHARED track if the group spanned a standard edition, so clear its edition
        // so it isn't mislabeled "Deluxe" just because the higher-quality file came from that edition.
        if group_has_standard.get(&key).copied().unwrap_or(false) {
            let _ = sqlx::query("UPDATE tracks SET edition = NULL WHERE content_hash = ?")
                .bind(&keep)
                .execute(&state.db)
                .await;
        }
        for (hash, entry) in &by_hash {
            if *hash == keep {
                continue;
            }
            for path in &entry.paths {
                match supersede_one(&state.db, library_id, hash, path, &trash_dir).await {
                    Ok(true) => superseded += 1,
                    Ok(false) => {}
                    Err(e) => warn!(path = %path, error = %e, "dedupe: supersede failed"),
                }
            }
        }
    }
    Ok(superseded)
}

/// Move one lower-quality file to the recoverable trash, then drop it from the index. Returns
/// `Ok(true)` if it was superseded, `Ok(false)` if skipped (for example the move couldn't be done
/// safely, so both copies are left intact). De-index happens only after the file has left the
/// scanned tree.
async fn supersede_one(
    db: &SqlitePool,
    library_id: &str,
    content_hash: &str,
    path: &str,
    trash_dir: &Path,
) -> anyhow::Result<bool> {
    let src = Path::new(path);
    let Some(file_name) = src.file_name() else {
        return Ok(false);
    };
    tokio::fs::create_dir_all(trash_dir).await?;
    // Prefix with a short content-hash slug so two superseded files that share a name never clobber
    // each other in the flat trash folder (each stored copy is uniquely recoverable).
    let slug = &content_hash[..content_hash.len().min(12)];
    let dest: PathBuf = trash_dir.join(format!("{slug}__{}", file_name.to_string_lossy()));

    // Try a rename, then fall back to copy+remove (handles a cross-device data_dir). If neither
    // works, leave the file (and the index) untouched rather than risk losing it or causing
    // re-index churn.
    if tokio::fs::rename(src, &dest).await.is_err() {
        match tokio::fs::copy(src, &dest).await {
            Ok(_) => {
                if let Err(e) = tokio::fs::remove_file(src).await {
                    // Copied but couldn't remove the original, so undo the copy to avoid duplicating.
                    let _ = tokio::fs::remove_file(&dest).await;
                    return Err(anyhow::anyhow!("removing superseded original: {e}"));
                }
            }
            Err(e) => return Err(anyhow::anyhow!("moving to trash: {e}")),
        }
    }

    // The file has left the scanned tree; now drop it from the index for this library.
    index::remove_track(db, library_id, src).await?;
    info!(from = %path, to = ?dest, "dedupe: superseded lower-quality copy");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_beats_lossy() {
        let flac = quality_rank(true, 44_100, 16, 2, 30_000_000);
        let mp3 = quality_rank(false, 44_100, 16, 2, 9_000_000);
        assert!(flac > mp3);
    }

    #[test]
    fn higher_resolution_wins_among_lossless() {
        let hi = quality_rank(true, 96_000, 24, 2, 80_000_000);
        let cd = quality_rank(true, 44_100, 16, 2, 30_000_000);
        assert!(hi > cd);
    }

    #[test]
    fn file_size_breaks_lossy_ties() {
        // Same codec params (say, two MP3s) means the larger file (higher bitrate) wins.
        let b320 = quality_rank(false, 44_100, 16, 2, 9_600_000);
        let b256 = quality_rank(false, 44_100, 16, 2, 7_700_000);
        assert!(b320 > b256);
    }
    /// Once tracks are identified, an album and a best-of share recording ids. Both keep the song;
    /// only the lesser copy of it on the same album goes.
    #[tokio::test]
    async fn a_song_on_two_albums_stays_on_both() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(&Config::embedded(dir.path().to_path_buf()))
            .await
            .unwrap();
        let run = async |sql: &'static str, binds: &[&str]| {
            let query = binds.iter().fold(sqlx::query(sql), |q, b| q.bind(*b));
            query.execute(&state.db).await.unwrap();
        };
        run(
            "INSERT INTO libraries (id, name, path) VALUES ('lib', 'Music', '/music')",
            &[],
        )
        .await;
        run(
            "INSERT INTO artists (id, name, name_normalized) VALUES ('ar', 'Mac', 'mac')",
            &[],
        )
        .await;
        run(
            "INSERT INTO albums (id, title, title_normalized, artist_id) VALUES \
                 ('album', 'Faces', 'faces', 'ar'), ('best', 'Best Of', 'best of', 'ar')",
            &[],
        )
        .await;
        for (id, album, track_no, lossless) in [
            ("the-album-flac", "album", "3", "1"),
            ("the-album-mp3", "album", "3", "0"),
            ("the-best-of-flac", "best", "9", "1"),
        ] {
            let file = dir.path().join("music").join(id);
            std::fs::write(&file, id).unwrap();
            run(
                "INSERT INTO files (content_hash, codec, sample_rate_hz, bit_depth, channels, \
                     lossless, duration_ms) VALUES (?, 'x', 44100, 16, 2, ?, 1000)",
                &[id, lossless],
            )
            .await;
            run(
                "INSERT INTO tracks (id, content_hash, title, title_norm, duration_ms, artist_id, \
                     album_id, track_no, disc_no, acoustid, recording_mbid) \
                 VALUES (?1, ?1, 'Diablo', 'diablo', 1000, 'ar', ?2, ?3, 1, 'acid', 'recording')",
                &[id, album, track_no],
            )
            .await;
            run(
                "INSERT INTO file_paths (id, content_hash, library_id, path) \
                     VALUES (?1, ?1, 'lib', ?2)",
                &[id, &file.to_string_lossy()],
            )
            .await;
            run(
                "INSERT INTO library_tracks (library_id, track_id) VALUES ('lib', ?)",
                &[id],
            )
            .await;
        }

        assert_eq!(dedupe_pass(&state).await.unwrap(), 1);
        let left: Vec<String> = sqlx::query_scalar("SELECT id FROM tracks ORDER BY id")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert_eq!(left, ["the-album-flac", "the-best-of-flac"]);
    }
}
