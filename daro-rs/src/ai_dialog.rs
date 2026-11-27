//! AI 助手窗口：设置（OpenAI 兼容接口）+ 询问 AI（聊天）。
//!
//! 设置页三字段（接口地址 / 模型 / 密钥）立即落盘到 `ai.json`；
//! 聊天页把用户输入 + 当前库方言的 system 提示发给模型，结果直接显示，
//! 不自动执行任何 SQL —— 要不要执行永远由用户决定。

use gpui_kit::component::input::InputState;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use daro_rs::ai::{self, Config, Message};

use crate::palette::Palette;
use crate::to_hsla;
use crate::ui;

/// 打开 AI 设置窗口。
pub(crate) fn open_ai_settings(dark: bool, cx: &mut App) {
    let mut options = ui::dialog_options();
    options.window_min_size = Some(size(px(480.), px(260.)));
    options.window_bounds = Some(WindowBounds::centered(size(px(560.), px(300.)), cx));
    if let Some(t) = options.titlebar.as_mut() {
        t.title = Some("AI 助手设置".into());
    }
    if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| AiSettings::new(dark, window, cx))
    }) {
        eprintln!("failed to open AI settings window: {e}");
    }
}

struct AiSettings {
    dark: bool,
    _esc: Subscription,
    base_url: Entity<InputState>,
    model: Entity<InputState>,
    api_key: Entity<InputState>,
    notice: Option<String>,
}

impl AiSettings {
    fn new(dark: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = Config::load();
        let base_url = cx.new(|cx| InputState::new(window, cx).default_value(cfg.base_url));
        let model = cx.new(|cx| InputState::new(window, cx).default_value(cfg.model));
        let api_key = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(cfg.api_key)
                .masked(true)
        });
        Self {
            dark,
            _esc: ui::close_on_escape(window, cx),
            base_url,
            model,
            api_key,
            notice: None,
        }
    }

    fn pal(&self) -> Palette {
        Palette::of(self.dark)
    }

    fn row(
        &self,
        label: &'static str,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.pal();
        h_flex()
            .w_full()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .w(px(84.))
                    .text_size(px(13.))
                    .text_color(to_hsla(p.foreground))
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(ui::field_input(input, self.dark, window, cx)),
            )
            .into_any_element()
    }
}

impl Render for AiSettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let dark = self.dark;
        let base = self.base_url.clone();
        let model = self.model.clone();
        let key = self.api_key.clone();
        v_flex()
            .w_full()
            .h_full()
            .p(px(16.))
            .gap(px(10.))
            .bg(to_hsla(p.background))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(to_hsla(p.muted_foreground))
                    .child("支持 OpenAI 兼容接口：OpenAI / DeepSeek / 通义 / Ollama 等。密钥只存本机。"),
            )
            .child(self.row("接口地址", &self.base_url, window, cx))
            .child(self.row("模型", &self.model, window, cx))
            .child(self.row("API 密钥", &self.api_key, window, cx))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(to_hsla(p.muted_foreground))
                    .child("例：https://api.deepseek.com/v1 + deepseek-chat；本机 Ollama 用默认地址"),
            )
            .child(
                h_flex()
                    .mt(px(4.))
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        ui::primary_button("ai-settings-save", "保存", dark, cx)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let cfg = Config {
                                    base_url: base.read(cx).value().trim().to_string(),
                                    model: model.read(cx).value().trim().to_string(),
                                    api_key: key.read(cx).value().to_string(),
                                    timeout_secs: Config::load().timeout_secs,
                                };
                                this.notice = Some(match cfg.save() {
                                    Ok(()) => "已保存到本地（ai.json）".to_string(),
                                    Err(e) => e,
                                });
                                cx.notify();
                            })),
                    ),
            )
            .when_some(self.notice.clone(), |el, text| {
                el.child(
                    div()
                        .mt(px(4.))
                        .text_size(px(12.))
                        .text_color(to_hsla(p.accent))
                        .child(text),
                )
            })
    }
}

/// 打开「AI 自动填充」窗口：描述字段规则，让模型生成可直接粘贴的示例数据行。
pub(crate) fn open_ai_fill(dark: bool, cx: &mut App) {
    let mut options = ui::dialog_options();
    options.window_min_size = Some(size(px(520.), px(420.)));
    options.window_bounds = Some(WindowBounds::centered(size(px(680.), px(480.)), cx));
    if let Some(t) = options.titlebar.as_mut() {
        t.title = Some("AI 自动填充".into());
    }
    if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| AiFill::new(dark, window, cx))
    }) {
        eprintln!("failed to open AI fill window: {e}");
    }
}

struct AiFill {
    dark: bool,
    _esc: Subscription,
    prompt: Entity<InputState>,
    result: String,
    busy: bool,
}

impl AiFill {
    fn new(dark: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            dark,
            _esc: ui::close_on_escape(window, cx),
            prompt: cx.new(|cx| InputState::new(window, cx)),
            result: String::new(),
            busy: false,
        }
    }

    fn pal(&self) -> Palette {
        Palette::of(self.dark)
    }

    fn generate(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let q = self.prompt.read(cx).value().trim().to_string();
        if q.is_empty() {
            self.result = "先描述要生成的字段与规则（如：姓名、年龄 18-60、城市）".to_string();
            cx.notify();
            return;
        }
        let cfg = Config::load();
        self.busy = true;
        self.result = "生成中…".to_string();
        cx.notify();

        let fut = cx.background_executor().spawn(async move {
            let messages = vec![
                Message::system(
                    "你是数据填充助手。用户描述字段规则后，输出制表符分隔的示例数据，\
                     第一行是字段名，后面最多 20 行数据。只输出数据本身，不要解释、不要代码块。\
                     不要生成真实个人敏感信息。"
                        .to_string(),
                ),
                Message::user(q),
            ];
            ai::chat(&cfg, &messages)
        });
        cx.spawn(async move |this, cx| {
            let res = fut.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.result = match res {
                    Ok(text) => text,
                    Err(e) => format!("生成失败：{e}"),
                };
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for AiFill {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let dark = self.dark;
        let busy = self.busy;
        v_flex()
            .w_full()
            .h_full()
            .p(px(16.))
            .gap(px(10.))
            .bg(to_hsla(p.background))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(to_hsla(p.muted_foreground))
                    .child("描述字段与取值规则，AI 生成制表符分隔的示例数据；复制后可粘进网格。"),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(px(10.))
                    .rounded(px(6.))
                    .bg(to_hsla(p.dialog_surface))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(to_hsla(p.foreground))
                            .child(self.result.clone()),
                    ),
            )
            .child(
                div()
                    .max_h(px(120.))
                    .child(ui::field_input(&self.prompt, dark, window, cx)),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        ui::secondary_button("ai-fill-settings", "设置")
                            .on_click(cx.listener(move |_, _, _, cx| open_ai_settings(dark, cx))),
                    )
                    .child(
                        ui::primary_button_enabled("ai-fill-go", "生成", dark, !busy, cx)
                            .on_click(cx.listener(move |this, _, _, cx| this.generate(cx))),
                    ),
            )
    }
}

// ── 询问 AI ────────────────────────────────────────────────────────────────

/// 打开「询问 AI」对话窗口。`dialect` 是当前连接的 SQL 方言，进 system 提示。
pub(crate) fn open_ai_chat(dark: bool, dialect: String, prefill: String, cx: &mut App) {
    let mut options = ui::dialog_options();
    options.window_min_size = Some(size(px(520.), px(420.)));
    options.window_bounds = Some(WindowBounds::centered(size(px(680.), px(480.)), cx));
    if let Some(t) = options.titlebar.as_mut() {
        t.title = Some("询问 AI".into());
    }
    if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| AiChat::new(dark, dialect, prefill, window, cx))
    }) {
        eprintln!("failed to open AI chat window: {e}");
    }
}

struct AiChat {
    dark: bool,
    _esc: Subscription,
    dialect: String,
    prompt: Entity<InputState>,
    result: String,
    busy: bool,
}

impl AiChat {
    fn new(
        dark: bool,
        dialect: String,
        prefill: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            dark,
            _esc: ui::close_on_escape(window, cx),
            dialect,
            prompt: cx.new(|cx| InputState::new(window, cx).default_value(prefill)),
            result: String::new(),
            busy: false,
        }
    }

    fn pal(&self) -> Palette {
        Palette::of(self.dark)
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let q = self.prompt.read(cx).value().trim().to_string();
        if q.is_empty() {
            self.result = "先输入你想问的内容".to_string();
            cx.notify();
            return;
        }
        let cfg = Config::load();
        let dialect = self.dialect.clone();
        self.busy = true;
        self.result = "请求中…".to_string();
        cx.notify();

        let fut = cx.background_executor().spawn(async move {
            let messages = vec![
                Message::system(ai::sql_system_prompt(&dialect)),
                Message::user(q),
            ];
            ai::chat(&cfg, &messages)
        });
        cx.spawn(async move |this, cx| {
            let res = fut.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.result = match res {
                    Ok(text) => text,
                    Err(e) => format!("调用失败：{e}"),
                };
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for AiChat {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let dark = self.dark;
        let busy = self.busy;
        v_flex()
            .w_full()
            .h_full()
            .p(px(16.))
            .gap(px(10.))
            .bg(to_hsla(p.background))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(to_hsla(p.muted_foreground))
                    .child(format!(
                        "当前方言：{} · AI 只给建议，不会自动执行",
                        self.dialect
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(px(10.))
                    .rounded(px(6.))
                    .bg(to_hsla(p.dialog_surface))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(to_hsla(p.foreground))
                            .child(self.result.clone()),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .max_h(px(120.))
                    .child(ui::field_input(&self.prompt, dark, window, cx)),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        ui::secondary_button("ai-chat-settings", "设置")
                            .on_click(cx.listener(move |_, _, _, cx| open_ai_settings(dark, cx))),
                    )
                    .child(
                        ui::primary_button_enabled("ai-chat-send", "发送", dark, !busy, cx)
                            .on_click(cx.listener(move |this, _, _, cx| this.send(cx))),
                    ),
            )
    }
}
