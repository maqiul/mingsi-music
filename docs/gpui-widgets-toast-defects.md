# gpui-widgets 轻提示缺陷报告与 0.3.1 修复记录(ToastStack / NotificationStack)

- **对象**:gpui-widgets 0.3.0(原始缺陷);0.3.1(修复实现)
- **来源**:mingsi-music 桌面应用接入登录提示时暴露
- **结论**:0.3.0 的受控设计本身没错,但默认行为与所对齐的 antd 不一致,且两处「按下标当身份」的实现会在条目自动消失时放大成正确性问题。0.3.1 已采用方案 B,新增 `ToastHost` / `NotificationHost` 自管容器,并补上 `duration`、`pause_on_hover`、稳定 `key` 与 `on_dismiss`。
- **验证环境**:mingsi-music 使用 `gpui-widgets = "=0.3.1"` 与 `gpui-pre = "=0.3.14"`;Windows 真窗口冒烟通过,workspace clippy 与测试全绿。

---

## 一、现象

界面弹出两条 info 提示(「正在打开登录窗口(webview),请完成授权」、「登录成功,会话已保存」),用户不点 × 就永远挂在屏幕顶部,把搜索框和账号区挡住。

排查后确认不是漏调 `on_close`:控件根本没有提供「到点自己走」的任何入口,调用方只能自己存到期时刻 + 自己起定时器。没做这件事的接入方,得到的界面就是「提示永不消失」。

---

## 二、四条缺陷

### D1 · 缺 `duration`,默认永不自愈,与 antd 的行为约定不一致

> **0.3.1 状态:已修复。** `ToastItem` / `NotificationItem` 新增 `duration`、`pause_on_hover`、`key`;`ToastHost` / `NotificationHost` 接管条目与计时。`Duration::ZERO` 表示常驻,未指定时长时分别使用 Message 的 3s / 4.5s / 6s 与 Notification 的 4.5s 预设。

以下字段与行号描述的是 0.3.0 的原始缺陷:`ToastItem` 只有三个字段(`toast.rs:30-34`):`message` / `description` / `variant`;builder 链只有 `new` / `success` / `warning` / `danger` / `description`(`toast.rs:36-65`),**没有任何时间入口**。`NotificationItem` 同样(`notification.rs:39-80`,多的只有 `action()` 按钮)。

而模块注释把这件事交给了调用方:

- `toast.rs:4`「自动消失可由调用方用定时器移除条目实现」
- `notification.rs:4` 同一句
- `docs/controls-reference.md:1345`「自动消失 / 手动移除由调用方管理条目集合」

问题不在「谁计时」,而在**默认值反了**。组件文档写的是「视觉对齐 antdv-next Message / Notification」,而 antd 的默认行为是到点自己关:

| 组件 | 属性 | antd 默认 | 语义 | gpui-widgets 0.3.0 | gpui-widgets 0.3.1 |
| --- | --- | --- | --- | --- | --- |
| Message | `duration` | **3**(秒) | 设 `0` 才不自动关 | 无此属性,等效于 `duration = 0` | `ToastHost` 默认 3s;`duration(ZERO)` 常驻 |
| Message | `pauseOnHover` | **true** | 悬停时暂停计时 | 无 | `ToastConfig` 默认 true,条目可覆盖 |
| Message | `key` | — | 唯一标识,`destroy(key)` | 无,只能用下标 | `ToastItem::key`;Host 也会自动分配稳定 key |
| Message | `maxCount` | — | 超限丢最旧 | 无 | `ToastConfig::max_count` |
| Notification | `duration` | **4.5**(秒) | `0` / `false` 不自动关 | 无此属性 | `NotificationHost` 默认 4.5s;`duration(ZERO)` 常驻 |
| Notification | `pauseOnHover` | **true**(5.18.0+) | 同上 | 无 | `NotificationConfig` 默认 true,条目可覆盖 |
| Notification | `key` | — | 同上 | 无 | `NotificationItem::key`;Host 也会自动分配稳定 key |

一个「轻提示」组件把「永不自愈」设成默认,而这条约定只写在源码第 4 行的模块注释里 —— 照着 `ToastItem::new("x").warning()` 这条 builder 链用的人不会读到它。这是本次问题的直接成因。

### D2 · `on_close` 回调的是下标,不是稳定 key

> **0.3.1 状态:已提供稳定身份方案,旧 API 保留兼容边界。** 新增 `on_dismiss(&ToastDismissed { key, index, by_timer })`;`ToastHost` 内部按 key 关闭。旧 `on_close(&usize)` 仍保留给既有调用方,继续把下标当身份时仍须自行承担竞态,新代码不应再使用它。

```rust
// toast.rs:219
pub fn on_close(mut self, listener: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self
// toast.rs:181,下标在构造元素时被捕获进闭包
let close = a11y::click_void(close, move |window, cx| on_close(&ix, window, cx));
// toast.rs:240,ix 来自 items 的位置
for (ix, item) in self.items.iter().enumerate() { ... }
```

只要条目会自己消失,「渲染时的第 2 条」和「点击时的第 2 条」就可能不是同一条:

```
帧 N   items = [A, B, C]     渲染出 close(0) close(1) close(2)
帧 N+k B 到期被移除           items = [A, C]
用户此刻点掉了 B 右边那条 ×   回调收到 ix = 2 → 越界 / 或删掉错误的条目
```

`docs/controls-reference.md:1344` 明确写着「回传被移除条目**下标**」,所以这是有意设计;但它在受控 + 可移除的组合下不成立。antd 用 `key` 正是为了避开这个。0.3.0 的调用方只能靠「越界返回 false」把竞态吞掉(mingsi-music 当时就是这么处理的),代价是偶尔关错一条。

### D3 · element id 由下标派生,违反 README 自己的规则

> **0.3.1 状态:key 优先已修复。** 卡片与关闭钮的 id 改为 `toast-{identity}` / `toast-close-{identity}`,Notification 同理;`identity` 优先取条目 key。`ToastHost` / `NotificationHost` 会自动补 key,因此自管容器全程稳定。无 key 的受控 `ToastStack` 仍回退到 `index-{ix}`,这是兼容底层而非默认推荐路径。

```rust
// toast.rs:103
let toast_id = format!("toast-{ix}");
// toast.rs:152
let close_id = format!("toast-close-{ix}");
// notification.rs:204
let close_id = format!("notif-close-{ix}");
```

卡片本身是 `.id(ElementId::Name(toast_id.into()))` 的有状态元素(`toast.rs:135`)。而 `README.md:283` 对叠层控件的要求是:

> id 须跨帧稳定,勿用每帧自增计数器

下标在条目移除后必然整体前移,等价于「用位置当身份」:hover / active / 焦点态会串到隔壁卡片上,读屏软件的 `Semantics` id 也会跟着错位(`toast.rs:104`、`toast.rs:182-185`)。D2 与 D3 是同一个根因的两面:**这套 API 没有条目的稳定身份**。

### D4 · 结构性事实:现有形态下组件不可能自管计时

> **0.3.1 状态:通过新增 Entity 容器解决。** 受控 `ToastStack` / `NotificationStack` 仍保持 `IntoElement<Element = Deferred>`;新增的 `ToastHost` / `NotificationHost` 实现 `Render`,自己持有条目、到期时刻与 ticker。

`README.md:266-272` 把 `ToastStack` / `NotificationStack` 归入「无状态控件」,0.3.0 的实现上它们是:

```rust
// toast.rs:225-228
impl IntoElement for ToastStack {
    type Element = Deferred;
    fn into_element(self) -> Self::Element { ... }
}
```

`IntoElement::into_element()` 不接 `&mut Window` / `&mut App`,更拿不到 `Context`,所以**在现有形态里无法 spawn 定时器**;而 `into_element` 每帧重建,即便换成自定义 `Element` 在 draw 里 spawn 也会重复起任务。

这条不是缺陷,但它决定了修法必须二选一:要么**保持受控、只补默认值与文档**,要么**引入一个 Entity 容器**。库内已经有现成的自管计时样板可以照搬 —— `src/display/countdown.rs:136-145`(`foreground_executor().spawn` + `background_executor().timer()` + `this.upgrade()` 退出)。

---

## 三、建议 API(0.3.1 实际采用方案 B,并吸收方案 A)

0.3.1 的公开入口与方案 B 一致:`ToastHost::new/config/show/show_with/dismiss/clear` 与 `NotificationHost` 同名方法;条目 builder 增加 `key/duration/pause_on_hover`,受控栈增加 `on_dismiss`。下面的方案 A / B 保留为设计决策记录。

### 方案 A(小改,保持受控,不破坏现有调用方)

```rust
impl ToastItem {
    /// 到点自动移除的时长。默认 3s;`Duration::ZERO` 表示常驻。
    /// 到期由 ToastStack 通过 on_expire 回报,条目集合仍由调用方持有。
    pub fn duration(self, duration: Duration) -> Self;
    pub fn pause_on_hover(self, pause: bool) -> Self;   // 默认 true
    pub fn key(self, key: impl Into<SharedString>) -> Self;
}

impl ToastStack {
    /// 替代 on_close(&usize):同时给 key 与当前下标,老调用方可继续只用下标。
    pub fn on_dismiss(self, f: impl Fn(&ToastDismissed, &mut Window, &mut App) + 'static) -> Self;
}

pub struct ToastDismissed {
    pub key: Option<SharedString>,
    pub index: usize,
    /// 到期为 true、用户点 × 为 false。调用方据此决定要不要记日志。
    pub by_timer: bool,
}
```

要点:

1. **到期回报必须由控件发出**。控件不持有状态,但仍可以在 draw 阶段比较「现在 vs 到期时刻」,把到期的 key 攒进一次回调 —— 或者更简单:让 `ToastStack::new(items)` 多接一个 `now: Instant` 参数,由调用方的心跳驱动(0.3.0 宿主当时就是这么做的)。
2. `on_close(&usize)` 保留一个过渡版本,内部转调 `on_dismiss`,下个大版本再删。
3. element id 改为 `key` 优先、无 key 时才退回下标:`toast-{key}` / `toast-close-{key}`,顺手解决 D3。
4. **默认值从「常驻」改成「3s / 4.5s」是行为变更**,建议在 CHANGELOG 里按 breaking 标注,或先在一个 minor 版本里只加 API、默认仍为常驻,由调用方显式打开。

### 方案 B(推荐,补一个自管容器)

新增 `ToastHost`(Entity + `Render`),把「条目集合 + 计时 + 上限」收进库内:

```rust
pub struct ToastHost;

impl ToastHost {
    pub fn new(cx: &mut Context<Self>) -> Self;
    /// 默认 TTL 按类型取:info/success 3s、warning 4.5s、error 6s;条目 duration 或 show_with 可覆盖
    pub fn show(&mut self, item: ToastItem, cx: &mut Context<Self>);
    pub fn show_with(&mut self, item: ToastItem, duration: Duration, cx: &mut Context<Self>);
    pub fn dismiss(&mut self, key: &SharedString, cx: &mut Context<Self>);
    pub fn clear(&mut self, cx: &mut Context<Self>);
    pub fn config(&mut self, cfg: ToastConfig) -> Self;   // max_count / pause_on_hover;TTL 由条目或 show_with 指定
}

// render 中:root.child(toast_host.clone())  // 内部复用卡片与堆栈布局,自己管定时器
```

这样接入方拿到的就是 antd 的开箱行为,不再需要自己有心跳;`ToastStack` 继续作为受控底层保留给需要完全掌控的人。`NotificationStack` 同理配 `NotificationHost`。

---

## 四、实现要点(0.3.1 已落地)

1. **单一 ticker,不要每条目一个任务**。每个 Host 一个循环 + 每条记录 `expires_at: Instant`,每拍只扫一遍;没有活跃计时器时退出,不空转。`NOTICE_TICK` 为 50ms。
2. **存到期时刻,不要存剩余时长**。剩余时长会被 ticker 频率绑死(改成 250ms 就全变慢),到期时刻不会。
3. **`pauseOnHover`**:暂停时记下 `paused_at`,恢复时把 `expires_at` 顺延,而不是冻结剩余时长。
4. **ticker 懒启动且只跑一份**:`show_with` 在有活跃计时器时启动;全部暂停或清空后停止,恢复悬停或新增条目时再启动。实体释放时 `weak_entity.update` 失败,循环自然退出。
5. **`max_count` 溢出丢最旧**(antd 行为),最新条目插在数组头部,截断尾部。
6. **id 稳定**:element id 与 `Semantics` id 都用 key;Host 自动补 key,受控栈无 key 时才回退当前位置。

---

## 五、验收清单

0.3.1 已覆盖纯逻辑测试;mingsi-music 另做了真窗口冒烟:约 3 秒时两条 error 提示可见,约 10 秒时全部消失,全程未点击按钮、未操作账号。悬停与 ticker 生命周期以库侧离线测试为准,未为验收操作用户桌面。

纯逻辑(可离线单测,不需要窗口):

- [x] `default_toast_duration(Success) < default_toast_duration(Warning) < default_toast_duration(Danger)`,且最长一档 < 30s
- [x] `duration = ZERO` 的条目在任何 `now` 下都不到期
- [x] 到期时刻恰好相等时算「已到期」(边界只有一种解释)
- [x] `trim_oldest` 丢最旧且保持剩余顺序;Host 的 key 不随当前位置变化
- [x] `max_count` 截断丢的是最旧一条
- [x] hover 暂停期间到期时刻被顺延,恢复后不会同拍集体消失

真窗口冒烟:

- [x] 一条 error 提示到点自动消失,不需要任何点击(mingsi-music 实测两条同时消失)
- [ ] 三条不同 TTL 的提示先后弹出,各自到点消失,不需要任何点击
- [ ] 一条到期消失后,立刻点另一条的 ×,关掉的确实是鼠标所指那条(验 D2/D3)
- [ ] 鼠标停在错误提示上不放,它不消失;移开后按剩余时间消失
- [ ] 全部提示消失后,后台 ticker 已退出(可用 FpsMeter 或日志确认无空转)

---

## 六、mingsi-music 迁移结果(0.3.1)

宿主侧的手写 TTL 兜底已删除,显示生命周期完全交给控件库:

- `crates/mingsi-app/src/state.rs`:`Notice` 只保留 `level` / `message`;`ViewState::take_notices()` 取走待显示提示并清空,不再有 `gone_at`、`ttl_for`、`expire(now)` 或 `dismiss(ix)`。
- `crates/mingsi-app/src/ui.rs`:`Shell` 持有 `Entity<ToastHost>`,配置 `max_count = 6` 并沿用默认 `pause_on_hover = true`;根视图直接挂载 `self.toast.clone()`。
- `Shell::say` 负责即时投递,`Shell::flush_notices` 在心跳里兜底;事件通道产生的提示统一走 `ToastHost::show`,Host 自行处理到期、悬停暂停、关闭与上限。
- 不再用 `ToastStack::on_close(&usize)`,因此 D2 的下标竞态在宿主侧消失。

这也是优先采用方案 B 的理由:每个接入方不必各自重写 TTL、心跳与 hover 暂停,控件库提供一套可测试的默认行为。

---

## 七、参考

- antd Message:<https://ant.design/components/message>(`duration` 默认 3、`pauseOnHover` 默认 true、`key`、`maxCount`)
- antd Notification:<https://ant.design/components/notification>(`duration` 默认 4.5、`pauseOnHover` 5.18.0+、`showProgress` 5.18.0+、`key`)
- 0.3.1 实现位置:`src/feedback/toast.rs:30-159,198-200,248-297,315-393,395-597`;`src/feedback/notification.rs:31-182,483-691`;`src/feedback/notice_timer.rs:1-90`
- 0.3.0 历史缺陷位置:`src/feedback/toast.rs:4,30-34,36-65,103,152,181,210-246`;`src/feedback/notification.rs:4,39-80,113,204,235,264-`;`src/display/countdown.rs:136-145`;`README.md:142-143,266-283`;`docs/controls-reference.md:1338-1353,1804`
