use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, header};
use axum::response::Response;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::{ApiResult, Ctx, Reply, ok};
use crate::server::utils::error::ApiError;
use crate::server::utils::lyrics;
use crate::server::utils::model::{ItemKind, kind_of_for};
use crate::server::utils::scanner::tags::read_cover;
use crate::server::utils::state::AppState;
use crate::server::utils::transcode::Format;

struct SongFile {
    id: String,
    mtime: i64,
    bitrate: i64,
    duration_ms: i64,
    path: PathBuf,
    content_type: String,
    title: String,
    suffix: String,
}

fn song_file(conn: &Connection, uid: Option<&str>, id: &str) -> Result<SongFile, ApiError> {
    if let Some(uid) = uid
        && let Some(library) = crate::server::utils::db::libraries::song_library(conn, id)?
        && !crate::server::utils::db::libraries::can_access(conn, uid, library)?
    {
        return Err(ApiError::not_found("song"));
    }
    let song = conn
        .query_row(
            "SELECT path, content_type, title, suffix, mtime, bitrate, duration_ms FROM songs WHERE id = ?1",
            [id],
            |r| {
                Ok(SongFile {
                    id: id.to_string(),
                    mtime: r.get(4)?,
                    bitrate: r.get(5)?,
                    duration_ms: r.get(6)?,
                    path: PathBuf::from(r.get::<_, String>(0)?),
                    content_type: r.get(1)?,
                    title: r.get(2)?,
                    suffix: r.get(3)?,
                })
            },
        )
        .optional()?;
    song.ok_or_else(|| ApiError::not_found("song"))
}

fn harden(headers: &mut HeaderMap) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
}

pub async fn serve_file(
    headers: &HeaderMap,
    path: &Path,
    content_type: &str,
    attachment: Option<String>,
) -> Result<Response, ApiError> {
    let mut builder = Request::builder().uri("/");
    for name in [
        header::RANGE,
        header::IF_RANGE,
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
    ] {
        if let Some(v) = headers.get(&name) {
            builder = builder.header(name, v);
        }
    }
    let req = builder
        .body(Body::empty())
        .map_err(|_| ApiError::generic("bad request"))?;
    let resp = ServeFile::new(path)
        .oneshot(req)
        .await
        .map_err(|_| ApiError::generic("could not read file"))?;
    let mut resp = resp.map(Body::new);
    if resp.status() == axum::http::StatusCode::NOT_FOUND {
        return Err(ApiError::not_found("file"));
    }
    if let Ok(v) = HeaderValue::from_str(content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    harden(resp.headers_mut());
    if let Some(name) = attachment {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_control() || matches!(c, '"' | '\\' | '/') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok(resp)
}

pub async fn serve_song(
    st: &AppState,
    id: &str,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let id = id.to_string();
    let song = st.db.run(move |c| song_file(c, None, &id)).await?;
    serve_file(headers, &song.path, &song.content_type, None).await
}

pub async fn serve_song_as(
    st: &AppState,
    uid: &str,
    id: &str,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let (id, uid) = (id.to_string(), uid.to_string());
    let song = st.db.run(move |c| song_file(c, Some(&uid), &id)).await?;
    serve_file(headers, &song.path, &song.content_type, None).await
}

async fn song_for(ctx: &Ctx) -> Result<SongFile, ApiError> {
    let id = ctx.params.req("id")?.to_string();
    let uid = ctx.user().id.clone();
    ctx.st.db.run(move |c| song_file(c, Some(&uid), &id)).await
}

fn note_streaming(ctx: &Ctx, song: &SongFile) {
    let user = ctx.user();
    let player = crate::server::utils::state::player_name(ctx.params.get("c"));
    let mut map = ctx.st.now_playing.lock().unwrap_or_else(|e| e.into_inner());
    let key = (user.id.clone(), player.clone());
    if map.get(&key).is_some_and(|n| n.song_id == song.id) {
        return;
    }
    let started = crate::server::utils::db::now();
    crate::server::utils::state::prune_now_playing(&mut map, &user.id);
    map.insert(
        key,
        crate::server::utils::state::NowPlaying {
            user_id: user.id.clone(),
            song_id: song.id.clone(),
            username: user.name.clone(),
            player,
            started,
            until: started + (song.duration_ms / 1000).max(30) + 15,
        },
    );
    drop(map);
    ctx.st.live.notify();
}

pub async fn stream(ctx: Ctx) -> ApiResult {
    let user = ctx.user();
    if !(user.stream || user.admin) {
        return Err(ApiError::forbidden("user is not authorized for streaming"));
    }
    let song = song_for(&ctx).await?;
    note_streaming(&ctx, &song);
    let wanted = ctx.params.get("format").and_then(Format::parse);
    if let Some(format) = wanted {
        let default = match format {
            Format::Opus | Format::Aac => 128,
            Format::Mp3 => 192,
        };
        let requested = ctx
            .params
            .int("maxBitRate")?
            .filter(|b| *b > 0)
            .unwrap_or(default)
            .clamp(32, 320);
        let same_format = song.suffix.eq_ignore_ascii_case(format.extension());
        let lossy_small_enough = song.bitrate > 0 && song.bitrate <= requested;
        let too_long = format == Format::Mp3
            && song.duration_ms / 1000 > crate::server::utils::transcode::MAX_BUFFERED_SECS;
        if (!same_format || !lossy_small_enough) && !too_long {
            let kbps = if song.bitrate > 0 {
                requested.min(song.bitrate.max(32))
            } else {
                requested
            };
            if let Some(resp) = transcoded(&ctx, &song, format, kbps).await? {
                return Ok(Reply::Raw(resp));
            }
            tracing::warn!(
                "{} transcode of {} unavailable, serving original",
                format.extension(),
                song.id
            );
        }
    }
    Ok(Reply::Raw(
        serve_file(&ctx.headers, &song.path, &song.content_type, None).await?,
    ))
}

const TRANSCODE_CACHE_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const ART_CACHE_LIMIT: u64 = 512 * 1024 * 1024;
const MAX_ART_DIMENSION: u32 = 12_000;
const MAX_ART_ALLOC: u64 = 256 * 1024 * 1024;

static ART_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
static ART_EVICTED: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
const ART_EVICT_INTERVAL: i64 = 30;

fn art_evict_due() -> bool {
    use std::sync::atomic::Ordering;
    let now = crate::server::utils::db::now();
    let last = ART_EVICTED.load(Ordering::Relaxed);
    now - last >= ART_EVICT_INTERVAL
        && ART_EVICTED
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

fn valid_hash(hash: &str) -> bool {
    (1..=64).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn evict_cache(dir: &Path, keep: &Path, limit: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().ends_with(".part"))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            meta.is_file().then(|| {
                (
                    meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                    meta.len(),
                    e.path(),
                )
            })
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= limit {
        return;
    }
    files.sort();
    for (_, size, path) in files {
        if total <= limit * 3 / 4 {
            break;
        }
        if path != keep && std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobState {
    Queued,
    Done,
    Failed,
}

#[derive(Clone)]
struct Job {
    part: PathBuf,
    state: tokio::sync::watch::Receiver<JobState>,
}

static JOBS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<PathBuf, Job>>> =
    std::sync::LazyLock::new(Default::default);

const CHUNK: usize = 64 * 1024;
const POLL: std::time::Duration = std::time::Duration::from_millis(50);

fn transcode_job(st: &AppState, src: PathBuf, target: PathBuf, format: Format, kbps: i64) -> Job {
    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = jobs.get(&target) {
        return job.clone();
    }
    let dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
    let part = dir.join(format!(".{}.part", crate::server::utils::ids::random()));
    let (tx, rx) = tokio::sync::watch::channel(JobState::Queued);
    let job = Job {
        part: part.clone(),
        state: rx,
    };
    jobs.insert(target.clone(), job.clone());
    drop(jobs);
    let slots = st.transcode_slots.clone();
    let label = src.display().to_string();
    tokio::spawn(async move {
        let result = async {
            let _permit = slots.acquire_owned().await?;
            tokio::fs::create_dir_all(&dir).await?;
            let dest = target.clone();
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let result = crate::server::utils::transcode::transcode(
                    &src,
                    &part,
                    format,
                    (kbps * 1000) as i32,
                )
                .and_then(|()| std::fs::rename(&part, &dest).map_err(Into::into));
                if result.is_err() {
                    let _ = std::fs::remove_file(&part);
                } else {
                    evict_cache(&dir, &dest, TRANSCODE_CACHE_LIMIT);
                }
                result
            })
            .await??;
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = &result {
            tracing::warn!("{} transcode of {label} failed: {e:#}", format.extension());
        }
        JOBS.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&target);
        let _ = tx.send(if result.is_ok() {
            JobState::Done
        } else {
            JobState::Failed
        });
    });
    job
}

async fn wait(state: &mut tokio::sync::watch::Receiver<JobState>) {
    tokio::select! {
        _ = state.changed() => {}
        () = tokio::time::sleep(POLL) => {}
    }
}

async fn open_job(job: &mut Job, target: &Path) -> Option<tokio::fs::File> {
    loop {
        if let Ok(f) = tokio::fs::File::open(&job.part).await {
            return Some(f);
        }
        let state = *job.state.borrow();
        match state {
            JobState::Done => return tokio::fs::File::open(target).await.ok(),
            JobState::Failed => return None,
            JobState::Queued => wait(&mut job.state).await,
        }
    }
}

async fn next_chunk(
    file: &mut tokio::fs::File,
    state: &mut tokio::sync::watch::Receiver<JobState>,
) -> Option<std::io::Result<bytes::Bytes>> {
    use tokio::io::AsyncReadExt;
    let mut buf = vec![0u8; CHUNK];
    loop {
        match file.read(&mut buf).await {
            Ok(0) => {}
            Ok(n) => {
                buf.truncate(n);
                return Some(Ok(buf.into()));
            }
            Err(e) => return Some(Err(e)),
        }
        let current = *state.borrow();
        match current {
            JobState::Done => {
                return match file.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some(Ok(buf.into()))
                    }
                    Err(e) => Some(Err(e)),
                };
            }
            JobState::Failed => {
                return Some(Err(std::io::Error::other("transcode failed")));
            }
            JobState::Queued => wait(state).await,
        }
    }
}

async fn transcoded(
    ctx: &Ctx,
    song: &SongFile,
    format: Format,
    kbps: i64,
) -> Result<Option<Response>, ApiError> {
    let target = ctx.st.cfg.transcode_dir().join(format!(
        "{}-{kbps}-{}.{}",
        song.id,
        song.mtime,
        format.extension()
    ));
    if target.exists() {
        return serve_file(&ctx.headers, &target, format.content_type(), None)
            .await
            .map(Some);
    }
    let mut job = transcode_job(&ctx.st, song.path.clone(), target.clone(), format, kbps);
    let Some(mut file) = open_job(&mut job, &target).await else {
        return Ok(None);
    };
    let mut state = job.state.clone();
    let first = match next_chunk(&mut file, &mut state).await {
        Some(Ok(chunk)) => chunk,
        _ => return Ok(None),
    };
    let stream = futures_util::stream::unfold(
        (Some(first), file, state),
        |(pending, mut file, mut state)| async move {
            if let Some(chunk) = pending {
                return Some((Ok(chunk), (None, file, state)));
            }
            next_chunk(&mut file, &mut state)
                .await
                .map(|item| (item, (None, file, state)))
        },
    );
    let mut resp = Response::new(Body::from_stream(stream));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    harden(headers);
    Ok(Some(resp))
}

pub async fn download(ctx: Ctx) -> ApiResult {
    let user = ctx.user();
    if !(user.download || user.admin) {
        return Err(ApiError::forbidden("user is not authorized for downloads"));
    }
    let song = song_for(&ctx).await?;
    let name = format!("{}.{}", song.title, song.suffix);
    Ok(Reply::Raw(
        serve_file(&ctx.headers, &song.path, &song.content_type, Some(name)).await?,
    ))
}

enum ArtSource {
    File(PathBuf),
    Embedded(PathBuf),
}

fn album_art(conn: &Connection, album_id: &str) -> rusqlite::Result<Option<(String, ArtSource)>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT cover_hash, cover_path FROM albums WHERE id = ?1",
            [album_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((Some(hash), path)) = row else {
        return Ok(None);
    };
    if let Some(p) = path {
        return Ok(Some((hash, ArtSource::File(PathBuf::from(p)))));
    }
    let song: Option<String> = conn
        .query_row(
            "SELECT path FROM songs WHERE album_id = ?1 AND cover_hash = ?2 LIMIT 1",
            [album_id, &hash],
            |r| r.get(0),
        )
        .optional()?;
    Ok(song.map(|p| (hash, ArtSource::Embedded(PathBuf::from(p)))))
}

fn resolve_art(
    conn: &Connection,
    uid: &str,
    id: &str,
) -> rusqlite::Result<Option<(String, ArtSource)>> {
    match kind_of_for(conn, uid, id)? {
        Some(ItemKind::Song) => {
            let row: Option<(String, Option<String>, String)> = conn
                .query_row(
                    "SELECT album_id, cover_hash, path FROM songs WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((album_id, hash, path)) = row else {
                return Ok(None);
            };
            match hash {
                Some(h) => Ok(Some((h, ArtSource::Embedded(PathBuf::from(path))))),
                None => album_art(conn, &album_id),
            }
        }
        Some(ItemKind::Album) => album_art(conn, id),
        Some(ItemKind::Artist) => {
            let image: Option<(String, String)> = conn
                .query_row(
                    "SELECT image_hash, image_path FROM artists WHERE id = ?1 AND image_path IS NOT NULL",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((hash, path)) = image {
                return Ok(Some((hash, ArtSource::File(PathBuf::from(path)))));
            }
            let album: Option<String> = conn
                .query_row(
                    "SELECT al.id FROM album_artists aa JOIN albums al ON al.id = aa.album_id
                     WHERE aa.artist_id = ?1 AND al.cover_hash IS NOT NULL ORDER BY al.year DESC LIMIT 1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            match album {
                Some(a) => album_art(conn, &a),
                None => Ok(None),
            }
        }
        Some(ItemKind::Playlist) => {
            let song: Option<String> = conn
                .query_row(
                    "SELECT song_id FROM playlist_songs WHERE playlist_id = ?1 ORDER BY position LIMIT 1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            match song {
                Some(s) => resolve_art(conn, uid, &s),
                None => Ok(None),
            }
        }
        None => Ok(None),
    }
}

pub fn warm_thumbnails(db: &crate::server::utils::db::Db, cache_dir: &Path, sizes: &[u32]) {
    let ids: Vec<String> = {
        let Ok(conn) = db.conn() else { return };
        let Ok(mut stmt) = conn.prepare("SELECT id FROM albums WHERE cover_hash IS NOT NULL")
        else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |r| r.get(0)) else {
            return;
        };
        rows.flatten().collect()
    };
    for id in ids {
        let art = db
            .conn()
            .ok()
            .and_then(|conn| album_art(&conn, &id).ok().flatten());
        let Some((hash, source)) = art else { continue };
        if !valid_hash(&hash) {
            continue;
        }
        let missing: Vec<u32> = sizes
            .iter()
            .copied()
            .filter(|size| !cache_dir.join(format!("{hash}_{size}.jpg")).exists())
            .collect();
        if missing.is_empty() {
            continue;
        }
        let Some(original) = load_art(&source) else {
            continue;
        };
        if std::fs::create_dir_all(cache_dir).is_err() {
            return;
        }
        for size in missing {
            let Some(bytes) = resized(&original, size) else {
                continue;
            };
            let tmp = cache_dir.join(format!(".{hash}_{size}.tmp"));
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, cache_dir.join(format!("{hash}_{size}.jpg")));
            }
        }
    }
}

fn load_art(source: &ArtSource) -> Option<Vec<u8>> {
    match source {
        ArtSource::File(p) => std::fs::read(p).ok(),
        ArtSource::Embedded(p) => read_cover(p),
    }
}

fn resized(bytes: &[u8], size: u32) -> Option<Vec<u8>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ART_DIMENSION);
    limits.max_image_height = Some(MAX_ART_DIMENSION);
    limits.max_alloc = Some(MAX_ART_ALLOC);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let img = if img.width() > size || img.height() > size {
        img.thumbnail(size, size)
    } else {
        img
    };
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    img.to_rgb8().write_with_encoder(encoder).ok()?;
    Some(out)
}

fn image_response(bytes: Vec<u8>, content_type: &str, etag: &str, versioned: bool) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    let h = resp.headers_mut();
    harden(h);
    if let Ok(v) = HeaderValue::from_str(content_type) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if versioned {
            "public, max-age=31536000, immutable"
        } else {
            "public, max-age=3600, must-revalidate"
        }),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        h.insert(header::ETAG, v);
    }
    resp
}

fn mime_of(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => "image/png",
        Ok(image::ImageFormat::WebP) => "image/webp",
        Ok(image::ImageFormat::Gif) => "image/gif",
        _ => "image/jpeg",
    }
}

pub async fn get_cover_art(ctx: Ctx) -> ApiResult {
    let id = ctx.params.req("id")?.to_string();
    let size = ctx.params.int("size")?.map(|s| s.clamp(16, 2400) as u32);
    let uid = ctx.user().id.clone();
    Ok(Reply::Raw(cover_response(&ctx.st, uid, id, size).await?))
}

pub async fn cover_response(
    st: &AppState,
    uid: String,
    id: String,
    size: Option<u32>,
) -> Result<Response, ApiError> {
    let cache_dir = st.cfg.art_cache_dir();
    let (base, versioned) = crate::server::utils::model::split_art_id(&id);
    let id = base.to_string();
    let found = st.db.run(move |c| Ok(resolve_art(c, &uid, &id)?)).await?;
    let (hash, source) = found
        .filter(|(hash, _)| valid_hash(hash))
        .ok_or_else(|| ApiError::not_found("cover art"))?;

    let _permit = ART_SLOTS
        .acquire()
        .await
        .map_err(|_| ApiError::generic("internal server error"))?;
    let resp = tokio::task::spawn_blocking(move || -> Result<Response, ApiError> {
        if let Some(size) = size {
            let cached = cache_dir.join(format!("{hash}_{size}.jpg"));
            if let Ok(bytes) = std::fs::read(&cached) {
                return Ok(image_response(
                    bytes,
                    "image/jpeg",
                    &format!("{hash}-{size}"),
                    versioned,
                ));
            }
            let original = load_art(&source).ok_or_else(|| ApiError::not_found("cover art"))?;
            return match resized(&original, size) {
                Some(bytes) => {
                    if std::fs::create_dir_all(&cache_dir).is_ok() {
                        let tmp = cache_dir.join(format!(".{hash}_{size}.tmp"));
                        if std::fs::write(&tmp, &bytes).is_ok() {
                            let _ = std::fs::rename(&tmp, &cached);
                            if art_evict_due() {
                                evict_cache(&cache_dir, &cached, ART_CACHE_LIMIT);
                            }
                        }
                    }
                    Ok(image_response(
                        bytes,
                        "image/jpeg",
                        &format!("{hash}-{size}"),
                        versioned,
                    ))
                }
                None => {
                    let mime = mime_of(&original);
                    Ok(image_response(original, mime, &hash, versioned))
                }
            };
        }
        let original = load_art(&source).ok_or_else(|| ApiError::not_found("cover art"))?;
        let mime = mime_of(&original);
        Ok(image_response(original, mime, &hash, versioned))
    })
    .await
    .map_err(|_| ApiError::generic("internal server error"))??;
    Ok(resp)
}

pub async fn get_lyrics_by_song_id(ctx: Ctx) -> ApiResult {
    let id = ctx.params.req("id")?.to_string();
    let found = find_lyrics(&ctx, id).await?;
    let Some(found) = found else {
        return ok(json!({"lyricsList": {"structuredLyrics": []}}));
    };
    let (synced, lines) = lyrics::parse(&found.text);
    let line_json: Vec<Value> = lines
        .iter()
        .map(|l| match l.start {
            Some(s) => json!({"start": s, "value": l.text}),
            None => json!({"value": l.text}),
        })
        .collect();
    let mut entry = json!({
        "displayArtist": found.artist,
        "displayTitle": found.title,
        "lang": "xxx",
        "synced": synced,
        "line": line_json,
    });
    if ctx.params.get("enhanced") == Some("true") {
        entry["kind"] = json!("main");
        let cue_lines: Vec<Value> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| synced && !line.words.is_empty())
            .map(|(index, line)| cue_line(index, line))
            .collect();
        if !cue_lines.is_empty() {
            entry["cueLine"] = Value::Array(cue_lines);
        }
    }
    ok(json!({"lyricsList": {"structuredLyrics": [entry]}}))
}

fn cue_line(index: usize, line: &lyrics::Line) -> Value {
    let mut offset = 0;
    let cues: Vec<Value> = line
        .words
        .iter()
        .enumerate()
        .map(|(i, word)| {
            let from = offset;
            offset += word.text.len();
            let mut cue = json!({
                "start": word.start,
                "value": word.text,
                "byteStart": from,
                "byteEnd": offset.saturating_sub(1),
            });
            if let Some(end) = line.end {
                cue["end"] = json!(line.words.get(i + 1).map_or(end, |next| next.start));
            }
            cue
        })
        .collect();
    let mut out = json!({
        "index": index,
        "start": line.start,
        "value": line.text,
        "cue": cues,
    });
    if let Some(end) = line.end {
        out["end"] = json!(end);
    }
    out
}

async fn find_lyrics(ctx: &Ctx, id: String) -> Result<Option<lyrics::Found>, ApiError> {
    let (uid, check) = (ctx.user().id.clone(), id.clone());
    let allowed = ctx
        .st
        .db
        .run(move |c| {
            Ok(crate::server::utils::db::libraries::can_access_song(
                c, &uid, &check,
            )?)
        })
        .await?;
    if !allowed {
        return Ok(None);
    }
    let (db, client) = (ctx.st.db.clone(), ctx.st.lyrics.clone());
    tokio::task::spawn_blocking(move || lyrics::find(&db, &client, &id))
        .await
        .map_err(|_| ApiError::generic("internal server error"))?
}

pub async fn get_lyrics(ctx: Ctx) -> ApiResult {
    let title = ctx.params.get("title").unwrap_or("").to_string();
    let artist = ctx.params.get("artist").unwrap_or("").to_string();
    if title.is_empty() {
        return ok(json!({"lyrics": {}}));
    }
    let uid = ctx.user().id.clone();
    let id = ctx
        .st
        .db
        .run(move |c| {
            Ok(c.query_row(
                "SELECT id FROM songs WHERE title = ?1 COLLATE NOCASE
                   AND (?2 = '' OR instr(lower(display_artist), lower(?2)) > 0)
                   AND (library_id IN (SELECT library_id FROM user_libraries WHERE user_id = ?3)
                        OR EXISTS (SELECT 1 FROM users WHERE id = ?3 AND admin_role = 1)) LIMIT 1",
                [&title, &artist, &uid],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
        })
        .await?;
    let Some(id) = id else {
        return ok(json!({"lyrics": {}}));
    };
    let Some(found) = find_lyrics(&ctx, id).await? else {
        return ok(json!({"lyrics": {}}));
    };
    let (_, lines) = lyrics::parse(&found.text);
    let plain = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    ok(json!({"lyrics": {"artist": found.artist, "title": found.title, "value": plain}}))
}
