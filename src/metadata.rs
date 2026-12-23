//! Metadata extraction and fingerprinting.
//!
//! `probe(path)` reads tags with `lofty` and probes the codec/container with `symphonia`, then
//! computes the SHA-256 content hash. The result maps directly to the SQLite `tracks` row.
//!
//! AcoustID (chromaprint) fingerprinting lives in [`crate::fingerprint`] as a background pass;
//! content_hash and normalized metadata computed here remain the synchronous match signals.

use std::io::Read;
use std::path::Path;

use lofty::ape::ApeTag;
use lofty::config::{ParseOptions, ParsingMode};
use lofty::ogg::tag::VorbisComments;
use lofty::picture::PictureType;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag, TagType};
use sha2::{Digest, Sha256};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTagKey};
use symphonia::core::probe::{Hint, ProbeResult};

/// Embedded album art lifted from a file's tags, deduped by content hash.
#[derive(Debug, Clone)]
pub struct CoverArt {
    /// Raw image bytes.
    pub data: Vec<u8>,
    /// MIME type, e.g. `image/jpeg`.
    pub mime: String,
    /// Hex SHA-256 of the image bytes, used to dedupe art across an album or library.
    pub hash: String,
}

/// Everything extracted from a single audio file.
#[derive(Debug, Clone)]
pub struct ProbedTrack {
    pub title: String,
    pub artist: String,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub total_tracks: Option<u32>,
    pub total_discs: Option<u32>,
    pub composer: Option<String>,
    pub comment: Option<String>,
    pub isrc: Option<String>,
    /// Record label / publisher.
    pub label: Option<String>,
    pub bpm: Option<u32>,
    /// Whether the album is a compilation ("various artists").
    pub compilation: bool,
    /// Content advisory from the iTunes/ID3 rating tag: `"explicit"` / `"clean"`, `None` if unrated.
    pub advisory: Option<String>,
    /// Unsynchronized lyrics, if embedded.
    pub lyrics: Option<String>,
    /// MusicBrainz IDs embedded in the tags (Picard-tagged libraries). Save a network lookup.
    pub recording_mbid: Option<String>,
    pub release_mbid: Option<String>,
    pub mb_artist_id: Option<String>,
    /// Embedded front-cover art, if any.
    pub cover: Option<CoverArt>,
    /// Codec name, lowercase. e.g. `flac`, `mp3`, `alac`, `aac`, `vorbis`, `opus`, `pcm`.
    pub codec: String,
    pub sample_rate_hz: u32,
    pub bit_depth: u32,
    pub channels: u32,
    pub lossless: bool,
    /// Spatial or Atmos track, flagged passthrough_only and never transcoded.
    pub spatial: bool,
    pub duration_ms: u32,
    /// Hex SHA-256 of raw file bytes. Used for exact-file match and integrity checks.
    pub content_hash: String,
    // Normalized versions for fuzzy own-copy matching.
    pub artist_norm: String,
    pub title_norm: String,
    pub album_norm: Option<String>,
}

/// Probe an audio file: extract tags, codec info, and compute the content hash.
pub fn probe(path: &Path) -> anyhow::Result<ProbedTrack> {
    // Tags (lofty). A field it can't make sense of, like a date with the day first, fails the whole
    // file. The second try leaves such a field out instead: the music is fine, and so are the others.
    let read = |mode| {
        Probe::open(path)
            .map_err(|e| anyhow::anyhow!("lofty open '{path:?}': {e}"))?
            .options(ParseOptions::new().parsing_mode(mode))
            .read()
            .map_err(|e| anyhow::anyhow!("lofty read '{path:?}': {e}"))
    };
    let (tagged, incomplete) = match read(ParseOptions::DEFAULT_PARSING_MODE) {
        Ok(tagged) => (tagged, false),
        Err(e) => (read(ParsingMode::Relaxed).map_err(|_| e)?, true),
    };

    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let title = tag
        .and_then(|t| t.title().map(|v| v.to_string()))
        .unwrap_or_else(|| stem(path));
    // Preserve multiple discrete artist values (e.g. ID3v2.4 multi-value frames) by joining with
    // "; ", which the Hub splits back into individual artist profiles. Falls back to the single
    // accessor, then to a placeholder.
    let artist = tag
        .map(|t| {
            t.get_strings(ItemKey::TrackArtist)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|s| !s.is_empty())
        .or_else(|| tag.and_then(|t| t.artist().map(|v| v.to_string())))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown Artist".to_string());
    let album_artist = tag.and_then(|t| t.get_string(ItemKey::AlbumArtist).map(String::from));
    let album = tag.and_then(|t| t.album().map(|v| v.to_string()));
    let year = tag.and_then(year_of);
    let genre = tag.and_then(|t| t.genre().map(|v| v.to_string()));
    let track_no = tag.and_then(|t| t.track());
    let disc_no = tag.and_then(|t| t.disk());
    let total_tracks = tag.and_then(|t| t.track_total());
    let total_discs = tag.and_then(|t| t.disk_total());

    let str_tag = |key: ItemKey| tag.and_then(|t| t.get_string(key).map(String::from));
    let composer = str_tag(ItemKey::Composer);
    let comment = str_tag(ItemKey::Comment);
    let isrc = str_tag(ItemKey::Isrc);
    // ID3v2 has one frame for both, which lofty hands out as the publisher, and some FLACs only name
    // a publisher.
    let label = str_tag(ItemKey::Label).or_else(|| str_tag(ItemKey::Publisher));
    let lyrics = str_tag(ItemKey::Lyrics);
    let bpm = str_tag(ItemKey::Bpm)
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| v.round() as u32);
    let compilation = str_tag(ItemKey::FlagCompilation)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    // iTunes/ID3 advisory rating: "1" = explicit, "2" = clean, "0"/absent = unrated. lofty maps
    // the ID3v2 `ITUNESADVISORY` frame and MP4 `rtng` atom to `ParentalAdvisory`, but has no
    // Vorbis-comment mapping, so fall back to the raw `ITUNESADVISORY` key for FLAC/OGG (and APE).
    let advisory = str_tag(ItemKey::ParentalAdvisory)
        .or_else(|| tag.and_then(|t| unmapped(t, "ITUNESADVISORY")))
        .and_then(|v| match v.trim() {
            "1" => Some("explicit".to_string()),
            "2" => Some("clean".to_string()),
            _ => None,
        });
    let recording_mbid = str_tag(ItemKey::MusicBrainzRecordingId);
    let release_mbid = str_tag(ItemKey::MusicBrainzReleaseId);
    let mb_artist_id = str_tag(ItemKey::MusicBrainzArtistId);
    // Embedded art first, then the folder's own image. Files that arrive from a downloader routinely
    // carry no embedded picture and a `cover.jpg` beside them instead — without this the track looks
    // artless, and the Hub goes off to fetch from fanart.tv something that was already sitting on
    // disk, usually at lower resolution than the file on disk.
    let cover = tag.and_then(extract_cover).or_else(|| sidecar_cover(path));

    // Codec probe (symphonia).
    let file = std::fs::File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| anyhow::anyhow!("symphonia probe '{path:?}': {e}"))?;

    let year = year.or_else(|| incomplete.then(|| year_left_out(&mut probed)).flatten());

    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow::anyhow!("no audio track in '{path:?}'"))?;

    let params = &track.codec_params;
    let codec = codec_name(params.codec);
    let sample_rate_hz = params.sample_rate.unwrap_or(44100);
    let bit_depth = params.bits_per_sample.unwrap_or(16) as u32;
    let channels = params.channels.map(|c| c.count() as u32).unwrap_or(2);
    let duration_ms = params
        .time_base
        .zip(params.n_frames)
        .map(|(tb, frames)| {
            let secs = frames as f64 * tb.numer as f64 / tb.denom as f64;
            (secs * 1000.0) as u32
        })
        .unwrap_or(0);

    let lossless = is_lossless(&codec);
    let spatial = is_spatial(&codec, path);

    // Content hash (SHA-256).
    let mut raw = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = raw.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let content_hash = hex::encode(hasher.finalize());

    Ok(ProbedTrack {
        artist_norm: normalize(&artist),
        title_norm: normalize(&title),
        album_norm: album.as_deref().map(normalize),
        title,
        artist,
        album_artist,
        album,
        year,
        genre,
        track_no,
        disc_no,
        total_tracks,
        total_discs,
        composer,
        comment,
        isrc,
        label,
        bpm,
        compilation,
        advisory,
        lyrics,
        recording_mbid,
        release_mbid,
        mb_artist_id,
        cover,
        codec,
        sample_rate_hz,
        bit_depth,
        channels,
        lossless,
        spatial,
        duration_ms,
        content_hash,
    })
}

/// Names a folder image goes by, in the order they win.
///
/// `cover` before `folder` before `front` because that is the order of intent: `cover` is what
/// taggers and downloaders write deliberately, `folder` is what Windows Media Player leaves behind,
/// and the rest are ripper fallbacks. Compared lowercased, so `Cover.JPG` matches.
const SIDECAR_NAMES: [&str; 4] = ["cover", "folder", "front", "album"];
const SIDECAR_EXTS: [&str; 4] = ["jpg", "jpeg", "png", "webp"];

/// The album folder's own cover image, for tracks that carry none of their own.
///
/// Read per track rather than cached per directory: a scan is I/O-bound on the audio files anyway,
/// the OS page cache makes the repeat reads nearly free, and a per-directory cache would need
/// invalidating by the watcher on every art change. Hashed exactly like embedded art, so dedup
/// treats the two identically and an album whose tracks share one folder image stores it once.
fn sidecar_cover(path: &Path) -> Option<CoverArt> {
    let dir = path.parent()?;
    let mut best: Option<(usize, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let candidate = entry.path();
        let (Some(stem), Some(ext)) = (
            candidate.file_stem().and_then(|s| s.to_str()),
            candidate.extension().and_then(|e| e.to_str()),
        ) else {
            continue;
        };
        if !SIDECAR_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
            continue;
        }
        // Rank is the position in SIDECAR_NAMES, so a folder holding both `cover.jpg` and
        // `folder.jpg` resolves the same way on every scan rather than by readdir order.
        let stem = stem.to_ascii_lowercase();
        if let Some(rank) = SIDECAR_NAMES.iter().position(|n| *n == stem) {
            if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                best = Some((rank, candidate));
            }
        }
    }

    let data = std::fs::read(best?.1).ok()?;
    // Sniffed from the bytes, not the extension: a .jpg that is really a PNG is common, and the
    // stored MIME is what a browser is told when it renders the art. No match means no art rather
    // than art that will not display.
    let mime = infer_image_mime(&data)?.to_string();
    let hash = hex::encode(Sha256::digest(&data));
    Some(CoverArt { data, mime, hash })
}

fn infer_image_mime(data: &[u8]) -> Option<&'static str> {
    const JPEG: [u8; 3] = [0xFF, 0xD8, 0xFF];
    const PNG: [u8; 4] = [0x89, 0x50, 0x4E, 0x47];
    const RIFF: [u8; 4] = [0x52, 0x49, 0x46, 0x46];
    const WEBP: [u8; 4] = [0x57, 0x45, 0x42, 0x50];
    if data.starts_with(&JPEG) {
        return Some("image/jpeg");
    }
    if data.starts_with(&PNG) {
        return Some("image/png");
    }
    if data.starts_with(&RIFF) && data.len() >= 12 && data[8..12] == WEBP {
        return Some("image/webp");
    }
    None
}

/// Pick the front cover (or first available picture) from a tag and hash it for dedup.
fn extract_cover(tag: &Tag) -> Option<CoverArt> {
    let pics = tag.pictures();
    let pic = pics
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .or_else(|| pics.first())?;
    let data = pic.data().to_vec();
    if data.is_empty() {
        return None;
    }
    let mime = pic
        .mime_type()
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "image/jpeg".to_string());
    let hash = hex::encode(Sha256::digest(&data));
    Some(CoverArt { data, mime, hash })
}

/// The release year. A `YEAR` of its own wins over the full date, and any date with a year in it will
/// do: lofty's own `date()` prefers the other one and is stricter about the rest of it.
fn year_of(tag: &Tag) -> Option<u32> {
    tag.get_string(ItemKey::Year)
        .or_else(|| tag.get_string(ItemKey::RecordingDate))
        .and_then(year_in)
}

/// The year in a date: the four digits it starts with, or else the first four that stand by
/// themselves, as in `17-05-2003`.
fn year_in(date: &str) -> Option<u32> {
    let digits = |s: &&str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit());
    date.trim_start()
        .get(..4)
        .filter(digits)
        .or_else(|| date.split(|c: char| !c.is_ascii_digit()).find(digits))?
        .parse()
        .ok()
}

/// The year of an ID3 date that lofty left out. symphonia has it too, the way it was written.
fn year_left_out(probed: &mut ProbeResult) -> Option<u32> {
    let metadata = probed.metadata.get()?;
    let tags = metadata.current()?.tags();
    tags.iter()
        // `TDAT` (`TDA` in the oldest tags) counts as a date as well, but it is a day and a month:
        // 1705 is no year.
        .filter(|t| t.std_key == Some(StandardTagKey::Date) && !t.key.starts_with("TDA"))
        .find_map(|t| year_in(&t.value.to_string()))
}

/// A field lofty has no key for, by the name it has in the file. The generic [`Tag`] keeps those out
/// of reach, so this goes through the format's own type.
fn unmapped(tag: &Tag, key: &str) -> Option<String> {
    match tag.tag_type() {
        TagType::VorbisComments => VorbisComments::from(tag.clone()).get(key).map(String::from),
        TagType::Ape => ApeTag::from(tag.clone())
            .get(key)
            .and_then(|item| item.value().text().map(String::from)),
        _ => None,
    }
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string()
}

/// Simple normalization: lowercase + collapse whitespace + strip common punctuation.
pub fn normalize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Qualifiers that mark the SAME album with extra/changed tracks, folded into the base album (the
/// edition is kept on the track), so e.g. "X" and "X (Deluxe)" share one album.
const EDITION_KEYWORDS: &[&str] = &[
    "deluxe",
    "expanded",
    "special",
    "anniversary",
    "collector",
    "complete",
    "definitive",
    "ultimate",
    "platinum",
    "bonus",
];
/// Qualifiers that mark a genuinely DIFFERENT work: never folded (kept as a distinct album). This
/// includes remasters/reissues: they're an ALTERNATE master of the same tracks, not bonus content, so
/// folding them would make dedupe collide them with the originals (keeping only one master) or list
/// every track twice. Keeping them separate preserves the original AND every remaster as its own album.
const VERSION_KEYWORDS: &[&str] = &[
    "live",
    "acoustic",
    "instrumental",
    "remix",
    "demo",
    "karaoke",
    "mono",
    "stereo",
    "commentary",
    "cappella",
    "acapella",
    "unplugged",
    "orchestral",
    "session",
    "remaster",
    "reissue",
];

/// Split an album title into `(base_title, edition)`. A trailing `(…)`/`[…]` edition qualifier
/// ("Deluxe", "Special Edition", …) is pulled off so those tracks fold into the base album; "version"
/// qualifiers (Live, Acoustic, Remaster, …) and ordinary parentheses (years, "Pt. 2", "feat. …") are
/// left intact so genuinely-different works (including remasters/reissues) stay separate.
pub fn parse_edition(title: &str) -> (String, Option<String>) {
    let trimmed = title.trim();
    let Some((base, inner)) = trailing_bracket(trimmed) else {
        return (trimmed.to_string(), None);
    };
    let low = inner.to_lowercase();
    if VERSION_KEYWORDS.iter().any(|k| low.contains(k)) {
        return (trimmed.to_string(), None);
    }
    let is_edition = EDITION_KEYWORDS.iter().any(|k| low.contains(k))
        || low.ends_with("edition")
        || low.ends_with("version");
    let base = base.trim();
    if is_edition && !base.is_empty() {
        (base.to_string(), Some(inner.trim().to_string()))
    } else {
        (trimmed.to_string(), None)
    }
}

/// Split an album title into `(base_title, version)` where version is `Some("instrumental")` /
/// `Some("live")` when the TRAILING bracket marks one — "X (Instrumental)", "X [Live at Wembley
/// 1986]". Aligned with the Hub's `classify_version`: only instrumental/live count as versions
/// here; everything else (remaster, acoustic, years, "feat. …") returns `(title, None)`. Matching
/// is token-based, not substring, so "X (Delivered)" or "X (Alive)" never match. Backs the
/// `{version}` organize template variable; album identity (title_normalized) is untouched.
pub fn parse_version(title: &str) -> (String, Option<&'static str>) {
    let trimmed = title.trim();
    let Some((base, inner)) = trailing_bracket(trimmed) else {
        return (trimmed.to_string(), None);
    };
    let base = base.trim();
    if base.is_empty() {
        return (trimmed.to_string(), None);
    }
    let low = inner.to_lowercase();
    let mut tokens = low
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty());
    let version = if tokens
        .clone()
        .any(|t| t == "instrumental" || t == "instrumentals")
    {
        Some("instrumental")
    } else if tokens.any(|t| t == "live") {
        Some("live")
    } else {
        None
    };
    match version {
        Some(v) => (base.to_string(), Some(v)),
        None => (trimmed.to_string(), None),
    }
}

/// Extract a trailing `(…)` or `[…]` group as `(before, inner)`; `None` if the string doesn't end in
/// a closing bracket.
fn trailing_bracket(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_end();
    let (open, close) = match s.chars().last()? {
        ')' => ('(', ')'),
        ']' => ('[', ']'),
        _ => return None,
    };
    let open_idx = s.rfind(open)?;
    Some((
        &s[..open_idx],
        &s[open_idx + open.len_utf8()..s.len() - close.len_utf8()],
    ))
}

fn is_lossless(codec: &str) -> bool {
    matches!(
        codec,
        "flac" | "alac" | "pcm" | "wav" | "aiff" | "ape" | "wavpack"
    )
}

fn is_spatial(codec: &str, path: &Path) -> bool {
    // E-AC-3 JOC (Atmos) or TrueHD with Atmos object track. This is simplified and flags by
    // codec name; full detection would inspect the bitstream.
    if matches!(codec, "eac3" | "truehd") {
        return true;
    }
    // Dolby Atmos in MP4/M4A, checked by extension for now.
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("atmos") {
            return true;
        }
    }
    false
}

fn codec_name(codec: symphonia::core::codecs::CodecType) -> String {
    use symphonia::core::codecs::*;
    match codec {
        CODEC_TYPE_FLAC => "flac",
        CODEC_TYPE_MP3 => "mp3",
        CODEC_TYPE_AAC => "aac",
        CODEC_TYPE_ALAC => "alac",
        CODEC_TYPE_VORBIS => "vorbis",
        CODEC_TYPE_OPUS => "opus",
        CODEC_TYPE_PCM_S16LE | CODEC_TYPE_PCM_S16BE | CODEC_TYPE_PCM_S24LE
        | CODEC_TYPE_PCM_S24BE | CODEC_TYPE_PCM_S32LE | CODEC_TYPE_PCM_S32BE
        | CODEC_TYPE_PCM_F32LE | CODEC_TYPE_PCM_F32BE => "pcm",
        _ => "unknown",
    }
    .to_string()
}

/// The canonical facts a download job already knew, written into the file itself.
///
/// `None` leaves the file's existing value alone — we only overwrite what we actually know.
#[derive(Default)]
pub struct CanonicalTags<'a> {
    pub title: Option<&'a str>,
    pub album: Option<&'a str>,
    pub track_no: Option<u16>,
    pub disc_no: Option<u16>,
    pub isrc: Option<&'a str>,
    pub recording_mbid: Option<&'a str>,
    pub release_mbid: Option<&'a str>,
}

impl CanonicalTags<'_> {
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.album.is_none()
            && self.track_no.is_none()
            && self.disc_no.is_none()
            && self.isrc.is_none()
            && self.recording_mbid.is_none()
            && self.release_mbid.is_none()
    }
}

/// Write canonical metadata into a file's tags.
///
/// **Order matters to the caller, not to this function.** `content_hash` is a SHA-256 of the whole
/// file, tags included, so retagging changes a track's identity. Do this BEFORE the file is
/// indexed — tagging afterwards makes the next scan compute a different hash, insert a second track
/// row and orphan the first.
///
/// Writes in place. lofty rewrites only the tag block, and the alternative — copy, tag, rename —
/// costs a full duplicate of every imported file for a failure mode (interrupted mid-write) that
/// leaves a re-downloadable file damaged rather than anything unrecoverable.
pub fn write_canonical_tags(path: &Path, want: &CanonicalTags<'_>) -> anyhow::Result<()> {
    if want.is_empty() {
        return Ok(());
    }
    let mut tagged = Probe::open(path)?.read()?;
    let kind = tagged.primary_tag_type();
    if tagged.primary_tag().is_none() {
        tagged.insert_tag(Tag::new(kind));
    }
    let tag = tagged
        .primary_tag_mut()
        .ok_or_else(|| anyhow::anyhow!("no writable tag for {}", path.display()))?;

    let mut set = |key: ItemKey, value: Option<String>| {
        if let Some(v) = value.filter(|v| !v.trim().is_empty()) {
            tag.insert_text(key, v);
        }
    };
    set(ItemKey::TrackTitle, want.title.map(str::to_string));
    set(ItemKey::AlbumTitle, want.album.map(str::to_string));
    set(ItemKey::TrackNumber, want.track_no.map(|n| n.to_string()));
    set(ItemKey::DiscNumber, want.disc_no.map(|n| n.to_string()));
    set(ItemKey::Isrc, want.isrc.map(str::to_string));
    set(
        ItemKey::MusicBrainzRecordingId,
        want.recording_mbid.map(str::to_string),
    );
    set(
        ItemKey::MusicBrainzReleaseId,
        want.release_mbid.map(str::to_string),
    );

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    tagged.save_to(&mut file, lofty::config::WriteOptions::default())?;
    Ok(())
}

#[cfg(test)]
mod canonical_tag_tests {
    use super::*;

    /// A real (tiny, silent) FLAC, so lofty writes a genuine tag block rather than a stub and the
    /// test exercises the same reader the scanner uses.
    const TINY_FLAC: &[u8] = include_bytes!("testdata/tiny.flac");

    fn fixture(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("chordia-tagtest");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, TINY_FLAC).unwrap();
        path
    }

    /// The round trip that makes this fix durable: canonical facts go into the FILE, and `probe` —
    /// what the scanner calls — reads them back. Correcting only the database left the file still
    /// saying "Back On Top 24", so a forced re-index read the wrong title straight back out.
    #[test]
    fn canonical_tags_survive_a_reprobe() {
        let path = fixture("roundtrip.flac");
        write_canonical_tags(
            &path,
            &CanonicalTags {
                title: Some("Historic Cemetery"),
                album: Some("Back on Top"),
                track_no: Some(6),
                disc_no: Some(1),
                isrc: Some("USAT21703201"),
                recording_mbid: Some("eeb02927-7e25-47d4-b142-287c38e0241c"),
                release_mbid: Some("0c2ff228-c00c-4c17-bd57-4536a5201ac4"),
            },
        )
        .expect("write tags");

        let got = probe(&path).expect("probe after");
        assert_eq!(got.title, "Historic Cemetery");
        assert_eq!(got.album.as_deref(), Some("Back on Top"));
        assert_eq!(got.track_no, Some(6));
        assert_eq!(got.disc_no, Some(1));
        assert_eq!(got.isrc.as_deref(), Some("USAT21703201"));
        assert_eq!(
            got.recording_mbid.as_deref(),
            Some("eeb02927-7e25-47d4-b142-287c38e0241c")
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Why the caller must retag BEFORE indexing. `content_hash` covers the whole file, tags
    /// included, so writing tags moves a track's identity — do it after the scan and the next pass
    /// computes a different hash, inserts a second row and orphans the first.
    #[test]
    fn retagging_moves_the_content_hash() {
        let path = fixture("hash.flac");
        let before = probe(&path).expect("probe before").content_hash;
        write_canonical_tags(
            &path,
            &CanonicalTags {
                album: Some("Back on Top"),
                ..Default::default()
            },
        )
        .expect("write tags");
        let after = probe(&path).expect("probe after").content_hash;
        assert_ne!(before, after, "tags are inside the content hash");
        let _ = std::fs::remove_file(&path);
    }

    /// Knowing nothing must write nothing. An empty request that still rewrote the file would move
    /// every import's content hash for no reason at all.
    #[test]
    fn an_empty_request_never_touches_the_file() {
        let path = fixture("untouched.flac");
        let before = probe(&path).expect("probe before").content_hash;
        write_canonical_tags(&path, &CanonicalTags::default()).expect("no-op");
        assert_eq!(probe(&path).expect("probe after").content_hash, before);
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;

    /// One 0.3 second silent file per kind of tag (ID3v2, Vorbis comments in FLAC and Ogg, MP4), all
    /// tagged alike by ffmpeg. What a tag is called inside the file differs per format, and so does
    /// what a new version of lofty changes about it.
    const TAGGED: [(&str, &[u8]); 4] = [
        ("tagged.mp3", include_bytes!("testdata/tagged.mp3")),
        ("tagged.flac", include_bytes!("testdata/tagged.flac")),
        ("tagged.ogg", include_bytes!("testdata/tagged.ogg")),
        ("tagged.m4a", include_bytes!("testdata/tagged.m4a")),
    ];

    fn each(check: impl Fn(&str, &Path)) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, bytes) in TAGGED {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).expect("write");
            check(name, &path);
        }
    }

    #[test]
    fn every_format_reads_the_same_tags() {
        each(|name, path| {
            let got = probe(path).expect(name);
            assert_eq!(got.title, "Título", "{name}");
            assert_eq!(got.artist, "ArtistA;ArtistB", "{name}");
            assert_eq!(got.album.as_deref(), Some("The_Album"), "{name}");
            assert_eq!(got.album_artist.as_deref(), Some("Various"), "{name}");
            assert_eq!(got.genre.as_deref(), Some("Rock"), "{name}");
            assert_eq!(got.composer.as_deref(), Some("Comp"), "{name}");
            // Written as "3/12" and "1/2".
            assert_eq!(
                (got.track_no, got.total_tracks, got.disc_no, got.total_discs),
                (Some(3), Some(12), Some(1), Some(2)),
                "{name}"
            );
            assert!(got.compilation, "{name}");
            // The FLAC also has a YEAR of 1999, which wins over its DATE of 2003-05-17.
            let year = if name == "tagged.flac" { 1999 } else { 2003 };
            assert_eq!(got.year, Some(year), "{name}");
            // ffmpeg writes no publisher or advisory into an MP4, and no picture into an Ogg.
            let label = (name != "tagged.m4a").then_some("Label");
            assert_eq!(got.label.as_deref(), label, "{name}");
            let explicit = (name != "tagged.m4a").then_some("explicit");
            assert_eq!(got.advisory.as_deref(), explicit, "{name}");
            let picture = (name != "tagged.ogg").then_some("image/png");
            assert_eq!(got.cover.map(|c| c.mime).as_deref(), picture, "{name}");
        });
    }

    /// A date is free text to whoever tags a file, and day first is how much of the world writes one.
    #[test]
    fn a_date_in_another_order_keeps_the_file_and_its_year() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dates = [
            ("17-05-2003", Some(2003)),
            ("05/17/2003", Some(2003)),
            ("2003/05/17", Some(2003)),
            ("17 V  2003", Some(2003)),
            ("no idea :(", None),
        ];
        for (name, file) in [
            ("day-first.mp3", TAGGED[0].1),
            ("day-first.m4a", TAGGED[3].1),
        ] {
            let at = file
                .windows(10)
                .position(|w| w == b"2003-05-17")
                .expect("the date in the sample");
            for (date, year) in dates {
                let mut bytes = file.to_vec();
                bytes[at..at + date.len()].copy_from_slice(date.as_bytes());
                let path = dir.path().join(name);
                std::fs::write(&path, bytes).expect("write");
                let got = probe(&path).unwrap_or_else(|e| panic!("{name} with {date}: {e}"));
                assert_eq!(got.year, year, "{name} with {date}");
                // The rest of the tag is as good as ever.
                assert_eq!(got.title, "Título", "{name} with {date}");
                assert_eq!(got.track_no, Some(3), "{name} with {date}");
                assert!(got.cover.is_some(), "{name} with {date}");
            }
        }
    }

    /// ID3v2.3 keeps the year and the day apart: `TYER` is the year and `TDAT` is 1705 for the 17th
    /// of May, which must not be taken for one.
    #[test]
    fn a_day_is_never_taken_for_the_year() {
        let mp3 = TAGGED[0].1;
        let size = mp3[6..10].iter().fold(0, |n, b| (n << 7) | usize::from(*b));
        let dir = tempfile::tempdir().expect("tempdir");
        for (tyer, year) in [("17-05-2003", Some(2003)), ("no idea :(", None)] {
            let mut frames = Vec::new();
            for (id, text) in [("TDAT", "1705"), ("TYER", tyer), ("TIT2", "Old tag")] {
                frames.extend_from_slice(id.as_bytes());
                frames.extend_from_slice(&(text.len() as u32 + 1).to_be_bytes());
                frames.extend_from_slice(&[0, 0, 0]);
                frames.extend_from_slice(text.as_bytes());
            }
            let mut bytes = b"ID3\x03\0\0\0\0\0".to_vec();
            bytes.push(frames.len() as u8);
            bytes.extend_from_slice(&frames);
            bytes.extend_from_slice(&mp3[10 + size..]);
            let path = dir.path().join("old.mp3");
            std::fs::write(&path, bytes).expect("write");
            let got = probe(&path).unwrap_or_else(|e| panic!("{tyer}: {e}"));
            assert_eq!(got.title, "Old tag", "{tyer}");
            assert_eq!(got.year, year, "{tyer}");
        }
    }

    #[test]
    fn written_tags_come_back_and_the_rest_stays() {
        each(|name, path| {
            write_canonical_tags(
                path,
                &CanonicalTags {
                    title: Some("New title"),
                    track_no: Some(7),
                    isrc: Some("GBAYE0601498"),
                    recording_mbid: Some("eeb02927-7e25-47d4-b142-287c38e0241c"),
                    release_mbid: Some("0c2ff228-c00c-4c17-bd57-4536a5201ac4"),
                    ..Default::default()
                },
            )
            .expect(name);
            let got = probe(path).expect(name);
            assert_eq!(got.title, "New title", "{name}");
            assert_eq!(got.track_no, Some(7), "{name}");
            assert_eq!(got.isrc.as_deref(), Some("GBAYE0601498"), "{name}");
            assert_eq!(
                got.recording_mbid.as_deref(),
                Some("eeb02927-7e25-47d4-b142-287c38e0241c"),
                "{name}"
            );
            assert_eq!(
                got.release_mbid.as_deref(),
                Some("0c2ff228-c00c-4c17-bd57-4536a5201ac4"),
                "{name}"
            );
            // Not asked for, so left as they were: the advisory is the one lofty has no key for.
            assert_eq!(got.album.as_deref(), Some("The_Album"), "{name}");
            let explicit = (name != "tagged.m4a").then_some("explicit");
            assert_eq!(got.advisory.as_deref(), explicit, "{name}");
            assert_eq!(got.cover.is_some(), name != "tagged.ogg", "{name}");
        });
    }
}

#[cfg(test)]
mod sidecar_tests {
    use super::{infer_image_mime, sidecar_cover};
    use std::fs;

    /// Smallest bytes that identify each format. Only the magic matters here — nothing decodes these.
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00];
    const PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    fn dir_with(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, bytes) in files {
            fs::write(dir.path().join(name), bytes).expect("write");
        }
        dir
    }

    #[test]
    fn finds_the_folder_image_beside_the_track() {
        let dir = dir_with(&[("cover.jpg", JPEG)]);
        let cover = sidecar_cover(&dir.path().join("01 - Track.flac")).expect("cover");
        assert_eq!(cover.mime, "image/jpeg");
        assert!(!cover.hash.is_empty());
    }

    /// The whole point of the feature: a downloader's output has no embedded art, so an album with
    /// nothing beside it must still come back empty rather than pretending.
    #[test]
    fn no_image_means_no_cover() {
        let dir = dir_with(&[("notes.txt", b"nothing here")]);
        assert!(sidecar_cover(&dir.path().join("01 - Track.flac")).is_none());
    }

    /// Deterministic across scans. readdir order is not stable, so without the ranking a folder
    /// holding both files could switch cover between runs and re-sync art to the Hub every time.
    #[test]
    fn cover_wins_over_folder() {
        let dir = dir_with(&[("folder.png", PNG), ("cover.jpg", JPEG)]);
        let picked = sidecar_cover(&dir.path().join("t.flac")).expect("cover");
        assert_eq!(picked.mime, "image/jpeg", "cover.jpg outranks folder.png");
    }

    #[test]
    fn case_and_extension_do_not_matter() {
        let dir = dir_with(&[("Folder.PNG", PNG)]);
        assert_eq!(
            sidecar_cover(&dir.path().join("t.flac"))
                .expect("cover")
                .mime,
            "image/png"
        );
    }

    /// Sniffed from the bytes, never the extension. Mislabelled art is common, and the stored MIME
    /// is what a browser is told when it renders it.
    #[test]
    fn a_png_named_jpg_is_still_a_png() {
        let dir = dir_with(&[("cover.jpg", PNG)]);
        assert_eq!(
            sidecar_cover(&dir.path().join("t.flac"))
                .expect("cover")
                .mime,
            "image/png"
        );
    }

    /// Better no art than art that will not display.
    #[test]
    fn a_text_file_named_cover_is_not_art() {
        let dir = dir_with(&[("cover.jpg", b"this is not an image")]);
        assert!(sidecar_cover(&dir.path().join("t.flac")).is_none());
        assert!(infer_image_mime(b"this is not an image").is_none());
    }

    /// Same bytes, same hash — so an album whose tracks all share one folder image stores it once,
    /// exactly as embedded art already dedupes.
    #[test]
    fn every_track_in_the_folder_hashes_to_one_cover() {
        let dir = dir_with(&[("cover.jpg", JPEG)]);
        let a = sidecar_cover(&dir.path().join("01.flac")).expect("a");
        let b = sidecar_cover(&dir.path().join("02.flac")).expect("b");
        assert_eq!(a.hash, b.hash);
    }
}
