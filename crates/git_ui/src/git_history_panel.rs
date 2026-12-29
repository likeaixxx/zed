use std::{ops::Range, path::Path};

use anyhow::Result;
use collections::HashSet;
use editor::{Editor, EditorEvent};
use git::repository::{Branch, CommitFilters, LogSource, RepoPath};
use gpui::{
    Action, AsyncWindowContext, Entity, EventEmitter, FocusHandle, Focusable, ScrollStrategy,
    Subscription, Task, UniformListScrollHandle, WeakEntity, actions, uniform_list,
};
use project::git_store::{GitStore, GitStoreEvent, Repository, RepositoryEvent};
use settings::{DockSide, RegisterSetting, Settings, SettingsContent};
use time::{Duration, OffsetDateTime};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, WithScrollbar, prelude::*};
use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::{
    HideStatusItem, StatusBarSettings, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::git_graph::GitGraph;

actions!(
    git_history,
    [
        /// Opens the Git History dock.
        Open,
        /// Toggles the Git History dock.
        Toggle,
    ]
);

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &Open, window, cx| {
        GitHistoryPanel::open(workspace, window, cx);
    });
    workspace.register_action(|workspace, _: &Toggle, window, cx| {
        if workspace
            .bottom_dock()
            .read(cx)
            .visible_panel()
            .is_some_and(|panel| panel.panel_key() == GitHistoryPanel::panel_key())
        {
            workspace.toggle_dock(DockPosition::Bottom, window, cx);
        } else {
            GitHistoryPanel::open(workspace, window, cx);
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RefGroup {
    Local,
    Remote,
    Tags,
}

impl RefGroup {
    const ALL: [Self; 3] = [Self::Local, Self::Remote, Self::Tags];

    fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Remote => "Remote",
            Self::Tags => "Tags",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Local => "refs/heads/",
            Self::Remote => "refs/remotes/",
            Self::Tags => "refs/tags/",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RefRow {
    Group(RefGroup),
    Ref {
        name: SharedString,
        label: SharedString,
        current: bool,
    },
    Status(&'static str),
}

enum Tags {
    Loading,
    Loaded(Vec<SharedString>),
    Unavailable,
}

fn ref_rows(
    branches: &[Branch],
    current: Option<&SharedString>,
    tags: Option<&Tags>,
    query: &str,
    collapsed: &HashSet<RefGroup>,
) -> Vec<RefRow> {
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
    for group in RefGroup::ALL {
        if group == RefGroup::Tags && tags.is_none() {
            continue;
        }
        rows.push(RefRow::Group(group));
        if collapsed.contains(&group) {
            continue;
        }

        let first_row = rows.len();
        let row = |name: &SharedString| {
            let label = name.strip_prefix(group.prefix())?;
            (query.is_empty() || name.to_lowercase().contains(&query)).then(|| RefRow::Ref {
                name: name.clone(),
                label: label.into(),
                current: current == Some(name),
            })
        };
        match group {
            RefGroup::Local | RefGroup::Remote => {
                rows.extend(branches.iter().filter_map(|branch| row(&branch.ref_name)));
            }
            RefGroup::Tags => match tags {
                Some(Tags::Loaded(tags)) => rows.extend(tags.iter().filter_map(row)),
                Some(Tags::Loading) => rows.push(RefRow::Status("Loading tags…")),
                Some(Tags::Unavailable) => rows.push(RefRow::Status("Could not load tags")),
                None => {}
            },
        }
        if rows.len() == first_row {
            rows.push(RefRow::Status(if query.is_empty() {
                "No refs"
            } else {
                "No matching refs"
            }));
        }
    }
    rows
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DatePreset {
    Any,
    LastWeek,
    LastMonth,
    LastQuarter,
}

impl DatePreset {
    const ALL: [Self; 4] = [
        Self::Any,
        Self::LastWeek,
        Self::LastMonth,
        Self::LastQuarter,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Any => "Any date",
            Self::LastWeek => "Last 7 days",
            Self::LastMonth => "Last 30 days",
            Self::LastQuarter => "Last 90 days",
        }
    }

    fn since(self, now: OffsetDateTime) -> Option<i64> {
        let days = match self {
            Self::Any => return None,
            Self::LastWeek => 7,
            Self::LastMonth => 30,
            Self::LastQuarter => 90,
        };
        Some((now - Duration::days(days)).unix_timestamp())
    }
}

fn commit_filters(
    author: &str,
    date: DatePreset,
    path: &str,
    path_style: PathStyle,
    now: OffsetDateTime,
) -> Result<CommitFilters> {
    let author = author.trim();
    anyhow::ensure!(
        !path.contains('\0') && (!path_style.is_windows() || !path.contains(':')),
        "Invalid path"
    );
    let path = RelPath::new(Path::new(path), path_style)?;
    Ok(CommitFilters {
        author: (!author.is_empty()).then(|| author.into()),
        since: date.since(now),
        // Preserve spaces and pathspec characters in a literal repo-relative path.
        path: (!path.is_empty()).then(|| RepoPath::from_rel_path(&path)),
    })
}

struct FilterForm {
    author: Entity<Editor>,
    path: Entity<Editor>,
    date: DatePreset,
    path_error: bool,
    path_style: PathStyle,
    graph: WeakEntity<GitGraph>,
}

impl FilterForm {
    fn apply(&mut self, cx: &mut Context<Self>) {
        match commit_filters(
            &self.author.read(cx).text(cx),
            self.date,
            &self.path.read(cx).text(cx),
            self.path_style,
            OffsetDateTime::now_utc(),
        ) {
            Ok(filters) => {
                self.path_error = false;
                self.graph
                    .update(cx, |graph, cx| graph.set_history_filters(filters, cx))
                    .log_err();
            }
            Err(_) => self.path_error = true,
        }
        cx.notify();
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for editor in [&self.author, &self.path] {
            editor.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        self.date = DatePreset::Any;
        self.apply(cx);
    }
}

impl Render for FilterForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let date = self.date;
        let form = cx.weak_entity();
        let date_picker = PopoverMenu::new("history-date")
            .trigger(
                Button::new("history-date-trigger", date.label())
                    .size(ButtonSize::Medium)
                    .end_icon(Icon::new(IconName::ChevronUpDown).size(IconSize::Small)),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for preset in DatePreset::ALL {
                        let form = form.clone();
                        menu = menu.toggleable_entry(
                            preset.label(),
                            date == preset,
                            IconPosition::Start,
                            None,
                            move |_, cx| {
                                form.update(cx, |form, cx| {
                                    form.date = preset;
                                    cx.notify();
                                })
                                .log_err();
                            },
                        );
                    }
                    menu
                }))
            });

        let path = render_input(&self.path, cx)
            .id("history-path-input")
            .h_8()
            .when(self.path_error, |input| {
                input
                    .border_color(Color::Error.color(cx))
                    .tooltip(Tooltip::text(
                        "Enter a file or directory inside this repository.",
                    ))
            });

        h_flex()
            .min_w_0()
            .gap_1p5()
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| {
                this.apply(cx);
                cx.stop_propagation();
            }))
            .child(
                render_input(&self.author, cx)
                    .id("history-author-input")
                    .h_8()
                    .w(rems(10.))
                    .min_w(rems(4.))
                    .tooltip(Tooltip::text("Filter by author name or email")),
            )
            .child(div().flex_none().child(date_picker))
            .child(path.w(rems(12.)).min_w(rems(5.)))
            .child(
                Button::new("apply-history-filters", "Apply")
                    .size(ButtonSize::Medium)
                    .style(ButtonStyle::Filled)
                    .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
            )
            .child(
                Button::new("clear-history-filters", "Clear")
                    .size(ButtonSize::Medium)
                    .on_click(cx.listener(|this, _, window, cx| this.clear(window, cx))),
            )
    }
}

struct History {
    repository: Entity<Repository>,
    graph: Entity<GitGraph>,
    ref_search: Entity<Editor>,
    ref_scroll: UniformListScrollHandle,
    collapsed: HashSet<RefGroup>,
    selected_ref: Option<SharedString>,
    rows: Vec<RefRow>,
    tags: Option<Tags>,
    _load_tags: Option<Task<()>>,
    _ref_search_subscription: Subscription,
}

impl History {
    fn refresh_refs(&mut self, cx: &mut App) {
        let repository = self.repository.read(cx);
        let branch = repository.branch.as_ref().map(|branch| &branch.ref_name);
        self.rows = ref_rows(
            &repository.branch_list,
            branch,
            self.tags.as_ref(),
            &self.ref_search.read(cx).text(cx),
            &self.collapsed,
        );

        // Only clear a selection when a successful snapshot confirms that it vanished.
        let selected_ref_was_removed = self.selected_ref.as_ref().is_some_and(|selected| {
            if selected.starts_with(RefGroup::Tags.prefix()) {
                matches!(&self.tags, Some(Tags::Loaded(tags)) if !tags.contains(selected))
            } else {
                repository.branch_list_error.is_none()
                    && !repository
                        .branch_list
                        .iter()
                        .any(|branch| &branch.ref_name == selected)
            }
        });
        if selected_ref_was_removed {
            self.set_ref(None, cx);
        }
    }

    fn set_ref(&mut self, reference: Option<SharedString>, cx: &mut App) {
        if self.selected_ref != reference {
            self.selected_ref = reference.clone();
            let source = reference.map(LogSource::Branch).unwrap_or_default();
            self.graph
                .update(cx, |graph, cx| graph.set_history_scope(source, cx));
        }
    }
}

#[derive(RegisterSetting)]
struct GitHistoryPanelSettings {
    dock: DockSide,
}

impl Settings for GitHistoryPanelSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        Self {
            dock: content
                .git_history_panel
                .as_ref()
                .and_then(|settings| settings.dock)
                .unwrap_or(DockSide::Right),
        }
    }
}

pub struct GitHistoryPanel {
    workspace: WeakEntity<Workspace>,
    git_store: Entity<GitStore>,
    focus_handle: FocusHandle,
    history: Option<History>,
    active: bool,
    zoomed: bool,
}

impl GitHistoryPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| Self::new(workspace, window, cx))
        })
    }

    fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let git_store = workspace.project().read(cx).git_store().clone();
        cx.subscribe_in(
            &git_store,
            window,
            |this, _, event, window, cx| match event {
                GitStoreEvent::ActiveRepositoryChanged(_) => {
                    this.sync_repository(window, cx);
                }
                GitStoreEvent::RepositoryUpdated(id, event, true)
                    if this.active
                        && this
                            .history
                            .as_ref()
                            .is_some_and(|history| history.repository.read(cx).id == *id) =>
                {
                    match event {
                        RepositoryEvent::BranchListChanged | RepositoryEvent::HeadChanged => {
                            if let Some(history) = &mut this.history {
                                history.refresh_refs(cx);
                                cx.notify();
                            }
                        }
                        RepositoryEvent::TagsChanged => this.load_tags(cx),
                        _ => {}
                    }
                }
                _ => {}
            },
        )
        .detach();

        Self {
            workspace: workspace.weak_handle(),
            git_store,
            focus_handle: cx.focus_handle(),
            history: None,
            active: false,
            zoomed: false,
        }
    }

    fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        if workspace.panel::<Self>(cx).is_none() {
            return;
        }
        workspace.reveal_panel::<Self>(window, cx);
        if let Some(panel) = workspace.focus_panel::<Self>(window, cx) {
            panel.update(cx, |panel, cx| panel.focus_search(window, cx));
        }
    }

    fn sync_repository(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let repository = self.git_store.read(cx).active_repository();
        if self.history.as_ref().map(|history| &history.repository) == repository.as_ref() {
            return false;
        }

        let was_focused = self.focus_handle.contains_focused(window, cx);
        self.history = None;
        if self.active
            && let Some(repository) = repository
        {
            let repository_id = repository.read(cx).id;
            let graph = cx.new(|cx| {
                GitGraph::new_for_history_panel(
                    repository_id,
                    self.git_store.clone(),
                    self.workspace.clone(),
                    window,
                    cx,
                )
            });
            let local = self.git_store.read(cx).is_local();
            if local {
                let filters = cx.new(|cx| FilterForm {
                    author: Self::input("Author", window, cx),
                    path: Self::input("File or directory", window, cx),
                    date: DatePreset::Any,
                    path_error: false,
                    path_style: repository.read(cx).path_style,
                    graph: graph.downgrade(),
                });
                graph.update(cx, |graph, cx| {
                    graph.set_history_filter_controls(filters.into(), cx);
                });
            }
            let ref_search = Self::input("Filter refs…", window, cx);
            let ref_search_subscription = cx.subscribe(&ref_search, |this, editor, event, cx| {
                if matches!(event, EditorEvent::BufferEdited)
                    && let Some(history) = &mut this.history
                    && history.ref_search == editor
                {
                    history
                        .ref_scroll
                        .scroll_to_item_strict(0, ScrollStrategy::Top);
                    history.refresh_refs(cx);
                    cx.notify();
                }
            });
            self.history = Some(History {
                repository,
                graph,
                ref_search,
                ref_scroll: UniformListScrollHandle::new(),
                collapsed: HashSet::default(),
                selected_ref: None,
                rows: Vec::new(),
                tags: local.then_some(Tags::Loading),
                _load_tags: None,
                _ref_search_subscription: ref_search_subscription,
            });
        }
        self.refresh_reference_data(cx);
        if was_focused {
            self.activation_focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        true
    }

    fn refresh_reference_data(&mut self, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.history {
            history.refresh_refs(cx);
            self.load_tags(cx);
            cx.notify();
        }
    }

    fn load_tags(&mut self, cx: &mut Context<Self>) {
        let Some(history) = &mut self.history else {
            return;
        };
        if history.tags.is_none() {
            return;
        }
        let graph_id = history.graph.entity_id();
        let tags = history.repository.update(cx, Repository::history_tags);
        history._load_tags = Some(cx.spawn(async move |this, cx| {
            let tags = match tags.await.log_err() {
                Some(tags) => Tags::Loaded(tags),
                None => Tags::Unavailable,
            };
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                if let Some(history) = &mut this.history
                    && history.graph.entity_id() == graph_id
                {
                    history.tags = Some(tags);
                    history.refresh_refs(cx);
                    cx.notify();
                }
            });
        }));
    }

    fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(history) = &self.history {
            history
                .graph
                .update(cx, |graph, cx| graph.focus_search(window, cx));
        }
    }

    fn input(placeholder: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
        cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(placeholder, window, cx);
            editor.focus_handle(cx).tab_stop(true);
            editor
        })
    }

    fn toggle_zoom(&mut self, _: &workspace::ToggleZoom, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(if self.zoomed {
            PanelEvent::ZoomOut
        } else {
            PanelEvent::ZoomIn
        });
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let zoomed = self.zoomed;
        h_flex()
            .w_full()
            .h_8()
            .flex_none()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .child(
                Icon::new(IconName::GitGraph)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(Label::new("Git History"))
            .when_some(self.history.as_ref(), |header, history| {
                header
                    .child(
                        Label::new(history.repository.read(cx).display_name())
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .when_some(history.selected_ref.as_ref(), |header, reference| {
                        let short = RefGroup::ALL
                            .into_iter()
                            .find_map(|group| reference.strip_prefix(group.prefix()))
                            .unwrap_or(reference.as_str());
                        header.child(
                            Label::new(format!("Ref: {short}"))
                                .color(Color::Accent)
                                .truncate(),
                        )
                    })
            })
            .child(div().flex_1())
            .child(
                IconButton::new("zoom-history", IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .toggle_state(zoomed)
                    .selected_icon(IconName::Minimize)
                    .tooltip(move |_, cx| {
                        Tooltip::for_action(
                            if zoomed { "Zoom Out" } else { "Zoom In" },
                            &workspace::ToggleZoom,
                            cx,
                        )
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_zoom(&workspace::ToggleZoom, window, cx);
                    })),
            )
            .child(
                IconButton::new("close-history", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Close Git History"))
                    .on_click(|_, window, cx| window.dispatch_action(Toggle.boxed_clone(), cx)),
            )
    }

    fn render_sidebar(
        &self,
        history: &History,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        v_flex()
            .w(rems(13.))
            .max_w(relative(0.33))
            .h_full()
            .min_h_0()
            .flex_none()
            .overflow_hidden()
            .border_r_1()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .child(
                v_flex()
                    .p_1p5()
                    .gap_1()
                    .flex_none()
                    .child(render_input(&history.ref_search, cx))
                    .child(
                        ListItem::new("history-all-refs")
                            .toggle_state(history.selected_ref.is_none())
                            .child(Label::new("All refs").size(LabelSize::Small))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(history) = &mut this.history {
                                    history.set_ref(None, cx);
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .id("history-ref-scroll")
                    .relative()
                    .overflow_hidden()
                    .flex_1()
                    .min_h_0()
                    .child(
                        uniform_list(
                            "history-refs",
                            history.rows.len(),
                            cx.processor(|this, range: Range<usize>, _, cx| {
                                let Some(history) = &this.history else {
                                    return Vec::new();
                                };
                                range
                                    .filter_map(|index| {
                                        history
                                            .rows
                                            .get(index)
                                            .map(|row| this.render_ref_row(history, row, index, cx))
                                    })
                                    .collect()
                            }),
                        )
                        .size_full()
                        .track_scroll(&history.ref_scroll),
                    )
                    .vertical_scrollbar_for(&history.ref_scroll, window, cx),
            )
    }

    fn render_ref_row(
        &self,
        history: &History,
        row: &RefRow,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match row {
            RefRow::Group(group) => {
                let group = *group;
                let collapsed = history.collapsed.contains(&group);
                ListItem::new(group.label())
                    .height(rems(1.5))
                    .start_slot(
                        Icon::new(if collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::Small)
                        .color(Color::Muted),
                    )
                    .child(Label::new(group.label()).size(LabelSize::Small))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(history) = &mut this.history {
                            if !history.collapsed.remove(&group) {
                                history.collapsed.insert(group);
                            }
                            history.refresh_refs(cx);
                            cx.notify();
                        }
                    }))
                    .into_any_element()
            }
            RefRow::Ref {
                name,
                label,
                current,
            } => {
                let reference = name.clone();
                let repository = history.repository.entity_id();
                ListItem::new(name.clone())
                    .height(rems(1.5))
                    .indent_level(1)
                    .toggle_state(history.selected_ref.as_ref() == Some(name))
                    .child(Label::new(label.clone()).size(LabelSize::Small).truncate())
                    .end_slot::<Icon>(current.then(|| {
                        Icon::new(IconName::Check)
                            .size(IconSize::Small)
                            .color(Color::Success)
                    }))
                    .tooltip(Tooltip::text(if *current {
                        format!("{name} (current branch)").into()
                    } else {
                        name.clone()
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(history) = &mut this.history
                            && history.repository.entity_id() == repository
                        {
                            let reference = (history.selected_ref.as_ref() != Some(&reference))
                                .then(|| reference.clone());
                            history.set_ref(reference, cx);
                            cx.notify();
                        }
                    }))
                    .into_any_element()
            }
            RefRow::Status(message) => h_flex()
                .id(("history-ref-status", index))
                .h_6()
                .px_4()
                .child(
                    Label::new(*message)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
                .into_any_element(),
        }
    }
}

fn render_input(editor: &Entity<Editor>, cx: &App) -> Div {
    h_flex()
        .h_7()
        .w_full()
        .min_w_0()
        .px_1p5()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().editor_background)
        .child(editor.clone())
}

impl Render for GitHistoryPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("git-history-panel")
            .key_context("GitHistoryPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .on_action(cx.listener(Self::toggle_zoom))
            .on_action(
                cx.listener(|this, _: &crate::git_graph::FocusSearch, window, cx| {
                    this.focus_search(window, cx);
                }),
            )
            .child(self.render_header(cx))
            .when_some(self.history.as_ref(), |panel, history| {
                panel.child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .child(self.render_sidebar(history, window, cx))
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .min_w_0()
                                .overflow_hidden()
                                .child(history.graph.clone()),
                        ),
                )
            })
            .when(self.history.is_none(), |panel| {
                panel.child(
                    h_flex()
                        .flex_1()
                        .justify_center()
                        .child(Label::new("No Git repository").color(Color::Muted)),
                )
            })
    }
}

impl Focusable for GitHistoryPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for GitHistoryPanel {}

impl Panel for GitHistoryPanel {
    fn persistent_name() -> &'static str {
        "GitHistoryPanel"
    }

    fn panel_key() -> &'static str {
        Self::persistent_name()
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.history.as_ref().map_or_else(
            || self.focus_handle.clone(),
            |history| history.graph.focus_handle(cx),
        )
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(360.)
    }

    fn min_size(&self, _: &Window, _: &App) -> Option<Pixels> {
        Some(px(160.))
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        StatusBarSettings::get_global(cx)
            .git_history_button
            .then_some(IconName::GitGraph)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Git History")
    }

    fn bottom_dock_button_side(&self, cx: &App) -> DockSide {
        GitHistoryPanelSettings::get_global(cx).dock
    }

    fn hide_button_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .status_bar
                .get_or_insert_default()
                .git_history_button = Some(false);
        }))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(Toggle)
    }

    fn activation_priority(&self) -> u32 {
        4
    }

    fn is_zoomed(&self, _: &Window, _: &App) -> bool {
        self.zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            if active && !self.sync_repository(window, cx) {
                self.refresh_reference_data(cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::MultiWorkspace;

    #[test]
    fn ref_search_preserves_full_names_and_current_branch() {
        let current = SharedString::from("refs/heads/Release");
        let branches = [
            current.clone(),
            "refs/remotes/origin/Release".into(),
            "refs/heads/other".into(),
        ]
        .map(|ref_name| Branch {
            is_head: ref_name == current,
            ref_name,
            upstream: None,
            most_recent_commit: None,
        });
        let tags = Tags::Loaded(vec!["refs/tags/Release".into()]);
        let rows = ref_rows(
            &branches,
            Some(&current),
            Some(&tags),
            "RELEASE",
            &HashSet::default(),
        );
        let refs = rows
            .iter()
            .filter_map(|row| match row {
                RefRow::Ref { name, current, .. } => Some((name.as_str(), *current)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            refs,
            [
                ("refs/heads/Release", true),
                ("refs/remotes/origin/Release", false),
                ("refs/tags/Release", false),
            ]
        );

        let rows = ref_rows(
            &branches,
            Some(&current),
            None,
            "Release",
            &HashSet::from_iter([RefGroup::Remote]),
        );
        assert!(rows.contains(&RefRow::Group(RefGroup::Remote)));
        assert!(!rows.contains(&RefRow::Group(RefGroup::Tags)));
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row, RefRow::Ref { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn author_date_and_literal_path_can_be_combined() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::days(100);
        let filters = commit_filters(
            " Ada ",
            DatePreset::LastWeek,
            "docs/[draft] notes ",
            PathStyle::Unix,
            now,
        )
        .unwrap();
        assert_eq!(filters.author.as_deref(), Some("Ada"));
        assert_eq!(filters.since, Some(Duration::days(93).whole_seconds()));
        assert_eq!(filters.path.unwrap().as_unix_str(), "docs/[draft] notes ");

        assert_eq!(
            commit_filters("", DatePreset::Any, "", PathStyle::Unix, now).unwrap(),
            CommitFilters::default()
        );
        for invalid_path in ["/tmp/file", "docs/../../outside", "nul\0path"] {
            assert!(
                commit_filters("", DatePreset::Any, invalid_path, PathStyle::Unix, now).is_err()
            );
        }
        assert!(commit_filters("", DatePreset::Any, "C:docs", PathStyle::Windows, now).is_err());
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn history_button_respects_visibility_and_dock_settings(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            language_model::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| GitHistoryPanel::new(workspace, window, cx));
            workspace.add_panel(panel, window, cx);
        });
        let button_side = |cx: &mut gpui::VisualTestContext| {
            let midpoint = cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.viewport_size().width / 2.
            });
            let bounds = cx.debug_bounds(GitHistoryPanel::persistent_name())?;
            Some(if bounds.center().x < midpoint {
                DockSide::Left
            } else {
                DockSide::Right
            })
        };
        let update_settings = |cx: &mut gpui::VisualTestContext, settings: &str| {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store
                        .set_user_settings(settings, cx)
                        .expect("valid Git History button settings");
                });
            });
            cx.run_until_parked();
        };

        assert_eq!(button_side(cx), Some(DockSide::Right));
        update_settings(
            cx,
            r#"{
                "status_bar": {"git_history_button": true},
                "git_history_panel": {"dock": "left"},
                "git_panel": {"dock": "right"}
            }"#,
        );
        assert_eq!(button_side(cx), Some(DockSide::Left));

        update_settings(
            cx,
            r#"{
                "status_bar": {"git_history_button": false},
                "git_history_panel": {"dock": "left"}
            }"#,
        );
        assert_eq!(button_side(cx), None);
    }

    #[gpui::test]
    async fn history_graph_is_lazy_and_scoped_to_active_repository(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            language_model::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/projects"),
            json!({
                "first": { ".git": {} },
                "second": { ".git": {} },
            }),
        )
        .await;
        let project = Project::test(
            fs,
            [
                Path::new(path!("/projects/first")),
                Path::new(path!("/projects/second")),
            ],
            cx,
        )
        .await;
        cx.run_until_parked();
        let (first, second) = project.read_with(cx, |project, cx| {
            let git_store = project.git_store().read(cx);
            let first = git_store.active_repository().expect("an active repository");
            let second = git_store
                .repositories()
                .values()
                .find(|repo| *repo != &first)
                .cloned()
                .expect("another repository");
            (first, second)
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| GitHistoryPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();
        assert!(panel.read_with(&*cx, |panel, _| panel.history.is_none()));

        cx.dispatch_action(Open);
        cx.run_until_parked();
        let (graph, ref_search) = panel.read_with(&*cx, |panel, _| {
            let history = panel.history.as_ref().unwrap();
            assert_eq!(history.repository, first);
            (history.graph.entity_id(), history.ref_search.clone())
        });
        ref_search.update_in(cx, |editor, window, cx| {
            editor.set_text("old ref search", window, cx)
        });

        second.update(cx, |repository, cx| repository.set_as_active_repository(cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, cx| {
            let history = panel.history.as_ref().unwrap();
            assert_eq!(history.repository, second);
            assert_ne!(history.graph.entity_id(), graph);
            assert!(history.ref_search.read(cx).is_empty(cx));
        });
        assert!(workspace.read_with(&*cx, |workspace, cx| {
            workspace.items_of_type::<GitGraph>(cx).next().is_none()
        }));

        cx.dispatch_action(Toggle);
        assert!(!workspace.read_with(&*cx, |workspace, cx| {
            workspace.bottom_dock().read(cx).is_open()
        }));
        first.update(cx, |repository, cx| repository.set_as_active_repository(cx));
        cx.run_until_parked();
        assert!(panel.read_with(&*cx, |panel, _| panel.history.is_none()));
    }
}
