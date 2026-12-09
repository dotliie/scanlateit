//! scanlateit - rig harness test against OpenCode Go.
//!
//! A minimal GPUI app: a message timeline plus a composer (model picker,
//! variant picker, Send, and a Settings button opening a dialog for the
//! OpenCode Go API key). Sending goes through rig's OpenCode Go provider
//! (rig::providers::opencode); there is no hand-rolled HTTP here.

use std::cell::Cell;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, WindowExt as _, h_flex, v_flex,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    label::Label,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;

type ModelSelectState = SelectState<SearchableVec<SharedString>>;

/// Reasoning-effort variants offered by the composer. "Default" sends no
/// reasoning option and lets the provider pick.
const VARIANTS: [&str; 7] = [
    "Default", "Minimal", "Low", "Medium", "High", "XHigh", "Max",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    User,
    Assistant,
    System,
    Error,
}

struct TimelineEntry {
    kind: EntryKind,
    text: SharedString,
    meta: SharedString,
}

struct HarnessView {
    composer_input: Entity<TextareaState>,
    api_key_input: Entity<InputState>,
    model_select: Entity<ModelSelectState>,
    variant_select: Entity<ModelSelectState>,
    model_id: SharedString,
    variant_index: usize,
    api_key: String,
    session_id: String,
    history: Vec<rig::message::Message>,
    entries: Vec<TimelineEntry>,
    sending: bool,
    scroll_handle: ScrollHandle,
    pending: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl HarnessView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = go_model_ids();
        let default_model_index = models
            .iter()
            .position(|m| m.to_string() == "glm-5.3")
            .unwrap_or(0);
        let model_id = models
            .get(default_model_index)
            .cloned()
            .unwrap_or_else(|| SharedString::from("glm-5.3"));

        let model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(models),
                Some(IndexPath::new(default_model_index)),
                window,
                cx,
            )
        });

        let variant_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(
                    VARIANTS
                        .iter()
                        .map(|v| SharedString::from(*v))
                        .collect::<Vec<_>>(),
                ),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });

        let initial_key = load_api_key();
        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("OpenCode Go API key")
                .masked(true)
        });
        api_key_input.update(cx, |input, cx| {
            input.set_value(initial_key.clone(), window, cx);
        });

        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Message via rig + OpenCode Go... (Enter to send, Shift+Enter for a new line)")
                .rows(3)
                .submit_on_enter(true)
        });

        let subscriptions = vec![
            cx.subscribe(&model_select, |this, _, event, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.model_id = value.clone();
                    cx.notify();
                }
            }),
            cx.subscribe(&variant_select, |this, _, event, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    if let Some(index) = VARIANTS.iter().position(|v| value.to_string() == *v) {
                        this.variant_index = index;
                        cx.notify();
                    }
                }
            }),
            cx.subscribe(&composer_input, |_this, _, event, cx| {
                if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                    let weak = cx.entity().downgrade();
                    cx.spawn(async move |_, cx| {
                        let _ = weak.update_in(cx, |this, window, cx| {
                            this.send(window, cx);
                        });
                    })
                    .detach();
                }
            }),
        ];

        let mut view = Self {
            composer_input,
            api_key_input,
            model_select,
            variant_select,
            model_id,
            variant_index: 0,
            api_key: initial_key,
            session_id: new_session_id(),
            history: Vec::new(),
            entries: Vec::new(),
            sending: false,
            scroll_handle: ScrollHandle::new(),
            pending: None,
            _subscriptions: subscriptions,
        };
        view.push_entry(
            EntryKind::System,
            "Rig harness ready. Pick a model and variant, set your OpenCode Go API key in Settings, then send a message.",
            "",
        );
        view
    }

    fn push_entry(
        &mut self,
        kind: EntryKind,
        text: impl Into<SharedString>,
        meta: impl Into<SharedString>,
    ) {
        self.entries.push(TimelineEntry {
            kind,
            text: text.into(),
            meta: meta.into(),
        });
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        let text = self.composer_input.read(cx).value();
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }

        if self.api_key.trim().is_empty() {
            self.push_entry(
                EntryKind::System,
                "No OpenCode Go API key set. Open Settings, paste your key, and press Save API key.",
                "",
            );
            self.scroll_handle.scroll_to_bottom();
            cx.notify();
            return;
        }

        self.push_entry(EntryKind::User, SharedString::from(text.clone()), "");
        self.composer_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.sending = true;
        cx.notify();
        self.scroll_handle.scroll_to_bottom();

        let meta = format!(
            "{} · {}",
            self.model_id,
            VARIANTS.get(self.variant_index).copied().unwrap_or("Default")
        );
        let api_key = self.api_key.clone();
        let model_id = self.model_id.to_string();
        let variant = variant_to_effort(self.variant_index);
        let session_id = self.session_id.clone();
        let history = std::mem::take(&mut self.history);

        self.pending = Some(cx.spawn(async move |this, cx| {
            let (new_history, result) =
                rig_chat(api_key, model_id, variant, session_id, text, history).await;
            let _ = this.update(cx, |this, cx| {
                this.sending = false;
                this.history = new_history;
                match result {
                    Ok(output) => {
                        this.push_entry(EntryKind::Assistant, output, meta);
                    }
                    Err(error) => {
                        this.push_entry(
                            EntryKind::Error,
                            format!("rig request failed: {error}"),
                            "",
                        );
                    }
                }
                this.scroll_handle.scroll_to_bottom();
                cx.notify();
            });
        }));
    }

    fn set_api_key(&mut self, key: String, cx: &mut Context<Self>) {
        let key = key.trim().to_string();
        self.api_key = key.clone();
        if key.is_empty() {
            let _ = persist_api_key("");
            self.push_entry(EntryKind::System, "OpenCode Go API key cleared.", "");
        } else {
            match persist_api_key(&key) {
                Ok(()) => self.push_entry(
                    EntryKind::System,
                    "OpenCode Go API key saved. You can now send messages.",
                    "",
                ),
                Err(error) => self.push_entry(
                    EntryKind::System,
                    format!(
                        "OpenCode Go API key set for this session only (could not save it locally: {error})."
                    ),
                    "",
                ),
            }
        }
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.api_key_input.clone();
        let view = cx.entity().downgrade();
        let first_focus = Cell::new(true);

        window.open_dialog(cx, move |dialog, window, cx| {
            if first_focus.replace(false) {
                input.focus_handle(cx).focus(window, cx);
            }

            let save_input = input.clone();
            let save_view = view.clone();

            dialog
                .title("Settings - OpenCode Go")
                .child(
                    v_flex()
                        .gap_2()
                        .child(Label::new("OpenCode Go API key"))
                        .child(Input::new(&input))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(
                                    "Paste your key from opencode.ai/auth. It is stored locally                                      (scanlateit/opencode-go-key.txt) and sent only to OpenCode Go                                      through rig.",
                                ),
                        ),
                )
                .footer(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("settings-cancel").label("Cancel").on_click(
                                |_, window, cx| {
                                    window.close_dialog(cx);
                                },
                            ),
                        )
                        .child(
                            Button::new("settings-save")
                                .primary()
                                .label("Save API key")
                                .on_click(move |_, window, cx| {
                                    let key = save_input.read(cx).value().to_string();
                                    let _ = save_view.update(cx, |this, cx| {
                                        this.set_api_key(key, cx);
                                    });
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    fn render_entry(&self, entry: &TimelineEntry, cx: &mut App) -> AnyElement {
        let theme = cx.theme();
        match entry.kind {
            EntryKind::User | EntryKind::Assistant => {
                let (label, is_user) = if entry.kind == EntryKind::User {
                    ("You", true)
                } else {
                    ("Assistant", false)
                };
                let bg = if is_user {
                    theme.secondary
                } else {
                    theme.muted
                };
                v_flex()
                    .gap_1()
                    .when(is_user, |this| this.items_end())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(label),
                            )
                            .when(!entry.meta.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(entry.meta.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .rounded(theme.radius)
                            .bg(bg)
                            .px_3()
                            .py_2()
                            .text_sm()
                            .child(entry.text.clone()),
                    )
                    .into_any_element()
            }
            EntryKind::System | EntryKind::Error => {
                let (label, color) = if entry.kind == EntryKind::Error {
                    ("Error", theme.danger)
                } else {
                    ("Status", theme.muted_foreground)
                };
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(label),
                    )
                    .child(div().text_sm().text_color(color).child(entry.text.clone()))
                    .into_any_element()
            }
        }
    }
}

impl Render for HarnessView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let status = if self.sending {
            SharedString::from("Sending via rig...")
        } else if self.api_key.trim().is_empty() {
            SharedString::from("No OpenCode Go API key - open Settings")
        } else {
            SharedString::from("OpenCode Go via rig - ready")
        };

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .bg(theme.muted)
                    .child(Label::new("scanlateit - rig harness test"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(status),
                    ),
            )
            .child(
                div()
                    .id("timeline")
                    .flex_1()
                    .min_h_0()
                    .track_scroll(&self.scroll_handle)
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .gap_3()
                            .p_4()
                            .children(
                                self.entries
                                    .iter()
                                    .map(|entry| self.render_entry(entry, cx)),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .child(
                        Textarea::new(&self.composer_input)
                            .aria_label("Message"),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div().w_64().child(
                                    Select::new(&self.model_select)
                                        .placeholder("Model")
                                        .accessibility_label("Model"),
                                ),
                            )
                            .child(
                                div().w_40().child(
                                    Select::new(&self.variant_select)
                                        .placeholder("Variant")
                                        .accessibility_label("Variant"),
                                ),
                            )
                            .child(div().flex_1())
                            .child(
                                Button::new("open-settings")
                                    .ghost()
                                    .label("Settings")
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.open_settings(window, cx);
                                        },
                                    )),
                            )
                            .child(
                                Button::new("send-message")
                                    .primary()
                                    .label(if self.sending {
                                        "Sending..."
                                    } else {
                                        "Send"
                                    })
                                    .loading(self.sending)
                                    .disabled(self.sending)
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.send(window, cx);
                                        },
                                    )),
                            ),
                    ),
            )
    }
}

/// Run one turn through rig's OpenCode Go provider. Returns the (possibly
/// unchanged, on error) history and the assistant output.
async fn rig_chat(
    api_key: String,
    model_id: String,
    variant: Option<rig::completion::Effort>,
    session_id: String,
    prompt_text: String,
    mut history: Vec<rig::message::Message>,
) -> (Vec<rig::message::Message>, Result<String, String>) {
    let mut options = rig::completion::GenerationOptions::default()
        // Go routes a conversation's requests by this header (rig maps
        // cache_key to it); one key per conversation keeps turns together.
        .cache_key(session_id)
        // A variant a model does not support is dropped, not fatal.
        .on_unsupported(rig::completion::OnUnsupported::Ignore);
    if let Some(effort) = variant {
        options = options.reasoning(effort);
    }

    let anthropic = is_anthropic_go_model(&model_id);
    let result = if anthropic {
        let client = rig::providers::opencode::go_anthropic_new(api_key);
        run_chat(client.completion(model_id), &prompt_text, &mut history, options).await
    } else {
        let client = rig::providers::opencode::go_new(api_key);
        run_chat(client.completion(model_id), &prompt_text, &mut history, options).await
    };
    (history, result)
}

async fn run_chat(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    prompt_text: &str,
    history: &mut Vec<rig::message::Message>,
    options: rig::completion::GenerationOptions,
) -> Result<String, String> {
    let agent = rig::AgentBuilder::new(model)
        .preamble(
            "You are a helpful assistant in a test harness app. Answer directly and concisely.",
        )
        .options(options)
        .build();
    let response = agent
        .chat(prompt_text, history)
        .await
        .map_err(|error| error.to_string())?;
    Ok(response.output())
}

fn is_anthropic_go_model(model_id: &str) -> bool {
    let spec = rig::catalog::Catalog::builtin()
        .iter()
        .find(|spec| spec.id == model_id && spec.provider.vendor() == "opencode-go");
    matches!(
        spec.and_then(|spec| spec.format()),
        Some(rig::providers::registry::Format::Anthropic)
    )
}

fn go_model_ids() -> Vec<SharedString> {
    let mut ids: Vec<SharedString> = rig::catalog::Catalog::builtin()
        .iter()
        .filter(|spec| spec.provider.vendor() == "opencode-go" && !spec.deprecated)
        .map(|spec| SharedString::from(spec.id.clone()))
        .collect();
    if ids.is_empty() {
        ids.push(SharedString::from("glm-5.3"));
    }
    ids
}

fn variant_to_effort(index: usize) -> Option<rig::completion::Effort> {
    use rig::completion::Effort;
    match VARIANTS.get(index).copied().unwrap_or("Default") {
        "Minimal" => Some(Effort::Minimal),
        "Low" => Some(Effort::Low),
        "Medium" => Some(Effort::Medium),
        "High" => Some(Effort::High),
        "XHigh" => Some(Effort::XHigh),
        "Max" => Some(Effort::Max),
        _ => None,
    }
}

fn new_session_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("scanlateit-{}-{millis}", std::process::id())
}

fn api_key_file() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("scanlateit").join("opencode-go-key.txt"))
}

fn load_api_key() -> String {
    if let Some(path) = api_key_file() {
        if let Ok(contents) = std::fs::read_to_string(path) {
            let key = contents.trim();
            if !key.is_empty() {
                return key.to_string();
            }
        }
    }
    std::env::var("OPENCODE_API_KEY").unwrap_or_default()
}

fn persist_api_key(key: &str) -> std::io::Result<()> {
    let Some(path) = api_key_file() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, key)
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| HarnessView::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
