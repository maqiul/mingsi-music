//! 双向 JSON-RPC 连接。
//!
//! 协议文档 §7 把「双向重入」列为最容易漏掉的一点：宿主正在等 `source.auth.login` 返回时，
//! 必须仍能处理插件发来的 `host.webview.open`。所以这里把四件事彻底拆开：
//!
//! - **读循环**只解帧与分派，绝不同步执行耗时 handler；
//! - **响应匹配**走独立的 pending 表；
//! - **请求执行**丢给 worker 线程；
//! - **写操作**串行化到单一队列，避免并发写导致帧交错。
//!
//! 等待对端响应时不持有任何 registry / 会话 / 数据库锁。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded};
use serde_json::Value;

use mingsi_proto::frame::{FrameReader, FrameWriter};
use mingsi_proto::rpc::{Id, Incoming, Notification, Request, Response, RpcError, RpcErrorCode};

/// 单次调用的默认预算（协议文档 §9：默认 60 秒）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// worker 上限。协议本身不限流，这里只防本机线程爆炸，正常音源流量远够不到。
const MAX_CONCURRENT_HANDLERS: usize = 32;

fn envelope<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("RPC 信封序列化不应失败")
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("连接已关闭")]
    Closed,
    #[error("调用超时，已请求取消")]
    Timeout,
    #[error("对端返回错误: {0}")]
    Remote(RpcError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("协议损坏: {0}")]
    Protocol(String),
}

impl TransportError {
    pub fn to_rpc_error(&self) -> RpcError {
        match self {
            Self::Closed => RpcError::new(RpcErrorCode::Unavailable, "音源连接已断开"),
            Self::Timeout => RpcError::new(RpcErrorCode::Canceled, "调用超时"),
            Self::Remote(err) => err.clone(),
            Self::Protocol(m) => RpcError::new(RpcErrorCode::Protocol, m.clone()),
            Self::Io(e) => RpcError::new(RpcErrorCode::Network, e.to_string()),
        }
    }
}

/// 传给 handler 的取消信号。超时或收到 `$/cancelRequest` 后置位；
/// handler 应在网络往返边界检查它，丢弃结果并停止写回。
#[derive(Clone, Default)]
pub struct CancellationToken {
    flag: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// 分发入站请求的回调。实现方决定如何把 method 映射到业务逻辑。
pub trait Dispatcher: Send + Sync + 'static {
    /// 在一个 worker 线程里调用；实现方负责用 [`Connection::respond`] 把 `id` 对应的结果送回。
    fn dispatch(
        &self,
        id: &Id,
        method: &str,
        params: Value,
        cancel: CancellationToken,
        conn: &Arc<Connection>,
    );

    /// 入站通知（`initialized` / `$/progress` / `shutdown` 等）。
    ///
    /// 在读线程上调用，因此**不得在这里做反向请求或任何阻塞操作**；
    /// 需要回手宿主时自己另起线程并把 `conn` 带过去。
    fn on_notification(&self, _method: &str, _params: Value, _conn: &Arc<Connection>) {}
}

/// 在飞请求表：对端 id → 应答回投通道。收成一个别名，不让这串泛型铺满字段声明。
type PendingReplies = Mutex<HashMap<String, Sender<Result<Value, RpcError>>>>;

/// 一条已建立的 stdio 双向连接。
pub struct Connection {
    write_tx: Sender<String>,
    pending: Arc<PendingReplies>,
    /// 正在执行的入站请求的取消令牌，按对端 id 索引。
    cancelling: Arc<Mutex<HashMap<String, CancellationToken>>>,
    next_seq: AtomicU64,
    id_prefix: &'static str,
    alive: Arc<AtomicBool>,
    inflight: Arc<AtomicUsize>,
}

impl Connection {
    /// 启动读/写两条后台线并把入站消息交给 dispatcher。
    pub fn start<R, W, D>(reader: R, writer: W, dispatcher: D, id_prefix: &'static str) -> Arc<Self>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
        D: Dispatcher,
    {
        let alive = Arc::new(AtomicBool::new(true));
        let (write_tx, write_rx) = bounded::<String>(256);
        let conn = Arc::new(Self {
            write_tx,
            pending: Arc::new(Mutex::new(HashMap::new())),
            cancelling: Arc::new(Mutex::new(HashMap::new())),
            next_seq: AtomicU64::new(1),
            id_prefix,
            alive: alive.clone(),
            inflight: Arc::new(AtomicUsize::new(0)),
        });

        // 写线程：所有出帧在此排队，保证一帧不会与另一帧交错。
        thread::spawn({
            let alive = alive.clone();
            let mut fw = FrameWriter::new(writer);
            move || {
                while let Ok(frame) = write_rx.recv() {
                    if fw.write_raw(&frame).is_err() {
                        alive.store(false, Ordering::SeqCst);
                        break;
                    }
                }
            }
        });

        // 读线程：只解帧 + 分派，绝不在这里执行 handler。
        thread::spawn({
            let conn = conn.clone();
            let dispatcher = Arc::new(dispatcher);
            move || {
                let mut fr = FrameReader::new(reader);
                // 读到 EOF 或解帧失败就收流，统一进 close()。
                while let Ok(raw) = fr.read_raw() {
                    conn.handle_raw(&raw, &dispatcher);
                }
                conn.close();
            }
        });

        conn
    }

    fn next_id(&self) -> Id {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        if self.id_prefix == "p" {
            Id::next_plugin(seq)
        } else {
            Id::next_host(seq)
        }
    }

    fn handle_raw<D: Dispatcher>(self: &Arc<Self>, raw: &str, dispatcher: &Arc<D>) {
        match Incoming::parse(raw) {
            Ok(Incoming::Response { id, outcome }) => {
                let key = id.to_string();
                let slot = self.pending.lock().unwrap().remove(&key);
                if let Some(slot) = slot {
                    let _ = slot.send(outcome);
                }
            }
            Ok(Incoming::Request(req)) => self.spawn_handler(req, dispatcher),
            Ok(Incoming::Notification(note)) => self.handle_notification(&note, dispatcher),
            // 畸形消息按「连接损坏」处理：协议文档 §3 要求不能靠宽松解析续命。
            Err(_) => self.close(),
        }
    }

    fn spawn_handler<D: Dispatcher>(self: &Arc<Self>, req: Request, dispatcher: &Arc<D>) {
        if self.inflight.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT_HANDLERS {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            let _ = self.respond(
                &req.id,
                Err(RpcError::new(RpcErrorCode::Unavailable, "音源正忙")),
            );
            return;
        }

        let cancel = CancellationToken::new();
        self.cancelling
            .lock()
            .unwrap()
            .insert(req.id.to_string(), cancel.clone());

        let conn = self.clone();
        let disp = dispatcher.clone();
        let inflight = self.inflight.clone();
        let id = req.id;
        let method = req.method;
        let params = req.params.unwrap_or(Value::Null);
        thread::spawn(move || {
            disp.dispatch(&id, &method, params, cancel, &conn);
            conn.cancelling.lock().unwrap().remove(&id.to_string());
            inflight.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn handle_notification<D: Dispatcher>(
        self: &Arc<Self>,
        note: &Notification,
        dispatcher: &Arc<D>,
    ) {
        match note.method.as_str() {
            "$/cancelRequest" => self.cancel_inflight(note),
            _ => dispatcher.on_notification(
                &note.method,
                note.params.clone().unwrap_or(Value::Null),
                self,
            ),
        }
    }

    /// 按 `$/cancelRequest` 的参数取消一条在飞的入站请求。
    /// 参数不合法或令牌已随请求结束被摘掉，都当无事发生。
    fn cancel_inflight(&self, note: &Notification) {
        let Some(id) = note
            .params
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(|v| v.as_str())
        else {
            return;
        };
        if let Some(tok) = self.cancelling.lock().unwrap().get(id) {
            tok.cancel();
        }
    }

    /// 回复一个入站请求。handler 用它把结果送回对端。
    pub fn respond(&self, id: &Id, outcome: Result<Value, RpcError>) -> Result<(), TransportError> {
        let body = match outcome {
            Ok(result) => Response::ok(id.clone(), result),
            Err(err) => Response::err(id.clone(), err),
        };
        self.send_frame(envelope(&body))
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), TransportError> {
        self.send_frame(envelope(&Notification::new(method, params)))
    }

    fn send_frame(&self, frame: String) -> Result<(), TransportError> {
        if !self.is_alive() {
            return Err(TransportError::Closed);
        }
        self.write_tx
            .send(frame)
            .map_err(|_| TransportError::Closed)
    }

    /// 发起一次请求并等待响应。超时后自动发 `$/cancelRequest` 并清掉等待项。
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        let id = self.next_id();
        let key = id.to_string();
        let (tx, rx) = bounded::<Result<Value, RpcError>>(1);
        self.pending.lock().unwrap().insert(key.clone(), tx);

        if let Err(e) = self.send_frame(envelope(&Request::new(id, method, params))) {
            self.pending.lock().unwrap().remove(&key);
            return Err(e);
        }

        match recv_with_wake(&rx, timeout, || self.is_alive()) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(TransportError::Remote(err)),
            Err(Wake::Timeout) => {
                self.pending.lock().unwrap().remove(&key);
                // 超时后告知对端可以放弃了。协议文档 §9：不保证平台请求已停止，
                // 但等待项必须立刻移除，不能让后续调用撞号。
                let _ = self.notify(
                    mingsi_proto::types::method::CANCEL_REQUEST,
                    serde_json::json!({ "id": key }),
                );
                Err(TransportError::Timeout)
            }
            Err(Wake::Closed) => Err(TransportError::Closed),
        }
    }

    /// 连接结束时唤醒所有等待者，避免调用方挂到超时为止。
    fn fail_all(&self) {
        let err = RpcError::new(RpcErrorCode::Unavailable, "音源连接已断开");
        let mut map = self.pending.lock().unwrap();
        for (_, slot) in map.drain() {
            let _ = slot.send(Err(err.clone()));
        }
        drop(map);
        for tok in self.cancelling.lock().unwrap().values() {
            tok.cancel();
        }
    }

    pub fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.fail_all();
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

enum Wake {
    Timeout,
    Closed,
}

/// `recv_timeout` 但要能在连接被判定断开时立刻醒来，而不是干等满 60 秒。
fn recv_with_wake<F: Fn() -> bool>(
    rx: &Receiver<Result<Value, RpcError>>,
    timeout: Duration,
    alive: F,
) -> Result<Result<Value, RpcError>, Wake> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(Wake::Timeout);
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(v) => return Ok(v),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if !alive() {
                    return Err(Wake::Closed);
                }
            }
            Err(_) => return Err(Wake::Closed),
        }
    }
}
