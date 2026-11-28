//! 浏览器帧流的**上行输入**：线上形状 → 一种可校验、可限流的输入值 → MCP 调用。
//!
//! 设计见 `docs/design/browser.md` §7.1。这一层只有三件事：
//!
//! 1. **解析**：同时接受前端 `browserProtocol.ts` 的线上形状（`input_mouse` /
//!    `input_keyboard` / `ack`）与 issue #19 写下的归一形状（`{type:"input",
//!    kind:"mouse|keyboard|navigate|scroll"}`）。前者是**契约**（`apps/web` 已经
//!    在发），后者是对外文档口径；两者归一成同一个 [`BrowserInput`]。
//! 2. **校验**：坐标 / 字符串长度 / 枚举取值都在这里挡住，不把任意 JSON 送进
//!    `tools/call`（否则一个坏字段就是一次 60 秒的 MCP 超时）。
//! 3. **映射**：`BrowserInput` → Playwright MCP 的工具名 + 参数。
//!
//! # 选型：为什么是 Playwright MCP 的坐标工具，不是自己讲 CDP
//!
//! 沙箱里的 Chromium 由 Playwright 启动，CDP 是 Playwright 的**进程内**通道；
//! 控制面拿不到那条 pipe，也没有第二个 CDP 端口可连（只有 MCP 端点绑在回环）。
//! 所以输入必须走 MCP。`@playwright/mcp@0.0.86` 在 `--caps=vision` 下提供
//! `browser_mouse_move_xy` / `_down` / `_up` / `_wheel` / `_click_xy` 与
//! `browser_press_key`，正好覆盖前端发来的鼠标/键盘消息（见 `assets/browser/`，
//! 镜像默认打开 `vision`）。
//!
//! **已知映射损失**（诚实记账，不假装支持）：
//!
//! - Playwright MCP 没有暴露 `keyboard.down/up`（`browser_keydown` 是 `skillOnly`
//!   工具，永远不在 `tools/list` 里）。所以一个 `keyDown` 映射成一次
//!   `keyboard.press`（down+up），`keyUp` 是 no-op；修饰键组合编码成
//!   `Control+Shift+a` 这种组合键字符串。按下不放的修饰键（按住 Shift 再点）
//!   在 v1 不成立——前端的每个 keyDown 都自带 modifiers，所以常用路径不受影响。
//! - 鼠标工具不接修饰键（MCP 的坐标工具没有 modifiers 参数），shift+点击在 v1
//!   会丢掉修饰键；前端仍会把 modifiers 发上来（协议不缺字段），只是执行侧忽略。
//! - 输入是**串行**执行的：一个连接同一时刻只有一条 `tools/call` 在路上，
//!   慢页面不会因为乱序输入而点错位置。

use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// 一帧输入允许的最大坐标（含负值：`mouseMoved` 可能来自拖出画布）。
pub const MAX_COORD: f64 = 100_000.0;

/// 滚轮 / 拖动增量的绝对值上限。
pub const MAX_DELTA: f64 = 100_000.0;

/// 单个按键名 / code 的最大长度。
pub const MAX_KEY_CHARS: usize = 64;

/// 单条 `text` 事件的最大字符数（前端逐字发送；这里只防一条消息塞一篇文章）。
pub const MAX_TEXT_CHARS: usize = 64;

/// 导航地址的最大长度（与浏览器的地址栏常量同量级）。
pub const MAX_URL_CHARS: usize = 4096;

/// 输入限流：每个连接每秒最多这么多个事件。
pub const INPUT_BURST_PER_SECOND: u32 = 240;

/// 鼠标按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    /// 线上字符串（Playwright 的 `button` 参数同值）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "left" => Some(Self::Left),
            "middle" => Some(Self::Middle),
            "right" => Some(Self::Right),
            _ => None,
        }
    }
}

/// 鼠标事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEvent {
    Move,
    Down,
    Up,
    Wheel,
}

/// 键盘事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    Down,
    Up,
    Char,
}

/// 页面动作（`navigate` 类输入共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageAction {
    Open,
    Back,
    Forward,
    Reload,
}

impl PageAction {
    /// 稳定字符串（错误体 / 测试断言）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Back => "back",
            Self::Forward => "forward",
            Self::Reload => "reload",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "open" | "navigate" | "goto" => Some(Self::Open),
            "back" => Some(Self::Back),
            "forward" => Some(Self::Forward),
            "reload" => Some(Self::Reload),
            _ => None,
        }
    }
}

/// 修饰键。线上既有对象形状（issue 记录）也有 CDP 位域（前端 `modifiers: 7`）。
// 四个独立的修饰键位，不是"三个以上布尔开关"的分支参数（clippy 的默认判据）。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub alt: bool,
    pub ctrl: bool,
    pub meta: bool,
    pub shift: bool,
}

impl Modifiers {
    /// CDP 位域：Alt=1、Ctrl=2、Meta=4、Shift=8。
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self {
            alt: bits & 1 != 0,
            ctrl: bits & 2 != 0,
            meta: bits & 4 != 0,
            shift: bits & 8 != 0,
        }
    }

    /// 组合键前缀（Playwright 的写法，顺序固定，保证测试可断言）。
    fn chord_prefix(self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.ctrl {
            parts.push("Control");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.meta {
            parts.push("Meta");
        }
        parts.join("+")
    }
}

/// 一次鼠标输入。
#[derive(Debug, Clone, PartialEq)]
pub struct MouseInput {
    pub event: MouseEvent,
    pub x: f64,
    pub y: f64,
    pub button: MouseButton,
    pub click_count: u32,
    pub delta_x: f64,
    pub delta_y: f64,
    /// 解析出来但 v1 的执行侧不用（MCP 的坐标工具没有 modifiers 参数）。
    pub modifiers: Modifiers,
}

/// 一次键盘输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInput {
    pub event: KeyEvent,
    pub key: String,
    pub code: String,
    pub key_code: u32,
    /// 这次按键要输入的文本（可打印字符 / Enter 的 `\r`）；快捷键为 `None`。
    pub text: Option<String>,
    pub modifiers: Modifiers,
}

/// 一条已校验的输入。
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserInput {
    Mouse(MouseInput),
    Key(KeyInput),
    /// 一段文本，一次一个字符地按键输入（前端 `kind:'text'` 的线上形状）。
    Text {
        text: String,
    },
    /// 页面动作；`url` 只在 `Open` 时有意义。
    Navigate {
        action: PageAction,
        url: Option<String>,
    },
}

/// 连接上行的一条消息。
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMessage {
    /// 确认上一帧已画完（`pacing=ack` 的节流依据）。
    Ack { seq: u64 },
    /// 一次输入。
    Input(BrowserInput),
}

/// 解析 / 校验失败的稳定分类。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    /// 不是 JSON。
    #[error("帧不是合法 JSON")]
    BadJson,
    /// 不是认识的 `type`。
    #[error("未知的帧类型: {0}")]
    UnknownType(String),
    /// 缺字段 / 取值非法。
    #[error("输入不合法: {0}")]
    Invalid(String),
    /// 超出长度 / 坐标范围。
    #[error("输入超出范围: {0}")]
    OutOfRange(String),
}

impl InputError {
    /// 稳定的机器可读码（回给前端 / 测试断言）。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadJson => "bad_json",
            Self::UnknownType(_) => "unknown_type",
            Self::Invalid(_) => "invalid_input",
            Self::OutOfRange(_) => "input_out_of_range",
        }
    }
}

/// 把一条 WS 文本帧解析成 [`ClientMessage`]。
///
/// 接受的形状（归一后语义一致）：
///
/// ```text
/// {"type":"ack","seq":12}
/// {"type":"input_mouse","eventType":"mouseMoved","x":1,"y":2,"button":"none",
///  "clickCount":1,"deltaX":0,"deltaY":0,"modifiers":0}
/// {"type":"input_keyboard","eventType":"keyDown","key":"a","code":"KeyA",
///  "windowsVirtualKeyCode":65,"modifiers":0,"text":"a"}
/// {"type":"input","kind":"mouse","event":"down","x":1,"y":2,"button":"left"}
/// {"type":"input","kind":"keyboard","event":"down","key":"a","code":"KeyA"}
/// {"type":"input","kind":"navigate","action":"back"}
/// {"type":"input","kind":"navigate","action":"open","url":"https://example.com/"}
/// {"type":"input","kind":"scroll","x":1,"y":2,"deltaX":0,"deltaY":-120}
/// ```
pub fn parse_client_message(raw: &str) -> Result<ClientMessage, InputError> {
    let value: Value = serde_json::from_str(raw).map_err(|_| InputError::BadJson)?;
    if !value.is_object() {
        return Err(InputError::Invalid("顶层必须是对象".to_owned()));
    }
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| InputError::Invalid("缺 type".to_owned()))?;
    match kind {
        "ack" => {
            let seq = value
                .get("seq")
                .and_then(Value::as_u64)
                .ok_or_else(|| InputError::Invalid("ack 缺 seq（非负整数）".to_owned()))?;
            Ok(ClientMessage::Ack { seq })
        }
        "input" => {
            let kind = value
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| InputError::Invalid("input 缺 kind".to_owned()))?;
            match kind {
                "mouse" | "scroll" => parse_mouse_object(&value, kind == "scroll")
                    .map(|input| ClientMessage::Input(BrowserInput::Mouse(input))),
                "keyboard" | "key" => parse_key_object(&value, true)
                    .map(|input| ClientMessage::Input(BrowserInput::Key(input))),
                "text" => {
                    let text = text_field(&value, "text")?;
                    Ok(ClientMessage::Input(BrowserInput::Text { text }))
                }
                "navigate" => {
                    let action = value
                        .get("action")
                        .and_then(Value::as_str)
                        .and_then(PageAction::parse)
                        .ok_or_else(|| {
                            InputError::Invalid(
                                "navigate 的 action 须是 open|back|forward|reload".to_owned(),
                            )
                        })?;
                    let url = match (action, value.get("url").and_then(Value::as_str)) {
                        (PageAction::Open, Some(raw)) => Some(checked_url(raw)?),
                        (PageAction::Open, None) => {
                            return Err(InputError::Invalid("open 缺 url".to_owned()));
                        }
                        (_, _) => None,
                    };
                    Ok(ClientMessage::Input(BrowserInput::Navigate { action, url }))
                }
                other => Err(InputError::UnknownType(format!("input.{other}"))),
            }
        }
        // 前端 `browserProtocol.ts` 的线上形状。
        "input_mouse" => parse_mouse_object(&value, false)
            .map(|input| ClientMessage::Input(BrowserInput::Mouse(input))),
        "input_keyboard" => parse_key_object(&value, false)
            .map(|input| ClientMessage::Input(BrowserInput::Key(input))),
        other => Err(InputError::UnknownType(other.to_owned())),
    }
}

/// 鼠标：同时接受 `eventType`（前端）与 `event`（归一），`scroll` 视作 `wheel`。
fn parse_mouse_object(value: &Value, scroll: bool) -> Result<MouseInput, InputError> {
    let event = if scroll {
        MouseEvent::Wheel
    } else {
        let raw = value
            .get("eventType")
            .or_else(|| value.get("event"))
            .and_then(Value::as_str)
            .ok_or_else(|| InputError::Invalid("鼠标事件缺 eventType".to_owned()))?;
        match raw {
            "mouseMoved" | "move" | "mousemove" => MouseEvent::Move,
            "mousePressed" | "down" | "mousedown" => MouseEvent::Down,
            "mouseReleased" | "up" | "mouseup" => MouseEvent::Up,
            "mouseWheel" | "wheel" | "scroll" => MouseEvent::Wheel,
            other => {
                return Err(InputError::Invalid(format!("未知的鼠标事件 {other}")));
            }
        }
    };
    let x = number_field(value, "x")?;
    let y = number_field(value, "y")?;
    check_coord(x)?;
    check_coord(y)?;
    let delta_x = optional_number_field(value, "deltaX")?.unwrap_or(0.0);
    let delta_y = optional_number_field(value, "deltaY")?.unwrap_or(0.0);
    check_delta(delta_x)?;
    check_delta(delta_y)?;
    // 前端在 move 里也会带 `button: "none"`；"none" / 缺省都是左键的占位，只有
    // down/up 才真正用按钮。
    let button = value
        .get("button")
        .and_then(Value::as_str)
        .filter(|raw| !raw.is_empty() && *raw != "none")
        .map(|raw| {
            MouseButton::parse(raw)
                .ok_or_else(|| InputError::Invalid(format!("未知的鼠标按钮 {raw}")))
        })
        .transpose()?
        .unwrap_or(MouseButton::Left);
    let click_count = match value.get("clickCount") {
        None | Some(Value::Null) => 1,
        Some(raw) => {
            let count = raw
                .as_u64()
                .ok_or_else(|| InputError::Invalid("clickCount 须是非负整数".to_owned()))?;
            u32::try_from(count)
                .ok()
                .filter(|count| *count <= 3)
                .ok_or_else(|| InputError::OutOfRange("clickCount 须在 0..=3".to_owned()))?
        }
    };
    Ok(MouseInput {
        event,
        x,
        y,
        button,
        click_count,
        delta_x,
        delta_y,
        modifiers: modifiers_field(value),
    })
}

/// 键盘：同时接受 `eventType`（前端 `keyDown`/`keyUp`/`char`）与 `event`。
fn parse_key_object(value: &Value, normalized: bool) -> Result<KeyInput, InputError> {
    let raw = value
        .get("eventType")
        .or_else(|| value.get("event"))
        .and_then(Value::as_str)
        .ok_or_else(|| InputError::Invalid("键盘事件缺 eventType".to_owned()))?;
    let event = match raw {
        "keyDown" | "down" | "keydown" => KeyEvent::Down,
        "keyUp" | "up" | "keyup" => KeyEvent::Up,
        "char" | "text" => KeyEvent::Char,
        other => return Err(InputError::Invalid(format!("未知的键盘事件 {other}"))),
    };
    // `char` 事件只带 text；down/up 才要求 key。
    let key = value
        .get("key")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|key| !key.is_empty());
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|text| !text.is_empty());
    let key = match event {
        KeyEvent::Char => {
            let text = text
                .as_deref()
                .or(key.as_deref())
                .ok_or_else(|| InputError::Invalid("char 事件缺 text".to_owned()))?;
            if text.chars().count() > MAX_TEXT_CHARS {
                return Err(InputError::OutOfRange(format!(
                    "char 文本超过 {MAX_TEXT_CHARS} 字符"
                )));
            }
            text.to_owned()
        }
        KeyEvent::Down | KeyEvent::Up => {
            let key = key.ok_or_else(|| InputError::Invalid("键盘事件缺 key".to_owned()))?;
            if key.chars().count() > MAX_KEY_CHARS {
                return Err(InputError::OutOfRange(format!(
                    "key 超过 {MAX_KEY_CHARS} 字符"
                )));
            }
            if let Some(text) = &text
                && text.chars().count() > MAX_TEXT_CHARS
            {
                return Err(InputError::OutOfRange(format!(
                    "text 超过 {MAX_TEXT_CHARS} 字符"
                )));
            }
            key
        }
    };
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if code.chars().count() > MAX_KEY_CHARS {
        return Err(InputError::OutOfRange(format!(
            "code 超过 {MAX_KEY_CHARS} 字符"
        )));
    }
    // 前端字段名是 `windowsVirtualKeyCode`；归一形状写 `keyCode`。负数是坏输入
    // （不是"没有 keyCode"）：静默当 0 会让 Enter/Backspace 之类的处理器失效。
    let key_code = match value
        .get("windowsVirtualKeyCode")
        .or_else(|| value.get("keyCode"))
    {
        None | Some(Value::Null) => 0,
        Some(raw) => raw
            .as_i64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| InputError::Invalid("keyCode 须是 0..=u32::MAX 的整数".to_owned()))?,
    };
    // 归一形状里 `text` 是按键要输入的内容；`char` 事件已经把它当 key 了。
    let text = if normalized && event == KeyEvent::Down {
        text.filter(|text| text != &key)
    } else if event == KeyEvent::Char {
        None
    } else {
        text
    };
    Ok(KeyInput {
        event,
        key,
        code: code.to_owned(),
        key_code,
        text,
        modifiers: modifiers_field(value),
    })
}

/// `modifiers`：对象（issue 形状）或 CDP 位域（前端形状）。
fn modifiers_field(value: &Value) -> Modifiers {
    match value.get("modifiers") {
        Some(Value::Number(number)) => Modifiers::from_bits(number.as_u64().unwrap_or(0)),
        Some(Value::Object(object)) => Modifiers {
            alt: object.get("alt").and_then(Value::as_bool).unwrap_or(false),
            ctrl: object.get("ctrl").and_then(Value::as_bool).unwrap_or(false),
            meta: object.get("meta").and_then(Value::as_bool).unwrap_or(false),
            shift: object
                .get("shift")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        _ => Modifiers::default(),
    }
}

fn number_field(value: &Value, key: &str) -> Result<f64, InputError> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| InputError::Invalid(format!("{key} 须是数字")))
}

fn optional_number_field(value: &Value, key: &str) -> Result<Option<f64>, InputError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => raw
            .as_f64()
            .map(Some)
            .ok_or_else(|| InputError::Invalid(format!("{key} 须是数字"))),
    }
}

fn text_field(value: &Value, key: &str) -> Result<String, InputError> {
    let text = value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| InputError::Invalid(format!("缺 {key}")))?
        .to_owned();
    if text.is_empty() {
        return Err(InputError::Invalid(format!("{key} 不能是空串")));
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(InputError::OutOfRange(format!(
            "{key} 超过 {MAX_TEXT_CHARS} 字符"
        )));
    }
    Ok(text)
}

fn check_coord(value: f64) -> Result<(), InputError> {
    if !value.is_finite() || value.abs() > MAX_COORD {
        return Err(InputError::OutOfRange(format!(
            "坐标必须是 ±{MAX_COORD} 内的有限数"
        )));
    }
    Ok(())
}

fn check_delta(value: f64) -> Result<(), InputError> {
    if !value.is_finite() || value.abs() > MAX_DELTA {
        return Err(InputError::OutOfRange(format!(
            "增量必须是 ±{MAX_DELTA} 内的有限数"
        )));
    }
    Ok(())
}

fn checked_url(raw: &str) -> Result<String, InputError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(InputError::Invalid("url 不能是空串".to_owned()));
    }
    if raw.chars().count() > MAX_URL_CHARS {
        return Err(InputError::OutOfRange(format!(
            "url 超过 {MAX_URL_CHARS} 字符"
        )));
    }
    Ok(raw.to_owned())
}

impl BrowserInput {
    /// 这条输入要发的 MCP `tools/call` 序列（空 = 不需要调用，例如 `keyUp`）。
    ///
    /// 返回 `Vec` 而不是单条：一段 `text`（粘贴）要逐字符按键，才能让页面的
    /// keydown/keypress 处理器都看到。导航不在这里——它要先过出口策略，由调用方
    /// 在 `navigate` 分支里处理。
    #[must_use]
    pub fn mcp_calls(&self) -> Vec<(&'static str, Value)> {
        match self {
            Self::Mouse(mouse) => match mouse.event {
                MouseEvent::Move => vec![(
                    "browser_mouse_move_xy",
                    json!({ "x": mouse.x, "y": mouse.y }),
                )],
                MouseEvent::Down => vec![(
                    "browser_mouse_down",
                    json!({ "button": mouse.button.as_str() }),
                )],
                MouseEvent::Up => vec![(
                    "browser_mouse_up",
                    json!({ "button": mouse.button.as_str() }),
                )],
                MouseEvent::Wheel => vec![(
                    "browser_mouse_wheel",
                    json!({ "deltaX": mouse.delta_x, "deltaY": mouse.delta_y }),
                )],
            },
            Self::Key(key) => key
                .press_key()
                .map(|key| vec![("browser_press_key", json!({ "key": key }))])
                .unwrap_or_default(),
            Self::Text { .. } => self
                .text_chars()
                .into_iter()
                .map(|ch| ("browser_press_key", json!({ "key": ch })))
                .collect(),
            Self::Navigate { .. } => Vec::new(),
        }
    }

    /// 文本输入要逐字发送的字符序列（其它输入为空）。
    #[must_use]
    pub fn text_chars(&self) -> Vec<String> {
        match self {
            Self::Text { text } => text.chars().map(|ch| ch.to_string()).collect(),
            _ => Vec::new(),
        }
    }
}

impl KeyInput {
    /// 一次 `keyboard.press` 的键名；`keyUp` 是 no-op。
    ///
    /// 映射损失见模块文档：MCP 没有 down/up 分离，一次 press 就是按下并松开。
    #[must_use]
    pub fn press_key(&self) -> Option<String> {
        match self.event {
            KeyEvent::Up => None,
            KeyEvent::Char => Some(self.key.clone()),
            KeyEvent::Down => {
                let key = if self.key == " " {
                    "Space".to_owned()
                } else {
                    self.key.clone()
                };
                // 单独的修饰键：按下再松开它本身（页面不会收到按键字符）。
                if matches!(
                    self.key.as_str(),
                    "Control" | "Shift" | "Alt" | "Meta" | "AltGraph"
                ) {
                    return Some(self.key.clone());
                }
                if let Some(text) = &self.text {
                    // 前端把可打印字符的产物放在 `text` 里（Enter 是 `\r`）。
                    if text == "\r" || text == "\n" {
                        return Some(format_chord(self.modifiers, "Enter"));
                    }
                    if let Some(ch) = text.chars().next()
                        && !text.chars().any(char::is_control)
                    {
                        return Some(format_chord(self.modifiers, &ch.to_string()));
                    }
                }
                Some(format_chord(self.modifiers, &key))
            }
        }
    }
}

fn format_chord(modifiers: Modifiers, key: &str) -> String {
    let prefix = modifiers.chord_prefix();
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}+{key}")
    }
}

/// 一个连接的上行限流器：固定 1 秒窗口，窗口内最多 [`INPUT_BURST_PER_SECOND`] 条。
///
/// 为什么不是令牌桶：这里的目标是"一个坏掉的/脚本化的客户端不要把 MCP 打满"，
/// 1 秒粒度的固定窗口已经够用，且行为在测试里是确定的（不需要 sleep 到抖动）。
#[derive(Debug)]
pub struct InputLimiter {
    window: Duration,
    burst: u32,
    window_start: Instant,
    used: u32,
}

impl Default for InputLimiter {
    fn default() -> Self {
        Self::new(
            Duration::from_secs(1),
            INPUT_BURST_PER_SECOND,
            Instant::now(),
        )
    }
}

impl InputLimiter {
    /// 指定窗口与配额（测试用短窗口）。
    #[must_use]
    pub fn new(window: Duration, burst: u32, now: Instant) -> Self {
        Self {
            window,
            burst,
            window_start: now,
            used: 0,
        }
    }

    /// 这条输入现在能不能发；`false` = 超限，调用方丢弃并记日志。
    pub fn allow(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_start) >= self.window {
            self.window_start = now;
            self.used = 0;
        }
        if self.used >= self.burst {
            return false;
        }
        self.used += 1;
        true
    }

    /// 当前窗口已用配额（诊断 / 测试）。
    #[must_use]
    pub const fn used(&self) -> u32 {
        self.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 坐标是线上 JSON 数字，断言只关心值本身（不用 `==` 比 f64）。
    fn close(left: f64, right: f64) -> bool {
        (left - right).abs() < f64::EPSILON
    }

    /// 前端 `browserProtocol.ts` 的鼠标形状：事件名、按钮、CDP 位域。
    #[test]
    fn frontend_mouse_messages_are_understood() {
        let message = parse_client_message(
            r#"{"type":"input_mouse","eventType":"mousePressed","x":12,"y":34,
                "button":"right","clickCount":2,"modifiers":9}"#,
        )
        .expect("合法鼠标输入");
        let ClientMessage::Input(BrowserInput::Mouse(mouse)) = message else {
            panic!("应解析成鼠标输入");
        };
        assert_eq!(mouse.event, MouseEvent::Down);
        assert!(close(mouse.x, 12.0));
        assert!(close(mouse.y, 34.0));
        assert_eq!(mouse.button, MouseButton::Right);
        assert_eq!(mouse.click_count, 2);
        // 位域 9 = Alt(1) + Shift(8)。
        assert_eq!(
            mouse.modifiers,
            Modifiers {
                alt: true,
                ctrl: false,
                meta: false,
                shift: true
            }
        );
        // MCP 映射：mousePressed 是 mouse_down（坐标工具只在 move 上用）。
        let calls = BrowserInput::Mouse(mouse).mcp_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "browser_mouse_down");
        assert_eq!(calls[0].1, json!({"button": "right"}));
    }

    /// `mouseMoved` 的 `button: "none"` 不当成未知按钮；滚轮带增量。
    #[test]
    fn mouse_none_button_and_wheel_are_understood() {
        let message = parse_client_message(
            r#"{"type":"input_mouse","eventType":"mouseMoved","x":1,"y":2,
                "button":"none","clickCount":1,"modifiers":0}"#,
        )
        .expect("移动");
        let ClientMessage::Input(BrowserInput::Mouse(mouse)) = message else {
            panic!("鼠标");
        };
        assert_eq!(mouse.button, MouseButton::Left, "none 按左键的占位处理");
        let calls = BrowserInput::Mouse(mouse).mcp_calls();
        assert_eq!(calls[0].0, "browser_mouse_move_xy");

        let message = parse_client_message(
            r#"{"type":"input_mouse","eventType":"mouseWheel","x":1,"y":2,
                "deltaX":-3,"deltaY":120,"modifiers":0}"#,
        )
        .expect("滚轮");
        let ClientMessage::Input(BrowserInput::Mouse(mouse)) = message else {
            panic!("鼠标");
        };
        assert_eq!(mouse.event, MouseEvent::Wheel);
        assert!(close(mouse.delta_y, 120.0));
        let calls = BrowserInput::Mouse(mouse).mcp_calls();
        assert_eq!(calls[0].0, "browser_mouse_wheel");
        assert_eq!(calls[0].1, json!({"deltaX": -3.0, "deltaY": 120.0}));
    }

    /// 键盘：一次 keyDown = 一次 press；keyUp 不发；修饰键编码进组合键。
    #[test]
    fn keyboard_events_become_single_presses() {
        let down = parse_client_message(
            r#"{"type":"input_keyboard","eventType":"keyDown","key":"a","code":"KeyA",
                "windowsVirtualKeyCode":65,"modifiers":2,"text":"a"}"#,
        )
        .expect("keyDown");
        let ClientMessage::Input(BrowserInput::Key(key)) = down else {
            panic!("键盘");
        };
        let calls = BrowserInput::Key(key).mcp_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "browser_press_key");
        assert_eq!(calls[0].1, json!({"key": "Control+a"}));

        // keyUp 没有对应的 MCP 工具（press 已经松开）；不是错误，只是没有调用。
        let up = parse_client_message(
            r#"{"type":"input_keyboard","eventType":"keyUp","key":"a","code":"KeyA","modifiers":0}"#,
        )
        .expect("keyUp");
        let ClientMessage::Input(BrowserInput::Key(key)) = up else {
            panic!("键盘");
        };
        assert!(BrowserInput::Key(key).mcp_calls().is_empty());
    }

    /// Enter 的 `text` 是 `\r`：映射成 `Enter`，不是回车字符；char 事件即文本。
    #[test]
    fn enter_and_char_events_are_mapped() {
        let enter = parse_client_message(
            r#"{"type":"input_keyboard","eventType":"keyDown","key":"Enter","code":"Enter",
                "windowsVirtualKeyCode":13,"modifiers":0,"text":"\r"}"#,
        )
        .expect("Enter");
        let ClientMessage::Input(BrowserInput::Key(key)) = enter else {
            panic!("键盘");
        };
        assert_eq!(key.press_key().as_deref(), Some("Enter"));

        let char_event =
            parse_client_message(r#"{"type":"input_keyboard","eventType":"char","text":"中"}"#)
                .expect("char");
        let ClientMessage::Input(BrowserInput::Key(key)) = char_event else {
            panic!("键盘");
        };
        assert_eq!(key.press_key().as_deref(), Some("中"));

        let text =
            parse_client_message(r#"{"type":"input","kind":"text","text":"héllo"}"#).expect("文本");
        let ClientMessage::Input(input) = text else {
            panic!("输入");
        };
        assert_eq!(input.text_chars(), ["h", "é", "l", "l", "o"]);
    }

    /// 归一形状（issue #19）：mouse / keyboard / navigate / scroll。
    #[test]
    fn the_normalized_shape_is_accepted_too() {
        let mouse = parse_client_message(
            r#"{"type":"input","kind":"mouse","event":"up","x":5,"y":6,"button":"middle"}"#,
        )
        .expect("鼠标");
        let ClientMessage::Input(BrowserInput::Mouse(mouse)) = mouse else {
            panic!("鼠标");
        };
        assert_eq!(mouse.event, MouseEvent::Up);
        assert_eq!(mouse.button, MouseButton::Middle);

        let scroll = parse_client_message(
            r#"{"type":"input","kind":"scroll","x":0,"y":0,"deltaX":0,"deltaY":-40}"#,
        )
        .expect("滚动");
        let ClientMessage::Input(BrowserInput::Mouse(mouse)) = scroll else {
            panic!("滚动");
        };
        assert_eq!(mouse.event, MouseEvent::Wheel);
        assert!(close(mouse.delta_y, -40.0));

        let keyboard = parse_client_message(
            r#"{"type":"input","kind":"keyboard","event":"down","key":"ArrowLeft",
                "modifiers":{"shift":true}}"#,
        )
        .expect("键盘");
        let ClientMessage::Input(BrowserInput::Key(key)) = keyboard else {
            panic!("键盘");
        };
        assert_eq!(key.press_key().as_deref(), Some("Shift+ArrowLeft"));

        let open = parse_client_message(
            r#"{"type":"input","kind":"navigate","action":"open","url":"https://example.com/"}"#,
        )
        .expect("导航");
        let ClientMessage::Input(BrowserInput::Navigate { action, url }) = open else {
            panic!("导航");
        };
        assert_eq!(action, PageAction::Open);
        assert_eq!(url.as_deref(), Some("https://example.com/"));

        let back = parse_client_message(r#"{"type":"input","kind":"navigate","action":"back"}"#)
            .expect("后退");
        let ClientMessage::Input(BrowserInput::Navigate { action, url }) = back else {
            panic!("导航");
        };
        assert_eq!(action, PageAction::Back);
        assert_eq!(url, None);
    }

    /// `ack` 只认非负整数 seq。
    #[test]
    fn ack_needs_a_sequence_number() {
        assert_eq!(
            parse_client_message(r#"{"type":"ack","seq":7}"#).expect("ack"),
            ClientMessage::Ack { seq: 7 }
        );
        for raw in [
            r#"{"type":"ack"}"#,
            r#"{"type":"ack","seq":-1}"#,
            r#"{"type":"ack","seq":"7"}"#,
        ] {
            assert_eq!(
                parse_client_message(raw).expect_err("应拒绝"),
                InputError::Invalid("ack 缺 seq（非负整数）".to_owned()),
                "{raw}"
            );
        }
    }

    /// 坏 JSON / 未知类型 / 越界坐标 / 超长字符串都是稳定错误，不放行。
    #[test]
    fn malformed_inputs_are_refused_with_stable_codes() {
        assert_eq!(
            parse_client_message("not json").expect_err("坏 JSON"),
            InputError::BadJson
        );
        assert_eq!(
            parse_client_message("[]").expect_err("不是对象"),
            InputError::Invalid("顶层必须是对象".to_owned())
        );
        assert_eq!(
            parse_client_message(r#"{"type":"exec","cmd":"rm -rf /"}"#).expect_err("未知类型"),
            InputError::UnknownType("exec".to_owned())
        );
        for (raw, code) in [
            (
                r#"{"type":"input_mouse","eventType":"mouseMoved","x":1e300,"y":0}"#,
                "input_out_of_range",
            ),
            (
                r#"{"type":"input_mouse","eventType":"mouseMoved","x":1,"y":0,"clickCount":99}"#,
                "input_out_of_range",
            ),
            (
                r#"{"type":"input_keyboard","eventType":"keyDown","key":"x","code":"x","text":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
                "input_out_of_range",
            ),
            (
                r#"{"type":"input_keyboard","eventType":"keyDown","key":"x","windowsVirtualKeyCode":-1}"#,
                "invalid_input",
            ),
        ] {
            let error = parse_client_message(raw).expect_err("应拒绝");
            assert_eq!(error.code(), code, "{raw}");
        }
        // NaN / Infinity 走 JSON 解析不了，但 `1e300` 能解析成有限 f64 之外的越界值。
        let error = parse_client_message(
            r#"{"type":"input_mouse","eventType":"mouseMoved","x":1e300,"y":0}"#,
        )
        .expect_err("越界");
        assert!(error.to_string().contains("坐标"));
    }

    /// 限流：窗口内配额用完就拒，跨窗口重置。
    #[test]
    fn the_input_limiter_drops_the_excess_and_resets_each_window() {
        let start = Instant::now();
        let mut limiter = InputLimiter::new(Duration::from_millis(100), 3, start);
        for offset in 0..3 {
            assert!(
                limiter.allow(start + Duration::from_millis(offset)),
                "第 {offset} 条应放行"
            );
        }
        assert!(
            !limiter.allow(start + Duration::from_millis(10)),
            "第 4 条超限"
        );
        assert_eq!(limiter.used(), 3);
        assert!(
            limiter.allow(start + Duration::from_millis(100)),
            "新窗口重置"
        );
        assert_eq!(limiter.used(), 1);
    }

    /// 修饰键组合的顺序稳定（测试与日志都依赖它）。
    #[test]
    fn modifier_chords_are_deterministic() {
        let all = Modifiers {
            alt: true,
            ctrl: true,
            meta: true,
            shift: true,
        };
        assert_eq!(format_chord(all, "a"), "Control+Alt+Shift+Meta+a");
        assert_eq!(format_chord(Modifiers::default(), "a"), "a");
        assert!(Modifiers::from_bits(0b1000).shift);
        assert!(Modifiers::from_bits(0b0010).ctrl);
        assert!(Modifiers::from_bits(0b0001).alt);
        assert!(Modifiers::from_bits(0b0100).meta);
        assert_eq!(Modifiers::from_bits(0), Modifiers::default());
    }
}
