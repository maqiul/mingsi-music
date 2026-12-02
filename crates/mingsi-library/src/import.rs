//! 导入快照语义。
//!
//! 曲库设计 §3 与协议 §8 把导入定义为「完整快照」:
//! - 一页页喂 [`ImportPage`],`nextCursor` 为空才是末页;
//! - **只有走到末页才允许提交**,中途 commit 一律拒绝([`LibraryError::ImportNotFinished`]);
//! - 提交时整批 upsert 包在**一个事务**里,任一条失败全部回滚,库要么全新要么全旧;
//! - `remoteDeleted` 只在正常结束的末页、且平台确认远端集合真被删除时才为真。
//!
//! 曲库本身不替调用方决定「这个快照对应收藏还是某个歌单」——那属于上层策展策略。
//! 这里只负责把快照原子地落到 recording + source_ref,并把涉及的录音 ID 交回,
//! 由 UI / curator 去 reconcile 收藏或歌单。

use mingsi_proto::types::{CollectionRef, ImportPage, Track};

use crate::error::{LibraryError, Result};
use crate::library::{Library, Tx};
use crate::model::{RecordingId, match_key};

/// 一次快照提交的统计。`created` / `updated` 指**平台来源**的新增与刷新:
/// 该 `(source, platform_track_id)` 之前不存在算 created,存在算 updated。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommitStats {
    pub created: usize,
    pub updated: usize,
    pub total: usize,
}

/// 累积分页、末页才提交的导入器。
pub struct Importer<'a> {
    lib: &'a Library,
    run_id: String,
    source: String,
    collection: CollectionRef,
    tracks: Vec<Track>,
    pages: usize,
    finished: bool,
    remote_deleted: bool,
    last_cursor: String,
}

impl<'a> Importer<'a> {
    pub fn new(
        lib: &'a Library,
        run_id: impl Into<String>,
        source: impl Into<String>,
        collection: CollectionRef,
    ) -> Self {
        Self {
            lib,
            run_id: run_id.into(),
            source: source.into(),
            collection,
            tracks: Vec::new(),
            pages: 0,
            finished: false,
            remote_deleted: false,
            last_cursor: String::new(),
        }
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn collection(&self) -> &CollectionRef {
        &self.collection
    }

    /// 已累积的曲目数。
    pub fn collected(&self) -> usize {
        self.tracks.len()
    }

    /// 是否已收到末页(`nextCursor` 为空)。
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// 末页确认的「远端集合已删除」标志;非结束时恒为 false。
    pub fn remote_deleted(&self) -> bool {
        self.remote_deleted
    }

    /// 喂入一页。空 `nextCursor` 记为末页;非末页时 cursor 必须相对上一次推进,
    /// 否则判定为死循环并拒绝(宿主客户端也有一道同样校验,这里纵深防御)。
    pub fn push_page(&mut self, page: &ImportPage) -> Result<()> {
        if self.finished {
            return Err(LibraryError::Invalid("导入已结束,不能再喂页".into()));
        }
        if !page.next_cursor.is_empty() && page.next_cursor == self.last_cursor {
            return Err(LibraryError::Invalid(
                "nextCursor 未推进,疑似分页死循环".into(),
            ));
        }
        self.last_cursor = page.next_cursor.clone();
        self.pages += 1;
        self.tracks.extend(page.tracks.iter().cloned());
        if page.next_cursor.is_empty() {
            self.finished = true;
            // remote_deleted 只有末页可信;中间页即便被误置也忽略。
            self.remote_deleted = page.remote_deleted;
        }
        Ok(())
    }

    /// 提交快照:必须已到末页。整批 upsert 在一个事务内完成,返回统计与涉及的录音 ID。
    /// 空标题的曲目跳过(不阻断整批),与 [`Library::upsert_track`] 的拒绝语义配合。
    pub fn commit(self) -> Result<(CommitStats, Vec<RecordingId>)> {
        if !self.finished {
            return Err(LibraryError::ImportNotFinished);
        }
        let tx = Tx::new(self.lib.conn())?;
        let mut created = 0usize;
        let mut updated = 0usize;
        let mut ids = Vec::with_capacity(self.tracks.len());
        for track in &self.tracks {
            if match_key(&track.title, &track.artists).is_empty() {
                continue;
            }
            let existed = self
                .lib
                .recording_for_source(&track.source, &track.id)?
                .is_some();
            let rid = self.lib.upsert_track(track)?;
            if existed {
                updated += 1;
            } else {
                created += 1;
            }
            ids.push(rid);
        }
        tx.commit()?;
        Ok((
            CommitStats {
                created,
                updated,
                total: self.tracks.len(),
            },
            ids,
        ))
    }

    /// 丢弃已累积的页,不写库。
    pub fn abort(self) {
        // 未开事务,直接丢弃 self.tracks。显式写出以表达意图。
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mingsi_proto::types::{Artist, Track};

    fn track(source: &str, id: &str, title: &str) -> Track {
        Track {
            source: source.into(),
            id: id.into(),
            title: title.into(),
            artists: vec![Artist {
                id: None,
                name: "歌手".into(),
                cover_url: None,
            }],
            album: None,
            cover_url: None,
            duration_seconds: Some(200.0),
            version: None,
        }
    }

    fn page(tracks: Vec<Track>, next: &str, remote_deleted: bool) -> ImportPage {
        ImportPage {
            tracks,
            next_cursor: next.into(),
            partial: false,
            remote_deleted,
        }
    }

    #[test]
    fn rejects_commit_before_last_page() {
        let lib = Library::open_in_memory().unwrap();
        let mut imp = Importer::new(&lib, "r1", "huawei", CollectionRef::default());
        imp.push_page(&page(vec![track("huawei", "1", "甲")], "c2", false))
            .unwrap();
        assert!(!imp.is_finished());
        assert!(matches!(
            imp.commit().unwrap_err(),
            LibraryError::ImportNotFinished
        ));
        // 未提交:库里什么都没有。
        let (rec, _, _) = lib.stats().unwrap();
        assert_eq!(rec, 0);
    }

    #[test]
    fn commits_full_snapshot_atomically() {
        let lib = Library::open_in_memory().unwrap();
        let mut imp = Importer::new(&lib, "r1", "huawei", CollectionRef::default());
        imp.push_page(&page(vec![track("huawei", "1", "甲")], "c2", false))
            .unwrap();
        imp.push_page(&page(vec![track("huawei", "2", "乙")], "", true))
            .unwrap();
        assert!(imp.is_finished());
        assert!(imp.remote_deleted());
        let (stats, ids) = imp.commit().unwrap();
        assert_eq!(stats.created, 2);
        assert_eq!(stats.updated, 0);
        assert_eq!(ids.len(), 2);
        assert_eq!(lib.stats().unwrap().0, 2);
    }

    #[test]
    fn reimport_is_idempotent_updates_not_creates() {
        let lib = Library::open_in_memory().unwrap();
        let mut first = Importer::new(&lib, "r1", "netease", CollectionRef::default());
        first
            .push_page(&page(vec![track("netease", "9", "夜曲")], "", false))
            .unwrap();
        first.commit().unwrap();

        let mut second = Importer::new(&lib, "r2", "netease", CollectionRef::default());
        second
            .push_page(&page(vec![track("netease", "9", "夜曲")], "", false))
            .unwrap();
        let (stats, _) = second.commit().unwrap();
        assert_eq!(stats.created, 0);
        assert_eq!(stats.updated, 1);
        // 仍是同一条录音。
        assert_eq!(lib.stats().unwrap().0, 1);
    }

    #[test]
    fn detects_stuck_cursor() {
        let lib = Library::open_in_memory().unwrap();
        let mut imp = Importer::new(&lib, "r", "x", CollectionRef::default());
        imp.push_page(&page(vec![], "same", false)).unwrap();
        let err = imp.push_page(&page(vec![], "same", false)).unwrap_err();
        assert!(matches!(err, LibraryError::Invalid(_)));
    }

    #[test]
    fn cross_source_same_song_shares_one_recording() {
        let lib = Library::open_in_memory().unwrap();
        let mut imp = Importer::new(&lib, "r", "a", CollectionRef::default());
        imp.push_page(&page(vec![track("a", "1", "同一首")], "", false))
            .unwrap();
        imp.commit().unwrap();

        let mut imp2 = Importer::new(&lib, "r2", "b", CollectionRef::default());
        imp2.push_page(&page(vec![track("b", "X", "同一首")], "", false))
            .unwrap();
        imp2.commit().unwrap();

        // 两个平台各一条来源,但合并成同一行录音。
        assert_eq!(lib.stats().unwrap().0, 1);
        let rid = lib.recording_for_source("a", "1").unwrap().unwrap();
        assert_eq!(lib.sources_of(rid).unwrap().len(), 2);
    }
}
