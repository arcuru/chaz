//! Terminal UI bridge. Elm-style architecture:
//! - `App` holds global UI state (mode, overlay, input, click regions, tab
//!   list) plus a `Vec<Tab>` where each `Tab` owns one session's state
//!   (entries, scroll, pending approval, session DB handle, etc.).
//! - `Action` is the update message.
//! - `view::ui` renders a frame from `&mut App`.
//! - `input::parse_chat_line` turns typed text into `ChatAction`s.
//!
//! Submodules:
//! - `input` — KeyEvent / MouseEvent handling, slash-command parsing
//! - `view`  — ratatui rendering

use chaz_core::backends::{BackendManager, ModelInfo};
use chaz_core::bridge::ApprovalExchange;
use chaz_core::commands::{self, Command, CommandContext, CommandOutcome, SessionInfo};
use chaz_core::config::Config;
use chaz_core::security::SecretStore;
use chaz_core::server::Server;
use chaz_core::session::SessionIndex;
use chaz_core::session::{AgentRef, EntryType, Session, SessionEntry, SessionMeta};

use std::collections::HashMap;

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyModifiers, MouseEvent,
};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::Terminal;
use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

#[cfg(test)]
#[path = "../../../../lib/src/test_support/counting_backend.rs"]
mod activity_backend;
mod branches;
mod bridge_impl;
mod command_palette;
mod terminal_input;
use terminal_input::{Input as TerminalEvent, TerminalInput};
mod components;
mod creation;
mod field_sheet;
mod file_completion;
mod forks;
mod inference;
mod input;
mod jobs;
mod operations;
mod paste;
mod peer_pages;
mod presentation;
#[cfg(test)]
mod readiness_tests;
mod reconnect;
mod refresh;
mod selection;
mod session_pages;
mod session_preview;
mod startup;
mod supervised;
mod theme;
mod tool_activity;
#[cfg(test)]
mod transition_tests;
mod view;
mod widgets;
mod workers;

pub struct TuiBridge {
    config: Config,
    secrets: SecretStore,
}

/// Approval routed from the server through a per-tab forwarder, tagged with
/// the owning session DB ID so the TUI knows which tab to show the prompt on.
pub(super) type TaggedApproval = (String, u64, ApprovalExchange);

enum Action {
    Terminal(TerminalEvent),
    Key(KeyEvent),
    Paste(String),
    Mouse(MouseEvent),
    ApprovalRequest(TaggedApproval),
    FilesIndexed(file_completion::Result),
    /// A background catalog fetch finished. `Ok` carries the live model
    /// list (already merged with cache); `Err` carries a display message.
    ModelsFetched(ModelCatalog),
    PeerPage(peer_pages::Loaded),
    SessionPage(session_pages::Loaded),
    SessionPreview(Option<session_preview::Details>),
    JobsLoaded(jobs::Loaded),
    WorkersLoaded(workers::Loaded),
    Operation(operations::Completion),
    Connection(reconnect::ResultMessage),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TuiMode {
    Jobs,
    Chat,
    NewSession,
    SessionPicker,
    ModelPicker,
    Settings(SettingsScope),
}

/// Which DB / domain a Settings page is editing. Two distinct surfaces:
/// `Peer` edits `chaz_peer` + config-derived globals; `Session` edits the
/// active tab's `SessionMeta`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsScope {
    Peer,
    Session,
}

/// Category → List → Content input ownership. Static pages skip List;
/// Tab / BackTab always return to Category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsFocus {
    Category,
    List,
    Content,
}

/// Geometry shared by Settings rendering and input, including its model picker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SettingsLayout {
    #[default]
    Normal,
    Compact,
    TooSmall,
}

impl SettingsLayout {
    fn for_size(width: u16, height: u16) -> Self {
        if width < 40 || height < 8 {
            Self::TooSmall
        } else if width < 64 || height < 14 {
            Self::Compact
        } else {
            Self::Normal
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SettingsReaderIdentity {
    scope: SettingsScope,
    category: usize,
    entity: Option<String>,
}

/// One reading position, not a cache of positions for previously visited entities.
#[derive(Default)]
pub(super) struct SettingsReader {
    identity: Option<SettingsReaderIdentity>,
    pub offset: u16,
    pub max_offset: u16,
    pub visible_rows: u16,
    pub viewport: Option<ratatui::layout::Rect>,
}

impl SettingsReader {
    pub fn scroll(&mut self, down: bool, lines: u16) {
        self.offset = if down {
            self.offset.saturating_add(lines).min(self.max_offset)
        } else {
            self.offset.saturating_sub(lines)
        };
    }
}

/// Categories listed in the Peer Settings sidebar. Ordering here is the
/// display order; read-only inspectors share the Content reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PeerSettingsCategory {
    Agents,
    Backends,
    Defaults,
    Bridges,
    Extensions,
    Mcp,
    Groups,
    Identity,
    About,
}

impl PeerSettingsCategory {
    pub(super) const ALL: &'static [Self] = &[
        Self::Agents,
        Self::Backends,
        Self::Defaults,
        Self::Bridges,
        Self::Extensions,
        Self::Mcp,
        Self::Groups,
        Self::Identity,
        Self::About,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Agents => "Agents",
            Self::Backends => "Backends",
            Self::Defaults => "Defaults",
            Self::Bridges => "Bridges",
            Self::Extensions => "Extensions",
            Self::Mcp => "MCP",
            Self::Groups => "Groups",
            Self::Identity => "Identity",
            Self::About => "About",
        }
    }
}

/// Categories listed in the Session Settings sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionSettingsCategory {
    Overview,
    Agents,
    Models,
    Routing,
    History,
    Sharing,
    Extensions,
}

impl SessionSettingsCategory {
    pub(super) const ALL: &'static [Self] = &[
        Self::Overview,
        Self::Agents,
        Self::Models,
        Self::Routing,
        Self::History,
        Self::Sharing,
        Self::Extensions,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Agents => "Agents",
            Self::Models => "Models",
            Self::Routing => "Routing",
            Self::History => "History",
            Self::Sharing => "Sharing",
            Self::Extensions => "Extensions",
        }
    }
}

/// A scope tab in the model picker. The active scope decides where the
/// selected model gets written: `Session` updates `SessionMeta.model` via
/// `Command::Model`; `Agent` updates `SessionMeta.agent_models[name]` via
/// `Command::AgentModel`. Built when the picker opens from the current
/// session's attached agents; `Session` is always present and pinned first.
#[derive(Clone, Debug)]
pub(super) enum ModelPickerScope {
    Session,
    Agent(String),
    /// Agent-level (DB) scope — writes to the agent's `AgentDbConfig.model`,
    /// not the session meta. Used from Peer→Agents detail Enter.
    AgentGlobal(String),
}

impl ModelPickerScope {
    pub(super) fn label(&self) -> &str {
        match self {
            ModelPickerScope::Session => "Session",
            ModelPickerScope::Agent(name) | ModelPickerScope::AgentGlobal(name) => name,
        }
    }
}

/// Bottom-strip inline edit prompt active inside a Settings page. When
/// `Some`, the status strip slot is replaced by the edit widget and
/// keystrokes route to the prompt instead of category navigation. On
/// Enter the main loop dispatches the appropriate command based on
/// `intent` and clears the slot.
pub(super) struct SettingsPrompt {
    pub label: String,
    pub input: String,
    pub cursor: usize,
    pub intent: SettingsPromptIntent,
}

/// What the active settings prompt is collecting. Each variant is a
/// distinct edit operation; the main loop dispatches on this when the
/// user hits Enter.
#[derive(Clone, Copy, Debug)]
pub(super) enum SettingsPromptIntent {
    /// Add an agent (by display name or DB id) to the active session.
    /// Translates to `Command::AgentAdd` on submit.
    AddSessionAgent,
    /// Append an agent name to the persisted `default_agents` list.
    /// Validated against the registered agent names; rejected entries
    /// surface in `settings_status`.
    AddPeerDefault,
}

/// Bottom-strip filter-as-you-type picker active inside a Settings page.
/// `Some` while the user is choosing an item from a known list; mutually
/// exclusive with `settings_prompt`. On Enter the highlighted candidate
/// dispatches the same `PromptSubmit` arm as the freeform prompt, keyed
/// by `intent`.
pub(super) struct SettingsPicker {
    pub label: String,
    pub filter: String,
    pub cursor: usize,
    pub candidates: Vec<String>,
    pub selected: usize,
    pub intent: SettingsPickerIntent,
    /// Match-row viewport from the last frame; hidden pickers own no hits.
    pub viewport: ratatui::layout::Rect,
}

/// What the active settings picker is collecting. Same shape as
/// `SettingsPromptIntent` but separate so the type system enforces that
/// only intents with a known candidate list reach the picker path.
#[derive(Clone, Copy, Debug)]
pub(super) enum SettingsPickerIntent {
    /// Pick an agent from the peer registry to add to the active session.
    /// Translates to `Command::AgentAdd` on submit, via the shared
    /// `PromptSubmit { AddSessionAgent }` arm.
    AddSessionAgent,
}

impl SettingsPicker {
    /// Indices into `candidates` whose entries case-insensitively contain
    /// `filter`. With empty filter this is `0..candidates.len()`.
    pub fn filtered(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.candidates.len()).collect();
        }
        let needle = self.filter.to_lowercase();
        self.candidates
            .iter()
            .enumerate()
            .filter(|(_, name)| name.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect()
    }

    /// Currently highlighted candidate name, if any.
    pub fn selected_name(&self) -> Option<&str> {
        let filtered = self.filtered();
        filtered
            .get(self.selected)
            .and_then(|i| self.candidates.get(*i))
            .map(|s| s.as_str())
    }
}

/// Read-only pending-folder/accepted-DB comparison with confirmed full reload.
pub(super) struct AgentDiffView {
    pub agent_name: String,
    pub db_id: eidetica::entry::ID,
    pub diff: chaz_core::agent_diff::AgentDiff,
    pub mode: AgentDiffMode,
    pub cursor: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AgentDiffMode {
    View,
    ConfirmReload,
}

/// Frozen view of an active session's meta + a few cached derivatives, taken
/// at the moment Session Settings opens. Keeps render code synchronous —
/// reading `SessionMeta` requires an `async` round-trip into the session DB.
/// Refreshed on `Action::SessionChanged` for the active tab so edits made
/// elsewhere (or via the Models passthrough) propagate without manual reload.
pub(super) struct SessionMetaSnapshot {
    pub session_db_id: String,
    pub model_pin: Option<String>,
    pub agent_models: HashMap<String, String>,
    pub agents: Vec<AgentRef>,
    pub host_agent_db_id: Option<String>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub entry_count: usize,
}

pub(super) enum ChatAction {
    CopyCommandResult,
    OpenJobs,
    OpenWorkers,
    OpenWorker(usize),
    OpenParent,
    OpenFork,
    PreviewFork(String),
    ConfirmFork(Box<chaz_core::session::forks::Preview>),
    OpenBranches,
    SelectBranch(chaz_core::session::ConversationPoint),
    Dispatch(Command),
    OpenPicker,
    /// Open the model picker scoped to `scope`. From `/models` and
    /// Session Settings → Models row Enter; the scope is decided by
    /// the caller and locked for the picker's lifetime.
    OpenModelPicker {
        scope: ModelPickerScope,
    },
    /// Open the Settings page in the given scope. From chat this is always
    /// `Session`; the `/settings` command in chat dispatches it that way.
    OpenSettings(SettingsScope),
    /// Open Session Settings landed on the Models page. Distinct from
    /// `OpenSettings(Session)` because `/models` shouldn't disturb
    /// `session_settings_index` for someone who navigated away from
    /// Models on a previous trip — it always jumps to the Models
    /// category.
    OpenModelsSettings,
    SendMessage(String),
}

pub(super) enum Overlay {
    CommandPalette(Box<command_palette::Palette>),
    Fork(Box<forks::Picker>),
    Branches {
        cursor: usize,
        at: eidetica::Snapshot,
    },
    Help {
        scroll: u16,
    },
    ContextHelp(HelpPage),
    SessionPreview(Box<session_preview::Preview>),
    /// Modal input for renaming a session. Submitting an empty string clears
    /// the alias (matches `/name` with no arg).
    RenamePrompt {
        session_db_id: String,
        title: String,
        input: String,
        cursor: usize,
    },
}

pub(super) enum HelpPage {
    Keys,
    Actions(usize),
    Commands { scroll: u16 },
}

#[derive(Clone, Copy)]
pub(super) enum HelpAction {
    Sessions,
    SessionSettings,
    Jobs,
    Commands,
}

impl HelpAction {
    const ALL: [Self; 4] = [
        Self::Sessions,
        Self::SessionSettings,
        Self::Jobs,
        Self::Commands,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Open session hub",
            Self::SessionSettings => "Open Session Settings",
            Self::Jobs => "Open jobs",
            Self::Commands => "Read slash command reference",
        }
    }
}

/// Inline slash-command completion popup state. Present only while the input
/// starts with `/` and at least one catalog command prefix-matches it (and the
/// user hasn't dismissed it with Esc for the current input).
pub(super) struct Completion {
    /// `(template, description)` pairs from the command catalog whose template
    /// prefix-matches the current input, case-insensitively.
    pub matches: Vec<(&'static str, &'static str)>,
    /// Index into `matches` of the highlighted row.
    pub selected: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClickTarget {
    OverlayDismiss,
    HelpCommand(&'static str),
    /// Accept completion row `i` into the input box.
    CompletionSelect(usize),
    FileSelect(usize),
    ApprovalApprove,
    ApprovalDeny,
    ApprovalApproveAll,
    /// Select session-list row `i` (display index is `i + 1` — the New
    /// session row is row 0).
    PickerSelect(usize),
    /// The virtual "New session" row at the top of the picker.
    PickerNew,
    /// Activate tab at the given index.
    TabActivate(usize),
    /// Close tab at the given index.
    TabClose(usize),
    /// Flip the per-entry expand override on the active tab's entry at the
    /// given index. Inverts against the tab's `expand_all` default, so the
    /// click always produces the opposite of whatever's currently rendered.
    ToggleEntryExpanded(usize),
    ToggleThinking(usize),
    ToggleToolRun(usize),
    ToggleToolItem(usize),
    OpenWorker(usize),
    OpenWorkers,
    OpenParent,
    /// Select a filtered model picker row from the painted catalog revision.
    ModelPickerSelect(usize, u64),
    /// Jump to Settings sidebar category `i` and pin focus to the sidebar.
    /// Index is into `PeerSettingsCategory::ALL` or `SessionSettingsCategory::ALL`
    /// depending on the active scope.
    SettingsSidebarItem(usize),
    /// Click inside the active category's inner list — sets focus to the
    /// detail pane and moves the per-category cursor to row `i`. Only
    /// emitted for categories that own an inner list.
    SettingsDetailRow(usize),
    /// Focus the visible read-only body without changing its selected entity.
    SettingsContent,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ClickRegion {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub target: ClickTarget,
}

impl ClickRegion {
    pub fn hit(&self, col: u16, row: u16) -> bool {
        col >= self.x && col < self.x + self.w && row >= self.y && row < self.y + self.h
    }
}

/// Per-session state. Each `Tab` wraps one eidetica session database plus the
/// UI state specific to viewing it (scroll position, pending approval, etc.).
pub(super) struct Tab {
    job: Option<jobs::JobTab>,
    pub session_db_id: String,
    pub session_db: eidetica::Database,
    pub entries: Vec<SessionEntry>,
    pub scroll_offset: u16,
    pub pending_approval: Option<ApprovalExchange>,
    pub active_turns: usize,
    pub current_agent: String,
    pub session_name: Option<String>,
    /// The model the runtime would actually use for this session's next
    /// turn, as resolved from session pins and the current agent/backend default.
    /// Refreshed on every draw; empty when no backends are configured.
    pub effective_model: String,
    /// Full roster of agents attached to this session, each with its
    /// resolved effective model and whether it is the designated host.
    /// Drives the multi-agent status-bar segment; for a single-agent
    /// session the bar falls back to `current_agent`/`effective_model` so
    /// its rendering stays byte-identical. Refreshed on session changes;
    /// the current agent's model also refreshes on draw.
    pub roster: Vec<RosterAgent>,
    /// The per-turn context budget (tokens) the runtime would target for the
    /// current agent's effective model — the model's resolved window, lowered
    /// by any per-agent cap, or the configured default when the window is
    /// unknown. Denominator for the status bar's numeric context pair. Refreshed on
    /// every draw from the runtime overlay and current agent cap.
    pub context_budget: usize,
    /// Session/per-agent pin, retaining any backend prefix. Kept separate from
    /// defaults so live agent edits can re-resolve unpinned models on draw.
    pub model_pin: Option<String>,
    /// Per-entry expand override (entry index → "opposite of the tab's
    /// `expand_all` default"). Empty by default; click on an entry's header
    /// row toggles its presence here.
    pub expanded_entries: HashSet<usize>,
    /// This session's expansion default: when true, tool calls / tool
    /// results / directives render their full content; when false (the
    /// default), they collapse to a one-line summary. Toggled by Ctrl+O or
    /// `/expand` for the active session only — every tab keeps its own.
    pub expand_all: bool,
    /// Backend-derived state refreshed off the input/render path, plus the
    /// transcript render cache. See [`refresh`].
    pub(in crate::bridge::tui) live: refresh::TabLive,
}

/// One attached agent as shown in the multi-agent status bar: its display
/// name, the model the runtime would actually use for it (per-agent pin →
/// session pin → agent default → backend default), and whether it is the
/// session's host agent (the un-mentioned-message responder).
#[derive(Clone)]
pub(super) struct RosterAgent {
    pub name: String,
    pub model: String,
    pub is_host: bool,
}

/// Build the status-bar roster for a session from its `SessionMeta`,
/// resolving each attached agent's effective model the same way the live
/// turn does (`SessionMeta::resolve_model_for_agent` → agent `default_model`
/// → `BackendManager::resolve_model_name`).
fn build_roster(
    server: &Server,
    backend: &BackendManager,
    meta: &SessionMeta,
    defaults: &HashMap<eidetica::entry::ID, components::Defaults>,
) -> Vec<RosterAgent> {
    meta.agents
        .iter()
        .map(|a| {
            let id = eidetica::entry::ID::parse(&a.db_id).ok();
            let (agent_default, _) =
                refresh::agent_defaults(server, defaults, &a.display_name, id.as_ref());
            let session_model = meta
                .resolve_model_for_agent(&a.display_name)
                .map(str::to_string);
            let model =
                backend.resolve_model_name(session_model.as_deref().or(agent_default.as_deref()));
            RosterAgent {
                name: a.display_name.clone(),
                model,
                is_host: meta.host_agent_db_id.as_deref() == Some(a.db_id.as_str()),
            }
        })
        .collect()
}

/// Short, human-distinguishable form of a session DB id, used for tab
/// titles, the status bar, and the picker. Session ids share a long common
/// leading prefix, so the first characters are useless for telling sessions
/// apart — show the *trailing* characters (the part that actually differs),
/// marked with a leading `…` so it's clear it's truncated.
pub(super) fn short_session_id(s: &str) -> String {
    let tail = s.rsplit(':').next().unwrap_or(s);
    let n = tail.chars().count();
    if n <= 8 {
        tail.to_string()
    } else {
        let suffix: String = tail.chars().skip(n - 8).collect();
        format!("…{suffix}")
    }
}

impl Tab {
    /// Title shown on the tab bar — session name if set, else a short id.
    pub fn title(&self) -> String {
        if self.job.is_some() {
            return jobs::clip(&jobs::tab_title(self), 32);
        }
        match &self.session_name {
            Some(name) => name.clone(),
            None => short_session_id(&self.session_db_id),
        }
    }
}

/// Width of the Settings category rail; the detail pane starts right of it.
pub(super) const SETTINGS_SIDEBAR_W: u16 = 16;

/// First visible row of each cursor-driven list in the TUI.
///
/// Held here rather than derived from the cursor so a list keeps its place
/// while the cursor moves inside the window — deriving it would snap the
/// window to the cursor on every keypress. Each list clamps its own entry to
/// the row count it just drew, so a list that shrinks self-corrects without an
/// explicit reset.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ListScroll {
    /// Row index into `App::picker_len()`; 0 is the virtual "New session" row.
    pub(super) picker: usize,
    /// Peer → Defaults agent list.
    pub(super) peer_defaults: usize,
    /// Peer → Agents list.
    pub(super) peer_agents: usize,
    /// Peer → MCP server list.
    pub(super) peer_mcp: usize,
    /// Session → Agents list.
    pub(super) session_agents: usize,
    /// Session → Models scope list.
    pub(super) session_models: usize,
}

struct ApprovalCode {
    approve_all: bool,
    digits: String,
    matched: usize,
}

pub(super) struct App {
    agent_defaults: HashMap<eidetica::entry::ID, components::Defaults>,
    agent_config_errors: HashMap<eidetica::entry::ID, String>,
    visible_peer_agents: std::ops::Range<usize>,
    jobs: jobs::JobsView,
    selection: selection::Selection,
    pub(super) mode: TuiMode,
    pub(super) overlay: Option<Overlay>,
    pub(super) click_regions: Vec<ClickRegion>,
    approval_input: Option<(u64, TuiMode)>,
    approval_scroll: view::approval::Scroll,
    approval_code: Option<ApprovalCode>,
    pub(super) input: String,
    command_input: Option<String>,
    creation: Option<creation::View>,
    pub(super) cursor: usize,
    paste: paste::Paste,
    inference: inference::State,
    files: file_completion::Files,
    /// Active slash-command completion popup, if any. Recomputed on every
    /// input edit (see `input::recompute_completion`).
    pub(super) completion: Option<Completion>,
    /// Set when the user dismisses the popup with Esc; suppresses re-opening
    /// until the input is edited again.
    pub(super) completion_dismissed: bool,
    pub(super) tabs: Vec<Tab>,
    pub(super) active_tab: usize,
    pub(super) agent_names: HashSet<String>,
    pub(super) should_quit: bool,
    pub(super) backend_available: bool,
    pub(super) backend_notice: Option<String>,
    pub(super) debug_mode: bool,
    /// Mirror of `Server::is_startup_ready`, refreshed each frame in `ui`.
    /// Drives the "⟳ reconciling agents…" status indicator on the fast-start
    /// path; the deferred at-startup work clears it once the gate opens.
    /// Defaults `true` so steady-state and tests show no indicator.
    pub(super) startup_ready: bool,
    pub(super) session_list: Vec<SessionInfo>,
    worker_groups: workers::Groups,
    workers_filter: Option<String>,
    /// Catalog rows retained by id so visible metadata requests never need to
    /// re-list the catalog.
    pub(super) session_indices: HashMap<String, SessionIndex>,
    row_fields: HashMap<String, components::RowFields>,
    pub(super) session_generation: u64,
    pub(super) session_catalog_loading: bool,
    pub(super) session_picker_error: Option<String>,
    /// One-shot result shown in the hub footer (a failed open or create);
    /// cleared by the next hub key.
    pub(super) hub_notice: Option<String>,
    /// Unsent composer text and cursor of each open conversation that is not
    /// focused. The focused one lives in `input`/`cursor`.
    drafts: HashMap<String, (String, usize, paste::Paste)>,
    session_row_errors: HashMap<String, String>,
    pub(super) picker_index: usize,
    /// Session rows actually visible in the last drawn picker frame. Requests
    /// run after drawing so input, catalog updates and resizes cannot use stale geometry.
    pub(super) picker_visible_rows: std::ops::Range<usize>,
    /// Scroll offsets for the cursor-driven lists — see [`ListScroll`].
    pub(super) scroll: ListScroll,
    /// Sorted snapshot of the model picker's contents — favorites
    /// (YAML-configured) followed by the live OpenRouter catalog when
    /// available. Repopulated when the picker opens. Sort order: current
    /// effective model first, then favorites alphabetical, then catalog
    /// alphabetical (catalog entries that duplicate a favorite id are
    /// dropped).
    pub(super) model_list: Vec<ModelInfo>,
    /// In-memory cache of the live provider catalog for this session, set the
    /// first time the picker pulls it and reused on subsequent opens (instant,
    /// no re-fetch). Never persisted — that's the whole point of the in-use
    /// model store. A refresh bypasses this cache, retaining last-good rows
    /// until a successful replacement; restart discards the in-memory cache.
    pub(super) session_catalog: Option<Vec<ModelInfo>>,
    /// Index into `model_picker_filtered`. `None` after an open catalog
    /// replacement loses the highlight, until the user selects a row again.
    pub(super) model_picker_index: Option<usize>,
    /// Invalidates hit regions from before an open catalog replacement.
    pub(super) model_picker_catalog_revision: u64,
    /// Indices into `model_list` that survive the current `model_search`
    /// filter, ordered by fuzzy-match score (best first) when there's a
    /// query, or in `model_list` order when the query is empty.
    pub(super) model_picker_filtered: Vec<usize>,
    /// Top row of the visible scroll window into `model_picker_filtered`.
    /// Clamped each frame to keep the selected row visible.
    pub(super) model_picker_scroll: u16,
    /// Live fuzzy-search query. Edited in place by typing in the picker;
    /// matched against the searchable text of each model (id + capability
    /// labels like "vision audio image-gen").
    pub(super) model_search: String,
    /// Reusable nucleo matcher — keeps internal scratch buffers across
    /// keystrokes so per-character recompute stays cheap.
    pub(super) model_picker_matcher: nucleo_matcher::Matcher,
    /// YAML-configured models held aside so a force-refresh doesn't
    /// briefly drop them from the visible list while the network call is
    /// in flight. Catalog enrichment patches missing prices/capabilities
    /// on these favorites by id-matching against the live catalog before
    /// the merged `model_list` is rebuilt.
    pub(super) model_picker_favorites: Vec<ModelInfo>,
    /// True while a background catalog fetch is in flight. The fetching hint
    /// can coexist with last-good rows retained from an earlier load.
    pub(super) model_picker_loading: bool,
    model_catalog_task: Option<supervised::Task<()>>,
    model_catalog_ticket: u64,
    /// Set when the last fetch failed; cleared on a successful retry.
    pub(super) model_picker_error: Option<String>,
    /// Scope the picker is editing. Set at open time from the caller
    /// (`/models` → Models page → row cursor). Decides whether Enter
    /// dispatches `Command::Model` (session-wide pin) or
    /// `Command::AgentModel` (per-agent override). Defaults to
    /// `Session` outside an open picker.
    pub(super) model_picker_scope: ModelPickerScope,
    /// Pin snapshot for the active scope, taken when the picker opened.
    /// Drives the `(current)` annotation on the matching list row
    /// without re-reading meta on every keystroke. `None` when the
    /// scope has no pin.
    pub(super) model_picker_current_pin: Option<String>,
    /// Snapshot of the active session's `SessionMeta` taken when Session
    /// Settings opens (and refreshed on `Action::SessionChanged` for the
    /// active tab). Lets the Session-side category renderers read the meta
    /// without doing async work mid-frame. `None` outside Session Settings.
    pub(super) session_settings_snapshot: Option<SessionMetaSnapshot>,
    peer_pages: peer_pages::Pages,
    session_pages: session_pages::Pages,
    /// Sub-cursor inside the Peer → Agents list. Cycles with ↑↓ while
    /// that category is selected; clamped each frame to the live agent
    /// count. Persists across category switches so the user lands back
    /// where they were.
    pub(super) peer_agents_cursor: usize,
    /// Sorted snapshot of `server.agents().names()` refreshed at the
    /// top of each `view::ui` frame while Peer Settings is up. The
    /// Peer→Agents view and the input handler both index into this so
    /// the cursor row always points at the same agent in both places.
    pub(super) peer_agents_names: Vec<String>,
    extension_agent_targets: Vec<field_sheet::Target>,
    /// Snapshot of `server.default_agents()` for the Peer→Defaults
    /// editor. Refreshed at the top of each frame so DB writes /
    /// `set_default_agents` calls show up live. Order is the persisted
    /// order — first entry is the routing host.
    pub(super) peer_defaults: Vec<String>,
    /// Sub-cursor inside the Peer → Defaults list. Clamped to live
    /// length each render; persists across category switches.
    pub(super) peer_defaults_cursor: usize,
    /// Snapshot of `server.mcp_registry().snapshot()` refreshed at the
    /// top of each frame while Peer Settings is up. Sorted by server
    /// name. The Peer→MCP view and input handler both index into this
    /// so the cursor row always points at the same server in both
    /// places.
    pub(super) peer_mcp_servers: Vec<chaz_core::mcp::McpRegistryEntry>,
    /// Monotonic ticket source for background tab refreshes; see
    /// [`refresh`] for how tickets reject stale results.
    pub(super) refresh_ticket: u64,
    pub(super) navigation_generation: u64,
    pub(in crate::bridge::tui) operations: operations::Operations,
    #[cfg(test)]
    branch_fixture: Option<Arc<chaz_core::session::PathFixture>>,
    /// Sub-cursor inside the Session → Models row list (row 0 =
    /// Session pin, rows 1..n = each attached agent). Drives which
    /// scope `Enter` opens the picker for. Clamped to live length
    /// each render.
    pub(super) session_models_cursor: usize,
    // Once this Settings visit has seen a scoped observation, losing it must
    // not reinterpret the same button or cursor as a legacy write target.
    scoped_models_seen: bool,
    /// Sub-cursor inside the Peer → MCP list. Clamped to live length
    /// each render; persists across category switches.
    pub(super) peer_mcp_cursor: usize,
    /// Sub-cursor inside the Session → Agents list (`meta.agents`). Same
    /// semantics as `peer_agents_cursor`.
    pub(super) session_agents_cursor: usize,
    /// Bottom-strip inline prompt active in the current Settings page.
    /// `Some` while the user is typing; `None` otherwise. Keys route to
    /// the prompt instead of category navigation when set.
    pub(super) settings_prompt: Option<SettingsPrompt>,
    /// Bottom-strip picker active in the current Settings page. Mutually
    /// exclusive with `settings_prompt` — opening one clears the other.
    /// Keys route to the picker (filter typing + ↑↓ + Enter) when set.
    pub(super) settings_picker: Option<SettingsPicker>,
    /// Peer→Agents yaml↔DB diff/merge modal. `Some` while open; takes over
    /// the Agents detail pane and routes keys to its own handler. Mutually
    /// exclusive with the prompt/picker.
    pub(super) agent_diff: Option<AgentDiffView>,
    /// Declared extension preference sheet; owns keys while open.
    pub(in crate::bridge::tui) field_sheet: Option<field_sheet::Sheet>,
    /// One-shot status line shown in the Settings status strip in place
    /// of the regular hints. Set by action keys (`[r]` reload, `[d]`
    /// remove, etc.) to confirm what just happened; cleared on the next
    /// navigation keypress.
    pub(super) settings_status: Option<String>,
    /// Mode to restore when the model picker closes (Esc or selection).
    /// Set when the picker opens; used so opening the picker from inside
    /// Session Settings returns there rather than dumping the user back
    /// to Chat. Defaults to Chat — the historical behavior — when the
    /// picker is opened from chat-mode.
    pub(super) model_picker_caller: TuiMode,
    /// Mode to restore when the user hits Esc inside a Settings page.
    /// Set on entry to Settings; cleared on exit. One step deep — Settings
    /// pages don't nest into other modes that would need a real stack.
    pub(super) settings_return: Option<TuiMode>,
    /// Index into `PeerSettingsCategory::ALL` of the active category in
    /// Peer Settings. Persists across enter/exit so the user lands where
    /// they last were.
    pub(super) peer_settings_index: usize,
    /// Index into `SessionSettingsCategory::ALL` of the active category in
    /// Session Settings.
    pub(super) session_settings_index: usize,
    /// Which pane in the active Settings page owns ↑↓ / Enter input.
    /// Reset to `Category` on `open_settings`; flipped by Right / Enter,
    /// Left, or a click that lands inside the corresponding region.
    pub(super) settings_focus: SettingsFocus,
    pub(super) settings_layout: SettingsLayout,
    pub(super) settings_reader: SettingsReader,
    /// Actual visible row slots, excluding the list header and footer.
    pub(super) settings_list_area: Option<ratatui::layout::Rect>,
}

impl App {
    /// An app focused on one open conversation.
    #[cfg(test)]
    fn new(agent_names: HashSet<String>, initial_tab: Tab) -> Self {
        let mut app = Self::hub(agent_names);
        app.push_tab(initial_tab);
        app.mode = TuiMode::Chat;
        app
    }

    /// The launch state: the session hub with no conversation open.
    fn hub(agent_names: HashSet<String>) -> Self {
        Self {
            agent_defaults: HashMap::new(),
            agent_config_errors: HashMap::new(),
            visible_peer_agents: 0..0,
            jobs: jobs::JobsView::default(),
            selection: selection::Selection::default(),
            mode: TuiMode::SessionPicker,
            overlay: None,
            click_regions: Vec::new(),
            approval_input: None,
            approval_scroll: view::approval::Scroll::default(),
            approval_code: None,
            input: String::new(),
            command_input: None,
            creation: None,
            cursor: 0,
            paste: paste::Paste::default(),
            inference: inference::State::default(),
            files: file_completion::Files::default(),
            completion: None,
            completion_dismissed: false,
            tabs: Vec::new(),
            active_tab: 0,
            agent_names,
            should_quit: false,
            backend_available: true,
            backend_notice: None,
            debug_mode: false,
            startup_ready: true,
            session_list: Vec::new(),
            worker_groups: Default::default(),
            workers_filter: None,
            session_indices: HashMap::new(),
            row_fields: HashMap::new(),
            session_generation: 0,
            session_catalog_loading: false,
            session_picker_error: None,
            hub_notice: None,
            drafts: HashMap::new(),
            session_row_errors: HashMap::new(),
            picker_index: 0,
            picker_visible_rows: 0..0,
            scroll: ListScroll::default(),
            model_list: Vec::new(),
            session_catalog: None,
            model_picker_index: Some(0),
            model_picker_catalog_revision: 0,
            model_picker_filtered: Vec::new(),
            model_picker_scroll: 0,
            model_search: String::new(),
            model_picker_matcher: nucleo_matcher::Matcher::new(nucleo_matcher::Config::DEFAULT),
            model_picker_favorites: Vec::new(),
            model_picker_loading: false,
            model_catalog_task: None,
            model_catalog_ticket: 0,
            model_picker_error: None,
            model_picker_scope: ModelPickerScope::Session,
            model_picker_current_pin: None,
            session_settings_snapshot: None,
            peer_pages: peer_pages::Pages::default(),
            session_pages: session_pages::Pages::default(),
            settings_return: None,
            peer_settings_index: 0,
            session_settings_index: 0,
            peer_agents_cursor: 0,
            peer_agents_names: Vec::new(),
            extension_agent_targets: Vec::new(),
            peer_defaults: Vec::new(),
            peer_defaults_cursor: 0,
            peer_mcp_servers: Vec::new(),
            refresh_ticket: 0,
            navigation_generation: 0,
            operations: operations::Operations::default(),
            #[cfg(test)]
            branch_fixture: None,
            peer_mcp_cursor: 0,
            session_models_cursor: 0,
            scoped_models_seen: false,
            session_agents_cursor: 0,
            settings_prompt: None,
            settings_picker: None,
            agent_diff: None,
            field_sheet: None,
            settings_status: None,
            model_picker_caller: TuiMode::Chat,
            settings_focus: SettingsFocus::Category,
            settings_layout: SettingsLayout::default(),
            settings_reader: SettingsReader::default(),
            settings_list_area: None,
        }
    }

    pub(super) fn settings_too_small(&self) -> bool {
        self.settings_layout == SettingsLayout::TooSmall
            && (matches!(self.mode, TuiMode::Settings(_))
                || (self.mode == TuiMode::ModelPicker
                    && matches!(self.model_picker_caller, TuiMode::Settings(_))))
    }

    /// Enter Settings in `scope`, remembering `from` so Esc returns there.
    /// No-op when already in Settings (avoids clobbering the return-to mode
    /// if `Ctrl+S` is hit twice).
    pub(super) fn open_settings(&mut self, scope: SettingsScope, from: TuiMode) {
        if matches!(self.mode, TuiMode::Settings(_))
            || (scope == SettingsScope::Session
                && self.current().is_some_and(|tab| tab.live.pinned_observer))
        {
            return;
        }
        self.settings_reader = SettingsReader::default();
        self.settings_list_area = None;
        self.field_sheet = None;
        self.scoped_models_seen = false;
        self.inference.close_models();
        self.settings_return = Some(from);
        self.settings_focus = SettingsFocus::Category;
        self.mode = TuiMode::Settings(scope);
    }

    /// Exit Settings, returning to whichever mode opened it (defaulting to
    /// Chat if the return-to slot was somehow empty).
    pub(super) fn close_settings(&mut self) {
        let back = self.settings_return.take().unwrap_or(TuiMode::Chat);
        self.mode = back;
        // Drop any transient Settings sub-state so re-entry starts clean.
        self.agent_diff = None;
        self.field_sheet = None;
        self.scoped_models_seen = false;
        self.inference.close_models();
        self.settings_reader = SettingsReader::default();
        self.settings_list_area = None;
        self.click_regions.clear();
    }

    /// Refresh before rendering/input, including while a submodal covers the body.
    /// A replacement at the same numeric cursor is still a different reader.
    pub(super) fn sync_settings_reader(&mut self, scope: SettingsScope) {
        let category = self.settings_index(scope);
        let entity = match scope {
            SettingsScope::Peer => match PeerSettingsCategory::ALL.get(category) {
                Some(PeerSettingsCategory::Agents) => self
                    .peer_agents_names
                    .get(
                        self.peer_agents_cursor
                            .min(self.peer_agents_names.len().saturating_sub(1)),
                    )
                    .cloned(),
                Some(PeerSettingsCategory::Mcp) => self
                    .peer_mcp_servers
                    .get(
                        self.peer_mcp_cursor
                            .min(self.peer_mcp_servers.len().saturating_sub(1)),
                    )
                    .map(|e| e.name.clone()),
                _ => None,
            },
            SettingsScope::Session => self.current().map(|tab| tab.session_db_id.clone()),
        };
        let identity = SettingsReaderIdentity {
            scope,
            category,
            entity,
        };
        if self.settings_reader.identity.as_ref() != Some(&identity) {
            self.settings_reader = SettingsReader {
                identity: Some(identity),
                ..Default::default()
            };
        }
    }

    pub(super) fn settings_category_count(&self, scope: SettingsScope) -> usize {
        match scope {
            SettingsScope::Peer => PeerSettingsCategory::ALL.len(),
            SettingsScope::Session => SessionSettingsCategory::ALL.len(),
        }
    }

    pub(super) fn settings_index(&self, scope: SettingsScope) -> usize {
        match scope {
            SettingsScope::Peer => self.peer_settings_index,
            SettingsScope::Session => self.session_settings_index,
        }
    }

    pub(super) fn set_settings_index(&mut self, scope: SettingsScope, idx: usize) {
        let n = self.settings_category_count(scope);
        if n == 0 {
            return;
        }
        let clamped = idx.min(n - 1);
        if self.settings_index(scope) != clamped {
            self.settings_reader = SettingsReader::default();
            self.settings_list_area = None;
        }
        match scope {
            SettingsScope::Peer => self.peer_settings_index = clamped,
            SettingsScope::Session => self.session_settings_index = clamped,
        }
    }

    /// The focused conversation. Only conversation-scoped modes (Chat,
    /// Session Settings, a session-scoped model picker) may call this; the
    /// hub and Peer Settings run with no conversation open.
    pub(super) fn active(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }

    pub(super) fn active_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active_tab]
    }

    /// Toggle the active session's tool-expansion default (Ctrl+O /
    /// `/expand`). Session-local: only this tab's rendering changes; every
    /// other open session keeps its own setting.
    pub(super) fn toggle_expand_all(&mut self) {
        let tab = self.active_mut();
        tab.expand_all = !tab.expand_all;
    }

    /// Admission must not capture a known-dead per-tab DB after the global
    /// runtime has recovered. Cached/local UI remains usable while it reopens.
    fn backend_ready(&self) -> bool {
        self.backend_available
            && (matches!(
                self.mode,
                TuiMode::NewSession
                    | TuiMode::Jobs
                    | TuiMode::SessionPicker
                    | TuiMode::Settings(SettingsScope::Peer)
            ) || (self.mode == TuiMode::ModelPicker
                && matches!(self.model_picker_scope, ModelPickerScope::AgentGlobal(_)))
                || self.current().is_none_or(|tab| !tab.live.unbound))
    }

    /// The focused conversation, if any is open.
    pub(super) fn current(&self) -> Option<&Tab> {
        self.tabs.get(self.active_tab)
    }

    pub(super) fn current_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active_tab)
    }

    /// Only conversation-scoped views navigate with their selected tab.
    /// Installing the first tab in the background must not invalidate a newer
    /// hub open request merely because `current()` now has a cached tab.
    fn focused_incarnation(&self) -> Option<u64> {
        let scoped = matches!(
            self.mode,
            TuiMode::Chat | TuiMode::Settings(SettingsScope::Session)
        ) || (self.mode == TuiMode::ModelPicker
            && !matches!(self.model_picker_scope, ModelPickerScope::AgentGlobal(_)));
        scoped
            .then(|| self.current())
            .flatten()
            .map(|t| t.live.incarnation)
    }

    /// Whether the focused conversation is waiting on a tool approval.
    pub(super) fn has_pending_approval(&self) -> bool {
        self.current()
            .is_some_and(|tab| tab.pending_approval.is_some())
    }

    fn approval_context(&self) -> Option<(u64, TuiMode)> {
        let tab = self.current()?;
        (tab.pending_approval.is_some()
            && matches!(self.mode, TuiMode::Chat | TuiMode::Settings(_))
            && self.overlay.is_none()
            && !self.settings_too_small())
        .then_some((tab.live.incarnation, self.mode))
    }

    fn visible_approval(&self) -> Option<(u64, TuiMode)> {
        self.click_regions
            .iter()
            .any(|r| {
                matches!(
                    r.target,
                    ClickTarget::ApprovalApprove
                        | ClickTarget::ApprovalDeny
                        | ClickTarget::ApprovalApproveAll
                )
            })
            .then(|| self.approval_context())
            .flatten()
    }

    // Both normal frames and the mid-batch mouse redraw can hide a prompt.
    fn reconcile_approval_frame(&mut self) -> Option<(u64, TuiMode)> {
        let visible = self.visible_approval();
        if visible.is_none() || (self.approval_input.is_some() && self.approval_input != visible) {
            self.disarm_approval();
        }
        visible
    }

    fn disarm_approval(&mut self) {
        self.approval_input = None;
        self.approval_code = None;
    }

    fn install_approval(&mut self, idx: usize, exchange: ApprovalExchange) {
        if idx == self.active_tab {
            self.disarm_approval();
            self.approval_scroll = Default::default();
        }
        self.tabs[idx].pending_approval = Some(exchange);
    }

    /// Focus tab `i`, parking the outgoing conversation's unsent draft and
    /// restoring the incoming one's.
    pub(super) fn set_active_tab(&mut self, i: usize) {
        if i >= self.tabs.len() || (i == self.active_tab && self.current().is_some()) {
            return;
        }
        self.inference = Default::default();
        if let Some(id) = self.current().map(|tab| tab.session_db_id.clone()) {
            let draft = (
                std::mem::take(&mut self.input),
                self.cursor,
                std::mem::take(&mut self.paste),
            );
            if draft.0.is_empty() {
                self.drafts.remove(&id);
            } else {
                self.drafts.insert(id, draft);
            }
        }
        self.navigation_generation += 1;
        self.active_tab = i;
        self.restore_draft();
    }

    fn restore_draft(&mut self) {
        self.approval_scroll = Default::default();
        self.files.reset();
        let draft = self
            .current()
            .map(|tab| tab.session_db_id.clone())
            .and_then(|id| self.drafts.remove(&id));
        (self.input, self.cursor, self.paste) = draft.unwrap_or_default();
        self.completion = None;
        self.completion_dismissed = false;
        input::recompute_completion(self);
    }

    /// Open a conversation view and focus it with an empty composer.
    pub(super) fn push_tab(&mut self, tab: Tab) {
        self.insert_tab(tab);
        self.set_active_tab(self.tabs.len() - 1);
    }

    /// Install observation state without stealing focus from a newer view.
    fn insert_tab(&mut self, mut tab: Tab) {
        tab.live.input_retry = self
            .jobs
            .publications
            .entry(tab.session_db_id.clone())
            .or_insert_with(|| tab.live.input_retry.clone())
            .clone();
        self.refresh_ticket += 1;
        tab.live.incarnation = self.refresh_ticket;
        let observed = tab.live.observation.is_some();
        self.tabs.push(tab);
        if observed {
            project_open_row(self, self.tabs.len() - 1);
        }
    }

    /// Close one conversation view. The stored session, its attachments and
    /// any running turn are untouched; a closed view's draft is discarded.
    pub(super) fn close_tab_at(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        self.navigation_generation += 1;
        let closed = self.tabs.remove(i);
        self.drafts.remove(&closed.session_db_id);
        if i == self.active_tab {
            self.inference = Default::default();
            self.input.clear();
            self.cursor = 0;
            self.active_tab = i.min(self.tabs.len().saturating_sub(1));
            self.restore_draft();
        } else if i < self.active_tab {
            self.active_tab -= 1;
        }
        self.ensure_view();
    }

    /// Restore the view contract immediately after a mutation, before any
    /// next batched handler or pre-click draw can access a conversation.
    fn ensure_view(&mut self) -> bool {
        let session_editor = self.mode == TuiMode::Settings(SettingsScope::Session)
            || (self.mode == TuiMode::ModelPicker
                && !matches!(self.model_picker_scope, ModelPickerScope::AgentGlobal(_)));
        if session_editor && self.current().is_some_and(|tab| tab.live.pinned_observer) {
            // Rebinding can discover v2 while an ordinary editor is open.
            // Retire its UI state without touching the conversation draft.
            self.close_settings();
            self.mode = TuiMode::Chat;
            self.session_settings_snapshot = None;
            self.settings_prompt = None;
            self.settings_picker = None;
            self.overlay = None;
            return true;
        }
        let needs_conversation = match self.mode {
            TuiMode::Chat | TuiMode::Settings(SettingsScope::Session) => true,
            TuiMode::ModelPicker => {
                !matches!(self.model_picker_scope, ModelPickerScope::AgentGlobal(_))
            }
            TuiMode::NewSession
            | TuiMode::Jobs
            | TuiMode::SessionPicker
            | TuiMode::Settings(SettingsScope::Peer) => false,
        };
        if self.tabs.is_empty() && needs_conversation {
            self.settings_return = None;
            self.session_settings_snapshot = None;
            open_session_picker(self);
            true
        } else {
            false
        }
    }

    /// Find a tab hosting the given session DB id, if any.
    pub(super) fn tab_index_for(&self, session_db_id: &str) -> Option<usize> {
        self.tabs
            .iter()
            .position(|t| t.session_db_id == session_db_id)
    }

    /// Number of selectable rows in the session picker: a virtual "New
    /// session" row at index 0, then one row per known session.
    pub(super) fn picker_len(&self) -> usize {
        self.session_list.len() + 1
    }

    /// Retire the current hub route and any deliveries queued for it.
    pub(super) fn retire_picker(&mut self) {
        self.session_catalog_loading = false;
        self.session_generation = self.session_generation.wrapping_add(1);
    }

    /// Resolve the highlighted picker row to a dispatch token: the
    /// `"__new__"` sentinel for the top row, otherwise the session's db id.
    pub(super) fn picker_selection(&self) -> String {
        match self.picker_index.checked_sub(1) {
            None => "__new__".to_string(),
            Some(i) => self
                .session_list
                .get(i)
                .map(|s| s.session_db_id.clone())
                .unwrap_or_else(|| "__new__".to_string()),
        }
    }

    /// Seed the picker with YAML-configured "favorites" and the pin
    /// snapshot for the caller-selected scope. Called when the picker
    /// opens; catalog rows arrive asynchronously via
    /// `Action::ModelsFetched`. The scope is locked at open time —
    /// users pick which scope to edit before the picker mounts (via
    /// the Models settings row list), so there's no in-picker scope
    /// cycling.
    pub(super) fn seed_model_picker(
        &mut self,
        backend: &BackendManager,
        current_pin: Option<String>,
        scope: ModelPickerScope,
    ) {
        self.model_picker_favorites = backend.list_known_models_with_info();
        self.model_picker_error = None;
        self.model_search.clear();
        self.model_picker_scroll = 0;
        self.model_picker_index = Some(self.model_picker_index.unwrap_or(0));

        self.model_picker_current_pin = current_pin;
        self.model_picker_scope = scope;

        self.rebuild_model_list(Vec::new());
    }

    /// Active scope's pin: the model id currently set in the scope
    /// the picker is editing. `None` when no model is pinned in that
    /// scope. Used to render the `(current)` indicator and the
    /// floating-active sort.
    pub(super) fn active_scope_pin(&self) -> Option<&str> {
        self.model_picker_current_pin.as_deref()
    }

    fn model_pin_for(&self, server: &Server, scope: &ModelPickerScope) -> Option<String> {
        match scope {
            ModelPickerScope::Session => self.current()?.live.meta.model.clone(),
            ModelPickerScope::Agent(name) => {
                self.current()?.live.meta.agent_models.get(name).cloned()
            }
            ModelPickerScope::AgentGlobal(name) => {
                components::default_model(self, server, name).flatten()
            }
        }
    }

    fn update_picker_pin(&mut self, server: &Server) {
        if self.mode == TuiMode::ModelPicker {
            self.model_picker_current_pin = self.model_pin_for(server, &self.model_picker_scope);
        }
    }

    /// Merge favorites with a catalog list. Favorites pinned at top;
    /// catalog entries duplicating a favorite id are dropped (but the
    /// catalog row's pricing/capabilities are folded into the favorite
    /// first so YAML-declared models still show full prices). The active
    /// scope's pin floats to the very top regardless of which list it
    /// came from — so when the user cycles scopes, that scope's pinned
    /// model jumps to row 0.
    pub(super) fn rebuild_model_list(&mut self, catalog: Vec<ModelInfo>) {
        let current = self
            .active_scope_pin()
            .map(str::to_string)
            .or_else(|| self.current().map(|tab| tab.effective_model.clone()))
            .unwrap_or_default();

        let catalog_by_id: std::collections::HashMap<String, &ModelInfo> =
            catalog.iter().map(|m| (m.id.clone(), m)).collect();

        // Enrich each favorite with catalog data for whichever fields the
        // YAML left blank. Catalog pricing/capability data wins on absent
        // fields; YAML keeps precedence where set so user-overrides hold.
        let mut favs: Vec<ModelInfo> = self
            .model_picker_favorites
            .iter()
            .map(|fav| match catalog_by_id.get(&fav.id) {
                None => fav.clone(),
                Some(cat) => ModelInfo {
                    id: fav.id.clone(),
                    price_input: fav.price_input.or(cat.price_input),
                    price_output: fav.price_output.or(cat.price_output),
                    price_cache_read: fav.price_cache_read.or(cat.price_cache_read),
                    price_cache_write: fav.price_cache_write.or(cat.price_cache_write),
                    cache_lifetime_seconds: fav
                        .cache_lifetime_seconds
                        .or(cat.cache_lifetime_seconds),
                    input_modalities: if fav.input_modalities.is_empty() {
                        cat.input_modalities.clone()
                    } else {
                        fav.input_modalities.clone()
                    },
                    output_modalities: if fav.output_modalities.is_empty() {
                        cat.output_modalities.clone()
                    } else {
                        fav.output_modalities.clone()
                    },
                    context_window: fav.context_window.or(cat.context_window),
                },
            })
            .collect();
        favs.sort_by(|a, b| a.id.cmp(&b.id));

        let fav_ids: std::collections::HashSet<String> =
            favs.iter().map(|m| m.id.clone()).collect();
        let mut catalog_only: Vec<ModelInfo> = catalog
            .into_iter()
            .filter(|m| !fav_ids.contains(&m.id))
            .collect();
        catalog_only.sort_by(|a, b| a.id.cmp(&b.id));

        let mut out: Vec<ModelInfo> = Vec::new();
        out.extend(favs);
        out.extend(catalog_only);

        // Floating-active sort applied after merge so the current model
        // appears at the top whether it lives in favorites or catalog.
        out.sort_by(|a, b| {
            let a_active = a.id == current;
            let b_active = b.id == current;
            match (a_active, b_active) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => std::cmp::Ordering::Equal,
            }
        });

        self.model_list = out;
        self.recompute_model_filter();
    }

    /// Recompute `model_picker_filtered` from `model_search` against
    /// `model_list`. Empty query keeps `model_list` order verbatim;
    /// non-empty query keeps only rows the matcher scores positively,
    /// sorted by descending score.
    pub(super) fn recompute_model_filter(&mut self) {
        use nucleo_matcher::Utf32String;
        use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};

        let prev_selected_idx = self
            .model_picker_index
            .and_then(|index| self.model_picker_filtered.get(index))
            .copied();

        if self.model_search.is_empty() {
            self.model_picker_filtered = (0..self.model_list.len()).collect();
        } else {
            let pattern = Pattern::parse(
                &self.model_search,
                CaseMatching::Ignore,
                Normalization::Smart,
            );
            // Trick: parse_into uses `AtomKind::Fuzzy` by default which is
            // exactly what we want — same scoring fzf uses. No retyping
            // needed unless we want exact/prefix modes later.
            let _ = AtomKind::Fuzzy;

            let mut scored: Vec<(usize, u32)> = self
                .model_list
                .iter()
                .enumerate()
                .filter_map(|(i, m)| {
                    let haystack = Utf32String::from(model_searchable(m));
                    pattern
                        .score(haystack.slice(..), &mut self.model_picker_matcher)
                        .map(|score| (i, score))
                })
                .collect();
            // Higher score first; break ties by original list order so the
            // current/favorites pinning stays stable.
            scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            self.model_picker_filtered = scored.into_iter().map(|(i, _)| i).collect();
        }

        // Preserve cursor on the same model where possible, else snap to top.
        if self.model_picker_index.is_some() {
            self.model_picker_index = Some(
                prev_selected_idx
                    .and_then(|orig| self.model_picker_filtered.iter().position(|&i| i == orig))
                    .unwrap_or(0),
            );
        }
        self.model_picker_scroll = 0;
    }

    /// Resolve the currently highlighted picker row to its model id, if any.
    pub(super) fn model_picker_selection(&self) -> Option<String> {
        self.model_picker_filtered
            .get(self.model_picker_index?)
            .and_then(|&i| self.model_list.get(i))
            .map(|m| m.id.clone())
    }
}

fn init_terminal() -> anyhow::Result<Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>> {
    crossterm::terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    crossterm::execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let terminal = Terminal::new(backend)?;
    Ok(terminal)
}

fn restore_terminal() {
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = crossterm::execute!(
        io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    );
}

pub(super) struct Observation {
    pub id: u64,
    active_tool: Option<tokio::sync::watch::Receiver<Option<Arc<str>>>>,
    watch: presentation::SessionWatch,
    _forwarder: Option<supervised::Task<()>>,
}

impl Tab {
    fn active_tool(&self) -> Option<Arc<str>> {
        if self.job.is_some()
            || self.live.worker_observer
            || self.live.pinned_observer
            || self.live.branch.is_some()
            || self.live.unbound
        {
            return None;
        }
        self.live
            .observation
            .as_ref()?
            .active_tool
            .as_ref()?
            .borrow()
            .clone()
    }
}

/// Register a session DB with the server and wire up per-tab notify and
/// approval forwarding. The raw approval channel given to the server is
/// per-session; a spawned forwarder tags each approval with the session_db_id
/// and pushes into the shared TUI approval channel.
async fn setup_session(
    server: &Server,
    session_db: &eidetica::Database,
    mut backend: BackendManager,
    approval_tx: mpsc::Sender<TaggedApproval>,
    notify_tx: presentation::Sender,
    pinned_only: bool,
) -> anyhow::Result<Observation> {
    let session_db_id = session_db.root_id().to_string();

    anyhow::ensure!(
        !chaz_core::session::jobs::is_job_session(session_db).await,
        "job sessions must be opened as observers"
    );
    anyhow::ensure!(
        !chaz_core::session::workers::is_worker_session(session_db).await?
            && !server
                .registry()
                .is_indexed_worker_session(&session_db_id)
                .await?,
        "Worker sessions must be opened as observers"
    );
    let history = Session::history(session_db).await?;
    if pinned_only || history.has_pinned_client_descriptor().await? {
        let watch = presentation::SessionWatch::open_pinned(session_db, notify_tx, server).await?;
        return Ok(Observation {
            id: presentation::next_id(),
            active_tool: None,
            watch,
            _forwarder: None,
        });
    }
    // Never register a path Session with the linear executor/catch-up route.
    if history.has_conversation_paths().await? {
        let watch = presentation::SessionWatch::open(session_db, notify_tx, false).await?;
        return Ok(Observation {
            id: presentation::next_id(),
            active_tool: None,
            watch,
            _forwarder: None,
        });
    }
    drop(history);
    let executor = server.is_executor_authorized();
    if executor {
        server.load_session_entities(session_db).await?;
    } else {
        server
            .load_session_entities_for_observation(session_db)
            .await?;
    }
    let observation_id = presentation::next_id();
    let active_tool = executor.then(|| backend.observe_active_tool(session_db_id.clone()));
    let forwarder = if executor {
        // Per-session raw approval channel → tagged forward to shared channel.
        let (raw_tx, mut raw_rx) = mpsc::channel::<ApprovalExchange>(8);
        let forwarder_id = session_db_id.clone();
        let forwarder_tx = approval_tx.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(ex) = raw_rx.recv().await {
                if forwarder_tx
                    .send((forwarder_id.clone(), observation_id, ex))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let forwarder = supervised::Task(forwarder);
        server
            .register_session(session_db, backend, None, Some(raw_tx))
            .await?;
        Some(forwarder)
    } else {
        server
            .watch_session(session_db, backend, None, None)
            .await?;
        None
    };
    let watch = presentation::SessionWatch::open(session_db, notify_tx, false).await?;
    Ok(Observation {
        id: observation_id,
        active_tool,
        watch,
        _forwarder: forwarder,
    })
}

/// `--session NAME`: reopen the session with that name, or create and name
/// one. An existing name that fails to open is an error, never a reason to
/// create a second session or fall back to another conversation.
async fn open_named_session(server: &Server, name: &str) -> anyhow::Result<eidetica::Database> {
    use anyhow::Context as _;
    if let Some(id) = server.registry().find_by_name(name).await? {
        let (_conv_id, db) = server
            .registry()
            .open_session_for_inspection(&id)
            .await
            .with_context(|| format!("Failed to open session '{name}'"))?;
        return Ok(db);
    }
    let (_conv_id, db) = server.registry().create_session(Some("tui")).await?;
    let session_db_id = db.root_id().to_string();
    server
        .registry()
        .set_session_name(&session_db_id, name.to_string())
        .await
        .with_context(|| format!("Failed to name new session '{name}'"))?;
    // Mirror routing reality in `meta.agents`, as `--print --session` does.
    server.auto_attach_default_agent(&session_db_id).await;
    Ok(db)
}

/// Resolve the conversation a launch opens directly: the named session, a new
/// one for a bare prompt, or none for the hub.
async fn launch_session(
    server: &Arc<Server>,
    session: Option<&str>,
    prompt: bool,
) -> anyhow::Result<Option<eidetica::Database>> {
    if let Some(name) = session {
        return open_named_session(server, name).await.map(Some);
    }
    if !prompt {
        return Ok(None);
    }
    match commands::dispatch_without_session(Command::NewSession(None), server).await {
        Ok(CommandOutcome::SessionSwitched(switch)) => Ok(Some(switch.db)),
        Ok(CommandOutcome::Error(e)) => anyhow::bail!(e),
        _ => anyhow::bail!("Failed to create a session for the prompt"),
    }
}

/// Compose the haystack the fuzzy matcher scores against for a given
/// model. The id is the primary key, but we also fold in capability
/// labels (`vision`, `audio`, `video`, `image-gen`, `audio-gen`) so
/// typing `vision` in the picker filters down to vision-capable
/// models without a separate filter UI.
pub(super) fn model_searchable(m: &ModelInfo) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(6);
    parts.push(&m.id);
    if m.input_modalities.iter().any(|s| s == "image") {
        parts.push("vision");
    }
    if m.input_modalities.iter().any(|s| s == "audio") {
        parts.push("audio");
    }
    if m.input_modalities.iter().any(|s| s == "video") {
        parts.push("video");
    }
    if m.output_modalities.iter().any(|s| s == "image") {
        parts.push("image-gen");
    }
    if m.output_modalities.iter().any(|s| s == "audio") {
        parts.push("audio-gen");
    }
    parts.join(" ")
}

/// Compact capability badge string for the picker's Caps column. One
/// uppercase letter per capability (text omitted — it's the baseline):
/// `V` vision, `A` audio in, `M` movie/video, `I` image-gen, `S` speech.
/// Empty when only text/text.
pub(super) fn model_caps_badge(m: &ModelInfo) -> String {
    let mut badge = String::new();
    if m.input_modalities.iter().any(|s| s == "image") {
        badge.push('V');
    }
    if m.input_modalities.iter().any(|s| s == "audio") {
        badge.push('A');
    }
    if m.input_modalities.iter().any(|s| s == "video") {
        badge.push('M');
    }
    if m.output_modalities.iter().any(|s| s == "image") {
        badge.push('I');
    }
    if m.output_modalities.iter().any(|s| s == "audio") {
        badge.push('S');
    }
    badge
}

/// Set the picker into "loading" and spawn a background task to pull the live
/// `/models` catalog; the result arrives on the UI thread as
/// `Action::ModelsFetched`, which caches it in memory for the session. The
/// catalog is intentionally never persisted — only the model you actually
/// switch to or use is (see `model_info_store`).
fn spawn_catalog_load(
    app: &mut App,
    backend: BackendManager,
    models_tx: mpsc::Sender<ModelCatalog>,
) {
    start_catalog_load(app, models_tx, async move {
        backend
            .fetch_models_with_info()
            .await
            .map_err(|e| e.to_string())
    });
}

struct ModelCatalog {
    ticket: u64,
    result: Result<Vec<ModelInfo>, String>,
}

fn start_catalog_load(
    app: &mut App,
    models_tx: mpsc::Sender<ModelCatalog>,
    load: impl Future<Output = Result<Vec<ModelInfo>, String>> + Send + 'static,
) {
    if !app.backend_available || app.model_picker_loading {
        return;
    }
    app.model_catalog_ticket += 1;
    let ticket = app.model_catalog_ticket;
    app.model_picker_loading = true;
    app.model_picker_error = None;
    app.model_catalog_task = Some(supervised::Task(tokio::spawn(async move {
        let result = supervised::read(load).await;
        let _ = models_tx.send(ModelCatalog { ticket, result }).await;
    })));
}

fn apply_model_catalog(app: &mut App, completion: ModelCatalog) {
    // A cancelled task can already have enqueued its result. Validate BEFORE
    // dropping task ownership or clearing the replacement's loading state.
    if completion.ticket != app.model_catalog_ticket {
        return;
    }
    app.model_picker_loading = false;
    app.model_catalog_task = None;
    match completion.result {
        Ok(catalog) => {
            app.model_picker_error = None;
            app.session_catalog = Some(catalog.clone());
            let open = app.mode == TuiMode::ModelPicker;
            let highlighted = open.then(|| app.model_picker_selection()).flatten();
            app.rebuild_model_list(catalog);
            if open {
                app.model_picker_catalog_revision += 1;
                if let Some(id) = highlighted {
                    app.model_picker_index = app
                        .model_picker_filtered
                        .iter()
                        .position(|&i| app.model_list[i].id == id);
                }
            }
        }
        Err(msg) => app.model_picker_error = Some(msg),
    }
}

/// Enter the picker synchronously; the terminal reconciles its native watch
/// registrations after drawing the viewport.
fn open_session_picker(app: &mut App) {
    enter_session_picker(app, None);
}

fn enter_session_picker(app: &mut App, filter: Option<String>) {
    if matches!(app.overlay, Some(Overlay::SessionPreview(_))) {
        app.overlay = None;
    }
    app.retire_picker();
    if app.workers_filter != filter {
        // The first frame draws before the new watch can replace these rows.
        app.session_list.clear();
        app.worker_groups = workers::Groups::default();
    }
    app.workers_filter = filter;
    app.picker_index = 0;
    app.mode = TuiMode::SessionPicker;
    app.session_picker_error = None;
    app.session_row_errors.clear();
    app.hub_notice = None;
    app.session_catalog_loading = app.backend_available;
}

fn apply_session_catalog(app: &mut App, indices: Vec<SessionIndex>) {
    let selected = app.picker_selection();
    app.session_indices = indices
        .iter()
        .map(|index| (index.session_db_id.clone(), index.clone()))
        .collect();
    app.row_fields
        .retain(|id, _| app.session_indices.contains_key(id));
    app.session_list = indices
        .iter()
        .map(|index| {
            let mut row = SessionInfo::placeholder(index);
            if let Some(fields) = app.row_fields.get(&index.session_db_id) {
                fields.project(&mut row, index.name.as_deref());
            }
            row
        })
        .collect();
    for idx in 0..app.tabs.len() {
        if app.tabs[idx].live.observation.is_some() && app.tabs[idx].live.covered.is_some() {
            project_open_row(app, idx);
        }
    }
    commands::sort_session_infos(&mut app.session_list);
    app.picker_index = app
        .session_list
        .iter()
        .position(|row| row.session_db_id == selected)
        .map(|i| i + 1)
        .unwrap_or(0);
    app.session_catalog_loading = false;
    app.session_picker_error = None;
}

/// The watched tab owns session metadata; catalog fields remain index-owned.
fn project_open_row(app: &mut App, idx: usize) {
    let tab = &app.tabs[idx];
    if tab.live.pinned_observer {
        // The pinned projection doesn't own the legacy catalog metadata.
        return;
    }
    let id = tab.session_db_id.clone();
    let fields = components::RowFields::from(&tab.live.meta);
    project_row(app, &id, fields);
}

fn project_row(app: &mut App, id: &str, fields: components::RowFields) {
    if let Some(row) = app.session_list.iter_mut().find(|r| r.session_db_id == id) {
        fields.project(
            row,
            app.session_indices
                .get(id)
                .and_then(|index| index.name.as_deref()),
        );
        app.row_fields.insert(id.to_owned(), fields);
    }
}

/// Open an ordinary tab with its execution wiring and its own initial view.
async fn open_live_tab(
    server: Arc<Server>,
    backend: BackendManager,
    db: eidetica::Database,
    approval_tx: mpsc::Sender<TaggedApproval>,
    notify_tx: presentation::Sender,
) -> Result<Tab, String> {
    notify_tx
        .clone()
        .prepare(Box::pin(async move {
            let observation =
                setup_session(&server, &db, backend.clone(), approval_tx, notify_tx, false)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
            build_observed_tab(&server, &backend, db, observation).await
        }))
        .await
}

async fn build_observed_tab(
    server: &Server,
    backend: &BackendManager,
    db: eidetica::Database,
    mut observation: Observation,
) -> Result<Tab, String> {
    let id = db.root_id().to_string();
    if observation.watch.pinned() {
        // The installed watch delivers the same projection on open and on
        // writes. Until that finishes the tab is already inspection-only.
        let mut live = refresh::TabLive::default();
        live.pinned_observer = true;
        live.observation = Some(observation);
        return Ok(Tab {
            job: None,
            session_db_id: id,
            session_db: db,
            entries: Vec::new(),
            scroll_offset: 0,
            pending_approval: None,
            active_turns: 0,
            current_agent: String::new(),
            session_name: None,
            effective_model: String::new(),
            roster: Vec::new(),
            context_budget: 0,
            model_pin: None,
            expanded_entries: HashSet::new(),
            expand_all: false,
            live,
        });
    }
    let presentation::Projection::Ordinary(snapshot) = observation.watch.initial().await?.result?
    else {
        return Err("Unexpected pinned Session projection".into());
    };
    let (snapshot, state) = *snapshot;
    let mut tab = tab_from_snapshot(server, backend, db, id, snapshot)?;
    if let Some(state) = state {
        tab.job = Some(jobs::JobTab {
            state: None,
            details: false,
        });
        jobs::apply_state(&mut tab, state);
    }
    tab.live.observation = Some(observation);
    Ok(tab)
}

#[cfg(test)]
async fn build_tab(
    server: &Server,
    backend: &BackendManager,
    session_db: eidetica::Database,
    session_db_id: String,
) -> Result<Tab, String> {
    let snapshot = refresh::load_session_snapshot(&session_db_id, session_db.clone()).await?;
    let mut tab = tab_from_snapshot(server, backend, session_db, session_db_id, snapshot)?;
    // Unhosted in-memory agents are a binary test seam, not a second DB source.
    tab.context_budget = server.effective_context_budget(
        tab.model_pin.as_deref().unwrap_or(&tab.effective_model),
        server
            .agents()
            .get(&tab.current_agent)
            .and_then(|a| a.max_context_tokens),
    );
    Ok(tab)
}

fn tab_from_snapshot(
    server: &Server,
    backend: &BackendManager,
    session_db: eidetica::Database,
    session_db_id: String,
    snapshot: refresh::SessionSnapshot,
) -> Result<Tab, String> {
    let meta = snapshot.meta;
    let session_name = meta.name.clone();
    // Reopening a session must honor persisted pins just like a live refresh.
    // A peer hosting no agent yet still opens sessions for administration.
    let (agent_name, _) = components::select_agent(server, &meta, &snapshot.writer_keys);
    let refresh::Resolved {
        effective_model,
        context_budget,
        roster,
    } = refresh::resolve_from(server, backend, &agent_name, &meta, &HashMap::new(), None);
    let entries = snapshot.entries;
    let evidence = snapshot.active_turns?;
    let active_turns = evidence.active_at(chrono::Utc::now()).count();
    let mut tab = Tab {
        job: None,
        session_db_id,
        session_db,
        entries,
        scroll_offset: 0,
        pending_approval: None,
        active_turns,
        current_agent: agent_name.clone(),
        session_name,
        effective_model,
        roster,
        context_budget,
        model_pin: meta
            .resolve_model_for_agent(&agent_name)
            .map(str::to_string),
        expanded_entries: HashSet::new(),
        expand_all: false,
        live: {
            let mut live = refresh::TabLive::with_meta(meta, snapshot.telemetry);
            live.branch = snapshot.branch;
            live.writer_keys = snapshot.writer_keys;
            live.tool_activity = snapshot.tool_activity;
            live.tool_activity.age(&evidence, chrono::Utc::now());
            live.entry_ids = snapshot.entry_ids.into_iter().map(Some).collect();
            live.fork_origin = snapshot.fork_origin;
            live.activity_evidence = Some(evidence);
            live.covered = snapshot.status.is_ok().then_some(snapshot.tips);
            live.steering = snapshot.steering;
            live.inputs = snapshot.inputs;
            live.input_attempt = snapshot.input_attempt;
            live
        },
    };
    refresh::replace_status(&mut tab, snapshot.status);
    Ok(tab)
}

/// Shift the active tab by `delta` (wraps around), only in the conversation
/// view. Settings and pickers retain their caller and scoped identity.
fn cycle_tab(app: &mut App, delta: i32) {
    if app.mode != TuiMode::Chat || app.tabs.is_empty() {
        return;
    }
    let n = app.tabs.len() as i32;
    let i = (app.active_tab as i32 + delta).rem_euclid(n);
    app.set_active_tab(i as usize);
}

fn operation_context(
    server: &Arc<Server>,
    backend: &BackendManager,
    secrets: &SecretStore,
    approval_tx: &mpsc::Sender<TaggedApproval>,
    notify_tx: &presentation::Sender,
) -> operations::Context {
    operations::Context {
        server: server.clone(),
        backend: backend.clone(),
        secrets: secrets.clone(),
        approval_tx: approval_tx.clone(),
        notify_tx: notify_tx.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_chat_action(
    action: ChatAction,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    secrets: &SecretStore,
    approval_tx: &mpsc::Sender<TaggedApproval>,
    notify_tx: &presentation::Sender,
    models_tx: &mpsc::Sender<ModelCatalog>,
) {
    if app.current().is_some_and(|tab| tab.live.pinned_observer)
        && !matches!(
            action,
            ChatAction::OpenPicker
                | ChatAction::OpenJobs
                | ChatAction::Dispatch(Command::Quit | Command::SwitchSession(_))
        )
    {
        app.operations.notice = Some("Pinned Session is read-only; action not submitted".into());
        return;
    }
    if app.current().is_some_and(|tab| tab.live.worker_observer)
        && !matches!(
            action,
            ChatAction::OpenPicker
                | ChatAction::OpenWorkers
                | ChatAction::OpenWorker(_)
                | ChatAction::OpenParent
                | ChatAction::OpenJobs
                | ChatAction::Dispatch(Command::Quit | Command::SwitchSession(_))
        )
    {
        show_error(
            app,
            "Worker transcript is inspection-only; action not submitted".into(),
        );
        return;
    }
    if app.current().is_some_and(|tab| tab.job.is_some())
        && !matches!(
            action,
            ChatAction::OpenJobs
                | ChatAction::OpenPicker
                | ChatAction::SendMessage(_)
                | ChatAction::Dispatch(Command::Quit)
        )
    {
        show_error(
            app,
            "Job-local commands/settings are unavailable in the observer".into(),
        );
        return;
    }
    // Path-format views do not inherit a legacy composer or command writer.
    if app.current().is_some_and(|tab| tab.live.branch.is_some())
        && !matches!(
            action,
            ChatAction::OpenBranches
                | ChatAction::SelectBranch(_)
                | ChatAction::SendMessage(_)
                | ChatAction::OpenPicker
                | ChatAction::OpenJobs
                | ChatAction::Dispatch(Command::Quit | Command::SwitchSession(_))
        )
    {
        app.operations.notice = Some("This action is unavailable in a path Session".into());
        return;
    }
    // The palette can request the legacy picker directly. For a scoped
    // Session redirect it to the local editor, never to catalog discovery.
    let action = match action {
        ChatAction::OpenModelPicker { ref scope }
            if !matches!(scope, ModelPickerScope::AgentGlobal(_))
                && (app.inference.has_observation()
                    || (app.mode == TuiMode::Settings(SettingsScope::Session)
                        && app.scoped_models_seen)) =>
        {
            if app.mode != TuiMode::Chat {
                return;
            }
            ChatAction::OpenModelsSettings
        }
        action => action,
    };
    match action {
        ChatAction::CopyCommandResult => {
            if let Some(text) = app.current().and_then(Tab::last_command_result) {
                selection::request_clipboard(&view::plain_command_text(text));
            } else {
                app.operations.notice = Some("No command result to copy in this tab".into());
            }
        }
        ChatAction::OpenWorkers => workers::open_picker(app),
        ChatAction::OpenWorker(index) => {
            if let Some(spawn) = app
                .current()
                .and_then(|t| t.live.tool_activity.items.get(index))
                .and_then(|i| i.worker.clone())
            {
                workers::navigate(
                    app,
                    server,
                    backend,
                    notify_tx,
                    workers::Destination::Child(spawn),
                );
            }
        }
        ChatAction::OpenParent => {
            if let Some(origin) = app.current().and_then(|t| t.live.fork_origin.clone()) {
                let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
                operations::submit(app, false, None, ctx.open_fork_parent(origin));
            } else if let Some(spawn) = app
                .current()
                .and_then(|t| t.live.workers.data.parent.clone())
            {
                workers::navigate(
                    app,
                    server,
                    backend,
                    notify_tx,
                    workers::Destination::Parent(spawn),
                );
            } else {
                show_error(app, "Parent unavailable or legacy ancestry unknown".into());
            }
        }
        ChatAction::OpenFork => {
            if server.is_executor_authorized() {
                forks::open(app);
            } else {
                show_error(
                    app,
                    "Fork needs an embedded TUI running the home Agent".into(),
                );
            }
        }
        ChatAction::PreviewFork(reply) => forks::load_preview(app, server, reply),
        ChatAction::ConfirmFork(preview) => {
            if operations::begin_creation(app) {
                let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
                operations::submit(app, true, None, ctx.create_fork(*preview));
            }
        }
        ChatAction::OpenJobs => {
            app.mode = TuiMode::Jobs;
        }
        ChatAction::OpenBranches => branches::open(app),
        ChatAction::SelectBranch(point) => branches::select(app, point),
        ChatAction::SendMessage(text) => {
            let Some(tab) = app.current() else {
                return;
            };
            if tab.live.branch.is_some() {
                branches::send(app, text);
                return;
            }
            let db = tab.session_db.clone();
            let retry = tab.live.input_retry.clone();
            let is_job = tab.job.is_some();
            let expected = tab.live.input_attempt.clone();
            let busy = tab.active_turns > 0 || is_job;
            operations::submit(
                app,
                true,
                Some(text.clone()),
                jobs::send(db, retry, text, is_job, expected, busy),
            );
        }
        ChatAction::Dispatch(Command::Quit) => {
            app.should_quit = app.operations.request_exit();
        }
        ChatAction::Dispatch(cmd) => {
            if matches!(cmd, Command::NewSession(_)) && !operations::begin_creation(app) {
                return;
            }
            let target = operations::Target::capture(app);
            let write = !operations::command_is_read(&cmd);
            let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
            let input = app.command_input.take();
            operations::submit(app, write, input, ctx.command(cmd, target, None));
        }
        ChatAction::OpenSettings(scope) => {
            if scope == SettingsScope::Session {
                seed_session_settings_snapshot(app, server);
            }
            app.open_settings(scope, TuiMode::Chat);
        }
        ChatAction::OpenModelPicker { scope } => {
            let current_pin = app.model_pin_for(server, &scope);
            app.seed_model_picker(backend, current_pin, scope);
            match app.session_catalog.clone() {
                Some(catalog) => app.rebuild_model_list(catalog),
                None => spawn_catalog_load(app, backend.clone(), models_tx.clone()),
            }
            app.model_picker_caller = app.mode;
            app.mode = TuiMode::ModelPicker;
        }
        ChatAction::OpenModelsSettings => {
            seed_session_settings_snapshot(app, server);
            let idx = SessionSettingsCategory::ALL
                .iter()
                .position(|c| matches!(c, SessionSettingsCategory::Models))
                .unwrap_or(0);
            app.set_settings_index(SettingsScope::Session, idx);
            app.session_models_cursor = 0;
            app.open_settings(SettingsScope::Session, TuiMode::Chat);
            app.settings_focus = SettingsFocus::List;
        }
        ChatAction::OpenPicker => open_session_picker(app),
    }
}

fn apply_picker_rename(app: &mut App, server: &Arc<Server>, id: String, name: Option<String>) {
    if app
        .tab_index_for(&id)
        .is_some_and(|i| app.tabs[i].live.pinned_observer)
    {
        app.operations.notice = Some("Pinned Session is read-only; rename not submitted".into());
        return;
    }
    let server = server.clone();
    operations::submit(app, true, None, async move {
        match &name {
            Some(n) => server.registry().set_session_name(&id, n.clone()).await,
            None => server.registry().clear_session_name(&id).await,
        }
        .map_err(|e| e.to_string())?;
        Ok(operations::Effect::Sent)
    });
}

fn dispatch_picker_selection(
    selected: String,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    approval_tx: &mpsc::Sender<TaggedApproval>,
    notify_tx: &presentation::Sender,
) {
    app.hub_notice = None;
    if let Some(i) = app.tab_index_for(&selected) {
        app.set_active_tab(i);
        app.mode = TuiMode::Chat;
        return;
    }
    let create = selected == "__new__";
    if create && !operations::begin_creation(app) {
        return;
    }

    let server = server.clone();
    let backend = backend.clone();
    let approval_tx = approval_tx.clone();
    let notify_tx = notify_tx.clone();
    // The lookup is supervised separately; the FIFO action can create or
    // register a conversation and must not be cancelled as a read.
    operations::submit(app, true, None, async move {
        if !create {
            return operations::inspect_open(
                &server,
                &backend,
                approval_tx,
                notify_tx,
                operations::InspectionTarget::Root(selected),
            )
            .await;
        }
        let outcome = commands::dispatch_without_session(Command::NewSession(None), &server)
            .await
            .map_err(|_| "Session command needs an open conversation".to_owned())?;
        match outcome {
            CommandOutcome::SessionSwitched(switch) => Ok(operations::resolved_open(
                &server,
                &backend,
                approval_tx,
                notify_tx,
                switch.session_db_id,
                switch.db,
            )),
            CommandOutcome::Error(e) => Err(e),
            outcome => Ok(operations::Effect::Outcome(outcome)),
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn dispatch_model_selection(
    model_id: String,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    secrets: &SecretStore,
    approval_tx: &mpsc::Sender<TaggedApproval>,
    notify_tx: &presentation::Sender,
) {
    if !app.backend_ready() || !app.operations.has_capacity() {
        app.operations.notice =
            Some("Backend unavailable or action queue full — model selection not accepted".into());
        return;
    }
    let selected_info = app.model_list.iter().find(|m| m.id == model_id).cloned();
    let cmd = match app.model_picker_scope.clone() {
        ModelPickerScope::Session => Command::Model(Some(model_id)),
        ModelPickerScope::Agent(agent) => Command::AgentModel {
            agent,
            model: Some(model_id),
        },
        ModelPickerScope::AgentGlobal(agent_ref) => Command::AgentSet {
            agent_ref,
            field: "model".into(),
            value: model_id,
        },
    };
    app.mode = app.model_picker_caller;
    let target = operations::Target::capture(app);
    let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
    operations::submit(app, true, None, ctx.command(cmd, target, selected_info));
}

#[allow(clippy::too_many_arguments)]
fn handle_settings_outcome(
    outcome: input::SettingsKey,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    secrets: &SecretStore,
    approval_tx: &mpsc::Sender<TaggedApproval>,
    notify_tx: &presentation::Sender,
    models_tx: &mpsc::Sender<ModelCatalog>,
) {
    match outcome {
        input::SettingsKey::None => {}
        input::SettingsKey::Field(request) => field_sheet::submit(app, server, request),
        input::SettingsKey::OpenModelPicker(scope) => {
            let scope = scope.unwrap_or_else(|| models_scope_from_cursor(app));
            handle_chat_action(
                ChatAction::OpenModelPicker { scope },
                app,
                server,
                backend,
                secrets,
                approval_tx,
                notify_tx,
                models_tx,
            );
        }
        input::SettingsKey::DispatchCommand(cmd) => {
            let target = operations::Target::capture(app);
            let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
            let write = !operations::command_is_read(&cmd);
            let generate = matches!(cmd, Command::GenerateSessionMetadata);
            operations::submit(app, write, None, async move {
                match ctx.command(cmd, target, None).await? {
                    operations::Effect::Outcome(CommandOutcome::Text(text)) if generate => {
                        Ok(operations::Effect::Settings(text.replace('\n', " · ")))
                    }
                    effect => Ok(effect),
                }
            });
        }
        input::SettingsKey::PromptSubmit {
            intent: SettingsPromptIntent::AddSessionAgent,
            value,
        } => {
            let target = operations::Target::capture(app);
            let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
            operations::submit(
                app,
                true,
                None,
                ctx.command(Command::AgentAdd(value), target, None),
            );
        }
        input::SettingsKey::PromptSubmit {
            intent: SettingsPromptIntent::AddPeerDefault,
            value,
        } => {
            submit_defaults_edit(app, server, DefaultsEdit::Add(value.trim().to_string()));
        }
        input::SettingsKey::OpenAgentDiff { name } => {
            let server = server.clone();
            operations::submit(app, false, None, async move {
                server
                    .load_hosted_indices()
                    .await
                    .map_err(|e| e.to_string())?;
                let entry = server
                    .resolve_agent_folder_name(&name)
                    .map_err(|e| e.to_string())?;
                match server
                    .agent_diff(&entry.db_id)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    Some(diff) => Ok(operations::Effect::Diff(AgentDiffView {
                        agent_name: name,
                        db_id: entry.db_id,
                        diff,
                        mode: AgentDiffMode::View,
                        cursor: 0,
                    })),
                    None => Ok(operations::Effect::Settings(format!(
                        "No managed folder for '{name}' on this peer — configure the folder root and project the accepted DB first"
                    ))),
                }
            });
        }
        input::SettingsKey::ProjectAgentFolder { name } => {
            let target = operations::Target::capture(app);
            let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
            let server = server.clone();
            operations::submit(app, true, None, async move {
                server
                    .load_hosted_indices()
                    .await
                    .map_err(|e| e.to_string())?;
                let entry = server
                    .resolve_agent_folder_name(&name)
                    .map_err(|e| e.to_string())?;
                ctx.command(Command::AgentProject(entry.db_id.to_string()), target, None)
                    .await
            });
        }
        input::SettingsKey::ReloadAgentFolder { db_id } => {
            let target = operations::Target::capture(app);
            let ctx = operation_context(server, backend, secrets, approval_tx, notify_tx);
            operations::submit(
                app,
                true,
                None,
                ctx.command(Command::AgentReload(Some(db_id.to_string())), target, None),
            );
        }
        input::SettingsKey::EditPeerDefaults(edit) => {
            submit_defaults_edit(app, server, edit);
        }
    }
}

#[derive(Clone)]
enum DefaultsEdit {
    Add(String),
    Remove(String),
    Move { name: String, neighbor: String },
}
impl DefaultsEdit {
    fn apply(&self, names: &mut Vec<String>) -> Result<String, String> {
        match self {
            Self::Add(name) => {
                if names.contains(name) {
                    return Ok(format!("'{name}' already in defaults"));
                }
                names.push(name.clone());
                Ok(format!("Added '{name}' to defaults"))
            }
            Self::Remove(name) => {
                names.retain(|n| n != name);
                Ok(format!("Removed '{name}' from defaults"))
            }
            Self::Move { name, neighbor } => {
                let i = names.iter().position(|n| n == name);
                let j = names.iter().position(|n| n == neighbor);
                let (Some(i), Some(j)) = (i, j) else {
                    return Err(
                        "Defaults changed — selected move target is no longer present".into(),
                    );
                };
                names.swap(i, j);
                Ok("Defaults reordered".into())
            }
        }
    }
}

fn submit_defaults_edit(app: &mut App, server: &Arc<Server>, edit: DefaultsEdit) {
    if !app.backend_ready() || !app.operations.has_capacity() {
        app.operations.notice =
            Some("Backend unavailable or action queue full — defaults edit not accepted".into());
        return;
    }
    if let DefaultsEdit::Add(name) = &edit
        && !server.agents().names().contains(name)
    {
        app.settings_status = Some(format!("No agent named '{name}' — not added"));
        return;
    }
    let mut preview = app.peer_defaults.clone();
    if let Err(error) = edit.apply(&mut preview) {
        app.settings_status = Some(error);
        return;
    }
    // Preview every accepted edit (including adds), so the next key targets
    // the row the user sees. Persistence uses worker state, NEVER this preview.
    app.peer_defaults = preview;
    let server = server.clone();
    operations::submit(app, true, None, async move {
        let mut names = server.default_agents();
        let text = edit.apply(&mut names)?;
        server
            .registry()
            .save_peer_default_agents(&names)
            .await
            .map_err(|e| e.to_string())?;
        server.set_default_agents(names);
        Ok(operations::Effect::Settings(text))
    });
}

/// Translate the Models page row cursor into the picker scope.
/// Row 0 = `Session`; rows 1..=n map to `meta.agents[row - 1]`. Falls
/// back to `Session` when the snapshot is missing or the cursor lands
/// past the agent list.
fn models_scope_from_cursor(app: &App) -> ModelPickerScope {
    let Some(snapshot) = app.session_settings_snapshot.as_ref() else {
        return ModelPickerScope::Session;
    };
    if app.session_models_cursor == 0 {
        return ModelPickerScope::Session;
    }
    let agent_idx = app.session_models_cursor - 1;
    match snapshot.agents.get(agent_idx) {
        Some(agent) => ModelPickerScope::Agent(agent.display_name.clone()),
        None => ModelPickerScope::Session,
    }
}

/// Seed Settings immediately from this tab's last-good data. Fresh data arrives
/// through the normal supervised session refresh, never an input-path read.
fn seed_session_settings_snapshot(app: &mut App, _server: &Arc<Server>) {
    let tab = app.active();
    let meta = &tab.live.meta;
    app.session_settings_snapshot = Some(SessionMetaSnapshot {
        session_db_id: tab.session_db_id.clone(),
        model_pin: meta.model.clone(),
        agent_models: meta.agent_models.clone(),
        agents: meta.agents.clone(),
        host_agent_db_id: meta.host_agent_db_id.clone(),
        created_at: app
            .session_indices
            .get(&tab.session_db_id)
            .and_then(|s| s.created_at),
        entry_count: tab.entries.len(),
    });
}

pub(super) fn show_system_msg(app: &mut App, content: String) {
    show_local(app, content, EntryType::Message);
}

pub(super) fn show_error(app: &mut App, content: String) {
    show_local(app, content, EntryType::Error);
}

/// Show a local result where the user is: in the hub's footer, in Settings'
/// status strip when no conversation is open, else in the focused transcript.
fn show_local(app: &mut App, content: String, entry_type: EntryType) {
    if app.mode == TuiMode::SessionPicker {
        app.hub_notice = Some(content);
        return;
    }
    let Some(tab) = app.current_mut() else {
        app.settings_status = Some(content);
        return;
    };
    tab.add_local(SessionEntry {
        sender: "system".to_string(),
        content,
        timestamp: chrono::Utc::now(),
        entry_type,
        metadata: None,
        routing: None,
    });
}

#[cfg(test)]
mod session_picker_tests {
    use super::*;
    use chaz_core::session::{BridgeKind, SessionStatus};
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    pub(super) async fn test_tab() -> Tab {
        test_tab_with_instance().await.1
    }

    pub(super) async fn test_tab_with_instance() -> (Instance, Tab) {
        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("lazy-picker", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let tab = Tab {
            job: None,
            session_db_id: db.root_id().to_string(),
            session_db: db,
            entries: Vec::new(),
            scroll_offset: 0,
            pending_approval: None,
            active_turns: 0,
            current_agent: "chaz".into(),
            session_name: None,
            effective_model: String::new(),
            roster: Vec::new(),
            context_budget: 0,
            model_pin: None,
            expanded_entries: HashSet::new(),
            expand_all: false,
            live: Default::default(),
        };
        (instance, tab)
    }

    #[tokio::test]
    async fn api_override_discovery_failure_keeps_offline_favorites() {
        let tab = test_tab().await;
        let secrets = chaz_core::security::SecretStore::new(tab.session_db.clone()).await;
        let configs = serde_yaml::from_str::<Vec<chaz_core::config::Backend>>(
            "- type: openaicompatible\n  models:\n    - name: chat-default\n    - name: favorite\n    - name: reasoner\n      api: responses\n"
        ).unwrap();
        let backend = BackendManager::new(&Some(configs), secrets);
        let mut app = App::new(HashSet::new(), tab);
        app.seed_model_picker(&backend, None, ModelPickerScope::Session);
        app.model_picker_loading = true;
        let ticket = app.model_catalog_ticket;
        apply_model_catalog(
            &mut app,
            ModelCatalog {
                ticket,
                result: Err("discovery unavailable".into()),
            },
        );
        assert!(!app.model_picker_loading);
        assert_eq!(
            app.model_picker_error.as_deref(),
            Some("discovery unavailable")
        );
        assert_eq!(
            app.model_list
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["chat-default", "favorite", "reasoner"]
        );
        assert_eq!(app.model_picker_filtered.len(), 3);
        assert_eq!(backend.resolve_model_name(None), "chat-default");
    }

    #[tokio::test]
    async fn tab_activity_follows_persisted_claim_not_old_ack() {
        // Keep the backend alive: the picker fixture normally drops it because
        // picker tests only inspect tab metadata, not session DB writes.
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("live-tab", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let mut tab = test_tab().await;
        tab.session_db_id = db.root_id().to_string();
        tab.session_db = db;
        let mut session = Session::new(
            chaz_core::types::ConversationId(tab.session_db_id.clone()),
            tab.session_db.clone(),
        )
        .await;
        let attempt = session
            .start_turn_attempt(chaz_core::session::TurnRequestId::parse("tui-message"))
            .await
            .unwrap();
        tab.active_turns = refresh::load_active_turns(&tab.session_db)
            .await
            .unwrap()
            .active_at(chrono::Utc::now())
            .count();
        assert_eq!(tab.active_turns, 1);
        assert!(view::turn_activity_line(tab.active_turns).is_some());
        session.complete_turn_attempt(&attempt, None).await.unwrap();
        session
            .add_entry(SessionEntry {
                sender: "chaz".into(),
                content: String::new(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Ack,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        tab.active_turns = refresh::load_active_turns(&tab.session_db)
            .await
            .unwrap()
            .active_at(chrono::Utc::now())
            .count();
        assert_eq!(tab.active_turns, 0);
        assert!(view::turn_activity_line(tab.active_turns).is_none());
    }

    #[tokio::test]
    async fn pasted_slash_survives_overlapping_paste_and_draft_switch() {
        let mut app = App::new(HashSet::new(), test_tab().await);
        input::handle_paste(&mut app, "/quit".into());
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        input::handle_paste(&mut app, "/".into());
        input::handle_chat_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        let mut other = test_tab().await;
        other.session_db_id = "another-tab".into();
        app.push_tab(other);
        assert!(app.input.is_empty());
        app.set_active_tab(0);
        assert!(app.completion.is_none());
        assert!(matches!(
            input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(ChatAction::SendMessage(text)) if text == "/quit"
        ));
    }

    #[tokio::test]
    async fn early_tool_status_makes_escape_stop_before_activity_hydration() {
        let (_instance, tab) = test_tab_with_instance().await;
        let mut app = App::new(HashSet::new(), tab);
        let (notify, _) = presentation::channel();
        let watch = presentation::SessionWatch::open(&app.active().session_db, notify, false)
            .await
            .unwrap();
        let (tool, active_tool) = tokio::sync::watch::channel(Some(Arc::from("fixture-tool")));
        app.active_mut().live.observation = Some(Observation {
            id: presentation::next_id(),
            active_tool: Some(active_tool),
            watch,
            _forwarder: None,
        });
        assert_eq!(app.active().active_turns, 0);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| view::ui_chat(f, &mut app, &[])).unwrap();
        let painted = |terminal: &Terminal<ratatui::backend::TestBackend>| {
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        assert!(painted(&terminal).contains("running fixture-tool · Esc stop"));
        assert!(app.active().entries.is_empty());
        assert!(matches!(
            input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(ChatAction::Dispatch(Command::Stop))
        ));
        assert!(!app.should_quit);
        tool.send(None).unwrap();
        assert!(app.active().active_tool().is_none());
        terminal.draw(|f| view::ui_chat(f, &mut app, &[])).unwrap();
        assert!(!painted(&terminal).contains("fixture-tool"));
    }

    #[tokio::test]
    async fn escape_stops_active_turn_but_dismisses_completion_first() {
        let mut app = App::new(HashSet::new(), test_tab().await);
        app.active_mut().active_turns = 1;
        let action =
            input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(
            action,
            Some(ChatAction::Dispatch(commands::Command::Stop))
        ));
        assert!(!app.should_quit);
        app.input = "/st".into();
        app.cursor = app.input.len();
        input::recompute_completion(&mut app);
        assert!(app.completion.is_some());
        assert!(
            input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
                .is_none()
        );
        assert!(app.completion.is_none());
        assert!(!app.should_quit);
        app.active_mut().active_turns = 0;
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.should_quit);
    }

    #[tokio::test]
    async fn pending_approval_allows_stop_without_answering_or_sticking() {
        // Unlike metadata-only picker tests, activity refresh needs a live DB.
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("approval-tab", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let mut tab = test_tab().await;
        tab.session_db_id = db.root_id().to_string();
        tab.session_db = db;
        let mut app = App::new(HashSet::new(), tab);
        app.active_mut().active_turns = 1;
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.active_mut().pending_approval = Some(ApprovalExchange {
            info: chaz_core::tool::ToolApprovalInfo {
                name: "shell".into(),
                arguments_display: "{}".into(),
                risk_level: chaz_core::tool::RiskLevel::High,
            },
            decision_tx: tx,
        });
        let new_session = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert!(input::handle_chat_key(&mut app, new_session).is_none());
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let action =
            input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, Some(ChatAction::Dispatch(Command::Stop))));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        for c in "/stop".chars() {
            input::handle_chat_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        let action =
            input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Some(ChatAction::Dispatch(Command::Stop))));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(rx); // Cancellation drops the runtime's pending decision receiver.
        refresh::fixture_reload(&mut app, |_, _| refresh::Resolved {
            effective_model: String::new(),
            context_budget: 0,
            roster: vec![],
        })
        .await;
        assert!(app.active().pending_approval.is_none());
        input::handle_chat_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        );
        assert_eq!(
            app.input, "y",
            "closed approval cannot consume the next draft"
        );
    }

    #[tokio::test]
    async fn chat_composer_edits_graphemes_and_multiline() {
        let mut app = App::new(HashSet::new(), test_tab().await);
        for c in "a界e\u{301}👍🏽z".chars() {
            input::handle_chat_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        assert_eq!(app.cursor, app.input.len());
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        input::handle_chat_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(app.input, "a界e\u{301}z");
        assert_eq!(app.cursor, "a界e\u{301}".len());
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.cursor, "a界".len());
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.input, "a界\ne\u{301}z");
        assert_eq!(app.cursor, "a界\n".len());
        // Alt+Enter is the break that legacy terminals can actually deliver —
        // bare Shift+Enter reaches us as an unmodified Enter (i.e. send).
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(app.input, "a界\n\ne\u{301}z");
        assert_eq!(app.cursor, "a界\n\n".len());
    }

    /// An unmodified Enter still submits rather than inserting a break: the
    /// draft is taken and the cursor resets.
    #[tokio::test]
    async fn chat_composer_plain_enter_still_submits() {
        let mut app = App::new(HashSet::new(), test_tab().await);
        input::handle_chat_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
        );
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.input.is_empty());
        assert_eq!(app.cursor, 0);
    }

    fn index(n: usize) -> SessionIndex {
        SessionIndex {
            session_db_id: format!("session-{n}"),
            source: Some("tui".into()),
            bridge: BridgeKind::Tui,
            created_at: None,
            status: SessionStatus::Active,
            name: None,
        }
    }

    fn draw_picker(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        app.click_regions.clear();
        terminal.draw(|f| view::ui_picker(f, app)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[tokio::test]
    async fn picker_scope_change_hides_previous_rows_until_catalog_arrives() {
        let mut app = App::new(HashSet::new(), test_tab().await);
        open_session_picker(&mut app);
        let mut previous = index(1);
        previous.name = Some("Previous scope row".into());
        apply_session_catalog(&mut app, vec![previous]);
        app.picker_index = 1;
        assert!(
            draw_picker(&mut app, 100, 13)
                .join("\n")
                .contains("Previous scope row")
        );
        assert_eq!(app.picker_selection(), "session-1");

        // Draw as the event loop does, before the new watch delivers a catalog.
        workers::open_picker(&mut app);
        let pending = draw_picker(&mut app, 100, 13).join("\n");
        assert!(pending.contains("Workers (parent-filtered)"), "{pending}");
        assert!(!pending.contains("Previous scope row"), "{pending}");
        assert!(pending.contains("Loading sessions"), "{pending}");
        assert!(visible_ids(&app).is_empty());
        input::handle_picker_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            input::handle_picker_key(&mut app, enter).as_deref(),
            Some("__new__")
        );

        let mut replacement = index(2);
        replacement.name = Some("Current scope row".into());
        apply_session_catalog(&mut app, vec![replacement]);
        let ready = draw_picker(&mut app, 100, 13).join("\n");
        assert!(ready.contains("Current scope row"), "{ready}");
        assert!(!ready.contains("Previous scope row"), "{ready}");
        assert_eq!(visible_ids(&app), HashSet::from(["session-2".to_string()]));
        input::handle_picker_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            input::handle_picker_key(&mut app, enter).as_deref(),
            Some("session-2")
        );
    }

    #[tokio::test]
    async fn session_meta_name_refreshes_tab_picker_and_catalog_together() {
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("name-projection", "test-password"),
        )
        .await
        .unwrap();
        let mut tab = test_tab().await;
        tab.session_db = user
            .create_database(eidetica::crdt::Doc::new(), &user.get_default_key().unwrap())
            .await
            .unwrap();
        let mut app = App::new(HashSet::new(), tab);
        let id = app.active().session_db_id.clone();
        let mut current = index(0);
        current.session_db_id = id.clone();
        apply_session_catalog(&mut app, vec![current, index(1)]);
        app.mode = TuiMode::SessionPicker;
        for name in [Some("Migration diagnosis"), None] {
            let db = app.active().session_db.clone();
            chaz_core::session::update_meta_on_db(&db, |meta| meta.name = name.map(str::to_owned))
                .await
                .unwrap();
            refresh::fixture_reload(&mut app, |_, _| refresh::Resolved {
                effective_model: "test-model".into(),
                context_budget: 0,
                roster: vec![],
            })
            .await;
            assert_eq!(app.active().session_name.as_deref(), name);
            assert_eq!(
                app.session_indices[&id].name, None,
                "the session projection cannot mutate the index"
            );
            assert_eq!(
                app.session_list
                    .iter()
                    .find(|r| r.session_db_id == id)
                    .unwrap()
                    .name
                    .as_deref(),
                name
            );
            assert_eq!(
                draw_picker(&mut app, 100, 13)
                    .join("\n")
                    .contains("Migration diagnosis"),
                name.is_some()
            );
            assert!(app.session_indices["session-1"].name.is_none());
        }
    }

    fn visible_ids(app: &App) -> HashSet<String> {
        app.click_regions
            .iter()
            .filter_map(|r| match r.target {
                ClickTarget::PickerSelect(i) => Some(app.session_list[i].session_db_id.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn picker_metadata_requests_follow_fresh_resize_and_input_frames() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = App::new(HashSet::new(), test_tab().await);
        apply_session_catalog(&mut app, (0..100).map(index).collect());
        app.mode = TuiMode::SessionPicker;
        app.scroll.picker = 50;
        assert!(
            components::visible_rows(&app).is_empty(),
            "no viewport before first draw"
        );
        draw_picker(&mut app, 100, 12);
        let small = visible_ids(&app);
        let requested = components::visible_rows(&app);
        assert_eq!(requested.into_keys().collect::<HashSet<_>>(), small);
        draw_picker(&mut app, 100, 22);
        let large = visible_ids(&app);
        assert!(large.len() > small.len());
        let extra = components::visible_rows(&app);
        assert_eq!(extra.into_keys().collect::<HashSet<_>>(), large);
        // Model completion of the previous reads before the next viewport move.
        // A click on the pinned row retains the viewport, while Down then wheel
        // changes the cursor; the next draw must update requests before dispatch.
        app.picker_index = 53;
        let new = *app
            .click_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::PickerNew))
            .unwrap();
        input::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: new.x,
                row: new.y,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.picker_index, 0);
        draw_picker(&mut app, 100, 12);
        assert_eq!(visible_ids(&app), small);
        input::handle_picker_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        input::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 2,
                row: 4,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.picker_index, 4);
        draw_picker(&mut app, 100, 12);
        let moved = visible_ids(&app);
        assert!(moved.is_disjoint(&large));
        assert_eq!(
            components::visible_rows(&app)
                .into_keys()
                .collect::<HashSet<_>>(),
            moved
        );
        draw_picker(&mut app, 100, 7);
        assert_eq!(
            visible_ids(&app).len(),
            1,
            "a clipped row's header is still visible"
        );
        assert_eq!(components::visible_rows(&app).len(), 1);
        draw_picker(&mut app, 100, 6);
        assert!(visible_ids(&app).is_empty());
        assert!(
            components::visible_rows(&app).is_empty(),
            "no rows fit below pinned header"
        );
    }
}
