//! 插件进程入口:在 stdin/stdout 上把华为音乐音源服务起来。
//!
//! 唯一的装配点是 [`mingsi_source_huawei::build_from_env`]:业务域可由环境变量
//! `HUAWEI_MUSIC_API_BASE` 覆盖(镜像/代理场景),缺省走生产域。音乐会话不来自环境变量,
//! 而是进程起来后由 `on_ready` 从宿主会话存储读回。
//! 插件身份 id 由宿主在握手时分配,进程本身不需要知道被装成了什么 id。

// 发行版不再带控制台:被宿主拉起时宿主会套一层 CREATE_NO_WINDOW,被双击运行时
// 也不该黑一个窗口出来。调试版保留,便于直接在终端里看日志。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use mingsi_plugin::sdk::serve_stdio;

fn main() -> std::io::Result<()> {
    serve_stdio(Arc::new(mingsi_source_huawei::build_from_env()))
}
