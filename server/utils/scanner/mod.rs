pub mod fingerprint;
pub mod grouping;
pub mod index;
pub mod tags;
pub mod watch;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;
use walkdir::WalkDir;

use crate::server::utils::db::libraries::{self, Library};
use crate::server::utils::db::{Db, now, now_ms};
use crate::server::utils::error::ApiError;
use crate::server::utils::live::Live;
use index::FolderCtx;
use tags::{TrackInfo, is_audio, read_track};

const CHUNK: usize = 256;

#[derive(Clone)]
pub struct Scanner {
    db: Db,
    running: Arc<AtomicBool>,
    count: Arc<AtomicU64>,
    index_lock: Arc<Mutex<()>>,
    live: Live,
}

#[derive(Debug, Clone)]
pub struct Status {
    pub scanning: bool,
    pub count: u64,
    pub folder_count: i64,
    pub last_scan: Option<i64>,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub scanned: u64,
    pub missing: usize,
    pub failed: usize,
}

struct Walked {
    path: PathBuf,
    size: i64,
    mtime: i64,
}

fn is_hidden(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| n.starts_with('.'))
}

fn walk(root: &Path) -> Vec<Walked> {
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_hidden(e.file_name()))
        .filter_map(|e| match e {
            Ok(e) => Some(e),
            Err(err) => {
                tracing::warn!("walk error: {err}");
                None
            }
        })
        .filter(|e| e.file_type().is_file() && is_audio(e.path()))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let mtime = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs() as i64;
            Some(Walked {
                path: e.into_path(),
                size: meta.len() as i64,
                mtime,
            })
        })
        .collect()
}

impl Scanner {
    pub fn new(db: Db, live: Live) -> Scanner {
        Scanner {
            db,
            live,
            running: Arc::new(AtomicBool::new(false)),
            count: Arc::new(AtomicU64::new(0)),
            index_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn status(&self) -> Result<Status, ApiError> {
        let conn = self.db.conn()?;
        let folder_count: i64 = conn.query_row("SELECT COUNT(*) FROM songs", [], |r| r.get(0))?;
        let last_scan: Option<i64> = conn.query_row(
            "SELECT last_scan_at FROM scan_state WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        Ok(Status {
            scanning: self.running.load(Ordering::Acquire),
            count: if self.running.load(Ordering::Acquire) {
                self.count.load(Ordering::Acquire)
            } else {
                folder_count as u64
            },
            folder_count,
            last_scan,
        })
    }

    pub fn start(&self, full: bool) -> bool {
        self.start_library(None, full)
    }

    pub fn start_library(&self, library: Option<i64>, full: bool) -> bool {
        if self.running.load(Ordering::Acquire) {
            return false;
        }
        let scanner = self.clone();
        tokio::task::spawn_blocking(move || match scanner.scan_library_blocking(library, full) {
            Ok(Some(s)) => tracing::info!(
                "scan finished: {} scanned, {} missing, {} failed",
                s.scanned,
                s.missing,
                s.failed
            ),
            Ok(None) => {}
            Err(e) => tracing::error!("scan failed: {e}"),
        });
        true
    }

    pub fn scan_blocking(&self, full: bool) -> Result<Option<Summary>, ApiError> {
        self.scan_library_blocking(None, full)
    }

    pub fn scan_library_blocking(
        &self,
        library: Option<i64>,
        full: bool,
    ) -> Result<Option<Summary>, ApiError> {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(None);
        }
        self.live.notify_topics(
            crate::server::utils::live::Live::LIBRARY | crate::server::utils::live::Live::SCAN,
        );
        let result = self.run_scan(library, full);
        self.running.store(false, Ordering::Release);
        self.live.notify_topics(
            crate::server::utils::live::Live::LIBRARY | crate::server::utils::live::Live::SCAN,
        );
        result.map(Some)
    }

    fn run_scan(&self, only: Option<i64>, full: bool) -> Result<Summary, ApiError> {
        self.count.store(0, Ordering::Release);
        let mut conn = self.db.conn()?;
        let scan_start = now_ms();
        conn.execute("UPDATE scan_state SET gen = gen + 1 WHERE id = 1", [])?;
        let generation: i64 =
            conn.query_row("SELECT gen FROM scan_state WHERE id = 1", [], |r| r.get(0))?;

        let mut summary = Summary::default();
        for library in libraries::list(&conn)? {
            if only.is_some_and(|id| id != library.id) {
                continue;
            }
            self.scan_library(
                &mut conn,
                &library,
                generation,
                scan_start,
                full,
                &mut summary,
            )?;
        }

        let repaired = index::repair_albums(&mut conn)?;
        if repaired > 0 {
            tracing::info!("repaired {repaired} albums with missing artist or cover");
        }
        index::prune_orphans(&mut conn)?;
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM songs", [], |r| r.get(0))?;
        conn.execute(
            "UPDATE scan_state SET last_scan_at = ?1, last_scan_count = ?2 WHERE id = 1",
            rusqlite::params![now(), total],
        )?;
        conn.execute(
            "DELETE FROM song_changes WHERE changed_at < ?1",
            [now_ms() - 90 * 24 * 3600 * 1000],
        )?;
        Ok(summary)
    }

    fn scan_library(
        &self,
        conn: &mut rusqlite::Connection,
        library: &Library,
        generation: i64,
        scan_start: i64,
        full: bool,
        summary: &mut Summary,
    ) -> Result<(), ApiError> {
        let root = library.path.clone();
        let ctx = FolderCtx {
            root: root.clone(),
            generation,
            library_id: library.id,
        };

        if !root.is_dir() || root.as_os_str().is_empty() {
            tracing::warn!(
                "library '{}' at {} is not accessible, skipping",
                library.name,
                root.display()
            );
            return Ok(());
        }

        let files = walk(&root);
        let known = index::known_files(conn, library.id)?;
        let mut unchanged = Vec::new();
        let mut changed = Vec::new();
        for f in &files {
            match known.get(f.path.to_string_lossy().as_ref()) {
                Some((size, mtime, id)) if !full && *size == f.size && *mtime == f.mtime => {
                    unchanged.push(id.clone())
                }
                _ => changed.push(f),
            }
        }
        index::touch_seen(conn, &unchanged, generation)?;
        self.count
            .fetch_add(unchanged.len() as u64, Ordering::AcqRel);

        let mut albums = HashSet::new();
        let mut moves = Vec::new();
        for chunk in changed.chunks(CHUNK) {
            let results: Vec<Result<TrackInfo, String>> = chunk
                .par_iter()
                .map(|f| read_track(&f.path).map_err(|e| format!("{}: {e:#}", f.path.display())))
                .collect();
            let mut tracks = Vec::with_capacity(results.len());
            for r in results {
                match r {
                    Ok(t) => tracks.push(t),
                    Err(e) => {
                        tracing::warn!("skipping unreadable file {e}");
                        summary.failed += 1;
                    }
                }
            }
            let outcome = index::upsert_tracks(conn, &ctx, &tracks)?;
            index::finalize_albums(conn, &outcome.albums, &outcome.album_moves)?;
            albums.extend(outcome.albums);
            moves.extend(outcome.album_moves);
            summary.scanned += tracks.len() as u64;
            self.count.fetch_add(chunk.len() as u64, Ordering::AcqRel);
            self.live.notify_topics(
                crate::server::utils::live::Live::LIBRARY | crate::server::utils::live::Live::SCAN,
            );
        }
        index::finalize_albums(conn, &albums, &moves)?;
        let missing = index::count_stale(conn, library.id, generation, scan_start)?;
        if missing > 0 {
            tracing::warn!(
                "{missing} song(s) in library '{}' are missing from disk, keeping them",
                library.name
            );
        }
        summary.missing += missing;
        Ok(())
    }

    pub fn index_file(&self, path: &Path) -> Result<String, ApiError> {
        let _guard = self.index_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut conn = self.db.conn()?;
        let library = libraries::containing(&conn, path)?
            .ok_or_else(|| ApiError::generic("file is outside every library"))?;
        let generation: i64 =
            conn.query_row("SELECT gen FROM scan_state WHERE id = 1", [], |r| r.get(0))?;
        let ctx = FolderCtx {
            root: library.path,
            generation,
            library_id: library.id,
        };
        let track = read_track(path).map_err(|e| {
            tracing::warn!("index_file {}: {e:#}", path.display());
            ApiError::generic("file could not be read as audio")
        })?;
        let outcome = index::upsert_tracks(&mut conn, &ctx, &[track])?;
        index::finalize_albums(&mut conn, &outcome.albums, &outcome.album_moves)?;
        self.live.notify_topics(
            crate::server::utils::live::Live::LIBRARY | crate::server::utils::live::Live::SCAN,
        );
        outcome
            .song_ids
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::generic("file already indexed from another path"))
    }

    pub fn predict_song_id(&self, library: &Library, target: &Path, t: &TrackInfo) -> String {
        let key = index::scoped_album_key(library.id, &index::rel_dir(&library.path, target), t);
        crate::server::utils::ids::song(&t.audio_hash, &key.id)
    }

    pub fn refresh_albums(&self, albums: &HashSet<String>) -> Result<(), ApiError> {
        let _guard = self.index_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut conn = self.db.conn()?;
        index::finalize_albums(&mut conn, albums, &[])
    }

    pub fn index_path(&self, path: &Path) {
        if path.is_dir() {
            for f in walk(path) {
                if let Err(e) = self.index_file(&f.path) {
                    tracing::warn!("indexing {}: {e}", f.path.display());
                }
            }
        } else if is_audio(path)
            && path.is_file()
            && let Err(e) = self.index_file(path)
        {
            tracing::warn!("indexing {}: {e}", path.display());
        }
    }

    pub fn remove_path(&self, path: &Path, purge_user_rows: bool) -> Result<usize, ApiError> {
        let _guard = self.index_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut conn = self.db.conn()?;
        let exact = path.to_string_lossy().into_owned();
        let prefix = format!("{}/", exact.trim_end_matches('/'));
        let ids: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM songs WHERE path = ?1 OR substr(path, 1, length(?2)) = ?2",
            )?;
            stmt.query_map([&exact, &prefix], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        if ids.is_empty() {
            return Ok(0);
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for id in &ids {
            tx.execute("DELETE FROM songs WHERE id = ?1", [id])?;
            index::log_song_change(&tx, id, true)?;
        }
        tx.commit()?;
        index::prune_entities(&mut conn)?;
        self.live.notify_topics(
            crate::server::utils::live::Live::LIBRARY | crate::server::utils::live::Live::SCAN,
        );
        if purge_user_rows {
            index::prune_user_rows(&mut conn)?;
        }
        Ok(ids.len())
    }

    pub fn remove_missing(&self, library_id: i64) -> Result<Option<usize>, ApiError> {
        let _guard = self.index_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut conn = self.db.conn()?;
        let Some(library) = libraries::list(&conn)?
            .into_iter()
            .find(|l| l.id == library_id)
        else {
            return Ok(None);
        };
        if !library.online() {
            return Ok(None);
        }
        let missing: Vec<String> = {
            let mut stmt = conn.prepare("SELECT id, path FROM songs WHERE library_id = ?1")?;
            stmt.query_map([library_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, p)| matches!(Path::new(p).try_exists(), Ok(false)))
            .map(|(id, _)| id)
            .collect()
        };
        if missing.is_empty() {
            return Ok(Some(0));
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for id in &missing {
            tx.execute("DELETE FROM songs WHERE id = ?1", [id])?;
            index::log_song_change(&tx, id, true)?;
        }
        tx.commit()?;
        index::prune_orphans(&mut conn)?;
        self.live.notify_topics(
            crate::server::utils::live::Live::LIBRARY | crate::server::utils::live::Live::SCAN,
        );
        Ok(Some(missing.len()))
    }
}
