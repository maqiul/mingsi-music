//! 关系模式与一次性迁移。
//!
//! 表设计的三条硬规则：
//! 1. `recording` 是「一行录音」，`match_key` 承载跨平台去重身份；
//! 2. `source_ref` 用 `UNIQUE(source, platform_track_id)` 保证一个平台条目只挂一处，
//!    换账号重导入走 upsert 而非新增行；
//! 3. `favorite` / `history` / `playlist_item` / `queue_item` 全部只引用 `recording.id`，
//!    配 `ON DELETE CASCADE`，删录音即清理悬挂引用。
//!
//! `lyric` 是唯一的例外：它按平台与平台曲目 ID 记账，跟本地录音行没关系（见下方表定义）。

/// 外键与 WAL 之外的全部建表语句。`PRAGMA` 单独执行（事务内无效）。
pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS recording (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    title            TEXT    NOT NULL,
    artists_json     TEXT    NOT NULL DEFAULT '[]',
    album            TEXT,
    cover_url        TEXT,
    duration_seconds REAL,
    version_json     TEXT,
    match_key        TEXT    NOT NULL,
    created_at       TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_recording_match ON recording(match_key);
CREATE INDEX IF NOT EXISTS idx_recording_title ON recording(title);

CREATE TABLE IF NOT EXISTS source_ref (
    recording_id      INTEGER NOT NULL REFERENCES recording(id) ON DELETE CASCADE,
    source            TEXT    NOT NULL,
    platform_track_id TEXT    NOT NULL,
    raw_title         TEXT    NOT NULL,
    raw_artists_json  TEXT    NOT NULL DEFAULT '[]',
    cover_url         TEXT,
    duration_seconds  REAL,
    version_json      TEXT,
    first_seen_at     TEXT    NOT NULL,
    last_seen_at      TEXT    NOT NULL,
    PRIMARY KEY (source, platform_track_id)
);
CREATE INDEX IF NOT EXISTS idx_source_rec ON source_ref(recording_id);

CREATE TABLE IF NOT EXISTS favorite (
    recording_id INTEGER PRIMARY KEY REFERENCES recording(id) ON DELETE CASCADE,
    added_at     TEXT NOT NULL
);

-- 最近播放:一首录音一行,反复播只挪时间、加次数。`played_at` 是唯一的例外——
-- 别的表存 RFC3339 是给人读的,这一列只用来做减法(排序、上限裁剪、「几分钟前」),
-- 存 UNIX 毫秒整数就省掉了解析,应用层不必为一句相对时间拖进一个日期库。
CREATE TABLE IF NOT EXISTS history (
    recording_id INTEGER PRIMARY KEY REFERENCES recording(id) ON DELETE CASCADE,
    played_at    INTEGER NOT NULL,
    plays        INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_history_played ON history(played_at DESC);

CREATE TABLE IF NOT EXISTS playlist (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL DEFAULT 'owned',
    description TEXT,
    cover_url   TEXT,
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS playlist_item (
    playlist_id  INTEGER NOT NULL REFERENCES playlist(id)   ON DELETE CASCADE,
    recording_id INTEGER NOT NULL REFERENCES recording(id)  ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    added_at     TEXT NOT NULL,
    PRIMARY KEY (playlist_id, position)
);

CREATE TABLE IF NOT EXISTS queue_item (
    position     INTEGER PRIMARY KEY,
    recording_id INTEGER NOT NULL REFERENCES recording(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 歌词缓存:一行「某个平台的某首歌的词」。故意不建外键——没入过库的歌也能有词,
-- 而 `lyrics()` 是按平台曲目 ID 要的。`lines_json` 可以是个空数组,那就是
-- 「问过,真的没词」—— 不存这一格的话,下一遍又要白请一次插件。
-- `fetched_at` 用 UNIX 毫秒,与 `history.played_at` 同理:只用来做减法。
CREATE TABLE IF NOT EXISTS lyric (
    source     TEXT    NOT NULL,
    track_id   TEXT    NOT NULL,
    lines_json TEXT    NOT NULL,
    fetched_at INTEGER NOT NULL,
    PRIMARY KEY (source, track_id)
);
"#;
