//! 曲库读写核心。
//!
//! 一个 `Library` 持有一个 SQLite 连接。所有列表按 0 起连续位置存储,歌单增删移
//! 走「读全表顺序 → 内存改 → 事务重写位置」的朴素策略;桌面端单曲数据量下足够,
//! 换来的是位置永远密实、翻页与拖拽不会留空洞。

use std::path::Path;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};

use mingsi_proto::types::{LyricLine, PlaylistKind, Track, TrackVersion};

use crate::error::{LibraryError, Result};
use crate::model::{
    CachedLyric, HistoryEntry, Playlist, PlaylistId, Recording, RecordingId, SourceRef, can_merge,
    match_key,
};
use crate::schema::SCHEMA;

/// recording 表统一列序,SELECT 与映射共用,避免下标漂移。
const REC_COLS: &str =
    "id, title, artists_json, album, cover_url, duration_seconds, version_json, created_at";
/// source_ref 表统一列序。
const SRC_COLS: &str = "recording_id, source, platform_track_id, raw_title, raw_artists_json, cover_url, duration_seconds, version_json, first_seen_at, last_seen_at";

/// 最近播放最多留几行。桌面端一天听不了几百首不同的歌,这个上限只为「多年不清」兜底。
pub const HISTORY_CAP: usize = 200;
/// 歌词缓存最多留几行。一首几千字,三千行不过十几 MB;再老的让位。
/// 上限写在曲库而不是调用方:谁写都要守同一个数,放在两边就会渐渐跑出两套口径。
pub const LYRIC_CAP: usize = 3000;

fn now() -> String {
    Utc::now().to_rfc3339()
}

/// 最近播放的时间戳。不复用 [`now()`]:那一串是给人读的,这一串只做减法。
fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn dump<T: serde::Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn parse_version(raw: Option<String>) -> Option<TrackVersion> {
    raw.and_then(|s| serde_json::from_str(&s).ok())
}

fn parse_json_vec<T: serde::de::DeserializeOwned>(raw: &str) -> Vec<T> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn row_to_recording(row: &rusqlite::Row<'_>) -> rusqlite::Result<Recording> {
    let artists_json: String = row.get(2)?;
    let version_raw: Option<String> = row.get(6)?;
    Ok(Recording {
        id: row.get(0)?,
        title: row.get(1)?,
        artists: parse_json_vec(&artists_json),
        album: row.get(3)?,
        cover_url: row.get(4)?,
        duration_seconds: row.get(5)?,
        version: parse_version(version_raw),
        created_at: row.get(7)?,
    })
}

fn row_to_source(row: &rusqlite::Row<'_>) -> rusqlite::Result<SourceRef> {
    let raw_artists_json: String = row.get(4)?;
    let version_raw: Option<String> = row.get(7)?;
    Ok(SourceRef {
        recording_id: row.get(0)?,
        source: row.get(1)?,
        platform_track_id: row.get(2)?,
        raw_title: row.get(3)?,
        raw_artists: parse_json_vec(&raw_artists_json),
        cover_url: row.get(5)?,
        duration_seconds: row.get(6)?,
        version: parse_version(version_raw),
        first_seen_at: row.get(8)?,
        last_seen_at: row.get(9)?,
    })
}

fn row_to_playlist(row: &rusqlite::Row<'_>) -> rusqlite::Result<Playlist> {
    let kind_raw: String = row.get(2)?;
    let kind = serde_json::from_value(serde_json::Value::String(kind_raw.clone()))
        .unwrap_or(PlaylistKind::Owned);
    Ok(Playlist {
        id: row.get(0)?,
        name: row.get(1)?,
        kind,
        description: row.get(3)?,
        cover_url: row.get(4)?,
        created_at: row.get(5)?,
    })
}

/// 把 `PlaylistKind` 序列化成清单里的小写字符串,与协议一致。
fn kind_str(kind: PlaylistKind) -> String {
    match serde_json::to_value(kind) {
        Ok(serde_json::Value::String(s)) => s,
        _ => "owned".to_string(),
    }
}

/// 本机曲库。
pub struct Library {
    conn: Connection,
}

impl Library {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// 内存库,单测与「先跑起来」用。
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        // PRAGMA 必须在事务外执行才生效。外键约束是级联清理的前提。
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        // WAL 只对文件库有意义;内存库会返回 "memory",忽略即可。
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    /// 暴露底层连接给同 crate 的兄弟模块(如 `import`)复用事务。
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    // -----------------------------------------------------------------------
    // 入库与查询
    // -----------------------------------------------------------------------

    /// 摄入一条平台曲目:去重到某条 recording(没有就新建),并把平台来源 upsert 上去。
    /// 返回该录音的本地 ID。重复调用同一平台条目只会刷新 `last_seen_at`,不增行。
    pub fn upsert_track(&self, track: &Track) -> Result<RecordingId> {
        let key = match_key(&track.title, &track.artists);
        if key.is_empty() {
            return Err(LibraryError::Invalid("曲目标题为空,无法入库".into()));
        }
        let ts = now();
        let rid = match self.find_mergeable(&key, track)? {
            Some(id) => id,
            None => self.insert_recording(track, &key, &ts)?,
        };
        self.backfill_duration(rid, track.duration_seconds)?;
        self.upsert_source(rid, track, &ts)?;
        Ok(rid)
    }

    /// 把时长补到 recording 行上。只在库里那一列还是 NULL、而这次拿到了值时才写:
    /// 早先入库的歌常没带时长,不回填就会一直空着;已有值不覆盖,免得拿一次
    /// 只报了预览时长的结果把完整时长顶掉。
    fn backfill_duration(&self, rid: RecordingId, seconds: Option<f64>) -> Result<()> {
        let Some(seconds) = seconds else {
            return Ok(());
        };
        self.conn.execute(
            "UPDATE recording SET duration_seconds = ?2 WHERE id = ?1 AND duration_seconds IS NULL",
            params![rid, seconds],
        )?;
        Ok(())
    }

    fn find_mergeable(&self, key: &str, track: &Track) -> Result<Option<RecordingId>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, version_json FROM recording WHERE match_key = ?1")?;
        let rows = stmt.query_map(params![key], |row| {
            let id: i64 = row.get(0)?;
            let v: Option<String> = row.get(1)?;
            Ok((id, v))
        })?;
        for row in rows {
            let (id, version_raw) = row?;
            let version = parse_version(version_raw);
            if can_merge(track, key, version.as_ref()) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    fn insert_recording(&self, track: &Track, key: &str, ts: &str) -> Result<RecordingId> {
        let rec = Recording::from_track(track, ts);
        let artists_json = dump(&rec.artists)?;
        let version_json = rec.version.as_ref().map(dump).transpose()?;
        self.conn.execute(
            "INSERT INTO recording (title, artists_json, album, cover_url, duration_seconds, version_json, match_key, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                rec.title,
                artists_json,
                rec.album,
                rec.cover_url,
                rec.duration_seconds,
                version_json,
                key,
                ts
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn upsert_source(&self, rid: RecordingId, track: &Track, ts: &str) -> Result<()> {
        let raw_artists_json = dump(&track.artists)?;
        let version_json = track.version.as_ref().map(dump).transpose()?;
        self.conn.execute(
            "INSERT INTO source_ref (recording_id, source, platform_track_id, raw_title, raw_artists_json, cover_url, duration_seconds, version_json, first_seen_at, last_seen_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)
             ON CONFLICT(source, platform_track_id) DO UPDATE SET
                 recording_id = excluded.recording_id,
                 raw_title = excluded.raw_title,
                 raw_artists_json = excluded.raw_artists_json,
                 cover_url = excluded.cover_url,
                 duration_seconds = excluded.duration_seconds,
                 version_json = excluded.version_json,
                 last_seen_at = excluded.last_seen_at",
            params![
                rid,
                track.source,
                track.id,
                track.title,
                raw_artists_json,
                track.cover_url,
                track.duration_seconds,
                version_json,
                ts
            ],
        )?;
        Ok(())
    }

    pub fn get_recording(&self, id: RecordingId) -> Result<Option<Recording>> {
        let sql = format!("SELECT {REC_COLS} FROM recording WHERE id = ?1");
        Ok(self
            .conn
            .query_row(&sql, params![id], row_to_recording)
            .optional()?)
    }

    /// 某平台条目当前挂在哪条录音下。
    pub fn recording_for_source(
        &self,
        source: &str,
        platform_track_id: &str,
    ) -> Result<Option<RecordingId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT recording_id FROM source_ref WHERE source = ?1 AND platform_track_id = ?2",
                params![source, platform_track_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?)
    }

    pub fn sources_of(&self, rid: RecordingId) -> Result<Vec<SourceRef>> {
        let sql = format!(
            "SELECT {SRC_COLS} FROM source_ref WHERE recording_id = ?1 ORDER BY first_seen_at"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![rid], row_to_source)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 全库搜索:标题子串,或艺人数组 JSON 里的名字子串。大小写不敏感靠 SQLite LIKE。
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Recording>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let like = format!("%{}%", escape_like(q));
        let sql = format!(
            "SELECT {REC_COLS} FROM recording WHERE title LIKE ?1 ESCAPE '\\' OR artists_json LIKE ?1 ESCAPE '\\' ORDER BY title LIMIT ?2"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![like, limit as i64], row_to_recording)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn list_recordings(&self, limit: usize) -> Result<Vec<Recording>> {
        let sql =
            format!("SELECT {REC_COLS} FROM recording ORDER BY created_at DESC, id DESC LIMIT ?1");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], row_to_recording)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn delete_recording(&self, rid: RecordingId) -> Result<()> {
        let n = self
            .conn
            .execute("DELETE FROM recording WHERE id = ?1", params![rid])?;
        if n == 0 {
            return Err(LibraryError::NoSuchRecording(rid));
        }
        Ok(())
    }

    fn recording_exists(&self, rid: RecordingId) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM recording WHERE id = ?1",
                params![rid],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    // -----------------------------------------------------------------------
    // 收藏
    // -----------------------------------------------------------------------

    /// 切换收藏状态,返回切换后是否为收藏。
    pub fn toggle_favorite(&self, rid: RecordingId) -> Result<bool> {
        if !self.recording_exists(rid)? {
            return Err(LibraryError::NoSuchRecording(rid));
        }
        let removed = self
            .conn
            .execute("DELETE FROM favorite WHERE recording_id = ?1", params![rid])?;
        if removed > 0 {
            return Ok(false);
        }
        self.conn.execute(
            "INSERT INTO favorite (recording_id, added_at) VALUES (?1, ?2)",
            params![rid, now()],
        )?;
        Ok(true)
    }

    pub fn is_favorite(&self, rid: RecordingId) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM favorite WHERE recording_id = ?1",
                params![rid],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn list_favorites(&self) -> Result<Vec<Recording>> {
        let sql = format!(
            "SELECT {REC_COLS} FROM recording r JOIN favorite f ON f.recording_id = r.id ORDER BY f.added_at DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_recording)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    // -----------------------------------------------------------------------
    // 最近播放
    // -----------------------------------------------------------------------

    /// 记一次播放。同一首反复播只把那一行改到最新、次数加一,不新增行。
    ///
    /// 先查存在再写:历史表里留一条悬挂 ID,列表就会画出一行根本点不开的歌。
    /// 调用方(播放器起播那一笔)本来就该 `let _ =` 兜住,失败不能影响正在听的这一首。
    pub fn touch_history(&self, rid: RecordingId) -> Result<()> {
        if !self.recording_exists(rid)? {
            return Err(LibraryError::NoSuchRecording(rid));
        }
        let ts = now_ms();
        let tx = Tx::new(&self.conn)?;
        // 时间戳取「当下」与「表内最大值 + 1」的较大者:同一毫秒里连着记几笔时,写序就是
        // 播序,「谁后播」不会平局到交给 SQLite 的行序去猜。多算那一毫秒不碍事 ——
        // 这一列只用来回答「刚才听过」,不负责「准点到哪一秒」。两个分支共用同一个表达式:
        // 新增时那一行还不在表里,更新时它带着旧值参与 MAX,各自都能拿到严格更大值。
        tx.conn.execute(
            "INSERT INTO history (recording_id, played_at, plays)
             VALUES (?1, MAX(?2, (SELECT COALESCE(MAX(played_at), 0) + 1 FROM history)), 1)
             ON CONFLICT(recording_id) DO UPDATE
             SET played_at = MAX(?2, (SELECT COALESCE(MAX(played_at), 0) + 1 FROM history)),
                 plays = plays + 1",
            params![rid, ts],
        )?;
        // 裁剪与写入同一个事务:不给人看见「先涨到 201 再退回 200」的中间态。
        tx.conn.execute(
            "DELETE FROM history WHERE recording_id NOT IN
                 (SELECT recording_id FROM history ORDER BY played_at DESC LIMIT ?1)",
            params![HISTORY_CAP as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 最近播放列表,按最后一次播放倒序。`limit` 留给界面「只画前 50」的余地。
    /// 平局拿行 ID 收尾,只为了让次序可复现。
    pub fn list_history(&self, limit: usize) -> Result<Vec<HistoryEntry>> {
        let sql = format!(
            "SELECT {REC_COLS}, h.played_at, h.plays FROM recording r JOIN history h ON h.recording_id = r.id ORDER BY h.played_at DESC, h.recording_id DESC LIMIT ?1"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(HistoryEntry {
                recording: row_to_recording(row)?,
                played_at: row.get(8)?,
                plays: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 抹掉最近播放,返回清了几行(提示语要说「已清掉 N 条」)。曲库本身不动:
    /// 这里清的是「听过」这件事,不是歌。
    pub fn clear_history(&self) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM history", [])?)
    }

    // -----------------------------------------------------------------------
    // 歌单
    // -----------------------------------------------------------------------

    pub fn create_playlist(&self, name: &str, kind: PlaylistKind) -> Result<PlaylistId> {
        let name = name.trim();
        if name.is_empty() {
            return Err(LibraryError::Invalid("歌单名不能为空".into()));
        }
        self.conn.execute(
            "INSERT INTO playlist (name, kind, created_at) VALUES (?1, ?2, ?3)",
            params![name, kind_str(kind), now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn get_playlist(&self, id: PlaylistId) -> Result<Option<Playlist>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, kind, description, cover_url, created_at FROM playlist WHERE id = ?1",
                params![id],
                row_to_playlist,
            )
            .optional()?)
    }

    pub fn list_playlists(&self) -> Result<Vec<Playlist>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, kind, description, cover_url, created_at FROM playlist ORDER BY created_at DESC, id DESC")?;
        let rows = stmt.query_map([], row_to_playlist)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn rename_playlist(&self, id: PlaylistId, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(LibraryError::Invalid("歌单名不能为空".into()));
        }
        let n = self.conn.execute(
            "UPDATE playlist SET name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
        if n == 0 {
            return Err(LibraryError::NoSuchPlaylist(id));
        }
        Ok(())
    }

    pub fn set_playlist_description(
        &self,
        id: PlaylistId,
        description: Option<&str>,
    ) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE playlist SET description = ?2 WHERE id = ?1",
            params![id, description],
        )?;
        if n == 0 {
            return Err(LibraryError::NoSuchPlaylist(id));
        }
        Ok(())
    }

    pub fn delete_playlist(&self, id: PlaylistId) -> Result<()> {
        let n = self
            .conn
            .execute("DELETE FROM playlist WHERE id = ?1", params![id])?;
        if n == 0 {
            return Err(LibraryError::NoSuchPlaylist(id));
        }
        Ok(())
    }

    /// 歌单内的录音 ID 顺序(按 position)。
    pub fn playlist_recording_ids(&self, id: PlaylistId) -> Result<Vec<RecordingId>> {
        let mut stmt = self.conn.prepare(
            "SELECT recording_id FROM playlist_item WHERE playlist_id = ?1 ORDER BY position",
        )?;
        let rows = stmt.query_map(params![id], |r| r.get::<_, i64>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn playlist_items(&self, id: PlaylistId) -> Result<Vec<Recording>> {
        let ids = self.playlist_recording_ids(id)?;
        let mut out = Vec::with_capacity(ids.len());
        for rid in ids {
            if let Some(rec) = self.get_recording(rid)? {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// 往歌单加一首。`at=None` 追加到末尾,`Some(i)` 插到第 i 个位置(越界钳制)。
    /// 同一录音在同一歌单里只允许出现一次(重复则报 Invalid),避免位置语义混乱。
    pub fn add_to_playlist(
        &self,
        id: PlaylistId,
        rid: RecordingId,
        at: Option<usize>,
    ) -> Result<()> {
        if self.get_playlist(id)?.is_none() {
            return Err(LibraryError::NoSuchPlaylist(id));
        }
        if !self.recording_exists(rid)? {
            return Err(LibraryError::NoSuchRecording(rid));
        }
        let mut order = self.playlist_recording_ids(id)?;
        if order.contains(&rid) {
            return Err(LibraryError::Invalid("该录音已在歌单中".into()));
        }
        let idx = at.map(|i| i.min(order.len())).unwrap_or(order.len());
        order.insert(idx, rid);
        self.rewrite_playlist_items(id, &order)?;
        Ok(())
    }

    /// 按位置移除。
    pub fn remove_from_playlist(&self, id: PlaylistId, position: usize) -> Result<RecordingId> {
        let mut order = self.playlist_recording_ids(id)?;
        if position >= order.len() {
            return Err(LibraryError::Invalid(format!(
                "位置 {position} 超出歌单长度 {}",
                order.len()
            )));
        }
        let removed = order.remove(position);
        self.rewrite_playlist_items(id, &order)?;
        Ok(removed)
    }

    pub fn move_in_playlist(&self, id: PlaylistId, from: usize, to: usize) -> Result<()> {
        let mut order = self.playlist_recording_ids(id)?;
        if from >= order.len() {
            return Err(LibraryError::Invalid(format!("源位置 {from} 越界")));
        }
        let rid = order.remove(from);
        let to = to.min(order.len());
        order.insert(to, rid);
        self.rewrite_playlist_items(id, &order)?;
        Ok(())
    }

    /// 用内存里的新顺序整体重写歌单项,包在一个事务里保证位置密实、不留半态。
    fn rewrite_playlist_items(&self, id: PlaylistId, order: &[RecordingId]) -> Result<()> {
        let ts = now();
        let tx = Tx::new(&self.conn)?;
        tx.conn.execute(
            "DELETE FROM playlist_item WHERE playlist_id = ?1",
            params![id],
        )?;
        for (pos, rid) in order.iter().enumerate() {
            tx.conn.execute(
                "INSERT INTO playlist_item (playlist_id, recording_id, position, added_at) VALUES (?1,?2,?3,?4)",
                params![id, rid, pos as i64, ts],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 播放队列
    // -----------------------------------------------------------------------

    /// 用一批录音整体替换队列,`current` 是初始播放位置(越界钳制到末尾)。
    /// 先全量校验录音存在再开事务:任一 ID 无效则整个队列保持原样(快照语义)。
    pub fn set_queue(&self, ids: &[RecordingId], current: usize) -> Result<usize> {
        for &rid in ids {
            if !self.recording_exists(rid)? {
                return Err(LibraryError::NoSuchRecording(rid));
            }
        }
        let tx = Tx::new(&self.conn)?;
        tx.conn.execute("DELETE FROM queue_item", [])?;
        for (pos, rid) in ids.iter().enumerate() {
            tx.conn.execute(
                "INSERT INTO queue_item (position, recording_id) VALUES (?1, ?2)",
                params![pos as i64, rid],
            )?;
        }
        let clamped = if ids.is_empty() {
            0
        } else {
            current.min(ids.len() - 1)
        };
        set_meta(&tx, "queue_current", &clamped.to_string())?;
        tx.commit()?;
        Ok(clamped)
    }

    /// 读取队列:录音 ID 顺序 + 当前位置。队列为空时 current=0。
    pub fn queue(&self) -> Result<(Vec<RecordingId>, usize)> {
        let mut stmt = self
            .conn
            .prepare("SELECT recording_id FROM queue_item ORDER BY position")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let current = self
            .queue_current()
            .unwrap_or(0)
            .min(ids.len().saturating_sub(1));
        Ok((ids, current))
    }

    pub fn queue_current(&self) -> Result<usize> {
        let v = get_meta(&self.conn, "queue_current")?;
        Ok(v.and_then(|s| s.parse().ok()).unwrap_or(0))
    }

    /// 设置当前播放位置(不改动队列内容)。越界报错,空队列无位置可设。
    pub fn set_queue_current(&self, pos: usize) -> Result<()> {
        let len = self
            .conn
            .query_row("SELECT COUNT(*) FROM queue_item", [], |r| {
                r.get::<_, i64>(0)
            })? as usize;
        if len == 0 {
            return Err(LibraryError::Invalid("队列为空,无当前位置可设".into()));
        }
        if pos >= len {
            return Err(LibraryError::Invalid(format!(
                "位置 {pos} 超出队列长度 {len}"
            )));
        }
        let tx = Tx::new(&self.conn)?;
        set_meta(&tx, "queue_current", &pos.to_string())?;
        tx.commit()?;
        Ok(())
    }

    pub fn clear_queue(&self) -> Result<()> {
        let tx = Tx::new(&self.conn)?;
        tx.conn.execute("DELETE FROM queue_item", [])?;
        set_meta(&tx, "queue_current", "0")?;
        tx.commit()?;
        Ok(())
    }

    // -- 会话偏好 ----------------------------------------------------------

    /// 读一个自由命名的键。`meta` 表里没这个键就是 `None` —— 区别于「存了个空串」,
    /// 后者是调用方存了个空串,得原样还回去。
    ///
    /// 为什么给通用 KV 而不是一堆专用方法:音量、播放模式、音质、上次听到第几秒
    /// 这些项的形状与上限都由应用层定,库把它们各建一张表既没必要又拖慢迁移。
    /// 代价是键名写歪了库拦不住,只能靠调用方集中定义常量来防。
    pub fn pref(&self, key: &str) -> Result<Option<String>> {
        get_meta(&self.conn, key)
    }

    /// 写一个自由命名的键。存在就覆盖,不存在就新增。
    pub fn set_pref(&self, key: &str, value: &str) -> Result<()> {
        let tx = Tx::new(&self.conn)?;
        set_meta(&tx, key, value)?;
        tx.commit()?;
        Ok(())
    }

    /// 抹掉一个键。删不掉不存在的不报错,返回是否真的删了一行。
    pub fn remove_pref(&self, key: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM meta WHERE key = ?1", params![key])?
            > 0)
    }

    // -----------------------------------------------------------------------
    // 歌词缓存
    // -----------------------------------------------------------------------

    /// 取一份缓存的歌词。命中不代表还能用 —— 新鲜与否由调用方拿 `fetched_at` 自己判。
    /// 行里的 JSON 读不懂(版本不兼容、写坏了)当没存过,不值得为这一首歌报错。
    pub fn lyric_cache(&self, source: &str, track_id: &str) -> Result<Option<CachedLyric>> {
        let found: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT lines_json, fetched_at FROM lyric WHERE source = ?1 AND track_id = ?2",
                params![source, track_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(found.and_then(|(raw, fetched_at)| {
            // 空数组要保留成「确实没词」,只有解不动才放弃这一行。
            serde_json::from_str::<Vec<LyricLine>>(&raw)
                .ok()
                .map(|lines| CachedLyric { lines, fetched_at })
        }))
    }

    /// 存一份歌词。空列表也写:「问过,真的没词」与「从没问过」必须分得开,
    /// 否则每一遍播放都要再麻烦一次插件。写入与限额清理走同一个事务:
    /// 拆成两次提交的话,中途被杀就可能留下一个超限的表。
    pub fn set_lyric_cache(&self, source: &str, track_id: &str, lines: &[LyricLine]) -> Result<()> {
        if source.is_empty() || track_id.is_empty() {
            return Err(LibraryError::Invalid("歌词缓存需要平台与曲目 ID".into()));
        }
        let raw = dump(&lines.to_vec())?;
        let ts = now_ms();
        let tx = Tx::new(&self.conn)?;
        tx.conn.execute(
            "INSERT INTO lyric (source, track_id, lines_json, fetched_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(source, track_id) DO UPDATE SET lines_json = ?3, fetched_at = ?4",
            params![source, track_id, raw, ts],
        )?;
        trim_lyrics(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn stats(&self) -> Result<(usize, usize, usize)> {
        let rec = self.count("recording")?;
        let fav = self.count("favorite")?;
        let pl = self.count("playlist")?;
        Ok((rec, fav, pl))
    }

    fn count(&self, table: &str) -> Result<usize> {
        // 表名来自内部常量,不接受用户输入。
        debug_assert!(matches!(table, "recording" | "favorite" | "playlist"));
        let n: i64 = self
            .conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
        Ok(n as usize)
    }
}

fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
            r.get::<_, String>(0)
        })
        .optional()?)
}

fn set_meta(tx: &Tx<'_>, key: &str, value: &str) -> Result<()> {
    tx.conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// 基于 `&self` 的轻量事务守卫。
///
/// rusqlite 的 `Connection::transaction()` 要求 `&mut self`,而曲库对外一律 `&self`
/// (UI 通过 `Mutex<Library>` 或直接共享只读方法调用)。这里用 `execute_batch("BEGIN")`
/// 走只读借用,`Drop` 时若未 commit 自动 `ROLLBACK`,保证 `?` 提前返回不会留下半态。
pub(crate) struct Tx<'a> {
    pub(crate) conn: &'a Connection,
    done: bool,
}

impl<'a> Tx<'a> {
    pub(crate) fn new(conn: &'a Connection) -> Result<Self> {
        // IMMEDIATE 立即抢写锁,单写入桌面端可避免中途 SQLITE_BUSY。
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self { conn, done: false })
    }

    pub(crate) fn commit(mut self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// 把 `lyric` 表压回 [`LYRIC_CAP`] 行以内:超多少就请走最旧的那多少行。
/// 组合主键的表仍有 `rowid`,拿它做定点删除比按时间区间写得准确。
/// 同一个毫秒里写进好几行是常态,所以拿插入序做平票时的第二个依据。
fn trim_lyrics(tx: &Tx) -> Result<()> {
    let kept: i64 = tx
        .conn
        .query_row("SELECT COUNT(*) FROM lyric", [], |row| row.get(0))?;
    let extra = kept - LYRIC_CAP as i64;
    if extra <= 0 {
        return Ok(());
    }
    tx.conn.execute(
        "DELETE FROM lyric WHERE rowid IN
         (SELECT rowid FROM lyric ORDER BY fetched_at ASC, rowid ASC LIMIT ?1)",
        params![extra],
    )?;
    Ok(())
}

/// LIKE 转义:把 `%` `_` `\` 还原为字面量,配合 SQL 里的 `ESCAPE '\'`。
fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mingsi_proto::types::Artist;

    fn artist(name: &str) -> Artist {
        Artist {
            id: None,
            name: name.into(),
            cover_url: None,
        }
    }

    fn trk(source: &str, id: &str, title: &str, version: Option<TrackVersion>) -> Track {
        Track {
            source: source.into(),
            id: id.into(),
            title: title.into(),
            artists: vec![artist("共性")],
            album: None,
            cover_url: None,
            duration_seconds: Some(180.0),
            version,
        }
    }

    #[test]
    fn dedups_same_song_across_platforms() {
        let lib = Library::open_in_memory().unwrap();
        let a = lib
            .upsert_track(&trk("netease", "1", "平凡之路", None))
            .unwrap();
        let b = lib.upsert_track(&trk("qq", "9", "平凡之路", None)).unwrap();
        assert_eq!(a, b, "跨平台同名同艺应归为同一行");
        assert_eq!(lib.stats().unwrap().0, 1);
        assert_eq!(lib.sources_of(a).unwrap().len(), 2);
    }

    #[test]
    fn upsert_same_source_twice_adds_no_row() {
        let lib = Library::open_in_memory().unwrap();
        let first = lib
            .upsert_track(&trk("netease", "1", "同一首", None))
            .unwrap();
        let again = lib
            .upsert_track(&trk("netease", "1", "同一首", None))
            .unwrap();
        assert_eq!(first, again);
        assert_eq!(lib.stats().unwrap().0, 1);
        assert_eq!(lib.sources_of(first).unwrap().len(), 1);
    }

    #[test]
    fn a_later_duration_backfills_a_blank_recording_row() {
        let lib = Library::open_in_memory().unwrap();
        // 早先入库时平台没报时长,recording 那一列就留了个 NULL。
        let headless = Track {
            duration_seconds: None,
            ..trk("netease", "1", "旧入库", None)
        };
        let rid = lib.upsert_track(&headless).unwrap();
        assert_eq!(
            lib.get_recording(rid).unwrap().unwrap().duration_seconds,
            None
        );
        // 后来搜到了带时长的那一条,同一首的 NULL 该被补上。
        let again = lib
            .upsert_track(&trk("netease", "1", "旧入库", None))
            .unwrap();
        assert_eq!(rid, again);
        assert_eq!(
            lib.get_recording(rid).unwrap().unwrap().duration_seconds,
            Some(180.0)
        );
    }

    #[test]
    fn a_known_duration_is_never_overwritten() {
        let lib = Library::open_in_memory().unwrap();
        let rid = lib
            .upsert_track(&trk("netease", "7", "完整时长", None))
            .unwrap();
        // 回填只管空位:这一次的结果只报了个短得多的时长,不能把已经知道的顶掉。
        let shorter = Track {
            duration_seconds: Some(30.0),
            ..trk("netease", "7", "完整时长", None)
        };
        lib.upsert_track(&shorter).unwrap();
        assert_eq!(
            lib.get_recording(rid).unwrap().unwrap().duration_seconds,
            Some(180.0)
        );
    }

    #[test]
    fn version_markers_split_rows() {
        let lib = Library::open_in_memory().unwrap();
        let studio = lib
            .upsert_track(&trk("netease", "1", "现场专辑", None))
            .unwrap();
        let live = TrackVersion {
            live: Some(true),
            ..Default::default()
        };
        let live_id = lib
            .upsert_track(&trk("netease", "2", "现场专辑", Some(live)))
            .unwrap();
        assert_ne!(studio, live_id, "现场版不应并入未标记的录音室行");
        assert_eq!(lib.stats().unwrap().0, 2);
    }

    #[test]
    fn empty_title_is_rejected() {
        let lib = Library::open_in_memory().unwrap();
        let err = lib
            .upsert_track(&trk("netease", "1", "   ", None))
            .unwrap_err();
        assert!(matches!(err, LibraryError::Invalid(_)));
    }

    #[test]
    fn favorite_toggle_and_missing_recording() {
        let lib = Library::open_in_memory().unwrap();
        let rid = lib
            .upsert_track(&trk("netease", "1", "收藏测试", None))
            .unwrap();
        assert!(!lib.is_favorite(rid).unwrap());
        assert!(lib.toggle_favorite(rid).unwrap());
        assert!(lib.is_favorite(rid).unwrap());
        assert_eq!(lib.list_favorites().unwrap().len(), 1);
        assert!(!lib.toggle_favorite(rid).unwrap());
        assert_eq!(lib.list_favorites().unwrap().len(), 0);
        // 不存在的录音不能收藏。
        assert!(matches!(
            lib.toggle_favorite(9999),
            Err(LibraryError::NoSuchRecording(_))
        ));
    }

    #[test]
    fn playlist_preserves_order_through_ops() {
        let lib = Library::open_in_memory().unwrap();
        let a = lib.upsert_track(&trk("n", "a", "A", None)).unwrap();
        let b = lib.upsert_track(&trk("n", "b", "B", None)).unwrap();
        let c = lib.upsert_track(&trk("n", "c", "C", None)).unwrap();
        let pl = lib.create_playlist("我的", PlaylistKind::Owned).unwrap();
        for rid in [a, b, c] {
            lib.add_to_playlist(pl, rid, None).unwrap();
        }
        assert_eq!(lib.playlist_recording_ids(pl).unwrap(), vec![a, b, c]);
        // 把末尾的 c 移到最前。
        lib.move_in_playlist(pl, 2, 0).unwrap();
        assert_eq!(lib.playlist_recording_ids(pl).unwrap(), vec![c, a, b]);
        // 中间插不重复的会拒。
        assert!(matches!(
            lib.add_to_playlist(pl, a, None),
            Err(LibraryError::Invalid(_))
        ));
        // 移除位置 1(现在是 a)。
        let removed = lib.remove_from_playlist(pl, 1).unwrap();
        assert_eq!(removed, a);
        assert_eq!(lib.playlist_recording_ids(pl).unwrap(), vec![c, b]);
    }

    #[test]
    fn history_keeps_one_row_per_song_and_the_newest_on_top() {
        let lib = Library::open_in_memory().unwrap();
        let a = lib.upsert_track(&trk("n", "a", "甲", None)).unwrap();
        let b = lib.upsert_track(&trk("n", "b", "乙", None)).unwrap();
        lib.touch_history(a).unwrap();
        lib.touch_history(b).unwrap();
        // 再听一遍 a。三次写入几乎必定在同一毫秒里,要排得对只能靠时间戳严格递增。
        lib.touch_history(a).unwrap();
        let got = lib.list_history(10).unwrap();
        assert_eq!(got.len(), 2, "两首歌就该两行");
        assert_eq!(
            got.iter().map(|e| e.recording.id).collect::<Vec<_>>(),
            vec![a, b],
            "最后播过的那首要顶到最前"
        );
        assert_eq!(got[0].plays, 2, "反复播只加次数,不该多出第二行");
    }

    #[test]
    fn history_trims_the_oldest_and_follows_a_deleted_recording() {
        let lib = Library::open_in_memory().unwrap();
        let ids: Vec<i64> = (0..=HISTORY_CAP)
            .map(|i| {
                lib.upsert_track(&trk("n", &i.to_string(), &format!("独唱 {i}"), None))
                    .unwrap()
            })
            .collect();
        for id in &ids {
            lib.touch_history(*id).unwrap();
        }
        let kept = lib.list_history(HISTORY_CAP + 10).unwrap();
        assert_eq!(kept.len(), HISTORY_CAP, "多播的那一笔该把最旧的一行裁掉");
        let last = *ids.last().unwrap();
        assert_eq!(kept.first().unwrap().recording.id, last);
        assert!(
            !kept.iter().any(|e| e.recording.id == ids[0]),
            "最早播的那首要被裁掉"
        );
        // 删了录音,历史行跟着走 —— 不能留一行点不开的歌。
        lib.delete_recording(last).unwrap();
        assert!(
            !lib.list_history(HISTORY_CAP)
                .unwrap()
                .iter()
                .any(|e| e.recording.id == last)
        );
        // 清空只抹「听过」,曲子本身还在库里。
        assert!(lib.clear_history().unwrap() > 0);
        assert!(lib.list_history(10).unwrap().is_empty());
        assert_eq!(lib.stats().unwrap().0, ids.len() - 1);
    }

    #[test]
    fn history_refuses_an_unknown_recording() {
        let lib = Library::open_in_memory().unwrap();
        assert!(matches!(
            lib.touch_history(9999),
            Err(LibraryError::NoSuchRecording(_))
        ));
        assert!(lib.list_history(10).unwrap().is_empty());
    }

    #[test]
    fn prefs_round_trip_and_tell_absent_from_empty() {
        let lib = Library::open_in_memory().unwrap();
        // 没存过是 None,存过空串是 `Some("")` —— 应用层要靠这一区分决定
        // 「用默认值」还是「用存下的那个值」。
        assert_eq!(lib.pref("play.volume").unwrap(), None);
        lib.set_pref("play.volume", "").unwrap();
        assert_eq!(lib.pref("play.volume").unwrap(), Some(String::new()));
        lib.set_pref("play.volume", "0.4").unwrap();
        assert_eq!(lib.pref("play.volume").unwrap().as_deref(), Some("0.4"));
        // 另一个键不该跟着挨写。
        lib.set_pref("play.mode", "shuffle").unwrap();
        assert_eq!(lib.pref("play.mode").unwrap().as_deref(), Some("shuffle"));
        assert_eq!(lib.pref("play.volume").unwrap().as_deref(), Some("0.4"));
        // 抹掉留痕:删得掉返 true,再删一次返 false 而不是报错。
        assert!(lib.remove_pref("play.mode").unwrap());
        assert!(!lib.remove_pref("play.mode").unwrap());
        assert_eq!(lib.pref("play.mode").unwrap(), None);
    }

    fn lyric(text: &str) -> LyricLine {
        LyricLine {
            time: 1.5,
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn lyric_cache_separates_unknown_from_known_empty() {
        let lib = Library::open_in_memory().unwrap();
        // 没存过 → None:调用方据此决定要不要去问插件。
        assert!(lib.lyric_cache("n", "a").unwrap().is_none());
        // 存了个空列表 → 命中但 lines 为空:那就是「问过,确实没词」。
        lib.set_lyric_cache("n", "a", &[]).unwrap();
        let hit = lib
            .lyric_cache("n", "a")
            .unwrap()
            .expect("空答案也要占一格");
        assert!(hit.lines.is_empty());
        assert!(hit.fetched_at > 0, "得给出抓取时刻,新鲜与否才有得算");
        // 后来补上了词:覆盖那一格,不是新增。
        lib.set_lyric_cache("n", "a", &[lyric("甲")]).unwrap();
        let hit = lib.lyric_cache("n", "a").unwrap().unwrap();
        assert_eq!(hit.lines.len(), 1);
        assert_eq!(hit.lines[0].text, "甲");
        // 平台或曲目 ID 差一个字就是另一格。
        assert!(lib.lyric_cache("other", "a").unwrap().is_none());
        assert!(lib.lyric_cache("n", "b").unwrap().is_none());
    }

    #[test]
    fn lyric_cache_refuses_an_anonymous_key_and_tolerates_junk() {
        let lib = Library::open_in_memory().unwrap();
        // 没平台或没曲目 ID 都存不了 —— 存进去就再也取不出来,比不存更坑。
        assert!(matches!(
            lib.set_lyric_cache("", "a", &[lyric("甲")]),
            Err(LibraryError::Invalid(_))
        ));
        assert!(matches!(
            lib.set_lyric_cache("n", "", &[lyric("甲")]),
            Err(LibraryError::Invalid(_))
        ));
        // 行里的 JSON 坏了不该让取词报错,只当没存过(下次重问一回)。
        lib.set_lyric_cache("n", "a", &[lyric("甲")]).unwrap();
        lib.conn()
            .execute("UPDATE lyric SET lines_json = '这不是 JSON'", [])
            .unwrap();
        assert!(lib.lyric_cache("n", "a").unwrap().is_none());
    }

    #[test]
    fn lyric_cache_trims_the_oldest_rows() {
        let lib = Library::open_in_memory().unwrap();
        for i in 0..=LYRIC_CAP {
            lib.set_lyric_cache("n", &i.to_string(), &[lyric("词")])
                .unwrap();
        }
        let kept: i64 = lib
            .conn()
            .query_row("SELECT COUNT(*) FROM lyric", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept as usize, LYRIC_CAP, "多写的那一笔该把最旧的一行裁掉");
        assert!(
            lib.lyric_cache("n", "0").unwrap().is_none(),
            "最早存的那首要被请走"
        );
        assert!(
            lib.lyric_cache("n", &LYRIC_CAP.to_string())
                .unwrap()
                .is_some(),
            "刚存的不能被一并删掉"
        );
    }

    #[test]
    fn queue_roundtrip_and_current_clamp() {
        let lib = Library::open_in_memory().unwrap();
        let a = lib.upsert_track(&trk("n", "a", "A", None)).unwrap();
        let b = lib.upsert_track(&trk("n", "b", "B", None)).unwrap();
        // current 越界应钳到末尾。
        let clamped = lib.set_queue(&[a, b], 9).unwrap();
        assert_eq!(clamped, 1);
        let (ids, current) = lib.queue().unwrap();
        assert_eq!(ids, vec![a, b]);
        assert_eq!(current, 1);
        lib.set_queue_current(0).unwrap();
        assert_eq!(lib.queue().unwrap().1, 0);
        // 空队列无位置可设。
        lib.clear_queue().unwrap();
        assert_eq!(lib.queue().unwrap().0.len(), 0);
        assert!(matches!(
            lib.set_queue_current(0),
            Err(LibraryError::Invalid(_))
        ));
    }

    #[test]
    fn search_matches_title_and_artist() {
        let lib = Library::open_in_memory().unwrap();
        lib.upsert_track(&trk("n", "1", "Bohemian Rhapsody", None))
            .unwrap();
        let mut other = trk("n", "2", "Yesterday", None);
        other.artists = vec![artist("The Beatles")];
        lib.upsert_track(&other).unwrap();
        assert_eq!(lib.search("bohemian", 10).unwrap().len(), 1);
        assert_eq!(lib.search("beatles", 10).unwrap().len(), 1);
        assert!(lib.search("不存在", 10).unwrap().is_empty());
    }
}
