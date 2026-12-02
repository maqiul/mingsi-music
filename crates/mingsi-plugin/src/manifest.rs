//! `source.json` 交付清单。
//!
//! 清单只回答「怎么启动」：展示信息与能力集一律来自 `initialize` 握手时插件自报的
//! descriptor（协议文档 §10），清单里的同名字段宿主不读。

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

pub const MANIFEST_NAME: &str = "source.json";
pub const DESCRIPTOR_CACHE_NAME: &str = "descriptor.json";

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("清单不是合法 JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("缺少 schemaVersion")]
    MissingSchemaVersion,
    #[error("schemaVersion {0} 不受支持，当前只实现 1")]
    UnsupportedSchema(u32),
    #[error("id `{0}` 非法：必须匹配 [a-z0-9_-]{{1,40}}")]
    InvalidId(String),
    #[error("entry 为空，没有任何平台入口")]
    EmptyEntry,
    #[error("当前平台 {platform} 既无平台键也无 any 兜底")]
    NoEntryForPlatform { platform: String },
    #[error("入口路径 `{0}` 逃逸出插件目录")]
    PathEscapes(String),
    #[error("args 必须是插件目录内的相对路径，收到 `{0}`")]
    AbsoluteArg(String),
    #[error("`{0}` 含 `..`，被拒绝")]
    DotDot(String),
    #[error("清单缺少 entry 字段")]
    MissingEntry,
}

/// 插件身份 id 的字符集校验，与宿主导入规则一致。
pub fn is_valid_source_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// 当前平台的清单键。
pub fn platform_key() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows-x64"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "darwin-arm64"
        } else {
            "darwin-x64"
        }
    } else if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-x64"
    }
}

/// 两种写法：目录内可执行文件的相对路径字符串，或 `{command,args,env}` 启动参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum EntrySpec {
    Binary(String),
    Interpreter {
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

// 手写 Deserialize：untagged 会把 `{"command":...}` 先往 Binary(String) 上试，
// 报出来的错误信息是「expected a string」，对插件作者毫无帮助。
struct EntrySpecVisitor;

impl<'de> Visitor<'de> for EntrySpecVisitor {
    type Value = EntrySpec;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("插件目录内的可执行路径字符串，或 {command,args,env} 对象")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<EntrySpec, E> {
        Ok(EntrySpec::Binary(v.to_string()))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<EntrySpec, A::Error> {
        let mut command: Option<String> = None;
        let mut args: Vec<String> = Vec::new();
        let mut env = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "command" => command = Some(map.next_value()?),
                "args" => args = map.next_value()?,
                "env" => env = map.next_value()?,
                _ => {
                    let _ = map.next_value::<serde_json::Value>()?;
                }
            }
        }
        let command = command.ok_or_else(|| de::Error::missing_field("command"))?;
        Ok(EntrySpec::Interpreter { command, args, env })
    }
}

impl<'de> Deserialize<'de> for EntrySpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<EntrySpec, D::Error> {
        d.deserialize_any(EntrySpecVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    pub id: String,
    /// 仅用于显示与更新提示，不参与身份判断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 官方源标记。宿主不再把它打进安装包，仍由用户「添加音源」安装。
    #[serde(default)]
    pub builtin: bool,
    /// 平台键优先、`any` 兜底。宿主只选一个，失败后不做替换。
    pub entry: BTreeMap<String, EntrySpec>,
}

impl Manifest {
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let m: Manifest = serde_json::from_str(raw)?;
        m.validate()?;
        Ok(m)
    }

    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let raw = std::fs::read_to_string(path).map_err(|_| {
            ManifestError::Json(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("读不到 {}", path.display()),
            )))
        })?;
        Self::parse(&raw)
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != 1 {
            return Err(ManifestError::UnsupportedSchema(self.schema_version));
        }
        if !is_valid_source_id(&self.id) {
            return Err(ManifestError::InvalidId(self.id.clone()));
        }
        if self.entry.is_empty() {
            return Err(ManifestError::EmptyEntry);
        }
        Ok(())
    }

    /// 取当前平台入口。宿主先试平台键，缺失才回退 `any`。
    pub fn entry_for(&self, platform: &str) -> Result<&EntrySpec, ManifestError> {
        self.entry
            .get(platform)
            .or_else(|| self.entry.get("any"))
            .ok_or_else(|| ManifestError::NoEntryForPlatform {
                platform: platform.to_string(),
            })
    }

    /// 把清单解析成可直接 `Command::new` 的 argv。
    ///
    /// 所有相对路径都在 `plugin_dir` 内解析，含 `..` 或逃逸目录的一律拒绝——
    /// 不经 shell，也不做变量展开（协议文档 §2.1）。
    pub fn resolve_command(&self, plugin_dir: &Path) -> Result<ResolvedCommand, ManifestError> {
        let spec = self.entry_for(platform_key())?;
        match spec {
            EntrySpec::Binary(rel) => {
                let exe = inside_dir(plugin_dir, rel)
                    .ok_or_else(|| ManifestError::PathEscapes(rel.clone()))?;
                Ok(ResolvedCommand {
                    program: exe,
                    args: Vec::new(),
                    env: BTreeMap::new(),
                    cwd: plugin_dir.to_path_buf(),
                })
            }
            EntrySpec::Interpreter { command, args, env } => {
                // 带本机路径分隔符的相对 command 在插件目录内解析；纯名字走 PATH。
                let program = if command.contains('/') || command.contains('\\') {
                    inside_dir(plugin_dir, command)
                        .ok_or_else(|| ManifestError::PathEscapes(command.clone()))?
                } else {
                    PathBuf::from(command)
                };
                let mut resolved = Vec::with_capacity(args.len());
                for a in args {
                    if a.contains("..") {
                        return Err(ManifestError::DotDot(a.clone()));
                    }
                    let p = Path::new(a);
                    // `is_absolute` 依赖当前平台：Windows 上 `/etc/passwd` 缺盘符不算绝对，
                    // 但它从根起算，绝不该被当作插件目录内的相对 arg。清单是可移植产物，
                    // 因此对前导分隔符（POSIX `/` 与 Windows `\`）一律按绝对拒绝。
                    if p.is_absolute() || a.starts_with('/') || a.starts_with('\\') {
                        return Err(ManifestError::AbsoluteArg(a.clone()));
                    }
                    // 插件目录内真实存在的相对 arg 才转成绝对路径，其余原样传。
                    resolved.push(match inside_dir(plugin_dir, a) {
                        Some(abs) if abs.exists() => abs.to_string_lossy().into_owned(),
                        None => return Err(ManifestError::PathEscapes(a.clone())),
                        Some(_) => a.clone(),
                    });
                }
                Ok(ResolvedCommand {
                    program,
                    args: resolved,
                    env: env.clone(),
                    cwd: plugin_dir.to_path_buf(),
                })
            }
        }
    }
}

/// 归一化后判断 `rel` 是否落在 `base` 内；是则返回拼接路径。
/// 只走 Component 不碰文件系统，所以符号链接由上层的安装校验负责。
fn inside_dir(base: &Path, rel: &str) -> Option<PathBuf> {
    let p = Path::new(rel);
    if p.is_absolute() || p.as_os_str().is_empty() {
        return None;
    }
    let mut out = base.to_path_buf();
    for c in p.components() {
        match c {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            // `..`、根、盘符一律拒绝，不给目录外写权限的机会。
            _ => return None,
        }
    }
    Some(out)
}

#[derive(Debug, Clone)]
pub struct ResolvedCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "schemaVersion": 1,
        "id": "example-node",
        "version": "1.0.0",
        "entry": {
            "darwin-arm64": "bin/netease",
            "windows-x64": "bin/netease.exe",
            "any": { "command": "node", "args": ["main.mjs"], "env": { "NODE_ENV": "production" } }
        }
    }"#;

    #[test]
    fn parses_and_picks_platform_key() {
        let m = Manifest::parse(SAMPLE).unwrap();
        assert_eq!(m.id, "example-node");
        assert!(!m.builtin);
        assert_eq!(
            m.entry_for("darwin-arm64").unwrap(),
            &EntrySpec::Binary("bin/netease".into())
        );
        assert_eq!(
            m.entry_for("linux-x64").unwrap(),
            &EntrySpec::Interpreter {
                command: "node".into(),
                args: vec!["main.mjs".into()],
                env: BTreeMap::from([("NODE_ENV".into(), "production".into())])
            }
        );
    }

    #[test]
    fn rejects_bad_id_and_schema() {
        assert!(Manifest::parse(&SAMPLE.replace("\"example-node\"", "\"Bad ID!\"")).is_err());
        assert!(Manifest::parse(&SAMPLE.replace("\"example-node\"", "\"\"")).is_err());
        assert!(
            Manifest::parse(&SAMPLE.replace("\"schemaVersion\": 1", "\"schemaVersion\": 2"))
                .is_err()
        );
        assert!(Manifest::parse(&SAMPLE.replace("\"example-node\"", "\"a\"")).is_ok());
    }

    #[test]
    fn missing_command_field_has_useful_message() {
        let raw = r#"{"schemaVersion":1,"id":"x","entry":{"any":{"args":["a.mjs"]}}}"#;
        let err = Manifest::parse(raw).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("command"), "实际: {msg}");
    }

    #[test]
    fn binary_entry_stays_inside_plugin_dir() {
        let raw = r#"{"schemaVersion":1,"id":"x","entry":{"any":"bin/run"}}"#;
        let m = Manifest::parse(raw).unwrap();
        let dir = Path::new("/tmp/plugin");
        let cmd = m.resolve_command(dir).unwrap();
        assert_eq!(cmd.program, dir.join("bin/run"));
        assert_eq!(cmd.cwd, dir);

        let escape = r#"{"schemaVersion":1,"id":"x","entry":{"any":"../../evil.bin"}}"#;
        let m = Manifest::parse(escape).unwrap();
        assert!(matches!(
            m.resolve_command(dir),
            Err(ManifestError::PathEscapes(_))
        ));

        let abs = r#"{"schemaVersion":1,"id":"x","entry":{"any":"/usr/bin/totally-not-mine"}}"#;
        let m = Manifest::parse(abs).unwrap();
        assert!(matches!(
            m.resolve_command(dir),
            Err(ManifestError::PathEscapes(_))
        ));
    }

    #[test]
    fn interpreter_rejects_absolute_and_dotdot_args() {
        let dir = Path::new("/tmp/plugin");
        let abs = r#"{"schemaVersion":1,"id":"x","entry":{"any":{"command":"node","args":["/etc/passwd"]}}}"#;
        assert!(matches!(
            Manifest::parse(abs).unwrap().resolve_command(dir),
            Err(ManifestError::AbsoluteArg(_))
        ));
        let up = r#"{"schemaVersion":1,"id":"x","entry":{"any":{"command":"node","args":["../main.mjs"]}}}"#;
        assert!(matches!(
            Manifest::parse(up).unwrap().resolve_command(dir),
            Err(ManifestError::DotDot(_))
        ));
    }

    #[test]
    fn no_fallback_when_platform_and_any_both_absent() {
        let raw = r#"{"schemaVersion":1,"id":"x","entry":{"darwin-arm64":"bin/a"}}"#;
        let m = Manifest::parse(raw).unwrap();
        assert!(matches!(
            m.entry_for("windows-x64"),
            Err(ManifestError::NoEntryForPlatform { .. })
        ));
    }

    #[test]
    fn id_charset_is_exactly_as_documented() {
        assert!(is_valid_source_id("huawei"));
        assert!(is_valid_source_id("example_1-2"));
        assert!(!is_valid_source_id(""));
        assert!(!is_valid_source_id("UPPER"));
        assert!(!is_valid_source_id("has space"));
        assert!(!is_valid_source_id(&"x".repeat(41)));
    }
}
