//! Native GPUI GitHub Copilot Chat sidebar rendered in the Secondary Side Bar (`Part::AuxiliaryBar`),
//! backed by the currently signed-in GitHub account (`ExtHostAuthentication` -> `copilot_internal/v2/token` -> `/chat/completions`).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use exthost::request::{Request, request};
use gpui::{AnyElement, ClickEvent, Context, FocusHandle, FontWeight, KeyDownEvent, MouseButton, ScrollHandle, Window, div, prelude::*, px};
use serde_json::{Value, json};

use super::Workbench;
use super::input_box_view::{InputId, InputLook, InputView};
use super::layout::Part;
use crate::commands::Outcome;
use crate::input_box::InputBox;

const COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
const DEFAULT_API_BASE: &str = "https://api.githubcopilot.com";
const DEFAULT_MODELS: [&str; 4] = ["gpt-4o", "gpt-4.1", "claude-sonnet-4", "o4-mini"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChatRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    pub context_file: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChatBlock {
    Text(String),
    Code { language: String, code: String },
}

pub(crate) struct CopilotChat {
    pub messages: Vec<ChatMessage>,
    pub input: InputBox,
    pub input_view: InputView,
    pub input_focus: FocusHandle,
    pub scroll: ScrollHandle,
    pub model: String,
    pub available_models: Vec<String>,
    pub include_active_file: bool,
    pub loading: bool,
    pub error: Option<String>,
    cached_token: Option<(String, u64, String)>,
}

impl CopilotChat {
    pub(crate) fn new(cx: &mut Context<Workbench>) -> Self {
        Self {
            messages: Vec::new(),
            input: InputBox::default(),
            input_view: InputView::default(),
            input_focus: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
            model: DEFAULT_MODELS[0].to_owned(),
            available_models: DEFAULT_MODELS.iter().map(|m| (*m).to_owned()).collect(),
            include_active_file: true,
            loading: false,
            error: None,
            cached_token: None,
        }
    }
}

impl Workbench {
    pub(crate) fn register_copilot_chat_commands(&mut self) {
        self.commands.register("workbench.action.chat.open", |workbench, _, window, cx| {
            workbench.open_copilot_chat(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.panel.chat", |workbench, _, window, cx| {
            if workbench.is_part_visible(Part::AuxiliaryBar) && workbench.active_container_in(Part::AuxiliaryBar).is_none() {
                workbench.set_part_hidden(Part::AuxiliaryBar, true, cx);
            } else {
                workbench.open_copilot_chat(window, cx);
            }
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.clear", |workbench, _, _, cx| {
            workbench.copilot_chat.messages.clear();
            workbench.copilot_chat.error = None;
            cx.notify();
            Outcome::done()
        });
    }

    pub(crate) fn open_copilot_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_part_hidden(Part::AuxiliaryBar, false, cx);
        let focus = self.copilot_chat.input_focus.clone();
        window.focus(&focus, cx);
        self.blink_caret(InputId::CopilotChat, window, cx);
        cx.notify();
    }

    pub(super) fn edit_copilot_chat_input(&mut self, edit: impl FnOnce(&mut InputBox), cx: &mut Context<Self>) {
        edit(&mut self.copilot_chat.input);
        cx.notify();
    }

    fn cycle_copilot_chat_model(&mut self, cx: &mut Context<Self>) {
        if self.copilot_chat.available_models.is_empty() {
            return;
        }
        let next = self
            .copilot_chat
            .available_models
            .iter()
            .position(|m| m == &self.copilot_chat.model)
            .map_or(0, |idx| (idx + 1) % self.copilot_chat.available_models.len());
        self.copilot_chat.model = self.copilot_chat.available_models[next].clone();
        cx.notify();
    }

    fn active_editor_context(&self) -> Option<(String, String, String)> {
        let editor = self.editors.active()?;
        let doc = editor.document();
        let name = doc.path.file_name().and_then(|n| n.to_str()).unwrap_or("untitled").to_owned();
        let lang = doc.language_id.clone();
        let content: String = doc.lines.iter().take(400).cloned().collect::<Vec<_>>().join("\n");
        Some((name, lang, content))
    }

    fn send_copilot_chat_prompt(&mut self, override_prompt: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.copilot_chat.loading {
            return;
        }
        let prompt = match override_prompt {
            Some(text) => text,
            None => {
                let text = self.copilot_chat.input.value.trim().to_owned();
                if text.is_empty() {
                    return;
                }
                self.copilot_chat.input = InputBox::default();
                text
            }
        };
        let file_ctx = if self.copilot_chat.include_active_file { self.active_editor_context() } else { None };
        let context_label = file_ctx.as_ref().map(|(name, _, _)| name.clone());
        self.copilot_chat.messages.push(ChatMessage {
            role: ChatRole::User,
            content: prompt,
            context_file: context_label,
        });
        self.copilot_chat.loading = true;
        self.copilot_chat.error = None;
        self.ensure_github_provider_activated(cx);
        let focus = self.copilot_chat.input_focus.clone();
        window.focus(&focus, cx);
        cx.notify();

        let model = self.copilot_chat.model.clone();
        let history = self.copilot_chat.messages.clone();
        let cached_token = self.copilot_chat.cached_token.clone();
        let api_messages = build_chat_payload_messages(&history, file_ctx.as_ref());

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let receiver = weak
                .update(cx, |workbench, _| {
                    workbench.host.call("ExtHostAuthentication", "$getSessions", vec![json!("github"), Value::Null, json!({})])
                })
                .ok();
            let sessions = match receiver {
                Some(receiver) => receiver.await.ok().and_then(|res| res.ok()),
                None => None,
            };
            let github_token = sessions
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|list| list.iter().find_map(|s| s["accessToken"].as_str().filter(|t| !t.is_empty()).map(str::to_owned)));

            let Some(github_token) = github_token else {
                let _ = weak.update(cx, |workbench, cx| {
                    workbench.copilot_chat.loading = false;
                    workbench.copilot_chat.error = Some("Not signed in to GitHub. Sign in to chat with GitHub Copilot.".into());
                    cx.notify();
                });
                return;
            };

            let result = cx
                .background_executor()
                .spawn(async move { send_copilot_completion(&github_token, cached_token, &model, &api_messages) })
                .await;

            let _ = weak.update(cx, |workbench, cx| {
                workbench.copilot_chat.loading = false;
                match result {
                    Ok((reply, token_info)) => {
                        workbench.copilot_chat.cached_token = Some(token_info);
                        workbench.copilot_chat.messages.push(ChatMessage {
                            role: ChatRole::Assistant,
                            content: reply,
                            context_file: None,
                        });
                        workbench.copilot_chat.error = None;
                    }
                    Err(error) => {
                        workbench.copilot_chat.cached_token = None;
                        workbench.copilot_chat.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn insert_chat_code(&mut self, code: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.editors.active().is_none() {
            return;
        }
        self.run_on_active_editor(|editor| editor.type_text(code), cx);
        let focus = self.editor_focus.clone();
        window.focus(&focus, cx);
    }

    pub(super) fn copilot_chat_panel(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let fg = self.color("foreground");
        let muted = self.color("descriptionForeground");
        let border = self.color("panel.border");
        let card_bg = self.color("editorWidget.background");
        let code_bg = self.color("editor.background");
        let badge_bg = self.color("badge.background");
        let badge_fg = self.color("badge.foreground");
        let btn_bg = self.color("button.background");
        let btn_fg = self.color("button.foreground");
        let btn_hover = self.color("button.hoverBackground");
        let err_bg = self.color("inputValidation.errorBackground");
        let err_border = self.color("inputValidation.errorBorder");

        let active_file_name = self.active_editor_context().map(|(name, _, _)| name);
        let account_name = self
            .authentication
            .accounts
            .iter()
            .find(|a| a.provider_id == "github")
            .map(|a| a.account_label.clone());

        let header = div()
            .px(px(10.))
            .py(px(6.))
            .border_b_1()
            .border_color(border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(self.icon("copilot", 16., 16., fg))
                    .child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).child("Copilot Chat")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("copilot-chat-model")
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(badge_bg)
                            .text_color(badge_fg)
                            .text_size(px(11.))
                            .cursor_pointer()
                            .child(self.copilot_chat.model.clone())
                            .on_click(cx.listener(|workbench, _: &ClickEvent, _, cx| workbench.cycle_copilot_chat_model(cx))),
                    )
                    .child(
                        self.icon("add", 18., 15., fg)
                            .id("copilot-chat-clear")
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|b| b.bg(self.color("toolbar.hoverBackground")))
                            .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| {
                                let _ = workbench.execute_command("workbench.action.chat.clear", Vec::new(), window, cx);
                            })),
                    )
                    .child(
                        self.icon("pulse", 18., 15., fg)
                            .id("copilot-chat-usage")
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|b| b.bg(self.color("toolbar.hoverBackground")))
                            .on_click(cx.listener(|workbench, _: &ClickEvent, _, cx| workbench.open_copilot_usage_modal(cx))),
                    ),
            );

        let mut message_list = div()
            .id("copilot-chat-messages")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.copilot_chat.scroll)
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(10.));

        if self.copilot_chat.messages.is_empty() && !self.copilot_chat.loading && self.copilot_chat.error.is_none() {
            let subtitle = match &account_name {
                Some(name) => format!("Signed in as {name}"),
                None => "Sign in with GitHub to start chatting".to_owned(),
            };
            let starter = |id: &'static str, prompt: &'static str| {
                div()
                    .id(id)
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(card_bg)
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|b| b.bg(self.color("list.hoverBackground")))
                    .child(prompt)
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| {
                        workbench.send_copilot_chat_prompt(Some(prompt.to_owned()), window, cx);
                    }))
            };
            message_list = message_list.child(
                div()
                    .py(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(self.icon("copilot", 22., 22., fg))
                            .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child("Ask Copilot")),
                    )
                    .child(div().text_size(px(12.)).text_color(muted).child(subtitle))
                    .child(
                        div()
                            .pt(px(6.))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(starter("chat-starter-explain", "Explain the current file"))
                            .child(starter("chat-starter-bugs", "Find potential bugs or edge cases"))
                            .child(starter("chat-starter-tests", "Write unit tests for this code")),
                    ),
            );
        }

        for (msg_idx, message) in self.copilot_chat.messages.iter().enumerate() {
            match message.role {
                ChatRole::User => {
                    let who = account_name.as_deref().unwrap_or("You").to_owned();
                    message_list = message_list.child(
                        div()
                            .p(px(8.))
                            .rounded(px(6.))
                            .bg(card_bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_size(px(11.))
                                    .text_color(muted)
                                    .child(who)
                                    .when_some(message.context_file.as_ref(), |row, file| {
                                        row.child(div().px(px(5.)).py(px(1.)).rounded(px(3.)).bg(badge_bg).text_color(badge_fg).child(file.clone()))
                                    }),
                            )
                            .child(div().text_size(px(12.)).child(message.content.clone())),
                    );
                }
                ChatRole::Assistant => {
                    let mut reply_box = div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(11.))
                                .text_color(muted)
                                .child(self.icon("copilot", 14., 14., fg))
                                .child("GitHub Copilot"),
                        );
                    for (block_idx, block) in parse_chat_blocks(&message.content).into_iter().enumerate() {
                        match block {
                            ChatBlock::Text(text) => {
                                if !text.trim().is_empty() {
                                    reply_box = reply_box.child(div().text_size(px(12.)).line_height(px(18.)).child(text));
                                }
                            }
                            ChatBlock::Code { language, code } => {
                                let code_for_copy = code.clone();
                                let code_for_insert = code.clone();
                                let lang_label = if language.is_empty() { "code".to_owned() } else { language };
                                reply_box = reply_box.child(
                                    div()
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(border)
                                        .bg(code_bg)
                                        .overflow_hidden()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .px(px(8.))
                                                .py(px(3.))
                                                .border_b_1()
                                                .border_color(border)
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .text_size(px(11.))
                                                .text_color(muted)
                                                .child(lang_label)
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(8.))
                                                        .child(
                                                            div()
                                                                .id(("chat-copy", msg_idx * 100 + block_idx))
                                                                .cursor_pointer()
                                                                .hover(|b| b.text_color(fg))
                                                                .child("Copy")
                                                                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(code_for_copy.clone()));
                                                                })),
                                                        )
                                                        .child(
                                                            div()
                                                                .id(("chat-insert", msg_idx * 100 + block_idx))
                                                                .cursor_pointer()
                                                                .hover(|b| b.text_color(fg))
                                                                .child("Insert")
                                                                .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| {
                                                                    workbench.insert_chat_code(&code_for_insert, window, cx);
                                                                })),
                                                        ),
                                                ),
                                        )
                                        .child(div().p(px(8.)).font_family(super::editor_view::monospace_font()).text_size(px(12.)).child(code)),
                                );
                            }
                        }
                    }
                    message_list = message_list.child(reply_box);
                }
            }
        }

        if self.copilot_chat.loading {
            message_list = message_list.child(div().text_size(px(12.)).text_color(muted).child("Copilot is thinking..."));
        }
        if let Some(error) = &self.copilot_chat.error {
            let signed_out = error.contains("Not signed in");
            message_list = message_list.child(
                div()
                    .p(px(8.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(err_border)
                    .bg(err_bg)
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .child(error.clone())
                    .when(signed_out, |box_div| {
                        box_div.child(
                            div()
                                .id("chat-signin-btn")
                                .self_start()
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(4.))
                                .bg(btn_bg)
                                .text_color(btn_fg)
                                .cursor_pointer()
                                .hover(|b| b.bg(btn_hover))
                                .child("Sign in with GitHub")
                                .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| {
                                    let _ = workbench.execute_command("workbench.action.signInWithGitHub", Vec::new(), window, cx);
                                })),
                        )
                    }),
            );
        }

        let input_focused = self.copilot_chat.input_focus.is_focused(window);
        let input_border = if input_focused { self.color("focusBorder") } else { border };
        let look = InputLook {
            password: false,
            placeholder: Some("Ask Copilot (Enter to send)...".into()),
            focused: input_focused,
        };

        let context_chip = active_file_name.map(|name| {
            let active = self.copilot_chat.include_active_file;
            div()
                .id("chat-context-toggle")
                .px(px(6.))
                .py(px(2.))
                .rounded(px(4.))
                .border_1()
                .border_color(border)
                .when(active, |chip| chip.bg(badge_bg).text_color(badge_fg))
                .when(!active, |chip| chip.text_color(muted))
                .text_size(px(11.))
                .cursor_pointer()
                .child(if active { format!("Context: {name}") } else { format!("+ Attach {name}") })
                .on_click(cx.listener(|workbench, _: &ClickEvent, _, cx| {
                    workbench.copilot_chat.include_active_file = !workbench.copilot_chat.include_active_file;
                    cx.notify();
                }))
        });

        let composer = div()
            .p(px(10.))
            .border_t_1()
            .border_color(border)
            .flex()
            .flex_col()
            .gap(px(6.))
            .when_some(context_chip, |box_div, chip| box_div.child(div().flex().items_center().child(chip)))
            .child(
                div()
                    .id("copilot-chat-input-box")
                    .debug_selector(|| "copilot-chat-input-box".into())
                    .min_h(px(34.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(input_border)
                    .bg(self.color("input.background"))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .track_focus(&self.copilot_chat.input_focus)
                    .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, window, cx| {
                        let focus = workbench.copilot_chat.input_focus.clone();
                        window.focus(&focus, cx);
                        workbench.blink_caret(InputId::CopilotChat, window, cx);
                    }))
                    .on_key_down(cx.listener(|workbench, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "enter" && !event.keystroke.modifiers.shift {
                            cx.stop_propagation();
                            workbench.send_copilot_chat_prompt(None, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(18.))
                            .debug_selector(|| "copilot-chat-text-field".into())
                            .child(self.input_text(InputId::CopilotChat, look, cx)),
                    )
                    .child(
                        div()
                            .id("copilot-chat-send")
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .bg(btn_bg)
                            .text_color(btn_fg)
                            .cursor_pointer()
                            .hover(|b| b.bg(btn_hover))
                            .child(self.icon("send", 14., 14., btn_fg))
                            .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| {
                                workbench.send_copilot_chat_prompt(None, window, cx);
                            })),
                    ),
            );

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(message_list)
            .child(composer)
            .into_any_element()
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn build_chat_payload_messages(history: &[ChatMessage], file_ctx: Option<&(String, String, String)>) -> Vec<Value> {
    let mut messages = vec![json!({
        "role": "system",
        "content": "You are GitHub Copilot, an AI programming assistant inside VSRustium. Be concise, accurate, and format code in fenced markdown blocks."
    })];
    if let Some((name, lang, content)) = file_ctx
        && !content.is_empty()
    {
        messages.push(json!({
            "role": "system",
            "content": format!("Active editor file `{name}` ({lang}):\n```{lang}\n{content}\n```")
        }));
    }
    for msg in history {
        let role = match msg.role {
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
        };
        messages.push(json!({ "role": role, "content": msg.content }));
    }
    messages
}

fn exchange_copilot_token(github_token: &str) -> Result<(String, u64, String), String> {
    let auth = format!("token {github_token}");
    let headers = [
        ("Accept", "application/json"),
        ("Authorization", auth.as_str()),
        ("User-Agent", "VSRustium"),
        ("Editor-Version", "vscode/1.148.0"),
        ("Editor-Plugin-Version", "copilot-chat/0.76.0"),
    ];
    let response = request(&Request { headers: &headers, ..Request::get(COPILOT_TOKEN_URL) })
        .map_err(|error| format!("Failed to reach Copilot token endpoint: {error}"))?;
    if !response.is_success() {
        return Err(format!("Copilot authentication failed (HTTP {}). Ensure your GitHub account has Copilot access.", response.status));
    }
    let body = response.as_json().map_err(|error| format!("Invalid Copilot token response: {error}"))?;
    let token = body["token"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| "Missing token in Copilot response".to_owned())?.to_owned();
    let expires_at = body["expires_at"].as_u64().unwrap_or_else(|| now_epoch_secs() + 1500);
    let api_base = body["endpoints"]["api"].as_str().unwrap_or(DEFAULT_API_BASE).trim_end_matches('/').to_owned();
    Ok((token, expires_at, api_base))
}

fn send_copilot_completion(
    github_token: &str,
    cached: Option<(String, u64, String)>,
    model: &str,
    messages: &[Value],
) -> Result<(String, (String, u64, String)), String> {
    let now = now_epoch_secs();
    let token_info = match cached {
        Some((token, expires_at, api_base)) if expires_at > now + 60 => (token, expires_at, api_base),
        _ => exchange_copilot_token(github_token)?,
    };
    let url = format!("{}/chat/completions", token_info.2);
    let auth = format!("Bearer {}", token_info.0);
    let payload = serde_json::to_vec(&json!({
        "model": model,
        "messages": messages,
        "stream": false,
    }))
    .map_err(|error| format!("Failed to serialize chat request: {error}"))?;
    let headers = [
        ("Accept", "application/json"),
        ("Content-Type", "application/json"),
        ("Authorization", auth.as_str()),
        ("User-Agent", "VSRustium"),
        ("Editor-Version", "vscode/1.148.0"),
        ("Editor-Plugin-Version", "copilot-chat/0.76.0"),
        ("Copilot-Integration-Id", "vscode-chat"),
        ("Openai-Intent", "conversation-panel"),
    ];
    let response = request(&Request {
        url: &url,
        method: "POST",
        headers: &headers,
        body: Some(&payload),
        timeout: Duration::from_secs(90),
    })
    .map_err(|error| format!("Copilot chat request failed: {error}"))?;
    if !response.is_success() {
        return Err(format!("Copilot chat returned HTTP {}", response.status));
    }
    let body = response.as_json().map_err(|error| format!("Invalid Copilot chat response: {error}"))?;
    let content = body["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| "Copilot response contained no message content".to_owned())?
        .to_owned();
    Ok((content, token_info))
}

pub(crate) fn parse_chat_blocks(markdown: &str) -> Vec<ChatBlock> {
    let mut blocks = Vec::new();
    let mut text_buf = String::new();
    let mut code_buf = String::new();
    let mut in_code = false;
    let mut code_lang = String::new();

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if in_code {
                blocks.push(ChatBlock::Code {
                    language: std::mem::take(&mut code_lang),
                    code: code_buf.trim_end_matches('\n').to_owned(),
                });
                code_buf.clear();
                in_code = false;
            } else {
                if !text_buf.is_empty() {
                    blocks.push(ChatBlock::Text(text_buf.trim_end_matches('\n').to_owned()));
                    text_buf.clear();
                }
                code_lang = fence_rest.trim().to_owned();
                in_code = true;
            }
        } else if in_code {
            code_buf.push_str(line);
            code_buf.push('\n');
        } else {
            text_buf.push_str(line);
            text_buf.push('\n');
        }
    }
    if in_code && !code_buf.is_empty() {
        blocks.push(ChatBlock::Code {
            language: code_lang,
            code: code_buf.trim_end_matches('\n').to_owned(),
        });
    } else if !text_buf.is_empty() {
        blocks.push(ChatBlock::Text(text_buf.trim_end_matches('\n').to_owned()));
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext};

    use crate::workbench::goto_symbol::tests::open;

    #[test]
    fn parses_prose_and_fenced_code_blocks() {
        let reply = "Here is an example:\n```rust\nfn main() {}\n```\nDone!";
        assert_eq!(
            parse_chat_blocks(reply),
            vec![
                ChatBlock::Text("Here is an example:".into()),
                ChatBlock::Code { language: "rust".into(), code: "fn main() {}".into() },
                ChatBlock::Text("Done!".into()),
            ]
        );
    }

    #[gpui::test]
    fn chat_input_accepts_typed_text(cx: &mut TestAppContext) {
        let (workbench, cx, _, _) = open(cx, "copilot-chat-input", "text");
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.panel.views.clear();
            workbench.open_copilot_chat(window, cx);
            window.focus(&workbench.editor_focus, cx);
        });
        cx.run_until_parked();

        let text_field = cx
            .debug_bounds("copilot-chat-text-field")
            .expect("chat text field is drawn");
        assert!(
            text_field.size.width > gpui::px(0.) && text_field.size.height > gpui::px(0.),
            "chat text field must have a clickable area"
        );
        let input = cx
            .debug_bounds("copilot-chat-input-box")
            .expect("chat input is drawn");
        cx.simulate_mouse_down(input.center(), gpui::MouseButton::Left, Modifiers::none());

        let focused =
            workbench.update_in(cx, |workbench, window, _| workbench.focused_input(window));
        assert_eq!(focused, Some(InputId::CopilotChat));
        cx.simulate_input("Hello Copilot");

        workbench.read_with(cx, |workbench, _| {
            assert_eq!(workbench.copilot_chat.input.value, "Hello Copilot")
        });
    }
}
