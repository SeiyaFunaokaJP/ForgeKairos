use std::{cell::RefCell, rc::Rc, sync::Arc};

use acp_thread::AgentSessionConfigOptions;
use agent_client_protocol::v2::schema as acp;
use agent_servers::AgentServer;

use collections::{HashMap, HashSet};
use fs::Fs;
use fuzzy_nucleo::StringMatchCandidate;
use gpui::{
    App, BackgroundExecutor, Context, DismissEvent, Entity, Focusable, Subscription, Task, Window,
    prelude::*,
};
use menu::SelectParent;
use picker::popover_menu::PickerPopoverMenu;
use picker::{Picker, PickerDelegate};
use settings::{AgentConfigOptionValue, SettingsStore};
use ui::{
    ContextMenu, ContextMenuEntry, ElevationIndex, IconButton, KeyBinding, LabelLike, ListItem,
    ListItemSpacing, PopoverMenu, PopoverMenuHandle, Tooltip, prelude::*,
};
use unicode_segmentation::UnicodeSegmentation;
use util::ResultExt as _;
use workspace::Workspace;
use zed_actions::agent::ToggleModelSelector;

use crate::model_search;
use crate::model_selector::{
    AgentLaunchSource, GroupCollapseState, PickerAiChoices, PickerGroup, PickerGroupKey,
    PickerItem, PickerRow, RowAnchor, anchor_row_index, build_picker_rows,
    filter_agent_launch_entries, group_row_index, initial_row_index, open_agent_launch_entry,
    refresh_rows_after_fold, render_agent_launch_row, render_group_header, row_anchor,
};

type OptionCollapseState = Rc<RefCell<GroupCollapseState<acp::SessionConfigValueId>>>;

use crate::ui::{
    description_tooltip, documentation_aside_side, fast_mode_button, thinking_effort_trigger,
};
use crate::{
    CycleFavoriteModels, CycleModeSelector, CycleThinkingEffort, ToggleFastMode,
    ToggleProfileSelector, ToggleThinkingEffortMenu,
};

const PICKER_THRESHOLD: usize = 5;

/// ACP エージェントが返す設定オプションのうち、思考の深さ (reasoning effort) に
/// あたるものを見分ける。
///
/// ACP スレッドには `LanguageModel` が無いのでツールバーのネイティブな思考
/// コントロールは出ず、代わりにこの `ConfigOptionsView` が同じ位置に置かれる。
/// エージェントは `name` を英語で返してくるので、**表示だけ**日本語にする。
/// `id` と値 (`SessionConfigValueId`) はプロトコル上の比較対象なので触らない。
fn is_thought_level_option(option: &acp::SessionConfigOption) -> bool {
    if option.category.as_ref() == Some(&acp::SessionConfigOptionCategory::ThoughtLevel) {
        return true;
    }

    // カテゴリを付けてこないエージェント (Claude Code / Codex の一部バージョン) 向けの
    // 保険。id は安定した機械可読の識別子なので、これで拾う。
    let id = option.config_id.0.to_ascii_lowercase();
    ["effort", "reasoning", "thinking", "thought"]
        .iter()
        .any(|needle| id.contains(needle))
}

/// The display name of a thinking-effort value. It goes through the one place
/// that names the standard levels (`LanguageModelEffortLevel::display_name`), so
/// it always reads the same as for the native providers; a level of the agent's
/// own keeps the agent's name.
fn thought_level_value_name(value_id: &acp::SessionConfigValueId, name: &str) -> String {
    language_model::LanguageModelEffortLevel {
        name: SharedString::from(name.to_string()),
        value: SharedString::from(value_id.0.to_string()),
        is_default: false,
        supports_disabling_thinking: None,
    }
    .display_name()
    .to_string()
}

/// The option's own name. Only the known kind is translated; any other keeps the
/// agent's wording, since translating an agent's own option names would drift
/// from what they mean.
fn config_option_display_name(option: &acp::SessionConfigOption) -> SharedString {
    if is_thought_level_option(option) {
        return i18n::t!("Thinking Effort").into();
    }
    option.name.clone().into()
}

/// The display name of a select option's current value, or `None` when the
/// value is not one of its choices.
fn select_value_name(option: &acp::SessionConfigOption) -> Option<String> {
    let acp::SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    let name = find_option_name(&select.options, &select.current_value)?;
    Some(if is_thought_level_option(option) {
        thought_level_value_name(&select.current_value, &name)
    } else {
        name
    })
}

/// The option's category, counting a thinking-effort option the agent sent
/// without one (see [`is_thought_level_option`]) as `ThoughtLevel`, so that it
/// still gets the toolbar slot and the thinking-effort keybindings.
fn effective_category(
    option: &acp::SessionConfigOption,
) -> Option<acp::SessionConfigOptionCategory> {
    option.category.clone().or_else(|| {
        (matches!(option.kind, acp::SessionConfigKind::Select(_))
            && is_thought_level_option(option))
        .then_some(acp::SessionConfigOptionCategory::ThoughtLevel)
    })
}

fn toolbar_category(option: &acp::SessionConfigOption) -> Option<acp::SessionConfigOptionCategory> {
    use acp::SessionConfigOptionCategory::*;

    let category = effective_category(option)?;
    match (&option.kind, &category) {
        (acp::SessionConfigKind::Select(_), Model | ThoughtLevel | Mode | Speed)
            if count_config_options(option) > 0 =>
        {
            Some(category)
        }
        (acp::SessionConfigKind::Boolean(_), Speed) => Some(category),
        _ => None,
    }
}

fn split_config_options(
    options: Vec<acp::SessionConfigOption>,
    read_only: bool,
) -> (Vec<acp::SessionConfigOption>, Vec<acp::SessionConfigOption>) {
    use acp::SessionConfigOptionCategory::*;

    let mut options: Vec<_> = options
        .into_iter()
        .filter(|option| match &option.kind {
            acp::SessionConfigKind::Select(_) => read_only || count_config_options(option) > 0,
            acp::SessionConfigKind::Boolean(_) => true,
            _ => false,
        })
        .collect();
    if read_only {
        options.reverse();
        return (options, Vec::new());
    }

    // The thinking effort sits right before the model, as the native thinking
    // control sits right before the model selector (`thread_view.rs`).
    let toolbar = [Mode, Speed, ThoughtLevel, Model]
        .iter()
        .filter_map(|category| {
            let index = options
                .iter()
                .position(|option| toolbar_category(option).as_ref() == Some(category))?;
            Some(options.remove(index))
        })
        .collect();
    (toolbar, options)
}

pub struct ConfigOptionsView {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    selectors: Vec<Entity<ConfigOptionSelector>>,
    has_overflow: bool,
    overflow_menu: PopoverMenuHandle<ContextMenu>,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    /// The other AIs (ADR-F94), for the model picker only.
    agent_launchers: Option<AgentLaunchSource>,
    /// Folded groups per option. Kept here because every config update
    /// rebuilds the selectors, and a fold must not spring open with it.
    collapse_states: HashMap<acp::SessionConfigId, OptionCollapseState>,
    _refresh_task: Task<()>,
}

impl ConfigOptionsView {
    pub(crate) fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        agent_launchers: Option<AgentLaunchSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rx = config_options.watch(cx);
        let refresh_task = cx.spawn_in(window, async move |this, cx| {
            if let Some(mut rx) = rx {
                while let Ok(()) = rx.recv().await {
                    this.update_in(cx, |this, window, cx| {
                        this.rebuild_selectors(window, cx);
                    })
                    .log_err();
                }
            }
        });

        let mut this = Self {
            config_options,
            selectors: Vec::new(),
            has_overflow: false,
            overflow_menu: PopoverMenuHandle::default(),
            agent_server,
            fs,
            agent_launchers,
            collapse_states: HashMap::default(),
            _refresh_task: refresh_task,
        };
        (this.selectors, this.has_overflow) = this.build_selectors(window, cx);
        this
    }

    pub fn is_read_only(&self) -> bool {
        self.config_options.is_read_only()
    }

    pub(crate) fn response_controls<'a>(
        &'a self,
        cx: &'a App,
    ) -> impl Iterator<Item = AnyElement> + 'a {
        self.selectors
            .iter()
            .filter(|selector| selector.read(cx).is_response_control)
            .map(|selector| selector.clone().into_any_element())
    }

    pub fn toggle_category_picker(
        &mut self,
        category: acp::SessionConfigOptionCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(config_id) = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| {
                toolbar_category(option).as_ref() == Some(&category)
                    && matches!(&option.kind, acp::SessionConfigKind::Select(_))
            })
            .map(|option| option.config_id)
        else {
            return false;
        };

        let Some(selector) = self.selector_for_config_id(&config_id, cx) else {
            return false;
        };

        selector.update(cx, |selector, cx| selector.toggle_picker(window, cx))
    }

    pub fn toggle_fast_mode(&self, window: &Window, cx: &mut App) {
        let Some(option) = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| {
                option.category == Some(acp::SessionConfigOptionCategory::Speed)
                    && matches!(option.kind, acp::SessionConfigKind::Boolean(_))
            })
        else {
            return;
        };

        toggle_boolean_config_option(
            self.config_options.clone(),
            self.agent_server.clone(),
            option.config_id,
            self.fs.clone(),
            window,
            cx,
        );
    }

    pub fn cycle_category_option(
        &mut self,
        category: acp::SessionConfigOptionCategory,
        favorites_only: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.config_options.is_read_only() {
            return false;
        }
        let Some(config_id) = self
            .config_options
            .config_options()
            .into_iter()
            .filter(|option| {
                effective_category(option).as_ref() == Some(&category)
                    && match &option.kind {
                        acp::SessionConfigKind::Select(_) => count_config_options(option) > 0,
                        acp::SessionConfigKind::Boolean(_) => !favorites_only,
                        _ => false,
                    }
            })
            .min_by_key(|option| toolbar_category(option).is_none())
            .map(|option| option.config_id)
        else {
            return false;
        };

        let Some(next_value) = self.next_value_for_config(&config_id, favorites_only, cx) else {
            return false;
        };
        set_config_option_and_default(
            self.config_options.clone(),
            self.agent_server.clone(),
            config_id,
            next_value,
            self.fs.clone(),
            window,
            cx,
        )
        .detach_and_log_err(cx);

        true
    }

    fn selector_for_config_id(
        &self,
        config_id: &acp::SessionConfigId,
        cx: &App,
    ) -> Option<Entity<ConfigOptionSelector>> {
        self.selectors
            .iter()
            .find(|selector| selector.read(cx).config_id() == config_id)
            .cloned()
    }

    fn next_value_for_config(
        &self,
        config_id: &acp::SessionConfigId,
        favorites_only: bool,
        cx: &mut Context<Self>,
    ) -> Option<acp::SessionConfigOptionValue> {
        let option = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| &option.config_id == config_id)?;

        match &option.kind {
            acp::SessionConfigKind::Select(_) => {
                let mut options = extract_options(&self.config_options, config_id);
                if options.is_empty() {
                    return None;
                }

                if favorites_only {
                    let favorites = self
                        .agent_server
                        .favorite_config_option_value_ids(config_id, cx);
                    options.retain(|option| favorites.contains(&option.value));
                    if options.is_empty() {
                        return None;
                    }
                }

                let current_value = get_current_select_value(&self.config_options, config_id);
                let current_index = current_value
                    .as_ref()
                    .and_then(|current| options.iter().position(|option| &option.value == current))
                    .unwrap_or(usize::MAX);

                let next_index = if current_index == usize::MAX {
                    0
                } else {
                    (current_index + 1) % options.len()
                };

                Some(acp::SessionConfigOptionValue::id(
                    options[next_index].value.clone(),
                ))
            }
            acp::SessionConfigKind::Boolean(boolean) => {
                if favorites_only {
                    None
                } else {
                    Some(acp::SessionConfigOptionValue::boolean(
                        !boolean.current_value,
                    ))
                }
            }
            _ => None,
        }
    }

    fn rebuild_selectors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Config option updates can mutate option values for existing IDs (for example,
        // reasoning levels after a model switch). Rebuild to refresh cached picker entries.
        self.overflow_menu.hide(cx);
        for selector in &self.selectors {
            if let Some(handle) = &selector.read(cx).picker_handle {
                handle.clone().hide(cx);
            }
        }
        (self.selectors, self.has_overflow) = self.build_selectors(window, cx);
        cx.notify();
    }

    fn build_selectors(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Vec<Entity<ConfigOptionSelector>>, bool) {
        let (toolbar, overflow) = split_config_options(
            self.config_options.config_options(),
            self.config_options.is_read_only(),
        );
        let selectors = toolbar
            .into_iter()
            .map(|option| {
                let on_popover_closed: Rc<dyn Fn(&mut Window, &mut App)> = {
                    let view = cx.weak_entity();
                    let config_id = option.config_id.clone();
                    Rc::new(move |window, cx| {
                        let view = view.clone();
                        let config_id = config_id.clone();
                        // The closing picker is being updated right now, and
                        // it may be the one to refresh.
                        window.defer(cx, move |window, cx| {
                            view.update(cx, |view, cx| {
                                view.release_folds_held_while_open(&config_id, window, cx)
                            })
                            .log_err();
                        });
                    })
                };
                // The other AIs go to the picker the model keybindings open,
                // not to every model-ish option. The toolbar holds one option
                // per category, so the model one here is that picker.
                let is_model_picker =
                    toolbar_category(&option) == Some(acp::SessionConfigOptionCategory::Model);
                let grouping = PickerGrouping {
                    collapse: self
                        .collapse_states
                        .entry(option.config_id.clone())
                        .or_default()
                        .clone(),
                    agent_launchers: self.agent_launchers.clone().filter(|_| is_model_picker),
                    on_popover_closed,
                };
                let config_options = self.config_options.clone();
                let agent_server = self.agent_server.clone();
                let fs = self.fs.clone();
                cx.new(|cx| {
                    ConfigOptionSelector::new(
                        config_options,
                        option,
                        agent_server,
                        fs,
                        grouping,
                        window,
                        cx,
                    )
                })
            })
            .collect();
        (selectors, !overflow.is_empty())
    }

    /// The popover of `config_id` closed: the next opening folds by the
    /// favorites as they are now. The picker to refresh is the current one,
    /// which is not the one that closed if a config update rebuilt the
    /// selectors while it was open.
    fn release_folds_held_while_open(
        &mut self,
        config_id: &acp::SessionConfigId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let released = self
            .collapse_states
            .get(config_id)
            .is_some_and(|collapse| collapse.borrow_mut().release_favorites_at_open());
        if !released {
            return;
        }
        if let Some(picker) = self
            .selector_for_config_id(config_id, cx)
            .and_then(|selector| selector.read(cx).picker.clone())
        {
            picker.update(cx, |picker, cx| picker.refresh(window, cx));
        }
    }

    fn build_overflow_menu(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let (_, overflow) =
            split_config_options(self.config_options.config_options(), self.is_read_only());
        if overflow.is_empty() {
            return None;
        }

        let format = self.config_options.description_format();
        Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
            menu = menu.header(i18n::t!("Agent Options"));
            for option in overflow {
                let config_options = self.config_options.clone();
                let agent_server = self.agent_server.clone();
                let fs = self.fs.clone();
                let config_id = option.config_id.clone();
                let option_name = config_option_display_name(&option);

                match &option.kind {
                    acp::SessionConfigKind::Boolean(boolean) => {
                        let entry = ContextMenuEntry::new(option_name)
                            .toggleable(IconPosition::End, boolean.current_value)
                            .handler(move |window, cx| {
                                toggle_boolean_config_option(
                                    config_options.clone(),
                                    agent_server.clone(),
                                    config_id.clone(),
                                    fs.clone(),
                                    window,
                                    cx,
                                );
                            })
                            .when_some(option.description, |entry, description| {
                                entry.documentation_aside(documentation_aside_side(cx), move |_| {
                                    crate::ui::description(&description, format)
                                })
                            });
                        menu = menu.item(entry);
                    }
                    acp::SessionConfigKind::Select(_) => {
                        let label = select_value_name(&option).map_or_else(
                            || option_name.to_string(),
                            |value| format!("{option_name}: {}", truncate_value_name(&value)),
                        );
                        let collapse = self
                            .collapse_states
                            .get(&config_id)
                            .cloned()
                            .unwrap_or_default();
                        menu = menu.submenu(label, move |menu, window, cx| {
                            let Some(option) =
                                config_options.config_options().into_iter().find(|option| {
                                    option.config_id == config_id
                                        && count_config_options(option) > 0
                                })
                            else {
                                return menu;
                            };
                            let grouping = PickerGrouping {
                                collapse: collapse.clone(),
                                agent_launchers: None,
                                on_popover_closed: Rc::new(|_, _| {}),
                            };
                            let picker = build_config_option_picker(
                                config_options.clone(),
                                &option,
                                agent_server.clone(),
                                fs.clone(),
                                grouping,
                                true,
                                window,
                                cx,
                            );
                            cx.subscribe_in(
                                &picker,
                                window,
                                |menu, _, _: &DismissEvent, window, cx| {
                                    menu.select_submenu_parent(&SelectParent, window, cx);
                                },
                            )
                            .detach();
                            let focus_handle = picker.focus_handle(cx);
                            menu.embedded_view(picker).focus_content(focus_handle)
                        });
                    }
                    _ => {}
                }
            }
            menu
        }))
    }

    fn render_overflow_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let view = cx.weak_entity();
        PopoverMenu::new("agent-options-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-options", IconName::Filter)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .aria_label(i18n::t!("Agent Options")),
                Tooltip::text(i18n::t!("Agent Options")),
            )
            .anchor(gpui::Anchor::BottomRight)
            .offset(gpui::point(px(0.), px(-2.)))
            .with_handle(self.overflow_menu.clone())
            .menu(move |window, cx| {
                view.upgrade()?
                    .update(cx, |view, cx| view.build_overflow_menu(window, cx))
            })
    }
}

impl Render for ConfigOptionsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.selectors.is_empty() && !self.has_overflow {
            return div().into_any_element();
        }

        h_flex()
            .min_w_0()
            .flex_wrap()
            .gap_1()
            .when(self.has_overflow, |this| {
                this.child(self.render_overflow_menu(cx))
            })
            .children(
                self.selectors
                    .iter()
                    .filter(|selector| !selector.read(cx).is_response_control)
                    .cloned(),
            )
            .into_any_element()
    }
}

/// What a selector's picker shares with the [`ConfigOptionsView`] that built
/// it, which outlives the selector being rebuilt on every config update.
struct PickerGrouping {
    collapse: OptionCollapseState,
    agent_launchers: Option<AgentLaunchSource>,
    on_popover_closed: Rc<dyn Fn(&mut Window, &mut App)>,
}

struct ConfigOptionSelector {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    config_id: acp::SessionConfigId,
    /// Rendered next to the fast mode control instead of with the other
    /// options. Only an on/off speed: the thinking effort stays next to the
    /// model, and a speed with several choices is a picker like the others.
    is_response_control: bool,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    picker_handle: Option<PopoverMenuHandle<Picker<ConfigOptionPickerDelegate>>>,
    picker: Option<Entity<Picker<ConfigOptionPickerDelegate>>>,
    setting_value: bool,
}

impl ConfigOptionSelector {
    fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        option: acp::SessionConfigOption,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        grouping: PickerGrouping,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let read_only = config_options.is_read_only();
        let is_response_control = !read_only
            && toolbar_category(&option) == Some(acp::SessionConfigOptionCategory::Speed)
            && matches!(option.kind, acp::SessionConfigKind::Boolean(_));
        let (picker_handle, picker) =
            if !read_only && matches!(&option.kind, acp::SessionConfigKind::Select(_)) {
                let picker = build_config_option_picker(
                    config_options.clone(),
                    &option,
                    agent_server.clone(),
                    fs.clone(),
                    grouping,
                    false,
                    window,
                    cx,
                );
                (Some(PopoverMenuHandle::default()), Some(picker))
            } else {
                (None, None)
            };

        Self {
            config_options,
            config_id: option.config_id,
            is_response_control,
            agent_server,
            fs,
            picker_handle,
            picker,
            setting_value: false,
        }
    }

    fn current_option(&self) -> Option<acp::SessionConfigOption> {
        self.config_options
            .config_options()
            .into_iter()
            .find(|opt| opt.config_id == self.config_id)
    }

    fn config_id(&self) -> &acp::SessionConfigId {
        &self.config_id
    }

    fn toggle_picker(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.config_options.is_read_only()
            || !self
                .current_option()
                .is_some_and(|option| count_config_options(&option) > 0)
        {
            return false;
        }

        if let Some(picker_handle) = &self.picker_handle {
            picker_handle.toggle(window, cx);
            true
        } else {
            false
        }
    }
}

impl Render for ConfigOptionSelector {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(option) = self.current_option() else {
            return div().into_any_element();
        };

        let format = self.config_options.description_format();
        if self.config_options.is_read_only() {
            let value = match &option.kind {
                acp::SessionConfigKind::Select(_) => {
                    select_value_name(&option).unwrap_or_else(|| i18n::t!("Unknown").to_string())
                }
                acp::SessionConfigKind::Boolean(boolean) => {
                    format!(
                        "{}: {}",
                        option.name,
                        if boolean.current_value { "On" } else { "Off" }
                    )
                }
                _ => return div().into_any_element(),
            };
            let option_name = config_option_display_name(&option);
            return div()
                .id(ElementId::Name(
                    format!("config-option-{}", option.config_id.0).into(),
                ))
                .px_1()
                .child(Label::new(value).size(LabelSize::Small).color(Color::Muted))
                .map(|this| match option.description {
                    Some(text) => this.tooltip(description_tooltip(text.into(), format)),
                    None => this.tooltip(Tooltip::text(option_name)),
                })
                .into_any_element();
        }

        match &option.kind {
            acp::SessionConfigKind::Select(_) => {
                let (Some(picker), Some(picker_handle)) =
                    (self.picker.clone(), self.picker_handle.clone())
                else {
                    return div().into_any_element();
                };

                let id = ElementId::Name(format!("config-option-{}", option.config_id.0).into());
                let option_name = config_option_display_name(&option);
                let value_name =
                    select_value_name(&option).unwrap_or_else(|| option_name.to_string());
                let aria_label = format!("{option_name}: {value_name}");
                let label = truncate_value_name(&value_name);
                let menu_open = picker_handle.is_deployed();

                let option_category = toolbar_category(&option);
                let is_thought_level = is_thought_level_option(&option);
                let option_description = option.description;

                let tooltip = Tooltip::element(move |_window, cx| {
                    let mut content = v_flex().gap_1().child(Label::new(option_name.clone()));
                    if let Some(desc) = option_description.as_ref() {
                        content = content.child(
                            LabelLike::new()
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .child(crate::ui::description(desc, format)),
                        );
                    }

                    let action_tooltip_container = |label: &str, keybinding: KeyBinding| {
                        h_flex()
                            .pt_1()
                            .gap_2()
                            .justify_between()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(Label::new(label))
                            .child(keybinding)
                    };

                    if let Some(category) = &option_category {
                        match category {
                            acp::SessionConfigOptionCategory::Mode => {
                                content = content
                                    .child(action_tooltip_container(
                                        i18n::t!("Change Mode"),
                                        KeyBinding::for_action(&ToggleProfileSelector, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        i18n::t!("Cycle Through Modes"),
                                        KeyBinding::for_action(&CycleModeSelector, cx),
                                    ));
                            }
                            acp::SessionConfigOptionCategory::Model => {
                                content = content
                                    .child(action_tooltip_container(
                                        i18n::t!("Change Model"),
                                        KeyBinding::for_action(&ToggleModelSelector, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        i18n::t!("Cycle Favorite Models"),
                                        KeyBinding::for_action(&CycleFavoriteModels, cx),
                                    ));
                            }
                            acp::SessionConfigOptionCategory::ThoughtLevel => {
                                content = content
                                    .child(action_tooltip_container(
                                        i18n::t!("Change Thinking Effort"),
                                        KeyBinding::for_action(&ToggleThinkingEffortMenu, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        i18n::t!("Cycle Thinking Effort"),
                                        KeyBinding::for_action(&CycleThinkingEffort, cx),
                                    ));
                            }
                            _ => {}
                        }
                    }
                    content.into_any()
                });

                // 値だけだと何のコントロールか分からないので、思考の深さのときは
                // ネイティブの思考コントロール (`thread_view.rs`) と同じ「思考: 高」の形にする。
                if is_thought_level {
                    let label = i18n::t!("Thinking: {level}", level = label);
                    return PickerPopoverMenu::new(
                        picker,
                        thinking_effort_trigger(id, label, menu_open, true)
                            .aria_label(aria_label)
                            .disabled(self.setting_value),
                        tooltip,
                        gpui::Anchor::BottomRight,
                        cx,
                    )
                    .with_handle(picker_handle)
                    .render(window, cx)
                    .into_any_element();
                }

                let (chevron, color) = if menu_open {
                    (IconName::ChevronUp, Color::Accent)
                } else {
                    (IconName::ChevronDown, Color::Muted)
                };
                let trigger_button = Button::new(id, label)
                    .label_size(LabelSize::Small)
                    .aria_label(aria_label)
                    .color(color)
                    .end_icon(Icon::new(chevron).size(IconSize::XSmall).color(color))
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .disabled(self.setting_value);
                PickerPopoverMenu::new(
                    picker,
                    trigger_button,
                    tooltip,
                    gpui::Anchor::BottomRight,
                    cx,
                )
                .with_handle(picker_handle)
                .render(window, cx)
                .into_any_element()
            }
            acp::SessionConfigKind::Boolean(boolean) => {
                let name = config_option_display_name(&option);
                let (label, tooltip_label) = if boolean.current_value {
                    (
                        i18n::t!("{name}: On", name = name),
                        i18n::t!("Disable {name}", name = name),
                    )
                } else {
                    (
                        i18n::t!("{name}: Off", name = name),
                        i18n::t!("Enable {name}", name = name),
                    )
                };
                let option_description = option.description;

                fast_mode_button(
                    ElementId::Name(format!("config-option-{}", option.config_id.0).into()),
                    boolean.current_value,
                    cx,
                )
                .aria_label(label)
                .disabled(self.setting_value)
                .tooltip(Tooltip::element(move |_window, cx| {
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_between()
                                .child(Label::new(tooltip_label.clone()))
                                .child(KeyBinding::for_action(&ToggleFastMode, cx)),
                        )
                        .when_some(option_description.as_ref(), |this, description| {
                            this.child(
                                LabelLike::new()
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .child(crate::ui::description(description, format)),
                            )
                        })
                        .into_any()
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    toggle_boolean_config_option(
                        this.config_options.clone(),
                        this.agent_server.clone(),
                        this.config_id.clone(),
                        this.fs.clone(),
                        window,
                        cx,
                    );
                }))
                .into_any_element()
            }
            _ => div().into_any_element(),
        }
    }
}

fn truncate_value_name(value_name: &str) -> String {
    let mut graphemes = value_name.graphemes(true);
    let mut truncated = graphemes.by_ref().take(32).collect::<String>();
    if graphemes.next().is_some() {
        truncated.push('…');
    }
    truncated
}

fn build_config_option_picker(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    option: &acp::SessionConfigOption,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    grouping: PickerGrouping,
    embedded: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Picker<ConfigOptionPickerDelegate>> {
    // The model picker ends with the エージェント section, whose rows are
    // found by typing (「claude」), so it needs a query field however few
    // models the agent offers.
    let is_model = option.category.as_ref() == Some(&acp::SessionConfigOptionCategory::Model);
    let searchable = count_config_options(option) >= PICKER_THRESHOLD || is_model;
    cx.new(|cx| {
        let mut delegate = ConfigOptionPickerDelegate::new(
            config_options,
            option.config_id.clone(),
            agent_server,
            fs,
            grouping,
            window,
            cx,
        );
        // Overflow pickers have no toolbar trigger to show the option's description.
        if embedded {
            delegate.option_description = option.description.clone().map(Into::into);
        }
        let picker = if searchable {
            Picker::list(delegate, window, cx)
        } else {
            Picker::nonsearchable_list(delegate, window, cx)
        }
        .show_scrollbar(true)
        .initial_width(rems(20.));
        if embedded {
            picker.embedded().reopenable(false, cx)
        } else {
            picker
        }
    })
}

#[derive(Clone, Debug, PartialEq)]
struct ConfigOptionValue {
    value: acp::SessionConfigValueId,
    name: String,
    description: Option<String>,
    group: Option<String>,
}

impl PickerItem for ConfigOptionValue {
    type Id = acp::SessionConfigValueId;

    fn item_id(&self) -> &acp::SessionConfigValueId {
        &self.value
    }
}

type ConfigOptionPickerEntry = PickerRow<ConfigOptionValue>;

struct ConfigOptionPickerDelegate {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    config_id: acp::SessionConfigId,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    filtered_entries: Vec<ConfigOptionPickerEntry>,
    all_options: Vec<ConfigOptionValue>,
    /// The last search's results. Folding a group rebuilds the rows from these
    /// on the spot, because `confirm` cannot call `Picker::refresh`.
    filtered_options: Vec<ConfigOptionValue>,
    filtered_agents: Option<PickerAiChoices>,
    agent_launchers: Option<AgentLaunchSource>,
    collapse: OptionCollapseState,
    /// Keeps the selection where it was when the list is updated for a fold
    /// or a star.
    reselect_row: Option<RowAnchor<acp::SessionConfigValueId>>,
    option_description: Option<SharedString>,
    selected_index: usize,
    selected_description: Option<(usize, SharedString)>,
    favorites: HashSet<acp::SessionConfigValueId>,
    _settings_subscription: Subscription,
    _dismiss_subscription: Subscription,
}

impl ConfigOptionPickerDelegate {
    fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        config_id: acp::SessionConfigId,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        grouping: PickerGrouping,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Self {
        let favorites = agent_server.favorite_config_option_value_ids(&config_id, cx);

        let all_options = extract_options(&config_options, &config_id);
        let PickerGrouping {
            collapse,
            agent_launchers,
            on_popover_closed,
        } = grouping;
        // A picker opens with an empty query, whatever the one this replaces
        // was showing.
        collapse.borrow_mut().set_query("");
        let filtered_agents = agent_launchers
            .as_ref()
            .and_then(|agent_launchers| (agent_launchers.choices)(cx));

        let agent_server_for_subscription = agent_server.clone();
        let config_id_for_subscription = config_id.clone();
        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |picker, window, cx| {
                let new_favorites = agent_server_for_subscription
                    .favorite_config_option_value_ids(&config_id_for_subscription, cx);
                if new_favorites != picker.delegate.favorites {
                    if picker.focus_handle(cx).contains_focused(window, cx) {
                        let delegate = &mut picker.delegate;
                        delegate
                            .collapse
                            .borrow_mut()
                            .hold_favorites_at_open(&delegate.favorites);
                        delegate.reselect_row =
                            row_anchor(&delegate.filtered_entries, delegate.selected_index);
                    }
                    picker.delegate.favorites = new_favorites;
                    picker.refresh(window, cx);
                }
            });

        // Every way the popover closes emits this on the picker.
        let picker = cx.entity();
        let dismiss_subscription = cx.subscribe_in(
            &picker,
            window,
            move |_, _, _: &DismissEvent, window, cx| on_popover_closed(window, cx),
        );

        cx.notify();

        let mut this = Self {
            config_options,
            config_id,
            agent_server,
            fs,
            filtered_entries: Vec::new(),
            filtered_options: all_options.clone(),
            all_options,
            filtered_agents,
            agent_launchers,
            collapse,
            reselect_row: None,
            option_description: None,
            selected_index: 0,
            selected_description: None,
            favorites,
            _settings_subscription: settings_subscription,
            _dismiss_subscription: dismiss_subscription,
        };
        this.rebuild_entries();
        this.selected_index =
            initial_row_index(&this.filtered_entries, this.current_value().as_ref());
        this
    }

    fn current_value(&self) -> Option<acp::SessionConfigValueId> {
        get_current_select_value(&self.config_options, &self.config_id)
    }

    fn rebuild_entries(&mut self) {
        let current_value = self.current_value();
        self.filtered_entries = options_to_picker_entries(
            &self.filtered_options,
            &self.favorites,
            current_value.as_ref(),
            self.filtered_agents.clone(),
            &self.collapse.borrow(),
        );
    }

    fn toggle_group(
        &mut self,
        key: PickerGroupKey,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.collapse
            .borrow_mut()
            .set_expanded(key.clone(), !expanded);
        self.rebuild_entries();
        if let Some(index) = group_row_index(&self.filtered_entries, &key) {
            self.selected_index = index;
        }
        self.selected_description = None;
        self.reselect_row = Some(RowAnchor::Group(key));
        refresh_rows_after_fold(window, cx);
        cx.notify();
    }
}

impl PickerDelegate for ConfigOptionPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "config options"
    }

    fn match_count(&self) -> usize {
        self.filtered_entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix.min(self.filtered_entries.len().saturating_sub(1));
        cx.notify();
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        match self.filtered_entries.get(ix) {
            Some(PickerRow::Item { item: option, .. }) => {
                extract_options(&self.config_options, &self.config_id)
                    .iter()
                    .any(|current| current.value == option.value)
            }
            Some(PickerRow::Group { .. } | PickerRow::Agent(_)) => true,
            Some(PickerRow::Label(_)) | None => false,
        }
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        i18n::t!("Select an option…").into()
    }

    fn render_header(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let description = self.option_description.clone()?;
        let format = self.config_options.description_format();
        Some(
            div()
                .id("config-option-description")
                .debug_selector(|| "config-option-description".into())
                .px_2()
                .py_1()
                .tooltip(description_tooltip(description.clone(), format))
                .child(
                    LabelLike::new()
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .line_clamp(3)
                        .child(crate::ui::description(description, format)),
                )
                .into_any_element(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_string();
        let all_options = self.all_options.clone();
        let agents = self
            .agent_launchers
            .as_ref()
            .and_then(|agent_launchers| (agent_launchers.choices)(cx));
        let executor = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let filtered_options = if query.is_empty() {
                all_options
            } else {
                fuzzy_search_options(all_options, &query, executor.clone()).await
            };
            let filtered_agents = filter_agent_launch_entries(agents, &query, executor).await;

            this.update_in(cx, |this, window, cx| {
                let delegate = &mut this.delegate;
                delegate.collapse.borrow_mut().set_query(&query);
                delegate.filtered_options = filtered_options;
                delegate.filtered_agents = filtered_agents;
                delegate.rebuild_entries();
                let current_value = delegate.current_value();
                let new_index = delegate
                    .reselect_row
                    .take()
                    .and_then(|anchor| anchor_row_index(&delegate.filtered_entries, &anchor))
                    .unwrap_or_else(|| {
                        initial_row_index(&delegate.filtered_entries, current_value.as_ref())
                    });

                this.set_selected_index(new_index, Some(picker::Direction::Down), true, window, cx);
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        match self.filtered_entries.get(self.selected_index) {
            Some(PickerRow::Item { item: option, .. }) => {
                // A deployed picker may outlive the option kind or choices that created it.
                if !extract_options(&self.config_options, &self.config_id)
                    .iter()
                    .any(|current| current.value == option.value)
                {
                    return;
                }

                set_config_option_and_default(
                    self.config_options.clone(),
                    self.agent_server.clone(),
                    self.config_id.clone(),
                    acp::SessionConfigOptionValue::id(option.value.clone()),
                    self.fs.clone(),
                    window,
                    cx,
                )
                .detach_and_log_err(cx);

                cx.emit(DismissEvent);
            }
            Some(PickerRow::Group { key, expanded, .. }) => {
                let key = key.clone();
                let expanded = *expanded;
                self.toggle_group(key, expanded, window, cx);
            }
            Some(PickerRow::Agent(entry)) => {
                open_agent_launch_entry(self.agent_launchers.as_ref(), entry, window, cx);
                cx.emit(DismissEvent);
            }
            Some(PickerRow::Label(_)) | None => {}
        }
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.defer_in(window, |picker, window, cx| {
            picker.set_query("", window, cx);
        });
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        match self.filtered_entries.get(ix)? {
            PickerRow::Label(title) => Some(
                div()
                    .when(ix > 0, |this| this.mt_1())
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(cx.theme().colors().text_muted)
                            .child(title.clone()),
                    )
                    .into_any_element(),
            ),
            PickerRow::Group { .. } => render_group_header(&self.filtered_entries, ix, selected),
            PickerRow::Agent(entry) => Some(render_agent_launch_row(ix, entry, selected)),
            PickerRow::Item {
                item: option,
                is_favorite,
            } => {
                let current_value = self.current_value();
                let is_selected = current_value.as_ref() == Some(&option.value);

                let is_favorite = *is_favorite;

                let option_name = option.name.clone();
                let description = option.description.clone();

                Some(
                    div()
                        .id(("config-option-picker-item", ix))
                        .when_some(description, |this, desc| {
                            let desc: SharedString = desc.into();
                            this.on_hover(cx.listener(move |menu, hovered, _, cx| {
                                if *hovered {
                                    menu.delegate.selected_description = Some((ix, desc.clone()));
                                } else if matches!(menu.delegate.selected_description, Some((id, _)) if id == ix)
                                {
                                    menu.delegate.selected_description = None;
                                }
                                cx.notify();
                            }))
                        })
                        .child(
                            ListItem::new(ix)
                                .inset(true)
                                .spacing(ListItemSpacing::Sparse)
                                .toggle_state(selected)
                                .child(h_flex().w_full().child(Label::new(option_name).truncate()))
                                .end_slot(div().pr_2().when(is_selected, |this| {
                                    this.child(Icon::new(IconName::Check).color(Color::Accent))
                                }))
                                .end_slot_on_hover(div().pr_1p5().child({
                                    let (icon, color, tooltip) = if is_favorite {
                                        (IconName::StarFilled, Color::Accent, i18n::t!("Unfavorite"))
                                    } else {
                                        (IconName::Star, Color::Default, i18n::t!("Favorite"))
                                    };

                                    let config_id = self.config_id.clone();
                                    let value_id = option.value.clone();
                                    let agent_server = self.agent_server.clone();
                                    let fs = self.fs.clone();
                                    let config_options = self.config_options.clone();

                                    IconButton::new(("toggle-favorite-config-option", ix), icon)
                                        .layer(ElevationIndex::ElevatedSurface)
                                        .icon_color(color)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::text(tooltip))
                                        .on_click(move |_, _, cx| {
                                            if !extract_options(&config_options, &config_id)
                                                .iter()
                                                .any(|current| current.value == value_id)
                                            {
                                                return;
                                            }

                                            agent_server.toggle_favorite_config_option_value(
                                                config_id.clone(),
                                                value_id.clone(),
                                                !is_favorite,
                                                fs.clone(),
                                                cx,
                                            );
                                        })
                                })),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    fn documentation_aside(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ui::DocumentationAside> {
        self.selected_description.as_ref().map(|(_, description)| {
            let description = description.clone();
            let format = self.config_options.description_format();

            let side = documentation_aside_side(cx);

            ui::DocumentationAside::new(
                side,
                Rc::new(move |_| crate::ui::description(description.clone(), format)),
            )
        })
    }

    fn documentation_aside_index(&self) -> Option<usize> {
        self.selected_description.as_ref().map(|(ix, _)| *ix)
    }
}

fn extract_options(
    config_options: &Rc<dyn AgentSessionConfigOptions>,
    config_id: &acp::SessionConfigId,
) -> Vec<ConfigOptionValue> {
    let Some(option) = config_options
        .config_options()
        .into_iter()
        .find(|opt| &opt.config_id == config_id)
    else {
        return Vec::new();
    };

    // メニューの項目名はトリガーボタンの表示と揃える必要がある
    // (思考の深さだけ日本語のレベル名になる)。
    let is_thought_level = is_thought_level_option(&option);
    let value_name = |value: &acp::SessionConfigValueId, name: &str| {
        if is_thought_level {
            thought_level_value_name(value, name)
        } else {
            name.to_string()
        }
    };

    match &option.kind {
        acp::SessionConfigKind::Select(select) => match &select.options {
            acp::SessionConfigSelectOptions::Ungrouped(options) => options
                .iter()
                .map(|opt| ConfigOptionValue {
                    name: value_name(&opt.value, &opt.name),
                    value: opt.value.clone(),
                    description: opt.description.clone(),
                    group: None,
                })
                .collect(),
            acp::SessionConfigSelectOptions::Grouped(groups) => groups
                .iter()
                .flat_map(|group| {
                    group.options.iter().map(|opt| ConfigOptionValue {
                        name: value_name(&opt.value, &opt.name),
                        value: opt.value.clone(),
                        description: opt.description.clone(),
                        group: Some(group.name.clone()),
                    })
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn get_current_select_value(
    config_options: &Rc<dyn AgentSessionConfigOptions>,
    config_id: &acp::SessionConfigId,
) -> Option<acp::SessionConfigValueId> {
    config_options
        .config_options()
        .into_iter()
        .find(|opt| &opt.config_id == config_id)
        .and_then(|opt| match &opt.kind {
            acp::SessionConfigKind::Select(select) => Some(select.current_value.clone()),
            _ => None,
        })
}

fn set_config_option_and_default(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    agent_server: Rc<dyn AgentServer>,
    config_id: acp::SessionConfigId,
    value: acp::SessionConfigOptionValue,
    fs: Arc<dyn Fs>,
    window: &Window,
    cx: &mut App,
) -> Task<anyhow::Result<()>> {
    if config_options.is_read_only() {
        return Task::ready(Err(anyhow::anyhow!("Session configuration is read-only")));
    }
    let workspace = Workspace::for_window(window, cx).map(|workspace| workspace.downgrade());
    let response = config_options.set_config_option(config_id.clone(), value, cx);
    cx.spawn(async move |cx| {
        let options = match response.await {
            Ok(options) => options,
            Err(error) => {
                if let Some(workspace) = workspace.and_then(|workspace| workspace.upgrade()) {
                    workspace.update(cx, |workspace, cx| {
                        workspace.show_error(
                            anyhow::anyhow!(i18n::t!(
                                "Could not change agent option: {error}",
                                error = format!("{error:#}")
                            )),
                            cx,
                        );
                    });
                }
                return Err(error);
            }
        };
        // Saving the request would make rejected or normalized choices future defaults.
        if let Some(value) = options
            .iter()
            .find(|option| option.config_id == config_id)
            .and_then(setting_value_for_config_option)
        {
            cx.update(|cx| {
                agent_server.set_default_config_option(config_id.0.as_ref(), Some(value), fs, cx);
            });
        }
        Ok(())
    })
}

fn toggle_boolean_config_option(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    agent_server: Rc<dyn AgentServer>,
    config_id: acp::SessionConfigId,
    fs: Arc<dyn Fs>,
    window: &Window,
    cx: &mut App,
) {
    if config_options.is_read_only() {
        return;
    }
    let Some(acp::SessionConfigKind::Boolean(boolean)) = config_options
        .config_options()
        .into_iter()
        .find(|option| option.config_id == config_id)
        .map(|option| option.kind)
    else {
        return;
    };
    set_config_option_and_default(
        config_options,
        agent_server,
        config_id,
        acp::SessionConfigOptionValue::boolean(!boolean.current_value),
        fs,
        window,
        cx,
    )
    .detach_and_log_err(cx);
}

fn setting_value_for_config_option(
    option: &acp::SessionConfigOption,
) -> Option<AgentConfigOptionValue> {
    match &option.kind {
        acp::SessionConfigKind::Select(select)
            if find_option_name(&select.options, &select.current_value).is_some() =>
        {
            Some(AgentConfigOptionValue::ValueId(
                select.current_value.0.to_string(),
            ))
        }
        acp::SessionConfigKind::Boolean(boolean) => {
            Some(AgentConfigOptionValue::Boolean(boolean.current_value))
        }
        _ => None,
    }
}

fn options_to_picker_entries(
    options: &[ConfigOptionValue],
    favorites: &HashSet<acp::SessionConfigValueId>,
    current_value: Option<&acp::SessionConfigValueId>,
    agents: Option<PickerAiChoices>,
    collapse: &GroupCollapseState<acp::SessionConfigValueId>,
) -> Vec<ConfigOptionPickerEntry> {
    let mut groups: Vec<PickerGroup<ConfigOptionValue>> = Vec::new();
    for option in options {
        let name = option.group.clone().map(SharedString::from);
        match groups.last_mut() {
            Some(group) if group.name == name => group.items.push(option.clone()),
            _ => groups.push(PickerGroup {
                name,
                items: vec![option.clone()],
            }),
        }
    }
    build_picker_rows(
        groups,
        favorites,
        current_value,
        agents,
        collapse,
        i18n::t!("All Options"),
    )
}

async fn fuzzy_search_options(
    options: Vec<ConfigOptionValue>,
    query: &str,
    executor: BackgroundExecutor,
) -> Vec<ConfigOptionValue> {
    let groups = options
        .iter()
        .map(|option| option.group.clone())
        .collect::<Vec<_>>();
    let mut matches = model_search::search(options, query, executor, |index, option| {
        (
            StringMatchCandidate::new(index, option.name.clone()),
            StringMatchCandidate::new(
                index,
                format!(
                    "{} {} {} {}",
                    option.name,
                    option.group.as_deref().unwrap_or_default(),
                    option.description.as_deref().unwrap_or_default(),
                    option.value.0,
                ),
            ),
        )
    })
    .await;

    // Matches stay in the agent's group order (best first within a group), so
    // that each group gets one heading to fold.
    matches.sort_by_key(|option| groups.iter().position(|group| *group == option.group));
    matches
}

fn find_option_name(
    options: &acp::SessionConfigSelectOptions,
    value_id: &acp::SessionConfigValueId,
) -> Option<String> {
    match options {
        acp::SessionConfigSelectOptions::Ungrouped(opts) => opts
            .iter()
            .find(|o| &o.value == value_id)
            .map(|o| o.name.clone()),
        acp::SessionConfigSelectOptions::Grouped(groups) => groups.iter().find_map(|group| {
            group
                .options
                .iter()
                .find(|o| &o.value == value_id)
                .map(|o| o.name.clone())
        }),
        _ => None,
    }
}

fn count_config_options(option: &acp::SessionConfigOption) -> usize {
    match &option.kind {
        acp::SessionConfigKind::Select(select) => match &select.options {
            acp::SessionConfigSelectOptions::Ungrouped(options) => options.len(),
            acp::SessionConfigSelectOptions::Grouped(groups) => {
                groups.iter().map(|g| g.options.len()).sum()
            }
            _ => 0,
        },
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_choices::{
        AiChoiceInputs, AiChoiceTarget, ExternalAgentInput, ThreadRunner, build_ai_choice_sections,
    };
    use acp_thread::AgentConnection;
    use fs::FakeFs;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use parking_lot::Mutex;
    use project::{AgentId, Project};
    use std::{any::Any, cell::Cell};

    #[test]
    fn composer_uses_the_first_matching_option_for_each_toolbar_control() {
        use acp::SessionConfigOptionCategory::*;

        let select = |id, category| {
            acp::SessionConfigOption::select(
                id,
                id,
                "value",
                vec![acp::SessionConfigSelectOption::new("value", "Value")],
            )
            .category(category)
        };
        let (toolbar, overflow) = split_config_options(
            vec![
                select("model", Model),
                acp::SessionConfigOption::boolean("extra-mode", "Extra Mode", true).category(Mode),
                select("effort", ThoughtLevel),
                select("another-model", Model),
                select("speed-select", Speed),
                acp::SessionConfigOption::boolean("fast-mode", "Fast Mode", true).category(Speed),
                acp::SessionConfigOption::boolean("tools", "Tools", true),
                acp::SessionConfigOption::select(
                    "empty-mode",
                    "Empty",
                    "none",
                    Vec::<acp::SessionConfigSelectOption>::new(),
                )
                .category(Mode),
                select("mode", Mode),
            ],
            false,
        );
        let ids = |options: Vec<acp::SessionConfigOption>| {
            options
                .into_iter()
                .map(|option| option.config_id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(toolbar), ["mode", "speed-select", "effort", "model"]);
        assert_eq!(
            ids(overflow),
            ["extra-mode", "another-model", "fast-mode", "tools"]
        );
    }

    #[gpui::test]
    fn response_controls_render_separately_from_other_options(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let config_options = Rc::new(TestSessionConfigOptions::new(Vec::new()));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (composer, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            move |window, cx| {
                let options = cx.new(|cx| {
                    ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
                });
                cx.observe(&options, |_, _, cx| cx.notify()).detach();
                TestConfigComposer { options }
            }
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-FastForwardOff").is_none());

        config_options.replace_options(vec![
            acp::SessionConfigOption::boolean("fast", "Fast Mode", false)
                .category(acp::SessionConfigOptionCategory::Speed),
            acp::SessionConfigOption::select(
                "effort",
                "Effort",
                "medium",
                vec![
                    acp::SessionConfigSelectOption::new("medium", "Medium"),
                    acp::SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::ThoughtLevel),
            acp::SessionConfigOption::boolean("tools", "Tools", false),
        ]);
        cx.run_until_parked();

        let response = cx
            .debug_bounds("ICON-FastForwardOff")
            .expect("fast mode control");
        let overflow = cx
            .debug_bounds("ICON-Filter")
            .expect("Agent Options button");
        assert!(response.right() < overflow.left());
        cx.simulate_click(response.center(), Modifiers::default());
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[("fast".into(), acp::SessionConfigOptionValue::boolean(true))]
        );

        let options = composer.read_with(cx, |composer, _| composer.options.clone());
        let effort_picker_deployed = options.update_in(cx, |options, window, cx| {
            options.toggle_category_picker(
                acp::SessionConfigOptionCategory::ThoughtLevel,
                window,
                cx,
            );
            options
                .selector_for_config_id(&"effort".into(), cx)
                .and_then(|selector| selector.read(cx).picker_handle.clone())
                .is_some_and(|handle| handle.is_deployed())
        });
        assert!(effort_picker_deployed);
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();

        config_options.replace_options(vec![
            acp::SessionConfigOption::select(
                "speed",
                "Response Speed",
                "standard",
                vec![
                    acp::SessionConfigSelectOption::new("standard", "Standard"),
                    acp::SessionConfigSelectOption::new("quick", "Quick"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::Speed),
        ]);
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        let speed = cx.debug_bounds("model-controls").expect("speed selector");
        cx.simulate_click(speed.center(), Modifiers::default());
        draw_menu_frames(cx);
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(
            config_options.set_values.borrow().last(),
            Some(&("speed".into(), acp::SessionConfigOptionValue::id("quick"))),
        );
    }

    #[gpui::test]
    fn overflow_options_stay_editable_after_a_config_update(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let fast_mode = acp::SessionConfigOption::boolean("fast-mode", "Fast Mode", false)
            .category(acp::SessionConfigOptionCategory::Speed);
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![fast_mode.clone()]));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            let agent_server = agent_server.clone();
            move |window, cx| {
                ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
            }
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        assert!(cx.debug_bounds("ICON-FastForwardOff").is_none());
        let initial_config_owners = Rc::strong_count(&config_options);

        config_options.replace_options(vec![
            fast_mode.clone(),
            acp::SessionConfigOption::boolean("web-search", "Web Search", false),
            acp::SessionConfigOption::select(
                "scope",
                "Scope",
                "choice-0",
                (0..PICKER_THRESHOLD)
                    .map(|index| {
                        acp::SessionConfigSelectOption::new(
                            format!("choice-{index}"),
                            format!("Choice {index}"),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
            .description("| Scope |\n| --- |\n| Folders the agent can see |"),
        ]);
        cx.run_until_parked();

        let overflow = cx
            .debug_bounds("ICON-Filter")
            .expect("Agent Options button");
        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        let boolean = cx
            .debug_bounds("MENU_ITEM-Web Search")
            .expect("overflow boolean row");
        cx.simulate_click(boolean.center(), Modifiers::default());
        cx.run_until_parked();

        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| view.read(cx).overflow_menu.is_focused(window, cx)));
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        draw_menu_frames(cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("config-option-description").is_some());
        assert!(
            cx.debug_bounds("markdown_table").is_some(),
            "option description renders as Markdown"
        );
        cx.simulate_input("Choice 4");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();

        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[
                (
                    "web-search".into(),
                    acp::SessionConfigOptionValue::boolean(true)
                ),
                (
                    "scope".into(),
                    acp::SessionConfigOptionValue::id("choice-4")
                ),
            ]
        );
        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[
                (
                    "web-search".into(),
                    Some(AgentConfigOptionValue::Boolean(true))
                ),
                (
                    "scope".into(),
                    Some(AgentConfigOptionValue::ValueId("choice-4".into()))
                ),
            ]
        );

        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| view.read(cx).overflow_menu.is_focused(window, cx)));
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| {
            let menu = &view.read(cx).overflow_menu;
            menu.is_deployed() && !menu.is_focused(window, cx) && window.focused(cx).is_some()
        }));
        config_options.replace_options(vec![fast_mode]);
        cx.run_until_parked();
        draw_menu_frames(cx);
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        assert_eq!(
            Rc::strong_count(&config_options),
            initial_config_owners,
            "removing options must also release the open overflow menu and its picker"
        );
    }

    fn option_names(options: Vec<ConfigOptionValue>) -> Vec<String> {
        options.into_iter().map(|option| option.name).collect()
    }

    #[gpui::test]
    async fn config_option_search_matches_all_searchable_fields(executor: BackgroundExecutor) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("openai/gpt-5.6-sol"),
                name: "GPT-5.6 Sol".to_string(),
                description: Some("Flagship reasoning model".to_string()),
                group: Some("OpenAI".to_string()),
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("anthropic/claude-sonnet-4"),
                name: "Claude Sonnet 4".to_string(),
                description: None,
                group: Some("Anthropic".to_string()),
            },
        ];

        for query in [
            "GPT 5.6",
            "GPT-5.6",
            "gpt5.6 sol",
            "openai",
            "openai/gpt-5.6-sol",
            "flagship",
            "openai reasoning",
        ] {
            assert_eq!(
                option_names(fuzzy_search_options(options.clone(), query, executor.clone()).await),
                ["GPT-5.6 Sol"],
                "query {query:?} should match the GPT model",
            );
        }
    }

    #[gpui::test]
    async fn config_option_search_ranks_names_before_metadata(executor: BackgroundExecutor) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("reasoner"),
                name: "Reasoner".to_string(),
                description: Some("High reasoning effort".to_string()),
                group: None,
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("xhigh"),
                name: "Extra High".to_string(),
                description: None,
                group: None,
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("high"),
                name: "High".to_string(),
                description: Some(
                    "High effort with advanced reasoning for complex tasks.".to_string(),
                ),
                group: None,
            },
        ];

        assert_eq!(
            option_names(fuzzy_search_options(options, "high", executor).await),
            ["High", "Extra High", "Reasoner"],
        );
    }

    #[gpui::test]
    async fn config_option_search_preserves_name_order_with_different_metadata(
        executor: BackgroundExecutor,
    ) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("model-a"),
                name: "Model A".to_string(),
                description: Some("Advanced reasoning for complex tasks".to_string()),
                group: Some("Provider A".to_string()),
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("b"),
                name: "Model B".to_string(),
                description: None,
                group: None,
            },
        ];

        assert_eq!(
            option_names(fuzzy_search_options(options, "model", executor).await),
            ["Model A", "Model B"],
        );
    }

    #[gpui::test]
    async fn config_option_search_returns_more_than_one_hundred_matches(
        executor: BackgroundExecutor,
    ) {
        let options = (0..101)
            .map(|index| ConfigOptionValue {
                value: acp::SessionConfigValueId::new(format!("model-{index}")),
                name: format!("Model {index}"),
                description: None,
                group: None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            fuzzy_search_options(options, "model", executor).await.len(),
            101
        );
    }

    #[gpui::test]
    fn config_defaults_wait_for_authoritative_response(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for boolean in [false, true] {
            let agent_server = Rc::new(TestAgentServer::default());
            let offered = if boolean {
                acp::SessionConfigOption::boolean("config", "Config", false)
            } else {
                acp::SessionConfigOption::select(
                    "config",
                    "Config",
                    "auto",
                    vec![
                        acp::SessionConfigSelectOption::new("auto", "Auto"),
                        acp::SessionConfigSelectOption::new("manual", "Manual"),
                    ],
                )
            }
            .category(acp::SessionConfigOptionCategory::ModelConfig);
            let config_options = Rc::new(TestSessionConfigOptions::new(vec![offered.clone()]));
            let _updates = config_options.updates.borrow().receiver();
            let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
            let view = cx.update(|window, cx| {
                cx.new(|cx| {
                    ConfigOptionsView::new(
                        config_options.clone(),
                        agent_server.clone(),
                        fs,
                        None,
                        window,
                        cx,
                    )
                })
            });
            let rejected = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            assert!(
                agent_server.saved_defaults.lock().is_empty(),
                "do not persist before acceptance"
            );
            rejected
                .send(Err(anyhow::anyhow!("rejected")))
                .expect("config response");
            cx.run_until_parked();
            assert!(
                agent_server.saved_defaults.lock().is_empty(),
                "rejection preserves preferences"
            );

            let accepted = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            config_options.replace_options(vec![offered.clone()]);
            accepted
                .send(Ok(vec![offered]))
                .expect("authoritative response");
            cx.run_until_parked();
            let expected = if boolean {
                AgentConfigOptionValue::Boolean(false)
            } else {
                AgentConfigOptionValue::ValueId("auto".into())
            };
            assert_eq!(
                agent_server.saved_defaults.lock().as_slice(),
                &[("config".into(), Some(expected))]
            );

            let removed = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            config_options.replace_options(Vec::new());
            removed.send(Ok(Vec::new())).expect("option removed");
            cx.run_until_parked();
            assert_eq!(
                agent_server.saved_defaults.lock().len(),
                1,
                "do not save an absent option"
            );
        }
    }

    #[gpui::test]
    fn cycling_preferred_config_option_saves_selected_value_as_default(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("extra_mode", "Extra Mode", false)
                .category(acp::SessionConfigOptionCategory::Mode),
            acp::SessionConfigOption::select(
                "mode",
                "Mode",
                "auto",
                vec![
                    acp::SessionConfigSelectOption::new("auto", "Auto"),
                    acp::SessionConfigSelectOption::new("manual", "Manual"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::Mode),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs,
                    None,
                    window,
                    cx,
                )
            });

            assert!(view.update(cx, |view, cx| {
                view.cycle_category_option(
                    acp::SessionConfigOptionCategory::Mode,
                    false,
                    window,
                    cx,
                )
            }));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "mode".to_string(),
                Some(AgentConfigOptionValue::ValueId("manual".to_string()))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "mode".to_string(),
                acp::SessionConfigOptionValue::id("manual")
            )]
        );
    }

    #[gpui::test]
    fn cycling_category_falls_back_to_boolean_if_it_has_no_selector(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("web_search", "Web Search", false)
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs,
                    None,
                    window,
                    cx,
                )
            });

            assert!(view.update(cx, |view, cx| {
                view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ThoughtLevel,
                    false,
                    window,
                    cx,
                )
            }));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "web_search".to_string(),
                Some(AgentConfigOptionValue::Boolean(true))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "web_search".to_string(),
                acp::SessionConfigOptionValue::boolean(true)
            )]
        );
    }

    #[gpui::test]
    fn toggling_fast_mode_uses_the_boolean_speed_option(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::select(
                "speed",
                "Speed",
                "standard",
                vec![acp::SessionConfigSelectOption::new("standard", "Standard")],
            )
            .category(acp::SessionConfigOptionCategory::Speed),
            acp::SessionConfigOption::boolean("web_search", "Web Search", false)
                .category(acp::SessionConfigOptionCategory::ModelConfig),
            acp::SessionConfigOption::boolean("fast_mode", "Fast Mode", false)
                .category(acp::SessionConfigOptionCategory::Speed),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs,
                    None,
                    window,
                    cx,
                )
            });
            view.update(cx, |view, cx| view.toggle_fast_mode(window, cx));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "fast_mode".to_string(),
                Some(AgentConfigOptionValue::Boolean(true))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "fast_mode".to_string(),
                acp::SessionConfigOptionValue::boolean(true)
            )]
        );
    }

    #[gpui::test]
    fn toggling_category_picker_without_select_config_option_is_unhandled(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("web_search", "Web Search", false)
                .category(acp::SessionConfigOptionCategory::Model),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update({
            move |window, cx| {
                let config_options: Rc<dyn AgentSessionConfigOptions> = config_options;
                let agent_server: Rc<dyn AgentServer> = agent_server;
                cx.new(|cx| {
                    ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
                })
            }
        });

        let handled = cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.toggle_category_picker(acp::SessionConfigOptionCategory::Model, window, cx)
            })
        });

        assert!(!handled);
    }

    /// ACP スレッド (Claude Code / Codex) の思考の深さは `LanguageModel` ではなく
    /// エージェントの config option として来る。ツールバーの表示だけ日本語に
    /// なることを固定する (値 / id は原文のまま)。
    #[test]
    fn thought_level_config_option_is_labelled_in_japanese() {
        let option = acp::SessionConfigOption::select(
            "reasoning_effort",
            "Reasoning Effort",
            "high",
            vec![
                acp::SessionConfigSelectOption::new("low", "Low"),
                acp::SessionConfigSelectOption::new("medium", "Medium"),
                acp::SessionConfigSelectOption::new("high", "High"),
                acp::SessionConfigSelectOption::new("turbo", "Turbo"),
            ],
        );
        let config_id = option.config_id.clone();

        assert!(is_thought_level_option(&option));
        assert_eq!(config_option_display_name(&option), "Thinking Effort");

        let config_options: Rc<dyn AgentSessionConfigOptions> =
            Rc::new(TestSessionConfigOptions::new(vec![option]));
        let names = extract_options(&config_options, &config_id)
            .into_iter()
            .map(|option| option.name)
            .collect::<Vec<_>>();

        // 標準の値は日本語、エージェント独自の値は原文のまま。
        assert_eq!(names, vec!["Low", "Medium", "High", "Turbo"]);

        let _japanese = i18n::test_support::LocaleOverride::new(Some(
            i18n_catalog::test_support::bundled_catalog("ja"),
        ));
        let names = extract_options(&config_options, &config_id)
            .into_iter()
            .map(|option| option.name)
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["低", "中", "高", "Turbo"]);
    }

    #[test]
    fn other_config_options_keep_the_agents_own_names() {
        let option = acp::SessionConfigOption::select(
            "model",
            "Model",
            "small",
            vec![
                acp::SessionConfigSelectOption::new("small", "Small"),
                acp::SessionConfigSelectOption::new("large", "Large"),
            ],
        )
        .category(acp::SessionConfigOptionCategory::Model);
        let config_id = option.config_id.clone();

        assert!(!is_thought_level_option(&option));
        assert_eq!(config_option_display_name(&option), "Model");

        let config_options: Rc<dyn AgentSessionConfigOptions> =
            Rc::new(TestSessionConfigOptions::new(vec![option]));
        let names = extract_options(&config_options, &config_id)
            .into_iter()
            .map(|option| option.name)
            .collect::<Vec<_>>();

        assert_eq!(names, vec!["Small", "Large"]);
    }

    fn init_picker_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
    }

    fn option_value(value: &str, group: Option<&str>) -> ConfigOptionValue {
        ConfigOptionValue {
            value: acp::SessionConfigValueId::from(value.to_string()),
            name: value.to_string(),
            description: None,
            group: group.map(str::to_string),
        }
    }

    fn searching(query: &str) -> GroupCollapseState<acp::SessionConfigValueId> {
        let mut collapse = GroupCollapseState::default();
        collapse.set_query(query);
        collapse
    }

    /// `# ` marks a label, `▶`/`▼` a folded/unfolded heading with its count,
    /// `@ ` an agent row; anything else is an option's value.
    fn config_entry_labels(entries: &[ConfigOptionPickerEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry {
                PickerRow::Label(label) => format!("# {label}"),
                PickerRow::Group {
                    name,
                    count,
                    expanded,
                    ..
                } => format!("{} {name} ({count})", if *expanded { "▼" } else { "▶" }),
                PickerRow::Item { item, .. } => item.value.0.to_string(),
                PickerRow::Agent(entry) => format!("@ {}", entry.choice.label),
            })
            .collect()
    }

    fn grouped_model_option(current_value: &'static str) -> acp::SessionConfigOption {
        acp::SessionConfigOption::select(
            "model",
            "Model",
            current_value,
            vec![
                acp::SessionConfigSelectGroup::new(
                    "anthropic",
                    "Anthropic",
                    vec![
                        acp::SessionConfigSelectOption::new("sonnet", "Sonnet"),
                        acp::SessionConfigSelectOption::new("opus", "Opus"),
                    ],
                ),
                acp::SessionConfigSelectGroup::new(
                    "openai",
                    "OpenAI",
                    vec![
                        acp::SessionConfigSelectOption::new("gpt-5", "GPT-5"),
                        acp::SessionConfigSelectOption::new("gpt-5-mini", "GPT-5 mini"),
                    ],
                ),
            ],
        )
        .category(acp::SessionConfigOptionCategory::Model)
    }

    fn option_picker(
        view: &Entity<ConfigOptionsView>,
        config_id: &str,
        cx: &mut VisualTestContext,
    ) -> Entity<Picker<ConfigOptionPickerDelegate>> {
        view.read_with(cx, |view, cx| {
            view.selectors
                .iter()
                .find(|selector| selector.read(cx).config_id.0.as_ref() == config_id)
                .and_then(|selector| selector.read(cx).picker.clone())
                .expect("a select option has a picker")
        })
    }

    fn picker_labels(
        picker: &Entity<Picker<ConfigOptionPickerDelegate>>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        picker.read_with(cx, |picker, _| {
            config_entry_labels(&picker.delegate.filtered_entries)
        })
    }

    #[gpui::test]
    async fn acp_model_groups_fold_behind_favorites_and_stay_folded_across_rebuilds(
        cx: &mut TestAppContext,
    ) {
        init_picker_test(cx);
        let agent_server = Rc::new(TestAgentServer {
            favorites: RefCell::new(HashSet::from_iter([acp::SessionConfigValueId::from(
                "sonnet",
            )])),
            ..TestAgentServer::default()
        });
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![grouped_model_option(
            "sonnet",
        )]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            move |window, cx| {
                let config_options: Rc<dyn AgentSessionConfigOptions> = config_options;
                let agent_server: Rc<dyn AgentServer> = agent_server;
                ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
            }
        });
        cx.run_until_parked();

        let picker = option_picker(&view, "model", cx);
        assert_eq!(
            picker_labels(&picker, cx),
            vec!["# Favorites", "sonnet", "▶ Anthropic (2)", "▶ OpenAI (2)"]
        );
        let dismissed = Rc::new(Cell::new(false));
        cx.update({
            let dismissed = dismissed.clone();
            |_, cx| {
                cx.subscribe(&picker, move |_, _: &DismissEvent, _| dismissed.set(true))
                    .detach();
            }
        });

        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.set_selected_index(3, window, cx);
            picker.delegate.confirm(false, window, cx);
        });
        cx.run_until_parked();
        let unfolded = vec![
            "# Favorites",
            "sonnet",
            "▶ Anthropic (2)",
            "▼ OpenAI (2)",
            "gpt-5",
            "gpt-5-mini",
        ];
        assert_eq!(picker_labels(&picker, cx), unfolded);
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.selected_index, 3, "still on the heading");
            assert!(
                picker.delegate.reselect_row.is_none(),
                "the list was updated for the new number of rows"
            );
        });
        assert!(
            config_options.set_values.borrow().is_empty(),
            "a heading is not an option to choose"
        );
        assert!(!dismissed.get(), "and the popover stays open");

        // Every config update rebuilds the selectors, pickers included.
        view.update_in(cx, |view, window, cx| view.rebuild_selectors(window, cx));
        cx.run_until_parked();
        let rebuilt = option_picker(&view, "model", cx);
        assert_ne!(rebuilt.entity_id(), picker.entity_id());
        assert_eq!(picker_labels(&rebuilt, cx), unfolded);
    }

    #[test]
    fn short_ungrouped_acp_lists_are_never_folded() {
        let favorites = HashSet::from_iter([acp::SessionConfigValueId::from("m0")]);
        let short = (0..4)
            .map(|index| option_value(&format!("m{index}"), None))
            .collect::<Vec<_>>();
        assert_eq!(
            config_entry_labels(&options_to_picker_entries(
                &short,
                &favorites,
                None,
                None,
                &GroupCollapseState::default(),
            )),
            vec!["# Favorites", "m0", "# All Options", "m0", "m1", "m2", "m3"]
        );

        let long = (0..12)
            .map(|index| option_value(&format!("m{index}"), None))
            .collect::<Vec<_>>();
        assert_eq!(
            config_entry_labels(&options_to_picker_entries(
                &long,
                &favorites,
                None,
                None,
                &GroupCollapseState::default(),
            )),
            vec!["# Favorites", "m0", "▶ All Options (12)"]
        );
    }

    #[gpui::test]
    async fn acp_search_names_groups_and_gives_each_group_one_heading(cx: &mut TestAppContext) {
        let options = vec![
            option_value("x", Some("Alpha")),
            option_value("x-with-a-much-longer-name", Some("Alpha")),
            option_value("x-mid", Some("Beta")),
            option_value("gpt-5", Some("OpenAI")),
            option_value("gpt-6", Some("OpenAI")),
        ];

        let found = fuzzy_search_options(options.clone(), "openai", cx.executor()).await;
        assert_eq!(
            found
                .iter()
                .map(|option| option.name.as_str())
                .collect::<Vec<_>>(),
            vec!["gpt-5", "gpt-6"]
        );

        let found = fuzzy_search_options(options, "x", cx.executor()).await;
        let rows =
            options_to_picker_entries(&found, &HashSet::default(), None, None, &searching("x"));
        assert_eq!(
            config_entry_labels(&rows),
            vec![
                "▼ Alpha (2)",
                "x",
                "x-with-a-much-longer-name",
                "▼ Beta (1)",
                "x-mid"
            ]
        );
    }

    #[gpui::test]
    async fn an_acp_star_leaves_the_open_list_unfolded_until_it_closes(cx: &mut TestAppContext) {
        init_picker_test(cx);
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![grouped_model_option(
            "gpt-5",
        )]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let agent_server = agent_server.clone();
            move |window, cx| {
                let config_options: Rc<dyn AgentSessionConfigOptions> = config_options;
                let agent_server: Rc<dyn AgentServer> = agent_server;
                ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx)
            }
        });
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            assert!(view.toggle_category_picker(
                acp::SessionConfigOptionCategory::Model,
                window,
                cx
            ));
        });
        let picker = option_picker(&view, "model", cx);
        // What the popover does on its next frames once it is shown.
        picker.update_in(cx, |picker, window, cx| {
            window.focus(&picker.focus_handle(cx), cx)
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(
            cx.update(|window, cx| picker.focus_handle(cx).contains_focused(window, cx)),
            "the popover is open"
        );
        let unfolded = vec![
            "▼ Anthropic (2)",
            "sonnet",
            "opus",
            "▼ OpenAI (2)",
            "gpt-5",
            "gpt-5-mini",
        ];
        assert_eq!(picker_labels(&picker, cx), unfolded);

        agent_server
            .favorites
            .borrow_mut()
            .insert(acp::SessionConfigValueId::from("opus"));
        cx.update(|_, cx| cx.update_global::<SettingsStore, _>(|_, _| {}));
        cx.run_until_parked();
        let starred = vec![
            "# Favorites",
            "opus",
            "▼ Anthropic (2)",
            "sonnet",
            "opus",
            "▼ OpenAI (2)",
            "gpt-5",
            "gpt-5-mini",
        ];
        assert_eq!(picker_labels(&picker, cx), starred, "nothing folds");

        // A config update closes the open list (`rebuild_selectors` hides the
        // popovers), which releases the folds held while it was open.
        view.update_in(cx, |view, window, cx| view.rebuild_selectors(window, cx));
        cx.run_until_parked();
        let rebuilt = option_picker(&view, "model", cx);
        assert_ne!(rebuilt.entity_id(), picker.entity_id());
        assert_eq!(
            picker_labels(&rebuilt, cx),
            vec![
                "# Favorites",
                "opus",
                "▶ Anthropic (2)",
                "▼ OpenAI (2)",
                "gpt-5",
                "gpt-5-mini",
            ],
            "the picker the next opening shows folds behind the favorites"
        );
    }

    #[gpui::test]
    async fn the_acp_model_picker_takes_a_query_and_lists_the_other_ais(cx: &mut TestAppContext) {
        init_picker_test(cx);
        let launched = Rc::new(RefCell::new(Vec::<AiChoiceTarget>::new()));
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::select(
                "mode",
                "Mode",
                "ask",
                vec![
                    acp::SessionConfigSelectOption::new("ask", "Ask"),
                    acp::SessionConfigSelectOption::new("code", "Code"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::Mode),
            acp::SessionConfigOption::select(
                "model",
                "Model",
                "default",
                vec![
                    acp::SessionConfigSelectOption::new("default", "Default"),
                    acp::SessionConfigSelectOption::new("opus", "Opus"),
                    acp::SessionConfigSelectOption::new("haiku", "Haiku"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::Model),
        ]));
        let external_agent = |id: &str, name: &str, from_registry: bool| ExternalAgentInput {
            id: AgentId::new(id.to_string()),
            display_name: name.to_string().into(),
            icon_path: None,
            from_registry,
            outside_by_choice: false,
            subscription_sign_in_allowed: true,
        };
        let sections = build_ai_choice_sections(&AiChoiceInputs {
            native_providers: Vec::new(),
            native_default_provider: None,
            external_agents: vec![
                external_agent("test-agent", "Test Agent", false),
                external_agent("codex-acp", "Codex", true),
            ],
            claude_code: None,
            installable_agents: Vec::new(),
            selected_agent: crate::Agent::NativeAgent,
        });
        let agent_launchers = AgentLaunchSource {
            choices: Rc::new(move |_| {
                Some(PickerAiChoices {
                    runner: ThreadRunner::ExternalAgent(AgentId::new("test-agent")),
                    sections: sections.clone(),
                })
            }),
            open: Rc::new({
                let launched = launched.clone();
                move |target, _, _| launched.borrow_mut().push(target.clone())
            }),
        };
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            move |window, cx| {
                let config_options: Rc<dyn AgentSessionConfigOptions> = config_options;
                let agent_server: Rc<dyn AgentServer> = Rc::new(TestAgentServer::default());
                ConfigOptionsView::new(
                    config_options,
                    agent_server,
                    fs,
                    Some(agent_launchers),
                    window,
                    cx,
                )
            }
        });
        cx.run_until_parked();

        let model = option_picker(&view, "model", cx);
        let mode = option_picker(&view, "mode", cx);
        assert_eq!(
            picker_labels(&model, cx),
            vec![
                "# OpenAI",
                "@ Codex",
                "# Local Models",
                "@ Local Model (Ollama, LM Studio, …)",
                "# Other",
                "default",
                "opus",
                "haiku",
            ],
            "the agent's own models stand in its row, under Other since it is no registry agent"
        );
        assert_eq!(
            picker_labels(&mode, cx),
            vec!["ask", "code"],
            "only the model picker carries the other AIs"
        );

        model.update_in(cx, |picker, window, cx| {
            picker.set_query("codex", window, cx)
        });
        mode.update_in(cx, |picker, window, cx| {
            picker.set_query("codex", window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            model.read_with(cx, |picker, cx| picker.query(cx)),
            "codex",
            "three models still get a query field"
        );
        assert_eq!(
            mode.read_with(cx, |picker, cx| picker.query(cx)),
            "",
            "other short lists keep their plain menu"
        );
        assert_eq!(picker_labels(&model, cx), vec!["# OpenAI", "@ Codex"]);

        let dismissed = Rc::new(Cell::new(false));
        cx.update({
            let dismissed = dismissed.clone();
            |window, cx| {
                cx.subscribe(&model, move |_, _: &DismissEvent, _| dismissed.set(true))
                    .detach();
                window.refresh();
            }
        });
        cx.run_until_parked();
        model.update_in(cx, |picker, window, cx| {
            assert_eq!(picker.delegate.selected_index, 1);
            picker.delegate.confirm(false, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            launched.borrow().as_slice(),
            &[AiChoiceTarget::ExternalAgentThread {
                agent_id: AgentId::new("codex-acp")
            }]
        );
        assert!(dismissed.get());
        assert!(
            config_options.set_values.borrow().is_empty(),
            "starting an agent leaves this thread's model alone"
        );
    }

    #[gpui::test]
    fn unknown_config_options_survive_live_selector_updates(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let category = acp::SessionConfigOptionCategory::Mode;
        let unknown = acp::SessionConfigOption::new(
            "mode",
            "Mode",
            acp::SessionConfigKind::Other(acp::OtherSessionConfigKind::new(
                "_future",
                agent_client_protocol::schema::IndexMap::from([(
                    "currentValue".to_string(),
                    serde_json::json!({"opaque": [1, true]}),
                )]),
            )),
        )
        .category(category.clone());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![unknown.clone()]));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            let config_options: Rc<dyn AgentSessionConfigOptions> = config_options.clone();
            let agent_server: Rc<dyn AgentServer> = agent_server.clone();
            cx.new(|cx| ConfigOptionsView::new(config_options, agent_server, fs, None, window, cx))
        });
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert!(view.selectors.is_empty());
                assert!(!view.has_overflow);
                assert!(!view.toggle_category_picker(category.clone(), window, cx));
                assert!(!view.cycle_category_option(category.clone(), false, window, cx));
            });
        });
        assert_eq!(config_options.config_options(), vec![unknown.clone()]);

        config_options.replace_options(vec![
            acp::SessionConfigOption::select(
                "mode",
                "Mode",
                "auto",
                vec![
                    acp::SessionConfigSelectOption::new("auto", "Auto"),
                    acp::SessionConfigSelectOption::new("manual", "Manual"),
                ],
            )
            .category(category.clone()),
        ]);
        cx.run_until_parked();
        let selector = cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.selectors.len(), 1);
                assert!(view.toggle_category_picker(category.clone(), window, cx));
                assert!(view.cycle_category_option(category.clone(), false, window, cx));
                view.selectors.first().expect("select control").clone()
            })
        });
        let picker = cx.update(|_, cx| selector.read(cx).picker.clone().expect("select picker"));

        config_options.replace_options(vec![unknown.clone()]);
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert!(view.selectors.is_empty());
                assert!(!view.toggle_category_picker(category.clone(), window, cx));
                assert!(!view.cycle_category_option(category.clone(), false, window, cx));
            });
            assert!(!selector.update(cx, |selector, cx| selector.toggle_picker(window, cx)));
            picker.update(cx, |picker, cx| {
                assert!(!picker.delegate.can_select(0, window, cx));
                picker.delegate.confirm(false, window, cx);
            });
        });
        assert_eq!(config_options.config_options(), vec![unknown]);
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "mode".to_string(),
                acp::SessionConfigOptionValue::id("manual")
            )]
        );
        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "mode".to_string(),
                Some(AgentConfigOptionValue::ValueId("manual".to_string()))
            )]
        );
    }

    #[gpui::test]
    async fn read_only_config_options_do_not_set_values_or_defaults(cx: &mut TestAppContext) {
        init_picker_test(cx);
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions {
            read_only: true,
            ..TestSessionConfigOptions::new(vec![
                acp::SessionConfigOption::select(
                    "model",
                    "Model",
                    "child",
                    vec![acp::SessionConfigSelectOption::new("child", "Child model")],
                )
                .category(acp::SessionConfigOptionCategory::Model),
                acp::SessionConfigOption::boolean("fast", "Fast", true)
                    .category(acp::SessionConfigOptionCategory::Speed),
            ])
        });
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs.clone(),
                    None,
                    window,
                    cx,
                )
            })
        });
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.selectors.len(), 2);
                assert!(!view.has_overflow);
                assert!(!view.toggle_category_picker(
                    acp::SessionConfigOptionCategory::Model,
                    window,
                    cx,
                ));
                for category in [
                    acp::SessionConfigOptionCategory::Model,
                    acp::SessionConfigOptionCategory::Speed,
                ] {
                    assert!(!view.cycle_category_option(category, false, window, cx));
                }
                view.toggle_fast_mode(window, cx);
            });
        });
        let error = cx
            .update(|window, cx| {
                set_config_option_and_default(
                    config_options.clone(),
                    agent_server.clone(),
                    "fast".into(),
                    acp::SessionConfigOptionValue::boolean(false),
                    fs,
                    window,
                    cx,
                )
            })
            .await
            .expect_err("even a stale picker cannot set a read-only value");
        assert!(error.to_string().contains("read-only"));
        assert!(config_options.set_values.borrow().is_empty());
        assert!(agent_server.saved_defaults.lock().is_empty());

        config_options.replace_options(vec![acp::SessionConfigOption::boolean(
            "fast", "Fast", false,
        )]);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.selectors.len(), 1);
            assert!(matches!(
                view.selectors.first().expect("updated selector").read(cx).current_option()
                    .expect("updated option").kind,
                acp::SessionConfigKind::Boolean(boolean) if !boolean.current_value
            ));
        });
    }

    fn init_test_ui(cx: &mut App) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    }

    fn draw_menu_frames(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
        }
    }

    struct TestConfigComposer {
        options: Entity<ConfigOptionsView>,
    }

    impl Render for TestConfigComposer {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            h_flex()
                .w_full()
                .justify_between()
                .child(h_flex().children(self.options.read(cx).response_controls(cx)))
                .child(
                    h_flex()
                        .debug_selector(|| "model-controls".into())
                        .child(self.options.clone()),
                )
        }
    }

    #[derive(Default)]
    struct TestAgentServer {
        saved_defaults: Arc<Mutex<Vec<(String, Option<AgentConfigOptionValue>)>>>,
        favorites: RefCell<HashSet<acp::SessionConfigValueId>>,
    }

    impl AgentServer for TestAgentServer {
        fn logo(&self) -> IconName {
            IconName::ZedAssistant
        }

        fn agent_id(&self) -> AgentId {
            AgentId::new("test-agent")
        }

        fn connect(
            &self,
            _delegate: agent_servers::AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<anyhow::Result<Rc<dyn AgentConnection>>> {
            Task::ready(Err(anyhow::anyhow!("test agent server cannot connect")))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }

        fn set_default_config_option(
            &self,
            config_id: &str,
            value: Option<AgentConfigOptionValue>,
            _fs: Arc<dyn Fs>,
            _cx: &mut App,
        ) {
            self.saved_defaults
                .lock()
                .push((config_id.to_string(), value));
        }

        fn favorite_config_option_value_ids(
            &self,
            _config_id: &acp::SessionConfigId,
            _cx: &mut App,
        ) -> HashSet<acp::SessionConfigValueId> {
            self.favorites.borrow().clone()
        }
    }

    struct TestSessionConfigOptions {
        read_only: bool,
        options: RefCell<Vec<acp::SessionConfigOption>>,
        set_values: RefCell<Vec<(String, acp::SessionConfigOptionValue)>>,
        updates: RefCell<watch::Sender<()>>,
        next_response: RefCell<
            Option<
                futures::channel::oneshot::Receiver<anyhow::Result<Vec<acp::SessionConfigOption>>>,
            >,
        >,
    }

    impl TestSessionConfigOptions {
        fn new(options: Vec<acp::SessionConfigOption>) -> Self {
            Self {
                read_only: false,
                options: RefCell::new(options),
                set_values: RefCell::new(Vec::new()),
                updates: RefCell::new(watch::channel(()).0),
                next_response: RefCell::new(None),
            }
        }

        fn defer_next_response(
            &self,
        ) -> futures::channel::oneshot::Sender<anyhow::Result<Vec<acp::SessionConfigOption>>>
        {
            let (sender, receiver) = futures::channel::oneshot::channel();
            assert!(self.next_response.borrow_mut().replace(receiver).is_none());
            sender
        }

        fn replace_options(&self, options: Vec<acp::SessionConfigOption>) {
            *self.options.borrow_mut() = options;
            self.updates.borrow_mut().send(()).expect("config watcher");
        }
    }

    impl AgentSessionConfigOptions for TestSessionConfigOptions {
        fn description_format(&self) -> acp_thread::AgentDescriptionFormat {
            acp_thread::AgentDescriptionFormat::Markdown
        }

        fn config_options(&self) -> Vec<acp::SessionConfigOption> {
            self.options.borrow().clone()
        }

        fn is_read_only(&self) -> bool {
            self.read_only
        }

        fn set_config_option(
            &self,
            config_id: acp::SessionConfigId,
            value: acp::SessionConfigOptionValue,
            cx: &mut App,
        ) -> Task<anyhow::Result<Vec<acp::SessionConfigOption>>> {
            self.set_values
                .borrow_mut()
                .push((config_id.0.to_string(), value.clone()));

            if let Some(response) = self.next_response.borrow_mut().take() {
                return cx.spawn(async move |_| response.await?);
            }
            let options = {
                let mut options = self.options.borrow_mut();
                if let Some(option) = options
                    .iter_mut()
                    .find(|option| option.config_id == config_id)
                {
                    match (&mut option.kind, value) {
                        (
                            acp::SessionConfigKind::Select(select),
                            acp::SessionConfigOptionValue::Id { value },
                        ) => {
                            select.current_value = value;
                        }
                        (
                            acp::SessionConfigKind::Boolean(boolean),
                            acp::SessionConfigOptionValue::Boolean { value },
                        ) => {
                            boolean.current_value = value;
                        }
                        _ => {}
                    }
                }
                options.clone()
            };

            self.updates.borrow_mut().send(()).expect("config watcher");
            Task::ready(Ok(options))
        }

        fn watch(&self, _cx: &mut App) -> Option<watch::Receiver<()>> {
            Some(self.updates.borrow().receiver())
        }
    }
}
