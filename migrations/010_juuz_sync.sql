CREATE TABLE song_changes (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    song_id TEXT NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    changed_at INTEGER NOT NULL
);
CREATE INDEX song_changes_song ON song_changes(song_id);
