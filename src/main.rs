//! scanlateit - rig harness test against OpenCode Go.
//!
//! A minimal GPUI app: a message timeline plus a composer (model picker,
//! variant picker, Send, and a Settings button opening a dialog for the
//! OpenCode Go API key). Sending goes through rig's OpenCode Go provider
//! (rig::providers::opencode); there is no hand-rolled HTTP here.
//!
//! Wiring:
//! - Models seed from rig's built-in catalog (opencode-go vendor) and are
//!   refreshed live via the client's list_models() once a key is set
//!   (startup and on settings save; rig's Go dialect has no verify
//!   endpoint - nothing checks a key without spending tokens).
//! - The variant list is rebuilt per selected model from the catalog spec's
//!   ReasoningSupport, so only efforts the model actually takes are offered.
//! - Rig's Go gateway refuses typed reasoning options, so the variant is
//!   sent via additional_params in the shape the model's API route takes
//!   (reasoning_effort / reasoning.effort / thinking.budget_tokens), plus
//!   the session cache key in GenerationOptions.
//! - Turns stream: reasoning fragments land in a Thinking timeline entry and
//!   text fragments in the Assistant entry, then FinalResponse's content
//!   (thinking included) and usage replace them authoritatively.

use std::cell::Cell;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt as _;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, WindowExt as _, h_flex, v_flex,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    label::Label,
    searchable_list::{SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use rig::catalog::{Catalog, ModelSpec, ReasoningSupport};
use rig::completion::{Effort, GenerationOptions, OnUnsupported, Reasoning};
use rig::message::AssistantContent;

type ModelSelectState = SelectState<SearchableVec<ModelChoice>>;
type VariantSelectState = SelectState<SearchableVec<SharedString>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    User,
    Assistant,
    Thinking,
    System,
    Error,
}

struct TimelineEntry {
    kind: EntryKind,
    text: SharedString,
    meta: SharedString,
}

/// One row of the model picker: the trigger shows the id, the dropdown row
/// shows id + display name, and the committed value is the id.
#[derive(Clone)]
struct ModelChoice {
    id: SharedString,
    title: SharedString,
}

impl SearchableListItem for ModelChoice {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(div().child(self.id.clone()).into_any_element())
    }

    fn value(&self) -> &SharedString {
        &self.id
    }
}

/// Which of OpenCode Go's three APIs serves a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoRoute {
    Chat,
    Responses,
    Messages,
}

/// What sending needs to know about a model, extracted from its catalog
/// spec (or defaults for a live-only model).
#[derive(Clone)]
struct ModelMeta {
    choice: ModelChoice,
    route: GoRoute,
    support: ReasoningSupport,
}

/// A reasoning control the composer offers for the selected model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VariantChoice {
    Default,
    Off,
    Effort(Effort),
}

impl VariantChoice {
    fn label(&self) -> String {
        match self {
            Self::Default => "Default".to_string(),
            Self::Off => "Off".to_string(),
            Self::Effort(effort) => effort_label(*effort),
        }
    }

    fn reasoning(&self) -> Option<Reasoning> {
        match self {
            Self::Default => None,
            Self::Off => Some(Reasoning::Off),
            Self::Effort(effort) => Some(Reasoning::Effort(*effort)),
        }
    }
}

fn effort_label(effort: Effort) -> String {
    match effort.as_str() {
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "XHigh",
        "max" => "Max",
        other => other,
    }
    .to_string()
}

/// The variants a model offers: Default always; Off only when the model can
/// disable reasoning; effort levels exactly as the catalog lists them.
/// Unknown support offers the full effort range (rig refuses nothing there).
fn variant_options(support: &ReasoningSupport) -> Vec<(String, VariantChoice)> {
    let mut out = vec![("Default".to_string(), VariantChoice::Default)];
    match support {
        ReasoningSupport::Listed {
            levels, can_disable, ..
        } => {
            if *can_disable {
                out.push(("Off".to_string(), VariantChoice::Off));
            }
            for effort in levels {
                out.push((effort_label(*effort), VariantChoice::Effort(*effort)));
            }
        }
        ReasoningSupport::None => {}
        _ => {
            for effort in [
                Effort::Minimal,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::XHigh,
                Effort::Max,
            ] {
                out.push((effort_label(effort), VariantChoice::Effort(effort)));
            }
        }
    }
    out
}

struct HarnessView {
    composer_input: Entity<TextareaState>,
    api_key_input: Entity<InputState>,
    model_select: Entity<ModelSelectState>,
    variant_select: Entity<VariantSelectState>,
    models: Vec<ModelMeta>,
    model_id: SharedString,
    variant_options: Vec<VariantChoice>,
    variant_choice: VariantChoice,
    variant_select_disabled: bool,
    api_key: String,
    session_id: String,
    history: Vec<rig::message::Message>,
    entries: Vec<TimelineEntry>,
    sending: bool,
    refreshing_models: bool,
    scroll_handle: ScrollHandle,
    pending: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl HarnessView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let metas = catalog_metas();
        let default_index = metas
            .iter()
            .position(|m| m.choice.id.to_string() == "glm-5.3")
            .unwrap_or(0);
        let model_id = metas
            .get(default_index)
            .map(|m| m.choice.id.clone())
            .unwrap_or_else(|| SharedString::from("glm-5.3"));
        let model_items: Vec<ModelChoice> =
            metas.iter().map(|m| m.choice.clone()).collect();

        let model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(model_items),
                Some(IndexPath::new(default_index)),
                window,
                cx,
            )
        });

        let initial_support = metas
            .get(default_index)
            .map(|m| m.support.clone())
            .unwrap_or(ReasoningSupport::Unknown { default: None });
        let initial_variant_options = variant_options(&initial_support);
        let variant_select_disabled = initial_variant_options.len() <= 1;
        let variant_labels: Vec<SharedString> = initial_variant_options
            .iter()
            .map(|(label, _)| SharedString::from(label.clone()))
            .collect();
        let variant_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(variant_labels),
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
            cx.subscribe(&model_select, |_this, _, event, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    let selected = value.to_string();
                    let weak = cx.entity().downgrade();
                    cx.spawn(async move |_, cx| {
                        let _ = weak.update_in(cx, |this, window, cx| {
                            this.on_model_selected(selected, window, cx);
                        });
                    })
                    .detach();
                }
            }),
            cx.subscribe(&variant_select, |this, _, event, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    if let Some(choice) = this
                        .variant_options
                        .iter()
                        .find(|choice| choice.label() == value.to_string())
                    {
                        this.variant_choice = *choice;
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
            models: metas,
            model_id,
            variant_options: initial_variant_options
                .iter()
                .map(|(_, choice)| *choice)
                .collect(),
            variant_choice: VariantChoice::Default,
            variant_select_disabled,
            api_key: initial_key.clone(),
            session_id: new_session_id(),
            history: Vec::new(),
            entries: Vec::new(),
            sending: false,
            refreshing_models: false,
            scroll_handle: ScrollHandle::new(),
            pending: None,
            _subscriptions: subscriptions,
        };
        view.push_entry(
            EntryKind::System,
            "Rig harness ready. Models are seeded from rig's catalog; with an API key set they refresh live from OpenCode Go.",
            "",
        );
        if !initial_key.trim().is_empty() {
            view.spawn_model_refresh(cx);
        }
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

    fn support_for(&self, model_id: &str) -> ReasoningSupport {
        self.models
            .iter()
            .find(|m| m.choice.id.to_string() == model_id)
            .map(|m| m.support.clone())
            .unwrap_or(ReasoningSupport::Unknown { default: None })
    }

    fn on_model_selected(
        &mut self,
        selected_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model_id = SharedString::from(selected_id);
        self.rebuild_variants(window, cx);
        cx.notify();
    }

    /// Rebuild the variant picker from the selected model's catalog support,
    /// preserving the current choice when the new model offers it.
    fn rebuild_variants(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let support = self.support_for(&self.model_id.to_string());
        let options = variant_options(&support);
        self.variant_options = options.iter().map(|(_, choice)| *choice).collect();
        if !self.variant_options.contains(&self.variant_choice) {
            self.variant_choice = VariantChoice::Default;
        }
        self.variant_select_disabled = options.len() <= 1;

        let labels: Vec<SharedString> = options
            .iter()
            .map(|(label, _)| SharedString::from(label.clone()))
            .collect();
        let selected_label = SharedString::from(self.variant_choice.label());
        self.variant_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(labels), window, cx);
            state.set_selected_value(&selected_label, window, cx);
        });
    }

    /// Replace the model list (e.g. after a live refresh), keep the current
    /// selection when it still exists, then rebuild its variants.
    fn apply_models(
        &mut self,
        metas: Vec<ModelMeta>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.models = metas;
        let current = self.model_id.to_string();
        let still_present = self
            .models
            .iter()
            .any(|m| m.choice.id.to_string() == current);
        if !still_present {
            let preferred = self
                .models
                .iter()
                .position(|m| m.choice.id.to_string() == "glm-5.3")
                .or(Some(0));
            if let Some(index) = preferred {
                if let Some(meta) = self.models.get(index) {
                    self.model_id = meta.choice.id.clone();
                }
            }
        }

        let items: Vec<ModelChoice> =
            self.models.iter().map(|m| m.choice.clone()).collect();
        let selected = self.model_id.clone();
        self.model_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(items), window, cx);
            state.set_selected_value(&selected, window, cx);
        });
        self.rebuild_variants(window, cx);
    }

    /// Verify the saved key and refresh the model list from OpenCode Go.
    fn spawn_model_refresh(&mut self, cx: &mut Context<Self>) {
        let key = self.api_key.clone();
        if key.trim().is_empty() || self.refreshing_models {
            return;
        }
        self.refreshing_models = true;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = refresh_models(key).await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.refreshing_models = false;
                match result {
                    Ok(metas) => {
                        let count = metas.len();
                        this.apply_models(metas, window, cx);
                        this.push_entry(
                            EntryKind::System,
                            format!("Model list refreshed from OpenCode Go: {count} models."),
                            "",
                        );
                    }
                    Err(error) => {
                        this.push_entry(
                            EntryKind::System,
                            format!("Model refresh failed: {error}"),
                            "",
                        );
                    }
                }
                this.scroll_handle.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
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
        self.push_entry(EntryKind::Thinking, "", "");
        let thinking_idx = self.entries.len() - 1;
        let base_meta = format!(
            "{} · {}",
            self.model_id,
            self.variant_choice.label()
        );
        self.push_entry(EntryKind::Assistant, "", base_meta.clone());
        let assistant_idx = self.entries.len() - 1;

        self.composer_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.sending = true;
        cx.notify();
        self.scroll_handle.scroll_to_bottom();

        let api_key = self.api_key.clone();
        let model_id = self.model_id.to_string();
        let reasoning = self.variant_choice.reasoning();
        let session_id = self.session_id.clone();
        let history = std::mem::take(&mut self.history);

        self.pending = Some(cx.spawn(async move |this, cx| {
            let (new_history, result) = rig_stream_chat(
                api_key,
                model_id,
                reasoning,
                session_id,
                text,
                history,
                this.clone(),
                cx,
                thinking_idx,
                assistant_idx,
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                this.sending = false;
                this.history = new_history;
                match result {
                    Ok(outcome) => {
                        if let Some(entry) = this.entries.get_mut(thinking_idx) {
                            entry.text = SharedString::from(outcome.thinking);
                        }
                        if let Some(entry) = this.entries.get_mut(assistant_idx) {
                            entry.text = SharedString::from(outcome.text);
                            entry.meta =
                                SharedString::from(format!("{base_meta}{}", outcome.usage_suffix));
                        }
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
            self.spawn_model_refresh(cx);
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
                                    "Paste your key from opencode.ai/auth. It is stored locally                                      (scanlateit/opencode-go-key.txt), the model list refreshes from OpenCode Go                                      on save, and sent only to OpenCode Go through rig.",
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

    fn render_entry(&self, entry: &TimelineEntry, cx: &mut App) -> Option<AnyElement> {
        let theme = cx.theme();
        match entry.kind {
            EntryKind::Thinking if entry.text.trim().is_empty() => None,
            EntryKind::Assistant if entry.text.is_empty() => None,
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
                Some(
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
                        .into_any_element(),
                )
            }
            EntryKind::Thinking => Some(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Thinking"),
                    )
                    .child(
                        div()
                            .w_full()
                            .rounded(theme.radius)
                            .bg(theme.background)
                            .px_3()
                            .py_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(entry.text.clone()),
                    )
                    .into_any_element(),
            ),
            EntryKind::System | EntryKind::Error => {
                let (label, color) = if entry.kind == EntryKind::Error {
                    ("Error", theme.danger)
                } else {
                    ("Status", theme.muted_foreground)
                };
                Some(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(label),
                        )
                        .child(div().text_sm().text_color(color).child(entry.text.clone()))
                        .into_any_element(),
                )
            }
        }
    }
}

impl Render for HarnessView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let status = if self.refreshing_models {
            SharedString::from("Refreshing models via rig...")
        } else if self.sending {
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
                                    .filter_map(|entry| self.render_entry(entry, cx)),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .child(Textarea::new(&self.composer_input).aria_label("Message"))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div().w_48().child(
                                    Select::new(&self.model_select)
                                        .placeholder("Model")
                                        .accessibility_label("Model"),
                                ),
                            )
                            .child(
                                div().w_32().child(
                                    Select::new(&self.variant_select)
                                        .placeholder("Variant")
                                        .accessibility_label("Variant")
                                        .disabled(self.variant_select_disabled),
                                ),
                            )
                            .child(div().flex_1())
                            .child(
                                Button::new("open-settings")
                                    .ghost()
                                    .label("Settings")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("send-message")
                                    .primary()
                                    .label(if self.sending { "Sending..." } else { "Send" })
                                    .loading(self.sending)
                                    .disabled(self.sending)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send(window, cx);
                                    })),
                            ),
                    ),
            )
    }
}

struct StreamOutcome {
    text: String,
    thinking: String,
    usage_suffix: String,
}

/// Run one streamed turn through rig's OpenCode Go provider, forwarding
/// reasoning/text deltas into the timeline entries at the given indices.
/// Returns the (possibly unchanged, on error) history and the final outcome.
async fn rig_stream_chat(
    api_key: String,
    model_id: String,
    reasoning: Option<Reasoning>,
    session_id: String,
    prompt_text: String,
    mut history: Vec<rig::message::Message>,
    view: WeakEntity<HarnessView>,
    cx: &mut AsyncApp,
    thinking_idx: usize,
    assistant_idx: usize,
) -> (Vec<rig::message::Message>, Result<StreamOutcome, String>) {
    let spec = catalog_spec(&model_id);
    let route = spec.map(route_from_spec).unwrap_or(GoRoute::Chat);
    let budget = spec.and_then(|spec| match &spec.reasoning {
        ReasoningSupport::Listed { budget, .. } => budget.as_ref(),
        _ => None,
    });
    let additional_params = reasoning_params(route, reasoning, budget);
    // Rig's Go gateway dialect refuses every typed generation option
    // ("send it through additional_params"), so the variant travels as
    // additional_params on the rig agent (above) and only the session
    // cache key goes in GenerationOptions - it still sets Go's
    // x-opencode-session header. Policy stays Ignore so a stray mapped
    // option can never fail the send.
    let options = GenerationOptions::default()
        .cache_key(session_id)
        .on_unsupported(OnUnsupported::Ignore);
    let result = if route == GoRoute::Messages {
        let client = rig::providers::opencode::go_anthropic_new(api_key);
        run_stream(
            client.completion(model_id),
            &prompt_text,
            &mut history,
            options,
            additional_params,
            &view,
            cx,
            thinking_idx,
            assistant_idx,
        )
        .await
    } else {
        let client = rig::providers::opencode::go_new(api_key);
        run_stream(
            client.completion(model_id),
            &prompt_text,
            &mut history,
            options,
            additional_params,
            &view,
            cx,
            thinking_idx,
            assistant_idx,
        )
        .await
    };
    (history, result)
}

async fn run_stream(
    model: impl Into<rig::DynModel<rig::operation::Completion>>,
    prompt_text: &str,
    history: &mut Vec<rig::message::Message>,
    options: GenerationOptions,
    additional_params: Option<rig::serde_json::Value>,
    view: &WeakEntity<HarnessView>,
    cx: &mut AsyncApp,
    thinking_idx: usize,
    assistant_idx: usize,
) -> Result<StreamOutcome, String> {
    let mut builder = rig::AgentBuilder::new(model)
        .preamble(
            "You are a helpful assistant in a test harness app. Answer directly and concisely.",
        )
        .options(options);
    if let Some(params) = additional_params {
        builder = builder.additional_params(params);
    }
    let agent = builder.build();
    let mut stream = agent
        .prompt(prompt_text)
        .history(history.iter().cloned())
        .stream();

    let mut text_buf = String::new();
    let mut think_buf = String::new();
    let mut outcome: Option<StreamOutcome> = None;

    while let Some(item) = stream.next().await {
        match item {
            Ok(rig::agent::MultiTurnStreamItem::StreamAssistantItem(
                rig::streaming::Item::Event(rig::streaming::StreamEvent::Text {
                    text, ..
                }),
            )) => {
                text_buf.push_str(&text);
                update_stream_entries(
                    view,
                    cx,
                    thinking_idx,
                    assistant_idx,
                    &think_buf,
                    &text_buf,
                );
            }
            Ok(rig::agent::MultiTurnStreamItem::StreamAssistantItem(
                rig::streaming::Item::Event(rig::streaming::StreamEvent::Reasoning {
                    text, ..
                }),
            )) => {
                think_buf.push_str(&text);
                update_stream_entries(
                    view,
                    cx,
                    thinking_idx,
                    assistant_idx,
                    &think_buf,
                    &text_buf,
                );
            }
            Ok(rig::agent::MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                // Provisional output for the rejected turn is discarded.
                text_buf.clear();
                think_buf.clear();
                update_stream_entries(
                    view,
                    cx,
                    thinking_idx,
                    assistant_idx,
                    &think_buf,
                    &text_buf,
                );
            }
            Ok(rig::agent::MultiTurnStreamItem::FinalResponse(response)) => {
                history.extend(response.messages().iter().cloned());
                let extracted = extract_thinking(response.content());
                if !extracted.is_empty() {
                    think_buf = extracted;
                }
                let output = response.output();
                if !output.is_empty() {
                    text_buf = output;
                }
                if text_buf.is_empty() && think_buf.is_empty() {
                    text_buf = "(empty response from model)".to_string();
                }
                let usage = response.usage();
                let mut usage_suffix = String::new();
                if let Some(tokens) = usage.input_tokens {
                    usage_suffix.push_str(&format!(" · in {tokens}"));
                }
                if let Some(tokens) = usage.output_tokens {
                    usage_suffix.push_str(&format!(" · out {tokens}"));
                }
                if let Some(tokens) = usage.reasoning_tokens {
                    usage_suffix.push_str(&format!(" · think {tokens}"));
                }
                outcome = Some(StreamOutcome {
                    text: text_buf.clone(),
                    thinking: think_buf.clone(),
                    usage_suffix,
                });
            }
            Ok(_) => {}
            Err(error) => return Err(error.to_string()),
        }
    }

    Ok(outcome.unwrap_or(StreamOutcome {
        text: text_buf,
        thinking: think_buf,
        usage_suffix: String::new(),
    }))
}

fn update_stream_entries(
    view: &WeakEntity<HarnessView>,
    cx: &mut AsyncApp,
    thinking_idx: usize,
    assistant_idx: usize,
    thinking: &str,
    text: &str,
) {
    let thinking = thinking.to_string();
    let text = text.to_string();
    let _ = view.update(cx, |this, cx| {
        if let Some(entry) = this.entries.get_mut(thinking_idx) {
            entry.text = SharedString::from(thinking);
        }
        if let Some(entry) = this.entries.get_mut(assistant_idx) {
            entry.text = SharedString::from(text);
        }
        this.scroll_handle.scroll_to_bottom();
        cx.notify();
    });
}

/// Concatenate the reasoning blocks of a final response, in order.
fn extract_thinking(content: &[AssistantContent]) -> String {
    let mut thinking = String::new();
    for part in content {
        if let AssistantContent::Reasoning(reasoning) = part {
            if reasoning.redacted {
                if thinking.is_empty() {
                    thinking.push_str("[thinking redacted by provider]");
                }
            } else {
                thinking.push_str(&reasoning.text);
            }
        }
    }
    thinking
}

fn catalog_spec(model_id: &str) -> Option<&'static ModelSpec> {
    Catalog::builtin()
        .iter()
        .find(|spec| spec.id == model_id && spec.provider.vendor() == "opencode-go")
}

fn meta_from_spec(spec: &ModelSpec) -> ModelMeta {
    let title = if spec.display_name.is_empty() || spec.display_name == spec.id {
        spec.id.clone()
    } else {
        format!("{} · {}", spec.id, spec.display_name)
    };
    ModelMeta {
        choice: ModelChoice {
            id: SharedString::from(spec.id.clone()),
            title: SharedString::from(title),
        },
        route: route_from_spec(spec),
        support: spec.reasoning.clone(),
    }
}

/// Which of Go's three APIs serves a model, from its catalog spec: the
/// provider format for Messages models, else the row's provider override
/// (shape / AI SDK package / API URL) for the OpenAI-format routes.
fn route_from_spec(spec: &ModelSpec) -> GoRoute {
    if matches!(
        spec.format(),
        Some(rig::providers::registry::Format::Anthropic)
    ) {
        return GoRoute::Messages;
    }
    if let Some(provider) = &spec.details.provider {
        if let Some(shape) = provider.shape.as_deref() {
            match shape {
                "responses" => return GoRoute::Responses,
                "messages" | "anthropic" => return GoRoute::Messages,
                _ => {}
            }
        }
        if let Some(npm) = provider.npm.as_deref() {
            if npm.contains("anthropic") {
                return GoRoute::Messages;
            }
            if npm == "@ai-sdk/openai" {
                return GoRoute::Responses;
            }
        }
        if let Some(api) = provider.api.as_deref() {
            if api.contains("/anthropic") {
                return GoRoute::Messages;
            }
            if api.contains("/responses") {
                return GoRoute::Responses;
            }
        }
    }
    GoRoute::Chat
}

/// The variant as additional_params JSON in the shape the model's API
/// route takes. (Rig's Go gateway dialect has no typed reasoning mapping
/// and refuses GenerationOptions.reasoning; its error says to send it
/// through additional_params.)
fn reasoning_params(
    route: GoRoute,
    reasoning: Option<Reasoning>,
    budget: Option<&std::ops::RangeInclusive<u32>>,
) -> Option<rig::serde_json::Value> {
    let reasoning = reasoning?;
    let word = match &reasoning {
        Reasoning::Effort(effort) => effort.as_str(),
        Reasoning::Off => "none",
        _ => return None,
    };
    Some(match route {
        GoRoute::Chat => rig::serde_json::json!({ "reasoning_effort": word }),
        GoRoute::Responses => {
            rig::serde_json::json!({ "reasoning": { "effort": word } })
        }
        GoRoute::Messages => {
            if matches!(reasoning, Reasoning::Off) {
                rig::serde_json::json!({ "thinking": { "type": "disabled" } })
            } else {
                let tokens = thinking_budget(word, budget);
                rig::serde_json::json!({
                    "thinking": { "type": "enabled", "budget_tokens": tokens }
                })
            }
        }
    })
}

fn thinking_budget(word: &str, budget: Option<&std::ops::RangeInclusive<u32>>) -> u32 {
    let base: u32 = match word {
        "minimal" => 1024,
        "low" => 2048,
        "medium" => 4096,
        "high" => 8192,
        "xhigh" => 16384,
        _ => 32768,
    };
    match budget {
        Some(range) => base.clamp(*range.start(), *range.end()).max(1024),
        None => base,
    }
}

fn catalog_metas() -> Vec<ModelMeta> {
    let mut metas: Vec<ModelMeta> = Catalog::builtin()
        .iter()
        .filter(|spec| spec.provider.vendor() == "opencode-go" && !spec.deprecated)
        .map(meta_from_spec)
        .collect();
    if metas.is_empty() {
        metas.push(ModelMeta {
            choice: ModelChoice {
                id: SharedString::from("glm-5.3"),
                title: SharedString::from("glm-5.3"),
            },
            route: GoRoute::Chat,
            support: ReasoningSupport::Unknown { default: None },
        });
    }
    metas
}

/// Fetch OpenCode Go's live model list through rig's Go client. (The Go
/// dialect has no credential-check endpoint - nothing checks a key
/// without spending tokens - so no verify call; the listing itself is
/// the refresh, and an invalid key surfaces on the first send.)
/// Enriches each entry with catalog metadata (route, reasoning support)
/// where rig's catalog knows the model.
async fn refresh_models(api_key: String) -> Result<Vec<ModelMeta>, String> {
    let client = rig::providers::opencode::go_new(api_key);
    let list = client
        .list_models()
        .await
        .map_err(|error| format!("model list failed: {error}"))?;

    // Keep chat models when the endpoint types them; embeddings and other
    // non-chat listings are not prompt targets.
    let all = list.data;
    let chat: Vec<_> = all
        .iter()
        .filter(|info| info.r#type.as_deref().map(|t| t == "chat").unwrap_or(true))
        .cloned()
        .collect();
    let infos = if chat.is_empty() { all } else { chat };

    let mut metas: Vec<ModelMeta> = infos
        .iter()
        .map(|info| match catalog_spec(&info.id) {
            Some(spec) => meta_from_spec(spec),
            None => {
                let display = info.display_name();
                let title = if display == info.id {
                    info.id.clone()
                } else {
                    format!("{} · {}", info.id, display)
                };
                ModelMeta {
                    choice: ModelChoice {
                        id: SharedString::from(info.id.clone()),
                        title: SharedString::from(title),
                    },
                    route: GoRoute::Chat,
                    support: ReasoningSupport::Unknown { default: None },
                }
            }
        })
        .collect();
    metas.sort_by(|a, b| a.choice.id.to_string().cmp(&b.choice.id.to_string()));
    if metas.is_empty() {
        return Err("no models returned by OpenCode Go".to_string());
    }
    Ok(metas)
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
            let options = WindowOptions {
                // Compact default window; still centered on screen.
                window_bounds: Some(WindowBounds::centered(
                    None,
                    Size {
                        width: px(720.),
                        height: px(540.),
                    },
                    cx,
                )),
                window_min_size: Some(Size {
                    width: px(560.),
                    height: px(420.),
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| HarnessView::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
