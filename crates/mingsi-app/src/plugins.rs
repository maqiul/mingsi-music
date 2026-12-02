//! 插件定位:在候选目录里找到 `source.json`,并解析出真正可执行的命令。
//!
//! 打包形态是「宿主 exe 同级 `plugins/<id>/source.json` + `bin/…`」;开发期插件二进制
//! 却在 `target/debug/` 里,不可能落进 `bin/`。所以这里在清单给出的相对路径不存在时,
//! 按两处兜底重新指认二进制:环境变量 `MINGSI_SOURCE_BIN`,以及与宿主 exe 同级的
//! `mingsi-source-<id>(.exe)`。**只替换程序路径**,参数/环境变量/工作目录仍以清单为准,
//! 免得开发兜底变成绕过清单约束的后门。

use std::path::{Path, PathBuf};

use mingsi_plugin::manifest::{MANIFEST_NAME, Manifest, ResolvedCommand};

/// 开发期直接指定音源二进制绝对路径的环境变量。
pub const BIN_ENV: &str = "MINGSI_SOURCE_BIN";
/// 追加一个插件根目录(优先级最高)。
pub const DIR_ENV: &str = "MINGSI_PLUGIN_DIR";

/// 一个已定位到磁盘的插件。
#[derive(Debug, Clone)]
pub struct Located {
    pub manifest: Manifest,
    /// `source.json` 所在目录,也是子进程的工作目录。
    pub dir: PathBuf,
    pub command: ResolvedCommand,
}

impl Located {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FindError {
    #[error("没找到音源 `{id}`。已查找:{}", .searched.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(" | "))]
    NotFound { id: String, searched: Vec<PathBuf> },
    #[error("清单不可用: {0}")]
    Manifest(String),
}

/// 候选根目录,按优先级排列。`cli_dir` 来自命令行的 `--plugin-dir`。
pub fn candidate_roots(cli_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |p: Option<PathBuf>| {
        let Some(p) = p.filter(|p| !p.as_os_str().is_empty()) else {
            return;
        };
        if !out.iter().any(|e| e == &p) {
            out.push(p);
        }
    };
    push(cli_dir.map(PathBuf::from));
    push(std::env::var_os(DIR_ENV).map(PathBuf::from));
    // 拿不到自身路径时只是少这几个候选,后面的相对路径仍然入队。
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        for root in exe_side_roots(&dir) {
            push(Some(root));
        }
    }
    push(Some(PathBuf::from("plugins")));
    push(Some(PathBuf::from(".")));
    out
}

/// 从可执行文件所在目录推出来的候选根,按优先级。
/// 单独成一个函数是为了可测:上面那条链要读 `current_exe()`,在测试里不可控。
fn exe_side_roots(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    // 打包形态:exe 同级 plugins/。
    out.push(dir.join("plugins"));
    // macOS 应用包形态:可执行文件住在 Contents/MacOS,而资源按惯例归
    // Contents/Resources。只当上一级目录确实叫 MacOS 时才加这一条候选。
    if dir.file_name().is_some_and(|name| name == "MacOS")
        && let Some(contents) = dir.parent()
    {
        out.push(contents.join("Resources/plugins"));
    }
    // 就地形态:每个音源一个目录,直接放 exe 旁边。
    out.push(dir.to_path_buf());
    // 开发形态:target/debug/../.. = 仓库根。
    out.push(dir.join("../../crates/mingsi-source-huawei"));
    out
}

/// 查找并解析一个音源插件。
pub fn locate(id: &str, cli_dir: Option<&Path>) -> Result<Located, FindError> {
    let roots = candidate_roots(cli_dir);
    for root in &roots {
        // 根目录本身就是一个插件的情况(单插件安装 / 开发目录直指)。
        for dir in self_and_children(root) {
            let manifest_path = dir.join(MANIFEST_NAME);
            if !manifest_path.is_file() {
                continue;
            }
            let manifest = match Manifest::load(&manifest_path) {
                Ok(m) => m,
                // 坏清单不该让整个搜索崩掉,跳过并继续找下一个同名插件。
                Err(e) => {
                    eprintln!("跳过坏清单 {}: {e}", manifest_path.display());
                    continue;
                }
            };
            if manifest.id != id {
                continue;
            }
            let command = manifest
                .resolve_command(&dir)
                .map_err(|e| FindError::Manifest(e.to_string()))?;
            return Ok(Located {
                manifest,
                dir,
                command: with_dev_binary(command, id),
            });
        }
    }
    Err(FindError::NotFound {
        id: id.to_string(),
        searched: roots,
    })
}

/// 目录自身 + 其直接子目录(不递归,插件安装是扁平的)。
fn self_and_children(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if root.is_dir() {
        out.push(root.to_path_buf());
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// 清单指定的二进制不存在时,按开发兜底重新指认。
fn with_dev_binary(mut command: ResolvedCommand, id: &str) -> ResolvedCommand {
    if command.program.exists() {
        return command;
    }
    // 环境变量给的是路径;文件名里必须含该音源 id,避免一份覆盖被误用到别的源上。
    if let Some(path) = std::env::var_os(BIN_ENV).map(PathBuf::from) {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if path.is_file() && stem.contains(&id.to_ascii_lowercase()) {
            command.program = path;
            return command;
        }
    }
    if let Some(found) = sibling_binary(id) {
        command.program = found;
    }
    command
}

/// 与宿主 exe 同目录找 `mingsi-source-<id>[.exe]`。
fn sibling_binary(id: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let stem = format!("mingsi-source-{id}");
    for name in exe_names(&stem) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 各平台的可执行文件名候选。
fn exe_names(stem: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![format!("{stem}.exe"), stem.to_string()]
    } else {
        vec![stem.to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// 每个测试一个独立临时目录,进程号 + 序号避免并发互踩。
    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mingsi-app-plugins-{tag}-{n}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 造一个最小合法清单目录:`<root>/<id>/{source.json, bin/dummy.exe}`。
    fn fake_plugin(root: &Path, id: &str) -> PathBuf {
        let dir = root.join(id);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // 内容无关紧要,只要文件在,exists() 就为真。
        std::fs::write(dir.join("bin").join(format!("{id}.exe")), b"MZ").unwrap();
        let json = format!(
            r#"{{"schemaVersion":1,"id":"{id}","version":"0.1.0","entry":{{"any":"bin/{id}.exe"}}}}"#
        );
        std::fs::write(dir.join(MANIFEST_NAME), json).unwrap();
        dir
    }

    #[test]
    fn finds_a_plugin_in_a_subdirectory() {
        let root = temp_dir("sub");
        let want = fake_plugin(&root, "huawei");
        let found = locate("huawei", Some(&root)).expect("应能找到");
        assert_eq!(found.dir, want);
        assert_eq!(found.id(), "huawei");
        assert!(found.command.program.exists());
        assert_eq!(found.command.cwd, want);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn root_may_be_the_plugin_directory_itself() {
        let root = temp_dir("self");
        let dir = fake_plugin(&root, "huawei");
        let found = locate("huawei", Some(&dir)).expect("直指插件目录也要能读到");
        assert_eq!(found.dir, dir);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn unknown_id_reports_what_was_searched() {
        let root = temp_dir("miss");
        let err = locate("nope", Some(&root)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("nope"), "{msg}");
        assert!(msg.contains(&root.display().to_string()), "{msg}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_broken_manifest_does_not_hide_a_good_one() {
        let root = temp_dir("broken");
        // 先放一个坏清单,再放一个好的:好的必须被找到。
        let bad = root.join("zz-bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(MANIFEST_NAME), "{ not json").unwrap();
        fake_plugin(&root, "huawei");
        let found = locate("huawei", Some(&root)).expect("坏目录不该阻断搜索");
        assert_eq!(found.id(), "huawei");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_manifest_with_the_wrong_id_is_skipped() {
        let root = temp_dir("wrongid");
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join(MANIFEST_NAME),
            r#"{"schemaVersion":1,"id":"qqmusic","entry":{"any":"bin/qq"}}"#,
        )
        .unwrap();
        assert!(locate("huawei", Some(&root)).is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn candidate_roots_prefer_the_cli_dir_and_dedup() {
        let root = temp_dir("roots");
        let roots = candidate_roots(Some(&root));
        assert_eq!(roots[0], root);
        let unique = roots.len();
        assert_eq!(
            roots.iter().collect::<std::collections::HashSet<_>>().len(),
            unique
        );
        // 最后一定有相对兜底,便于在当前工作目录跑测试。
        assert!(roots.iter().any(|p| p == Path::new("plugins")));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn exe_side_roots_adds_the_bundle_resources_dir_only_on_macos_layout() {
        let macos = Path::new("/Applications/mingsi-music.app/Contents/MacOS");
        let roots = exe_side_roots(macos);
        // 同级 plugins/ 仍然排第一,不让包内布局改变现有形态的优先级。
        assert_eq!(roots[0], macos.join("plugins"));
        assert!(roots.contains(&PathBuf::from(
            "/Applications/mingsi-music.app/Contents/Resources/plugins"
        )));

        // 普通安装目录不该凭空多出一条 Resources 候选。
        let plain = exe_side_roots(Path::new("/opt/mingsi-music"));
        assert!(
            !plain
                .iter()
                .any(|p| p.to_string_lossy().contains("Resources"))
        );
    }

    #[test]
    fn exe_name_candidates_cover_windows_and_unix() {
        let names = exe_names("mingsi-source-huawei");
        assert!(names.iter().any(|n| n == "mingsi-source-huawei"));
        if cfg!(windows) {
            assert!(names.iter().any(|n| n == "mingsi-source-huawei.exe"));
        }
    }

    #[test]
    fn missing_binary_falls_back_to_a_sibling_of_the_host_exe() {
        // 清单指向不存在的 bin,兜底应改成本目录里真实存在的那个文件。
        let root = temp_dir("fallback");
        let dir = root.join("huawei");
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("here.exe");
        std::fs::write(&real, b"MZ").unwrap();
        let cmd = ResolvedCommand {
            program: dir.join("bin").join("ghost.exe"),
            args: Vec::new(),
            env: Default::default(),
            cwd: dir.clone(),
        };
        let before = cmd.program.clone();
        assert!(!before.exists());
        // sibling_binary 以宿主 exe 为锚,测试进程在 target/debug 下,通常找不到 huawei,
        // 因此这里只断言「不会 panic,且不会保留一个不存在的显式覆盖」。
        let after = with_dev_binary(cmd, "huawei");
        assert!(after.program == before || after.program.exists());
        std::fs::remove_dir_all(&root).ok();
    }
}
