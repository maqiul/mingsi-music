//! 音源访问抽象与多源注册表。
//!
//! 编排层只依赖 [`PlayableSource`] 这个最小 trait,而不是具体的 [`PluginClient`]:
//! - 生产环境 [`impl`](impl-PlayableSource-for-PluginClient) 把子进程客户端适配进来;
//! - 测试里用内存假源实现同一 trait,无需拉起任何子进程即可跑完整链路。

use std::collections::HashMap;
use std::sync::Arc;

use mingsi_plugin::PluginClient;
use mingsi_proto::error::SourceError;
use mingsi_proto::types::{AuthStatus, LyricLine, Page, Playback, Track};

/// 播放器需要的音源能力子集。签名对齐 [`PluginClient`] 的宿主侧方法。
pub trait PlayableSource: Send + Sync {
    /// 稳定身份,等于 `source.json` 的 id,也是曲库 `SourceRef.source` 里存的值。
    fn id(&self) -> &str;

    /// descriptor 声明的能力位;编排层据此决定要不要发某类请求。
    fn supports(&self, capability: &str) -> bool;

    fn search(&self, query: &str, cursor: &str, limit: u32) -> Result<Page<Track>, SourceError>;

    fn resolve(&self, track: &Track, quality: &str) -> Result<Playback, SourceError>;

    fn lyrics(&self, track_id: &str) -> Result<Vec<LyricLine>, SourceError>;

    /// 登录态。默认按未登录处理,真实实现应转发给音源。
    fn auth_status(&self) -> Result<AuthStatus, SourceError> {
        Ok(AuthStatus::default())
    }
}

impl PlayableSource for PluginClient {
    fn id(&self) -> &str {
        &self.id
    }

    fn supports(&self, capability: &str) -> bool {
        PluginClient::supports(self, capability)
    }

    fn search(&self, query: &str, cursor: &str, limit: u32) -> Result<Page<Track>, SourceError> {
        PluginClient::search(self, query, cursor, limit)
    }

    fn resolve(&self, track: &Track, quality: &str) -> Result<Playback, SourceError> {
        PluginClient::resolve(self, track, quality)
    }

    fn lyrics(&self, track_id: &str) -> Result<Vec<LyricLine>, SourceError> {
        PluginClient::lyrics(self, track_id)
    }

    fn auth_status(&self) -> Result<AuthStatus, SourceError> {
        PluginClient::auth_status(self)
    }
}

/// 已注册音源的集合,按 id 取用;保留注册顺序以便稳定地跨源搜索。
#[derive(Default)]
pub struct SourceRegistry {
    sources: HashMap<String, Arc<dyn PlayableSource>>,
    order: Vec<String>,
}

impl SourceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册(同 id 覆盖)。返回被替换的旧客户端(若有)。
    pub fn register(&mut self, source: Arc<dyn PlayableSource>) -> Option<Arc<dyn PlayableSource>> {
        let id = source.id().to_string();
        let replaced = self.sources.insert(id.clone(), source);
        if replaced.is_none() {
            self.order.push(id);
        }
        replaced
    }

    pub fn unregister(&mut self, id: &str) -> Option<Arc<dyn PlayableSource>> {
        self.order.retain(|x| x != id);
        self.sources.remove(id)
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn PlayableSource>> {
        self.sources.get(id).cloned()
    }

    /// 注册顺序的 id 列表。
    pub fn ids(&self) -> &[String] {
        &self.order
    }

    /// 按注册顺序遍历。
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn PlayableSource>> {
        self.order.iter().filter_map(move |id| self.sources.get(id))
    }

    pub fn len(&self) -> usize {
        self.sources.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy {
        id: String,
    }

    impl PlayableSource for Dummy {
        fn id(&self) -> &str {
            &self.id
        }
        fn supports(&self, _c: &str) -> bool {
            true
        }
        fn search(&self, _q: &str, _cu: &str, _l: u32) -> Result<Page<Track>, SourceError> {
            Ok(Page {
                items: Vec::new(),
                next_cursor: String::new(),
                has_more: false,
            })
        }
        fn resolve(&self, _t: &Track, _q: &str) -> Result<Playback, SourceError> {
            Ok(Playback::default())
        }
        fn lyrics(&self, _id: &str) -> Result<Vec<LyricLine>, SourceError> {
            Ok(Vec::new())
        }
    }

    fn dummy(id: &str) -> Arc<dyn PlayableSource> {
        Arc::new(Dummy { id: id.into() })
    }

    #[test]
    fn registry_keeps_registration_order_and_dedups() {
        let mut reg = SourceRegistry::new();
        reg.register(dummy("a"));
        reg.register(dummy("b"));
        assert_eq!(reg.ids(), &["a".to_string(), "b".to_string()]);
        // 覆盖同名不应重复追加顺序。
        reg.register(dummy("a"));
        assert_eq!(reg.ids(), &["a".to_string(), "b".to_string()]);
        assert_eq!(reg.len(), 2);
        assert!(reg.get("a").is_some());
        assert!(reg.get("missing").is_none());
        reg.unregister("a");
        assert_eq!(reg.ids(), &["b".to_string()]);
    }
}
