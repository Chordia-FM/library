//! Acoustic fingerprinting and track identification.
//!
//! Two halves, split along the one boundary that matters:
//!
//! * [`compute`] shells out to `fpcalc` (Chromaprint) to turn a decoded track into a fingerprint.
//!   **This is the only half that touches audio, and it stays here, on the machine that owns the
//!   file.** Nothing downstream ever sees a sample.
//! * The lookup — fingerprint → AcoustID → MusicBrainz recording. What leaves this host is the
//!   Chromaprint string: a lossy, one-way hash of a few hundred bytes describing the track's coarse
//!   spectral shape over time. Nothing listenable can be reconstructed from it, which is why this
//!   call may cross a boundary audio never may.
//!
//! # Two ways to do the lookup, and why both exist
//!
//! The lookup used to be here only, gated behind this library's own `[acoustid] api_key`.
//! Essentially no self-hoster sets one, so the feature was off by default for everyone: a Manager
//! download of FLACs carrying only ARTIST and TITLE imported 33 tracks with no album and no artwork,
//! and not one was ever fingerprinted, because the key that would have allowed it did not exist on
//! that instance or on effectively any other. A Hub already holds third-party provider credentials,
//! a shared rate limiter and a response cache, so it holds an AcoustID key too and identifies for
//! every library paired to it. **A paired library needs no configuration at all** — that is the
//! point of [`Resolver::Hub`].
//!
//! But a library is meant to be a complete music server by itself: client plus library, no Hub. If
//! the Hub were the *only* route, then getting an album, track numbers and artwork onto an untagged
//! import would require joining someone's network — a core capability held hostage to a component
//! the design says you should be able to do without. So [`Resolver::Local`] stays: set
//! `[acoustid] api_key` and this library identifies entirely on its own.
//!
//! The Hub is preferred when both are available, and a Hub that turns out to have no key falls back
//! to the local key rather than giving up. See [`Resolver::pick`].
//!
//! Because two encodings of the same recording produce the same AcoustID id, storing it lets
//! [`crate::catalog::find_track_by_acoustid`] match an owned copy across encodings — the preferred
//! own-copy layer, above content-hash and fuzzy matching.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chordia_contracts::identify::{IdentifyRequest, IdentifyResponse};
use serde::Deserialize;
use tracing::{info, warn};

use crate::config::MetadataStorage;
use crate::http::AppState;
use crate::metadata::normalize;
use crate::pairing::{HubClient, IdentifyOutcome, PairingCredentials};

/// How many unidentified tracks to attempt per pass.
const BATCH: i64 = 25;
/// Idle wait when there's nothing to do (or identification isn't available).
const IDLE_SECS: u64 = 300;
/// How long a track AcoustID has no match for is left alone. Its database grows by what people
/// submit, so the answer can change, but not by tomorrow.
const NO_MATCH_RETRY_SECS: i64 = 30 * 24 * 60 * 60;
/// How long a file `fpcalc` cannot read is left alone: it may have been halfway through a copy.
const UNREADABLE_RETRY_SECS: i64 = 24 * 60 * 60;
/// How long a track is left alone when the lookup itself failed. Short, as nothing was learned about
/// the track, but long enough that the others have their turn first.
const FAILED_RETRY_SECS: i64 = 60 * 60;
/// Minimum gap between identify requests, in milliseconds.
///
/// **On [`Resolver::Local`] this is AcoustID's published rate limit and not a courtesy**: at most
/// 3 requests/second per application key, and exceeding it earns a 429 and eventually a revoked key.
/// One spawned loop issues at most one request per iteration, so this spacing IS the rate limit —
/// there is no other gate behind it on that route.
///
/// On [`Resolver::Hub`] it paces calls to the Hub instead, which spends one key across every library
/// attached to it and queues on its own gate regardless; the spacing here keeps one library's
/// backlog from arriving as a burst that every other library then waits behind.
///
/// 400 ms = 2.5 req/s, deliberately under the ceiling rather than exactly at it.
const REQ_SPACING_MS: u64 = 400;

/// AcoustID's documented ceiling. Encoded so the assertion below can be read against the source.
const ACOUSTID_MAX_RPS: u64 = 3;

// A guard, not decoration: [`REQ_SPACING_MS`] is the ONLY thing standing between the standalone path
// and a rate-limit violation, and "make identification faster" is an obvious-looking edit that would
// breach it silently — the failure arrives later, as someone else's revoked key.
const _: () = assert!(
    REQ_SPACING_MS > 1000 / ACOUSTID_MAX_RPS,
    "REQ_SPACING_MS would exceed AcoustID's 3 requests/second limit"
);

const REQ_SPACING: Duration = Duration::from_millis(REQ_SPACING_MS);

/// A computed Chromaprint fingerprint. Produced locally; only ever leaves this host as the two
/// scalars below, never as audio.
pub struct Fingerprint {
    pub duration_secs: u32,
    pub fingerprint: String,
}

/// The `fpcalc` program itself could not be started. That says nothing about the track it was started
/// for, so a pass ends at the first one instead of failing the same way for every file.
#[derive(Debug, thiserror::Error)]
#[error("starting fpcalc ({path}): {source}")]
struct FpcalcMissing {
    path: String,
    source: std::io::Error,
}

/// The exit code with which `fpcalc` says that decoding ended in an error, but that it has a
/// fingerprint nonetheless.
///
/// Not a rare one: with FFmpeg 5 and later, Chromaprint 1.5.1 (what Debian and Ubuntu ship) takes the
/// end of the file for such an error, so it leaves this way for every song shorter than the two
/// minutes it listens to. The fingerprint is whole.
const FPCALC_HAS_A_RESULT: i32 = 3;

/// Run `fpcalc -json <path>` and parse its `{duration, fingerprint}` output.
///
/// Unchanged by the move to Hub-side lookup, and deliberately so: this is the step that opens the
/// file, so this is the step that must stay on the library host.
pub async fn compute(path: &Path, fpcalc_path: &str) -> anyhow::Result<Fingerprint> {
    #[derive(Deserialize)]
    struct FpcalcOut {
        duration: f64,
        fingerprint: String,
    }
    let out = tokio::process::Command::new(fpcalc_path)
        .arg("-json")
        .arg(path)
        .output()
        .await
        .map_err(|source| match source.kind() {
            ErrorKind::NotFound | ErrorKind::PermissionDenied => FpcalcMissing {
                path: fpcalc_path.to_string(),
                source,
            }
            .into(),
            _ => anyhow::anyhow!("spawning fpcalc ({fpcalc_path}): {source}"),
        })?;
    if !out.status.success() && out.status.code() != Some(FPCALC_HAS_A_RESULT) {
        anyhow::bail!(
            "fpcalc failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let parsed: FpcalcOut = serde_json::from_slice(&out.stdout)
        .map_err(|e| anyhow::anyhow!("parsing fpcalc output: {e}"))?;
    Ok(Fingerprint {
        duration_secs: parsed.duration.round().max(0.0) as u32,
        fingerprint: parsed.fingerprint,
    })
}

/// Who answers "what recording is this fingerprint?".
enum Resolver {
    /// Ask the paired Hub. Preferred: no key to configure here, and the Hub caches responses and
    /// spends one rate budget across every library attached to it.
    Hub(Box<PairingCredentials>),
    /// Call AcoustID directly with this library's own key. The standalone path — a library with no
    /// Hub is still a complete music server, so it still identifies.
    Local(String),
}

impl Resolver {
    /// Choose how to identify right now, or `None` when neither route is open.
    ///
    /// Re-evaluated every pass rather than fixed at startup, because both inputs change while we
    /// run: pairing can complete, and `hub_has_key` flips the moment a Hub answers 501.
    async fn pick(state: &AppState, hub_has_key: bool) -> Option<Self> {
        let local = state
            .config
            .acoustid
            .api_key
            .clone()
            .filter(|k| !k.trim().is_empty());

        // A Hub only answers for libraries whose metadata it actually stores.
        if hub_has_key && state.config.metadata_storage == MetadataStorage::Hub {
            if let Some(creds) = state.credentials.read().await.clone() {
                return Some(Self::Hub(Box::new(creds)));
            }
        }
        local.map(Self::Local)
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Hub(_) => "hub",
            Self::Local(_) => "local key",
        }
    }
}

/// Spawn the background identification pass.
///
/// A paired library needs no configuration. An unpaired one — or one on local metadata storage, or
/// one whose Hub has no key — identifies through `[acoustid] api_key` instead, and only goes quiet
/// when neither route is open.
pub fn start_identification(state: AppState) {
    tokio::spawn(async move {
        // Flipped false the first time a Hub answers 501. That is a property of the Hub, not of any
        // one track, so it is worth remembering: it stops us re-asking a guaranteed-501 question
        // every five minutes, and it is what promotes the local key to the active route.
        let mut hub_has_key = true;
        // So that a missing program is one line in the log, not one every pass.
        let mut fpcalc_missing = false;
        loop {
            let Some(resolver) = Resolver::pick(&state, hub_has_key).await else {
                tokio::time::sleep(Duration::from_secs(IDLE_SECS)).await;
                continue;
            };

            match identify_batch(&state, &resolver, BATCH).await {
                Ok(pass) => {
                    if pass.tried > 0 {
                        fpcalc_missing = false;
                    }
                    if pass.identified > 0 {
                        info!(
                            identified = pass.identified,
                            tried = pass.tried,
                            via = resolver.label(),
                            "acoustid: identified tracks"
                        );
                    }
                    // On to the next ones, unless nothing is due or the lookups are failing.
                    if pass.tried == 0 || pass.failed > 0 {
                        tokio::time::sleep(Duration::from_secs(IDLE_SECS)).await;
                    }
                }
                Err(e) if e.is::<FpcalcMissing>() => {
                    if !fpcalc_missing {
                        fpcalc_missing = true;
                        warn!(
                            error = %e,
                            "tracks cannot be identified without Chromaprint's fpcalc; install it \
                             (Debian and Ubuntu: libchromaprint-tools) or set [acoustid] fpcalc_path"
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(IDLE_SECS)).await;
                }
                // Not an error: this Hub does not offer identification. Stop asking it — but only
                // the Hub is ruled out, not identification itself. If a local key is configured the
                // next pass picks it up and carries on; otherwise `pick` returns None and we idle,
                // which still beats returning, because a key can be added and reloaded later.
                Err(e) if e.is::<NotConfigured>() => {
                    hub_has_key = false;
                    state.identify_available.store(false, Ordering::Relaxed);
                    if state.config.acoustid.api_key.is_some() {
                        info!(
                            "the Hub has no AcoustID key; falling back to this library's own key"
                        );
                    } else {
                        info!(
                            "the Hub has no AcoustID key configured; track identification is off. \
                             Set ACOUSTID_API_KEY on the Hub, or [acoustid] api_key here to \
                             identify without one."
                        );
                    }
                }
                Err(e) => {
                    warn!(error = %e, via = resolver.label(), "acoustid pass failed");
                    tokio::time::sleep(Duration::from_secs(IDLE_SECS)).await;
                }
            }
        }
    });
}

/// Marker carried by the error that retires the Hub route. A typed marker rather than a string match
/// so the "stop asking the Hub" decision cannot be broken by reworded log text.
#[derive(Debug, thiserror::Error)]
#[error("the Hub has no AcoustID key configured")]
struct NotConfigured;

/// One track awaiting identification: its current tags (to disambiguate the AcoustID candidates) and
/// a library and path (to fingerprint and, once enriched, organize on disk).
#[derive(sqlx::FromRow)]
struct PendingRow {
    id: String,
    title: String,
    album: String,
    album_id: Option<String>,
    /// Needed to CREATE an album when the track has none; `albums.artist_id` is not nullable.
    artist_id: Option<String>,
    library_id: String,
    path: String,
}

/// What one pass did.
#[derive(Debug, Default, PartialEq)]
struct Pass {
    /// Tracks that were due and had their turn, whatever came of it.
    tried: u32,
    identified: u32,
    /// Lookups that got no answer at all.
    failed: u32,
}

/// Identify up to `batch` tracks that have no AcoustID yet, storing the authoritative recording id,
/// track/disc position, and album info (which the metadata organize/dedupe need), then placing the
/// file on disk now that it's complete.
///
/// A track that stays without one is put off ([`try_again_in`]), so the next pass gets to the tracks
/// behind it.
async fn identify_batch(state: &AppState, resolver: &Resolver, batch: i64) -> anyhow::Result<Pass> {
    let hub = HubClient::new(state.config.backend_url.clone(), state.http.clone());

    let rows: Vec<PendingRow> = sqlx::query_as(
        "SELECT t.id, t.title, COALESCE(al.title, '') AS album, t.album_id, t.artist_id, \
                lt.library_id, fp.path \
         FROM tracks t \
         JOIN file_paths fp ON fp.content_hash = t.content_hash \
         JOIN library_tracks lt ON lt.track_id = t.id AND lt.library_id = fp.library_id \
         LEFT JOIN albums al ON al.id = t.album_id \
         WHERE t.acoustid IS NULL \
           AND (t.identify_after IS NULL OR t.identify_after <= unixepoch()) \
         GROUP BY t.id ORDER BY t.identify_after, t.id LIMIT ?",
    )
    .bind(batch)
    .fetch_all(&state.db)
    .await?;

    let mut pass = Pass::default();
    for r in rows {
        // Audio is read here and nowhere else. Everything past this line is a hash.
        let fp = match compute(Path::new(&r.path), &state.config.acoustid.fpcalc_path).await {
            Ok(fp) => fp,
            Err(e) if e.is::<FpcalcMissing>() => return Err(e),
            Err(e) => {
                warn!(track = %r.id, error = %e, "fpcalc failed - skipping");
                pass.tried += 1;
                try_again_in(state, &r.id, UNREADABLE_RETRY_SECS).await?;
                continue;
            }
        };
        tokio::time::sleep(REQ_SPACING).await;

        let outcome =
            match resolver {
                Resolver::Hub(creds) => {
                    let req = IdentifyRequest {
                        fingerprint: fp.fingerprint,
                        duration_ms: fp.duration_secs.saturating_mul(1000),
                        title: Some(r.title.clone()).filter(|t| !t.is_empty()),
                        artist: None,
                        album: Some(r.album.clone()).filter(|a| !a.is_empty()),
                    };
                    hub.identify(&creds.server_api_key, &req).await
                }
                Resolver::Local(key) => lookup(&state.http, key, &fp, &r.title, &r.album)
                    .await
                    .map(|id| match id {
                        Some(id) => IdentifyOutcome::Identified(Box::new(id)),
                        None => IdentifyOutcome::NoMatch,
                    }),
            };

        match outcome {
            Ok(IdentifyOutcome::Identified(identity)) => {
                apply_identity(state, &r, &identity).await?;
                pass.identified += 1;
            }
            Ok(IdentifyOutcome::NoMatch) => {
                try_again_in(state, &r.id, NO_MATCH_RETRY_SECS).await?;
            }
            // Abort the whole pass, not just this track: the answer is a property of the Hub, so
            // every remaining track in the batch would get it too.
            Ok(IdentifyOutcome::NotConfigured) => return Err(NotConfigured.into()),
            // Never swallowed into "no match" — the library has to know this is worth retrying.
            Err(e) => {
                warn!(track = %r.id, error = %e, "identify request failed");
                pass.failed += 1;
                try_again_in(state, &r.id, FAILED_RETRY_SECS).await?;
            }
        }
        pass.tried += 1;
    }
    Ok(pass)
}

/// Leave a track that got no AcoustID this time alone for `secs`.
async fn try_again_in(state: &AppState, track_id: &str, secs: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE tracks SET identify_after = unixepoch() + ? WHERE id = ?")
        .bind(secs)
        .bind(track_id)
        .execute(&state.db)
        .await?;
    Ok(())
}

/// Resolve a fingerprint to an identity by calling AcoustID directly — the standalone path, used
/// when there is no Hub to ask.
///
/// Requests rich meta so the response carries the recording's releases and this track's position on
/// them, which is what lets an untagged import gain an album and a track number.
async fn lookup(
    http: &reqwest::Client,
    api_key: &str,
    fp: &Fingerprint,
    title: &str,
    album: &str,
) -> anyhow::Result<Option<IdentifyResponse>> {
    let duration = fp.duration_secs.to_string();
    let url = reqwest::Url::parse_with_params(
        "https://api.acoustid.org/v2/lookup",
        &[
            ("client", api_key),
            ("duration", duration.as_str()),
            ("fingerprint", fp.fingerprint.as_str()),
            ("meta", "recordings releases tracks"),
        ],
    )
    .map_err(|e| anyhow::anyhow!("building acoustid url: {e}"))?;
    let body: serde_json::Value = http
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(parse_lookup(&body, &normalize(title), &normalize(album)))
}

/// True when a release's title normalizes to the wanted album (and the wanted album isn't blank).
fn release_matches_album(rel: &serde_json::Value, album_norm: &str) -> bool {
    !album_norm.is_empty()
        && rel["title"]
            .as_str()
            .is_some_and(|t| normalize(t) == album_norm)
}

/// A recording has a release matching the wanted album.
fn recording_matches_album(rec: &serde_json::Value, album_norm: &str) -> bool {
    rec["releases"].as_array().is_some_and(|rels| {
        rels.iter()
            .any(|rel| release_matches_album(rel, album_norm))
    })
}

/// A recording's title normalizes to the wanted title.
fn recording_matches_title(rec: &serde_json::Value, title_norm: &str) -> bool {
    !title_norm.is_empty()
        && rec["title"]
            .as_str()
            .is_some_and(|t| normalize(t) == title_norm)
}

/// Extract `(disc_no, track_no)` from the first medium of a release that lists this recording's
/// track (AcoustID nests just our track under each medium).
fn release_position(rel: &serde_json::Value) -> (Option<u16>, Option<u16>) {
    let small = |v: &serde_json::Value| v.as_u64().and_then(|n| u16::try_from(n).ok());
    for m in rel["mediums"].as_array().into_iter().flatten() {
        if let Some(track) = m["tracks"].as_array().and_then(|ts| ts.first()) {
            let track_no = small(&track["position"]);
            if track_no.is_some() {
                return (small(&m["position"]), track_no);
            }
        }
    }
    (None, None)
}

/// Parse an AcoustID `v2/lookup` (rich meta) response into an [`IdentifyResponse`].
///
/// From the highest-scoring result it picks the recording that best matches the file being
/// identified, preferring one whose release matches the file's album tag — this is what makes two
/// encodings of the same track on the same album converge on one `recording_mbid` — then a title
/// match, then the first. Pure, so the ranking is testable.
///
/// The Hub runs an equivalent parse in `api/v1/identify.rs`, so the two routes agree on what a
/// response means. They are separate on purpose: the library must be able to do this with no Hub in
/// the picture at all. The tests below pin the ranking on both sides of that split.
fn parse_lookup(
    body: &serde_json::Value,
    want_title_norm: &str,
    want_album_norm: &str,
) -> Option<IdentifyResponse> {
    if body["status"].as_str() != Some("ok") {
        return None;
    }
    let results = body["results"].as_array()?;
    let best = results.iter().max_by(|a, b| {
        let score = |v: &serde_json::Value| v["score"].as_f64().unwrap_or(0.0);
        score(a)
            .partial_cmp(&score(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    })?;
    let acoustid = best["id"].as_str()?.to_string();

    let empty = Vec::new();
    let recordings = best["recordings"].as_array().unwrap_or(&empty);

    // Album match is the strongest signal that two encodings refer to the same track; combine with
    // a title match when possible, then degrade gracefully.
    let rec = recordings
        .iter()
        .find(|r| {
            recording_matches_album(r, want_album_norm)
                && recording_matches_title(r, want_title_norm)
        })
        .or_else(|| {
            recordings
                .iter()
                .find(|r| recording_matches_album(r, want_album_norm))
        })
        .or_else(|| {
            recordings
                .iter()
                .find(|r| recording_matches_title(r, want_title_norm))
        })
        .or_else(|| recordings.first());

    let mut id = IdentifyResponse {
        acoustid,
        recording_mbid: None,
        album: None,
        release_mbid: None,
        album_artist: None,
        title: None,
        track_no: None,
        disc_no: None,
        year: None,
    };
    if let Some(rec) = rec {
        id.recording_mbid = rec["id"].as_str().map(String::from);
        id.title = rec["title"].as_str().map(String::from);
        // Prefer the release matching the album tag; else the first listed.
        let rel = rec["releases"].as_array().and_then(|rels| {
            rels.iter()
                .find(|rel| release_matches_album(rel, want_album_norm))
                .or_else(|| rels.first())
        });
        if let Some(rel) = rel {
            id.album = rel["title"].as_str().map(String::from);
            id.release_mbid = rel["id"].as_str().map(String::from);
            // A year outside u16 is dropped rather than truncated into a plausible wrong answer,
            // matching what the Hub does with the same field.
            id.year = rel["date"]["year"]
                .as_u64()
                .and_then(|y| u16::try_from(y).ok());
            let (disc, track) = release_position(rel);
            id.disc_no = disc;
            id.track_no = track;
        }
    }
    Some(id)
}

/// Write a resolved identity onto the track (and its album), then place the file on disk.
async fn apply_identity(
    state: &AppState,
    r: &PendingRow,
    identity: &IdentifyResponse,
) -> anyhow::Result<()> {
    let year = identity.year.map(i64::from);
    let track_no = identity.track_no.map(i64::from);
    let disc_no = identity.disc_no.map(i64::from);

    // recording_mbid is overwritten (the album/title-matched pick is more reliable than any prior
    // guess); track/disc backfill only where the file tags lack them.
    sqlx::query(
        "UPDATE tracks SET acoustid = ?, \
         recording_mbid = COALESCE(?, recording_mbid), \
         track_no = COALESCE(track_no, ?), disc_no = COALESCE(disc_no, ?) WHERE id = ?",
    )
    .bind(&identity.acoustid)
    .bind(identity.recording_mbid.as_deref())
    .bind(track_no)
    .bind(disc_no)
    .bind(&r.id)
    .execute(&state.db)
    .await?;

    // Backfill album-level facts (year / release id) onto the album.
    // The album the fingerprint resolved is only useful to a track that HAS NONE — which is exactly
    // the branch this used to skip. Create it, then fall through to the same backfill so year and
    // release id land on it either way.
    let album_id = match (&r.album_id, &r.artist_id, identity.album.as_deref()) {
        (None, Some(artist_id), Some(album)) => match crate::index::attach_album_from_identity(
            &state.db,
            &r.id,
            artist_id,
            album,
            year,
            identity.release_mbid.as_deref(),
        )
        .await
        {
            Ok(id) => {
                if id.is_some() {
                    info!(track = %r.id, album, "identified an album for an untagged track");
                }
                id
            }
            Err(e) => {
                warn!(track = %r.id, error = %e, "attaching the identified album failed");
                None
            }
        },
        _ => r.album_id.clone(),
    };

    if let Some(album_id) = &album_id {
        sqlx::query(
            "UPDATE albums SET year = COALESCE(year, ?), \
             release_mbid = COALESCE(release_mbid, ?) WHERE id = ?",
        )
        .bind(year)
        .bind(identity.release_mbid.as_deref())
        .bind(album_id)
        .execute(&state.db)
        .await?;
    }

    // Now that the track has its real metadata, place it on disk (organize was gated earlier when
    // the track number was missing).
    if let Some((root, settings)) =
        crate::organize::library_settings(&state.db, &r.library_id).await
    {
        if let Err(e) = crate::organize::organize_file(
            &state.db,
            &r.library_id,
            &root,
            &settings,
            Path::new(&r.path),
        )
        .await
        {
            warn!(track = %r.id, error = %e, "organize after identify failed");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_highest_scoring_result() {
        let body = serde_json::json!({
            "status": "ok",
            "results": [
                { "id": "low-score", "score": 0.3, "recordings": [{ "id": "mbid-a" }] },
                { "id": "best-id",   "score": 0.91, "recordings": [{ "id": "mbid-b" }] }
            ]
        });
        let id = parse_lookup(&body, "", "").expect("should identify");
        assert_eq!(id.acoustid, "best-id");
        assert_eq!(id.recording_mbid.as_deref(), Some("mbid-b"));
    }

    #[test]
    fn handles_no_recordings_and_errors() {
        // A result without recordings → acoustid set, mbid None.
        let no_rec = serde_json::json!({
            "status": "ok",
            "results": [{ "id": "only-acoustid", "score": 0.8 }]
        });
        let id = parse_lookup(&no_rec, "", "").unwrap();
        assert_eq!(id.acoustid, "only-acoustid");
        assert_eq!(id.recording_mbid, None);

        // Non-ok status or empty results → None.
        assert!(parse_lookup(&serde_json::json!({ "status": "error" }), "", "").is_none());
        assert!(parse_lookup(
            &serde_json::json!({ "status": "ok", "results": [] }),
            "",
            ""
        )
        .is_none());
    }

    #[test]
    fn picks_album_matched_recording_and_position() {
        // Mirrors the real AcoustID shape for "Diablo": several candidate recordings; the right one
        // is the one whose release matches the file's album tag. That's how a FLAC and MP3 of the
        // same track converge on one recording id.
        let body = serde_json::json!({
            "status": "ok",
            "results": [{
                "id": "acid-1", "score": 0.99,
                "recordings": [
                    { "id": "wrong-comp", "title": "Diablo",
                      "releases": [{ "title": "Faces Era", "id": "rel-era", "date": {"year": 2021} }] },
                    { "id": "right-rec", "title": "Diablo",
                      "releases": [{ "title": "Faces", "id": "rel-faces", "date": {"year": 2014},
                                     "mediums": [{ "position": 1, "tracks": [{ "position": 13 }] }] }] }
                ]
            }]
        });
        let id = parse_lookup(&body, &normalize("Diablo"), &normalize("Faces")).unwrap();
        assert_eq!(id.recording_mbid.as_deref(), Some("right-rec"));
        assert_eq!(id.album.as_deref(), Some("Faces"));
        assert_eq!(id.release_mbid.as_deref(), Some("rel-faces"));
        assert_eq!(id.year, Some(2014));
        assert_eq!(id.track_no, Some(13));
        assert_eq!(id.disc_no, Some(1));
    }

    /// A year AcoustID reports outside `u16` is dropped, not truncated. A wrong-but-plausible year
    /// is worse than none: it silently sorts an album into the wrong era forever.
    #[test]
    fn absurd_years_are_dropped_rather_than_truncated() {
        let body = serde_json::json!({
            "status": "ok",
            "results": [{ "id": "a", "score": 1.0, "recordings": [{ "id": "r",
                "releases": [{ "title": "X", "id": "rel", "date": {"year": 70000} }] }] }]
        });
        assert_eq!(parse_lookup(&body, "", "").unwrap().year, None);
    }

    // -----------------------------------------------------------------------------------------
    // Whole passes: a real database, a stand-in for the Hub over HTTP and one for `fpcalc`.
    // -----------------------------------------------------------------------------------------

    use std::sync::{Arc, Mutex};

    use axum::response::IntoResponse;

    use crate::config::Config;

    /// The titles the Hub was asked about, in order.
    type Asked = Arc<Mutex<Vec<String>>>;

    /// A Hub that recognises the track called "Known" and has never heard of any other.
    async fn hub() -> (String, Asked) {
        let asked = Asked::default();
        let log = asked.clone();
        let app = axum::Router::new().route(
            "/v1/catalog/identify",
            axum::routing::post(move |axum::Json(req): axum::Json<IdentifyRequest>| {
                let title = req.title.unwrap_or_default();
                log.lock().unwrap().push(title.clone());
                async move {
                    if title != "Known" {
                        return axum::http::StatusCode::NO_CONTENT.into_response();
                    }
                    axum::Json(IdentifyResponse {
                        acoustid: "acid-1".into(),
                        album: Some("Faces".into()),
                        track_no: Some(13),
                        ..Default::default()
                    })
                    .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (base, asked)
    }

    /// A library paired to `hub`, holding one track without an album for each title.
    async fn library(hub: String, fpcalc: &str, titles: &[&str]) -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::embedded(dir.path().to_path_buf());
        config.backend_url = Some(hub);
        config.metadata_storage = MetadataStorage::Hub;
        config.acoustid.fpcalc_path = fpcalc.to_string();
        PairingCredentials {
            server_id: uuid::Uuid::nil(),
            server_api_key: "test-server-key".into(),
            management_token: "test-token".into(),
        }
        .save(dir.path())
        .unwrap();
        let state = AppState::new(&config).await.unwrap();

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
        for (i, title) in titles.iter().enumerate() {
            let (id, path) = (format!("t{i}"), format!("/music/{title}.flac"));
            run(
                "INSERT INTO files (content_hash, codec, sample_rate_hz, bit_depth, channels, \
                     lossless, duration_ms) VALUES (?, 'flac', 44100, 16, 2, 1, 215000)",
                &[&id],
            )
            .await;
            run(
                "INSERT INTO tracks (id, content_hash, title, title_norm, duration_ms, artist_id) \
                     VALUES (?1, ?1, ?2, ?2, 215000, 'ar')",
                &[&id, title],
            )
            .await;
            run(
                "INSERT INTO file_paths (id, content_hash, library_id, path) \
                     VALUES (?1, ?1, 'lib', ?2)",
                &[&id, &path],
            )
            .await;
            run(
                "INSERT INTO library_tracks (library_id, track_id) VALUES ('lib', ?)",
                &[&id],
            )
            .await;
        }
        (state, dir)
    }

    fn fake_fpcalc() -> String {
        let name = if cfg!(windows) {
            "fpcalc.cmd"
        } else {
            "fpcalc"
        };
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    async fn resolver(state: &AppState) -> Resolver {
        Resolver::pick(state, true).await.expect("paired to a Hub")
    }

    /// Tracks nothing is known about must not keep the ones behind them from their turn, however
    /// many there are: here the first two passes are full of them.
    #[tokio::test]
    async fn tracks_without_an_answer_make_room_for_the_next_ones() {
        let (hub, asked) = hub().await;
        let titles = ["Unknown 1", "broken", "Unknown 2", "Unknown 3", "Known"];
        let (state, _dir) = library(hub, &fake_fpcalc(), &titles).await;
        let resolver = resolver(&state).await;

        let mut passes = Vec::new();
        for _ in 0..4 {
            passes.push(identify_batch(&state, &resolver, 2).await.unwrap());
        }
        let tried: Vec<_> = passes.iter().map(|p| (p.tried, p.identified)).collect();
        assert_eq!(tried, [(2, 0), (2, 0), (1, 1), (0, 0)]);
        // Each once, and the file that could not be read never got as far as the Hub.
        assert_eq!(
            *asked.lock().unwrap(),
            ["Unknown 1", "Unknown 2", "Unknown 3", "Known"]
        );

        // The track without an album has one now, from its sound alone.
        let (acoustid, album, track_no): (String, String, i64) = sqlx::query_as(
            "SELECT t.acoustid, al.title, t.track_no FROM tracks t \
             JOIN albums al ON al.id = t.album_id WHERE t.title = 'Known'",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            (acoustid.as_str(), album.as_str(), track_no),
            ("acid-1", "Faces", 13)
        );

        // And the rest are not given up on: a day later the file is tried again, a month later all.
        for (days, due) in [(1, 1), (29, 4)] {
            sqlx::query("UPDATE tracks SET identify_after = identify_after - 86400 * ?")
                .bind(days)
                .execute(&state.db)
                .await
                .unwrap();
            let pass = identify_batch(&state, &resolver, BATCH).await.unwrap();
            assert_eq!((pass.tried, pass.failed), (due, 0), "{days} days on");
        }
    }

    /// Without the program no track is at fault: the pass ends at once, and every track is still due
    /// when the program is there.
    #[tokio::test]
    async fn a_missing_fpcalc_ends_the_pass_and_costs_no_track_its_turn() {
        let (hub, asked) = hub().await;
        let (mut state, _dir) =
            library(hub, "no-such-program-as-fpcalc", &["Unknown", "Known"]).await;
        let resolver = resolver(&state).await;

        let err = identify_batch(&state, &resolver, BATCH).await.unwrap_err();
        assert!(err.is::<FpcalcMissing>(), "{err:#}");
        assert!(asked.lock().unwrap().is_empty());

        let mut config = (*state.config).clone();
        config.acoustid.fpcalc_path = fake_fpcalc();
        state.config = Arc::new(config);
        let pass = identify_batch(&state, &resolver, BATCH).await.unwrap();
        assert_eq!((pass.tried, pass.identified), (2, 1));
    }

    /// A Hub that is down teaches nothing about a track, so it is asked again soon, not in a month.
    #[tokio::test]
    async fn a_failed_lookup_is_tried_again_within_the_hour() {
        let (state, _dir) = library("http://127.0.0.1:9".into(), &fake_fpcalc(), &["Known"]).await;
        let resolver = resolver(&state).await;
        let pass = identify_batch(&state, &resolver, BATCH).await.unwrap();
        assert_eq!((pass.tried, pass.failed), (1, 1));
        let wait: i64 = sqlx::query_scalar("SELECT identify_after - unixepoch() FROM tracks")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert!((3_000..=3_600).contains(&wait), "{wait} s");
    }
}
