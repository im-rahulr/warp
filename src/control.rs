//! `warpctrl` command-line surface: argument parsing, command-to-action
//! mapping, and output rendering. Nano port of Warp's
//! `crates/warp_cli/src/local_control/{mod,commands,output,selectors,
//! completions}.rs`. All 16 command groups / 84 actions are preserved;
//! the channel is passed in by `main` instead of read from global
//! `ChannelState` (upstream channelizes the binary; nano uses
//! `$WARP_CHANNEL`/argv0, default `warp-oss`).

use std::ffi::OsString;
use std::io::Write as _;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::aot::{generate, Shell};
use serde::Serialize;

use crate::catalog::ActionKind;
use crate::discovery::{InstanceId, InstanceRecord, InstanceSelector};
use crate::proto::{
    Action, ActionNameParams, BindingNameParams, BooleanValueParams, ColorValueParams,
    ControlError, ControlResponse, Direction, DirectionParams, EmptyParams, ErrorCode,
    FileOpenParams, KeyParams, KeyValueParams, NamespaceParams, PageQueryParams, QueryParams,
    RenameParams, RequestEnvelope, ResizeParams, TabActivateParams, TabActivationMode,
    TabCloseMode, TabCloseParams, TabCreateParams, TabSelector, TabTarget, TargetSelector,
    TextParams, ThemeNameParams, PaneSelector, PaneTarget, SessionSelector, SessionTarget,
    WindowSelector, WindowTarget,
};

/// Hidden flag used by the channel-specific Warp app binary to enter control mode.
pub const CONTROL_MODE_FLAG: &str = "--warpctrl";

// ------------------------------------------------------------- output format

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum OutputFormat {
    /// Output as JSON.
    #[value(name = "json")]
    Json,
    /// Output as newline-delimited JSON.
    #[value(name = "ndjson")]
    Ndjson,
    /// Output as human-readable text.
    #[default]
    #[value(name = "pretty")]
    Pretty,
    /// Output as plain text.
    #[value(name = "text")]
    Text,
}

impl std::fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Json => "json",
            Self::Ndjson => "ndjson",
            Self::Pretty => "pretty",
            Self::Text => "text",
        })
    }
}

// -------------------------------------------------------------------- args

#[derive(Debug, Parser)]
#[command(
    name = "warpctrl",
    display_name = "warpctrl",
    about = "Control a running local Warp app instance"
)]
pub struct ControlArgs {
    /// Set the output format.
    #[arg(
        long = "output-format",
        global = true,
        value_enum,
        default_value_t = OutputFormat::Pretty,
        env = "WARP_OUTPUT_FORMAT"
    )]
    pub output_format: OutputFormat,

    #[command(subcommand)]
    pub command: ControlCommand,
}

impl ControlArgs {
    /// Parse control arguments only when `--warpctrl` is present. Arguments
    /// through the flag are removed; the rest is parsed as `warpctrl ...`.
    pub fn try_parse_control_mode_from<I, T>(args: I) -> Option<Result<Self, clap::Error>>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let mut stripped_args = vec![OsString::from("warpctrl")];
        let mut found = false;
        for arg in args {
            let arg = arg.into();
            if !found {
                if arg.to_str() == Some(CONTROL_MODE_FLAG) {
                    found = true;
                }
                continue;
            }
            stripped_args.push(arg);
        }
        found.then(|| Self::try_parse_from(stripped_args, "warpctrl"))
    }

    /// Parse as warpctrl with an explicit display binary name (argv0 mode).
    pub fn try_parse_from(args: Vec<OsString>, bin_name: &str) -> Result<Self, clap::Error> {
        let matches = Self::clap_command_for(bin_name).try_get_matches_from(args)?;
        Self::from_arg_matches(&matches)
    }

    pub fn clap_command_for(bin_name: &str) -> clap::Command {
        <Self as CommandFactory>::command()
            .version(crate::version_string())
            .bin_name(bin_name.to_owned())
            .after_help(format!(
                "Examples:\n\n  $ {bin_name} instance list\n\n  $ {bin_name} tab create\n  $ {bin_name} action list\n\n  $ {bin_name} action inspect surface.settings.open\n\nLearn more:\n* Use {bin_name} help to learn more about each command\n* Use {bin_name} action list to inspect allowlisted actions\n"
            ))
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum ControlCommand {
    /// Inspect local Warp app instances.
    #[command(subcommand)]
    Instance(InstanceCommand),
    /// Inspect a selected local Warp app.
    #[command(subcommand)]
    App(AppCommand),
    /// Inspect local-control capabilities.
    #[command(subcommand)]
    Capability(CapabilityCommand),
    /// Inspect public action metadata and implementation status.
    #[command(subcommand)]
    Action(ActionCatalogCommand),
    /// Inspect local Warp windows.
    #[command(subcommand)]
    Window(WindowCommand),
    /// Control local Warp tabs.
    #[command(subcommand)]
    Tab(TabCommand),
    /// Inspect local Warp panes.
    #[command(subcommand)]
    Pane(PaneCommand),
    /// Inspect local Warp sessions.
    #[command(subcommand)]
    Session(SessionCommand),
    /// Inspect terminal input state.
    #[command(subcommand)]
    Input(InputCommand),
    /// Inspect Warp themes.
    #[command(subcommand)]
    Theme(ThemeCommand),
    /// Inspect appearance state.
    #[command(subcommand)]
    Appearance(AppearanceCommand),
    /// Inspect allowlisted settings.
    #[command(subcommand)]
    Setting(SettingCommand),
    /// Inspect keybinding metadata.
    #[command(subcommand)]
    Keybinding(KeybindingCommand),
    /// Inspect open file app-state metadata.
    #[command(subcommand)]
    File(FileCommand),
    /// Open or toggle local Warp surfaces.
    #[command(subcommand)]
    Surface(SurfaceCommand),
    /// Generate shell completions for your shell to stdout.
    #[command(verbatim_doc_comment)]
    Completions {
        /// Shell to generate completions for.
        #[arg(value_enum)]
        shell: Option<Shell>,
    },
}

/// Commands that inspect the public action catalog.
#[derive(Debug, Clone, Subcommand)]
pub enum ActionCatalogCommand {
    /// List allowlisted catalog actions.
    List,
    /// Inspect a single allowlisted catalog action.
    Inspect {
        /// Canonical action name, such as `tab.create` or `surface.settings.open`.
        action: String,
    },
}

/// Commands that inspect locally discoverable Warp instances.
#[derive(Debug, Clone, Subcommand)]
pub enum InstanceCommand {
    /// List locally discoverable Warp instances.
    List,
    /// Print app, protocol, active target, and action metadata for the selected instance.
    Inspect(TargetArgs),
}

/// Commands that inspect the selected Warp app instance.
#[derive(Debug, Clone, Subcommand)]
pub enum AppCommand {
    /// Check that the selected local Warp app responds.
    Ping(TargetArgs),
    /// Print protocol and build identity metadata for the selected local Warp app.
    Version(TargetArgs),
    /// Print the active window/tab/pane/session chain.
    Active(TargetArgs),
    /// Focus the selected local Warp app.
    Focus(TargetArgs),
}

/// Commands that inspect public local-control capabilities.
#[derive(Debug, Clone, Subcommand)]
pub enum CapabilityCommand {
    /// List allowlisted local-control capabilities.
    List,
    /// Inspect a single local-control capability by canonical action name.
    Inspect {
        /// Canonical action name, such as `tab.create` or `surface.settings.open`.
        action: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum WindowCommand {
    /// List windows in the selected local Warp app.
    List(TargetArgs),
    /// Inspect one window in the selected local Warp app.
    Inspect(TargetArgs),
    /// Create a new window.
    Create(TabCreateArgs),
    /// Focus a window.
    Focus(TargetArgs),
    /// Close a window.
    Close(TargetArgs),
}

/// Commands that control tabs in the selected Warp app instance.
#[derive(Debug, Clone, Subcommand)]
pub enum TabCommand {
    /// List tabs in the selected local Warp app.
    List(TargetArgs),
    /// Inspect one tab in the selected local Warp app.
    Inspect(TargetArgs),
    /// Create a new terminal tab in the active window.
    Create(TabCreateArgs),
    /// Activate a tab.
    Activate(TabActivateArgs),
    /// Move the active tab.
    Move(TabMoveArgs),
    /// Close tabs.
    Close(TabCloseArgs),
    /// Rename a tab.
    Rename(RenameArgs),
    /// Reset a tab name.
    ResetName(TargetArgs),
    /// Set or clear a tab color.
    #[command(subcommand)]
    Color(TabColorCommand),
}

/// Commands that control tab colors.
#[derive(Debug, Clone, Subcommand)]
pub enum TabColorCommand {
    /// Set a tab color.
    Set(ColorSetArgs),
    /// Clear a tab color.
    Clear(TargetArgs),
}

/// Commands that inspect local Warp panes.
#[derive(Debug, Clone, Subcommand)]
pub enum PaneCommand {
    /// List panes in the selected local Warp app.
    List(TargetArgs),
    /// Inspect one pane in the selected local Warp app.
    Inspect(TargetArgs),
    /// Split the active pane.
    Split(PaneSplitArgs),
    /// Focus a pane.
    Focus(TargetArgs),
    /// Navigate between panes.
    Navigate(PaneNavigateArgs),
    /// Resize the active pane.
    Resize(PaneResizeArgs),
    /// Maximize the active pane.
    Maximize(TargetArgs),
    /// Unmaximize the active pane.
    Unmaximize(TargetArgs),
    /// Close the active pane.
    Close(TargetArgs),
    /// Rename a pane.
    Rename(RenameArgs),
    /// Reset a pane name.
    ResetName(TargetArgs),
}

/// Commands that inspect local Warp sessions.
#[derive(Debug, Clone, Subcommand)]
pub enum SessionCommand {
    /// List sessions in the selected local Warp app.
    List(TargetArgs),
    /// Inspect one session in the selected local Warp app.
    Inspect(TargetArgs),
    /// Activate a session.
    Activate(TargetArgs),
    /// Activate the previous session.
    Previous(TargetArgs),
    /// Activate the next session.
    Next(TargetArgs),
    /// Reopen the most recently closed session.
    ReopenClosed(TargetArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum InputCommand {
    /// Insert text into the input buffer without submitting it.
    Insert(TextTargetArgs),
    /// Replace the input buffer without submitting it.
    Replace(TextTargetArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum SurfaceCommand {
    /// List available and unavailable tour surfaces.
    List(TargetArgs),
    /// Open settings surfaces.
    #[command(subcommand)]
    Settings(SurfaceSettingsCommand),
    /// Open the command palette.
    #[command(subcommand)]
    CommandPalette(SurfaceQueryCommand),
    /// Open command search.
    #[command(subcommand)]
    CommandSearch(SurfaceQueryCommand),
    /// Open the theme picker.
    #[command(subcommand)]
    ThemePicker(SurfaceOpenCommand),
    /// Open keybinding settings.
    #[command(subcommand)]
    Keybindings(SurfaceOpenCommand),
    /// Open or toggle Warp Drive.
    #[command(subcommand)]
    WarpDrive(SurfaceOpenToggleCommand),
    /// Toggle the resource center.
    #[command(subcommand)]
    ResourceCenter(SurfaceToggleCommand),
    /// Toggle the AI assistant.
    #[command(subcommand)]
    AiAssistant(SurfaceToggleCommand),
    /// Open or toggle code review.
    #[command(subcommand)]
    CodeReview(SurfaceOpenToggleCommand),
    /// Open the project explorer.
    #[command(subcommand)]
    ProjectExplorer(SurfaceOpenCommand),
    /// Open global search.
    #[command(subcommand)]
    GlobalSearch(SurfaceOpenCommand),
    /// Open the conversation list.
    #[command(subcommand)]
    ConversationList(SurfaceOpenCommand),
    /// Toggle the left panel.
    #[command(subcommand)]
    LeftPanel(SurfaceToggleCommand),
    /// Toggle the right panel.
    #[command(subcommand)]
    RightPanel(SurfaceToggleCommand),
    /// Open or toggle vertical tabs.
    #[command(subcommand)]
    VerticalTabs(SurfaceOpenToggleCommand),
    /// Open agent management.
    #[command(subcommand)]
    AgentManagement(SurfaceOpenCommand),
}

#[derive(Debug, Clone, Subcommand)]
pub enum SurfaceSettingsCommand {
    /// Open Settings, optionally scoped to a page or query.
    Open(PageQueryArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum SurfaceQueryCommand {
    /// Open the surface with an optional seeded query.
    Open(QueryArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum SurfaceOpenCommand {
    /// Open the surface.
    Open(TargetArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum SurfaceOpenToggleCommand {
    /// Open the surface.
    Open(TargetArgs),
    /// Toggle the surface.
    Toggle(TargetArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum SurfaceToggleCommand {
    /// Toggle the surface.
    Toggle(TargetArgs),
}

/// Commands that inspect Warp themes.
#[derive(Debug, Clone, Subcommand)]
pub enum ThemeCommand {
    /// List available themes.
    List(TargetArgs),
    /// Read current theme state.
    Get(TargetArgs),
    /// Set the current theme.
    Set(ThemeSetArgs),
    /// Set whether Warp follows the system theme.
    SystemSet(ThemeSystemSetArgs),
    /// Set the light theme used when following the system theme.
    LightSet(ThemeSetArgs),
    /// Set the dark theme used when following the system theme.
    DarkSet(ThemeSetArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum AppearanceCommand {
    /// Read appearance state.
    Get(TargetArgs),
    /// Increase terminal font size.
    FontSizeIncrease(TargetArgs),
    /// Decrease terminal font size.
    FontSizeDecrease(TargetArgs),
    /// Reset terminal font size.
    FontSizeReset(TargetArgs),
    /// Increase UI zoom.
    ZoomIncrease(TargetArgs),
    /// Decrease UI zoom.
    ZoomDecrease(TargetArgs),
    /// Reset UI zoom.
    ZoomReset(TargetArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum SettingCommand {
    /// List allowlisted settings.
    List(NamespaceTargetArgs),
    /// Read one allowlisted setting.
    Get(SettingGetArgs),
    /// Set one allowlisted setting.
    Set(SettingSetArgs),
    /// Toggle one allowlisted boolean setting.
    Toggle(SettingToggleArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum KeybindingCommand {
    /// List keybindings.
    List(TargetArgs),
    /// Read one keybinding by name.
    Get(KeybindingGetArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum FileCommand {
    /// Open a file in Warp.
    Open(FileOpenArgs),
}

/// Exact selectors for a target within the selected Warp instance.
#[derive(Debug, Clone, Args, Default)]
pub struct TargetArgs {
    /// Target a specific local Warp instance id from `warpctrl instance list`.
    #[arg(long = "instance", conflicts_with = "pid")]
    pub instance: Option<String>,
    /// Target a specific local Warp process id.
    #[arg(long = "pid", conflicts_with = "instance")]
    pub pid: Option<u32>,
    /// Target the active window or an opaque window id.
    #[arg(long = "window", conflicts_with_all = ["window_index", "window_title"])]
    pub window: Option<String>,
    /// Target a window by scoped index when the handler supports it.
    #[arg(long = "window-index", conflicts_with_all = ["window", "window_title"])]
    pub window_index: Option<u32>,
    /// Target a window by exact title when the handler supports it.
    #[arg(long = "window-title", conflicts_with_all = ["window", "window_index"])]
    pub window_title: Option<String>,
    /// Target the active tab or an opaque tab id.
    #[arg(long = "tab", conflicts_with_all = ["tab_index", "tab_title"])]
    pub tab: Option<String>,
    /// Target a tab by scoped index when the handler supports it.
    #[arg(long = "tab-index", conflicts_with_all = ["tab", "tab_title"])]
    pub tab_index: Option<u32>,
    /// Target a tab by exact title when the handler supports it.
    #[arg(long = "tab-title", conflicts_with_all = ["tab", "tab_index"])]
    pub tab_title: Option<String>,
    /// Target the active pane or an opaque pane id.
    #[arg(long = "pane", conflicts_with = "pane_index")]
    pub pane: Option<String>,
    /// Target a pane by scoped index when the handler supports it.
    #[arg(long = "pane-index", conflicts_with = "pane")]
    pub pane_index: Option<u32>,
    /// Target the active session or an opaque session id.
    #[arg(long = "session")]
    pub session: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct TabCreateArgs {
    #[arg(long = "type", value_enum)]
    pub tab_type: Option<CliTabType>,
    #[command(flatten)]
    pub target: TargetArgs,
}

#[derive(Debug, Clone, Args)]
pub struct TabActivateArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long = "previous", conflicts_with_all = ["next", "last"])]
    pub previous: bool,
    #[arg(long = "next", conflicts_with_all = ["previous", "last"])]
    pub next: bool,
    #[arg(long = "last", conflicts_with_all = ["previous", "next"])]
    pub last: bool,
}

#[derive(Debug, Clone, Args)]
pub struct TabMoveArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long = "direction", value_enum)]
    pub direction: CliTabMoveDirection,
}

#[derive(Debug, Clone, Args)]
pub struct TabCloseArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long = "active", conflicts_with_all = ["others", "right_of"])]
    pub active: bool,
    #[arg(long = "others", conflicts_with_all = ["active", "right_of"])]
    pub others: bool,
    #[arg(long = "right-of", conflicts_with_all = ["active", "others"])]
    pub right_of: bool,
}

#[derive(Debug, Clone, Args)]
pub struct PaneSplitArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long = "direction", value_enum)]
    pub direction: CliCardinalDirection,
}

#[derive(Debug, Clone, Args)]
pub struct PaneNavigateArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long = "direction", value_enum)]
    pub direction: CliDirection,
}

#[derive(Debug, Clone, Args)]
pub struct PaneResizeArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long = "direction", value_enum)]
    pub direction: CliCardinalDirection,
    #[arg(long = "amount")]
    pub amount: Option<u32>,
}

#[derive(Debug, Clone, Args)]
pub struct TextTargetArgs {
    pub text: String,
    #[command(flatten)]
    pub target: TargetArgs,
}

#[derive(Debug, Clone, Args)]
pub struct PageQueryArgs {
    #[arg(long = "page")]
    pub page: Option<String>,
    #[arg(long = "query")]
    pub query: Option<String>,
    #[command(flatten)]
    pub target: TargetArgs,
}

#[derive(Debug, Clone, Args)]
pub struct QueryArgs {
    #[arg(long = "query")]
    pub query: Option<String>,
    #[command(flatten)]
    pub target: TargetArgs,
}

#[derive(Debug, Clone, Args)]
pub struct FileOpenArgs {
    pub path: String,
    #[arg(long = "line")]
    pub line: Option<u32>,
    #[arg(long = "column")]
    pub column: Option<u32>,
    #[arg(long = "new-tab")]
    pub new_tab: bool,
    #[command(flatten)]
    pub target: TargetArgs,
}

#[derive(Debug, Clone, Args)]
pub struct RenameArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    pub title: String,
}

#[derive(Debug, Clone, Args)]
pub struct ColorSetArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    pub color: String,
}

#[derive(Debug, Clone, Args)]
pub struct ThemeSetArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    pub name: String,
}

#[derive(Debug, Clone, Args)]
pub struct ThemeSystemSetArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(action = clap::ArgAction::Set)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Args)]
pub struct SettingSetArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Args)]
pub struct SettingToggleArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    pub key: String,
}

#[derive(Debug, Clone, Args)]
pub struct NamespaceTargetArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long = "namespace")]
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct SettingGetArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Allowlisted setting key.
    pub key: String,
}

#[derive(Debug, Clone, Args)]
pub struct KeybindingGetArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Keybinding action name.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliTabType {
    Terminal,
    Agent,
    CloudAgent,
    Default,
}

impl From<CliTabType> for crate::proto::TabType {
    fn from(value: CliTabType) -> Self {
        match value {
            CliTabType::Terminal => Self::Terminal,
            CliTabType::Agent => Self::Agent,
            CliTabType::CloudAgent => Self::CloudAgent,
            CliTabType::Default => Self::Default,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliCardinalDirection {
    Left,
    Right,
    Up,
    Down,
}

impl From<CliCardinalDirection> for Direction {
    fn from(value: CliCardinalDirection) -> Self {
        match value {
            CliCardinalDirection::Left => Self::Left,
            CliCardinalDirection::Right => Self::Right,
            CliCardinalDirection::Up => Self::Up,
            CliCardinalDirection::Down => Self::Down,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliDirection {
    Left,
    Right,
    Up,
    Down,
    Previous,
    Next,
}

impl From<CliDirection> for Direction {
    fn from(value: CliDirection) -> Self {
        match value {
            CliDirection::Left => Self::Left,
            CliDirection::Right => Self::Right,
            CliDirection::Up => Self::Up,
            CliDirection::Down => Self::Down,
            CliDirection::Previous => Self::Previous,
            CliDirection::Next => Self::Next,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliTabMoveDirection {
    Left,
    Right,
    Previous,
    Next,
}

impl From<CliTabMoveDirection> for Direction {
    fn from(value: CliTabMoveDirection) -> Self {
        match value {
            CliTabMoveDirection::Left => Self::Left,
            CliTabMoveDirection::Right => Self::Right,
            CliTabMoveDirection::Previous => Self::Previous,
            CliTabMoveDirection::Next => Self::Next,
        }
    }
}

// --------------------------------------------------------------------- run

/// Runs parsed warpctrl args; returns the process exit code (0 ok, 1 error).
pub fn run(args: ControlArgs, channel: &str) -> u8 {
    let output_format = args.output_format;
    match run_inner(args, channel) {
        Ok(()) => 0,
        Err(error) => {
            if let Err(write_error) = write_control_error(&error, output_format) {
                eprintln!("error: failed to render local-control error: {}", write_error.message);
            }
            1
        }
    }
}

fn run_inner(args: ControlArgs, channel: &str) -> Result<(), ControlError> {
    let fmt = args.output_format;
    match args.command {
        ControlCommand::Instance(command) => run_instance_command(command, fmt, channel),
        ControlCommand::App(command) => run_app_command(command, fmt, channel),
        ControlCommand::Capability(command) => run_capability_command(command, fmt, channel),
        ControlCommand::Action(command) => run_action_catalog_command(command, fmt, channel),
        ControlCommand::Window(command) => run_window_command(command, fmt, channel),
        ControlCommand::Tab(command) => run_tab_command(command, fmt, channel),
        ControlCommand::Pane(command) => run_pane_command(command, fmt, channel),
        ControlCommand::Session(command) => run_session_command(command, fmt, channel),
        ControlCommand::Input(command) => run_input_command(command, fmt, channel),
        ControlCommand::Theme(command) => run_theme_command(command, fmt, channel),
        ControlCommand::Appearance(command) => run_appearance_command(command, fmt, channel),
        ControlCommand::Setting(command) => run_setting_command(command, fmt, channel),
        ControlCommand::Keybinding(command) => run_keybinding_command(command, fmt, channel),
        ControlCommand::File(command) => run_file_command(command, fmt, channel),
        ControlCommand::Surface(command) => run_surface_command(command, fmt, channel),
        ControlCommand::Completions { shell } => {
            let bin_name = crate::binary_name().unwrap_or_else(|| "warpctrl".to_owned());
            generate_completions_to_stdout(shell, &bin_name)
        }
    }
}

fn run_instance_command(command: InstanceCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        InstanceCommand::List => render_instance_list(crate::discovery::list_instances(channel), fmt),
        InstanceCommand::Inspect(args) => {
            run_action_with_params(args, ActionKind::InstanceInspect, EmptyParams {}, fmt, channel)
        }
    }
}

/// JSON payload for `warpctrl instance list`.
#[derive(Serialize)]
struct InstanceListOutput {
    instances: Vec<InstanceSummary>,
}

#[derive(Serialize)]
struct InstanceSummary {
    instance_id: String,
    pid: u32,
    channel: String,
    app_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_version: Option<String>,
    protocol_version: u32,
}

fn instance_list_output(records: Vec<InstanceRecord>) -> InstanceListOutput {
    InstanceListOutput {
        instances: records
            .into_iter()
            .map(|record| InstanceSummary {
                instance_id: record.instance_id.0,
                pid: record.pid,
                channel: record.channel,
                app_id: record.app_id,
                app_version: record.app_version,
                protocol_version: record.protocol_version,
            })
            .collect(),
    }
}

/// Zero reachable instances is a successful empty list, never an error.
fn render_instance_list(records: Vec<InstanceRecord>, fmt: OutputFormat) -> Result<(), ControlError> {
    let output = instance_list_output(records);
    match fmt {
        OutputFormat::Json => write_json(&output),
        OutputFormat::Ndjson => write_json_line(&output),
        OutputFormat::Pretty | OutputFormat::Text => {
            if output.instances.is_empty() {
                println!("No running Warp instances with local control were found.");
                return Ok(());
            }
            for instance in &output.instances {
                println!(
                    "{} (pid {}, channel {}, app {}, protocol {})",
                    instance.instance_id, instance.pid, instance.channel, instance.app_id,
                    instance.protocol_version
                );
            }
            Ok(())
        }
    }
}

fn run_app_command(command: AppCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        AppCommand::Ping(args) => run_action(args, ActionKind::AppPing, fmt, channel),
        AppCommand::Version(args) => run_action(args, ActionKind::AppVersion, fmt, channel),
        AppCommand::Active(args) => {
            run_action_with_params(args, ActionKind::AppActive, EmptyParams {}, fmt, channel)
        }
        AppCommand::Focus(args) => run_action(args, ActionKind::AppFocus, fmt, channel),
    }
}

fn run_action_catalog_command(command: ActionCatalogCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        ActionCatalogCommand::List => run_action_with_params(
            TargetArgs::default(), ActionKind::ActionList, EmptyParams {}, fmt, channel,
        ),
        ActionCatalogCommand::Inspect { action } => run_action_with_params(
            TargetArgs::default(), ActionKind::ActionInspect, ActionNameParams { action }, fmt, channel,
        ),
    }
}

fn run_capability_command(command: CapabilityCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        CapabilityCommand::List => run_action_with_params(
            TargetArgs::default(), ActionKind::CapabilityList, EmptyParams {}, fmt, channel,
        ),
        CapabilityCommand::Inspect { action } => run_action_with_params(
            TargetArgs::default(), ActionKind::CapabilityInspect, ActionNameParams { action }, fmt, channel,
        ),
    }
}

fn run_window_command(command: WindowCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        WindowCommand::List(args) => run_action_with_params(args, ActionKind::WindowList, EmptyParams {}, fmt, channel),
        WindowCommand::Inspect(args) => run_action_with_params(args, ActionKind::WindowInspect, EmptyParams {}, fmt, channel),
        WindowCommand::Create(args) => run_action_with_params(
            args.target, ActionKind::WindowCreate,
            TabCreateParams { tab_type: args.tab_type.map(Into::into) }, fmt, channel,
        ),
        WindowCommand::Focus(args) => run_action_with_params(args, ActionKind::WindowFocus, EmptyParams {}, fmt, channel),
        WindowCommand::Close(args) => run_action_with_params(args, ActionKind::WindowClose, EmptyParams {}, fmt, channel),
    }
}

fn run_tab_command(command: TabCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        TabCommand::List(args) => run_action_with_params(args, ActionKind::TabList, EmptyParams {}, fmt, channel),
        TabCommand::Inspect(args) => run_action_with_params(args, ActionKind::TabInspect, EmptyParams {}, fmt, channel),
        TabCommand::Create(args) => run_action_with_params(
            args.target, ActionKind::TabCreate,
            TabCreateParams { tab_type: args.tab_type.map(Into::into) }, fmt, channel,
        ),
        TabCommand::Activate(args) => {
            let mode = tab_activation_mode(&args);
            run_action_with_params(args.target, ActionKind::TabActivate, TabActivateParams { mode }, fmt, channel)
        }
        TabCommand::Move(args) => run_action_with_params(
            args.target, ActionKind::TabMove, DirectionParams { direction: args.direction.into() }, fmt, channel,
        ),
        TabCommand::Close(args) => {
            let mode = tab_close_mode(&args);
            run_action_with_params(args.target, ActionKind::TabClose, TabCloseParams { mode }, fmt, channel)
        }
        TabCommand::Rename(args) => run_action_with_params(
            args.target, ActionKind::TabRename, RenameParams { title: args.title }, fmt, channel,
        ),
        TabCommand::ResetName(args) => run_action(args, ActionKind::TabResetName, fmt, channel),
        TabCommand::Color(command) => match command {
            TabColorCommand::Set(args) => run_action_with_params(
                args.target, ActionKind::TabColorSet, ColorValueParams { color: args.color }, fmt, channel,
            ),
            TabColorCommand::Clear(args) => run_action(args, ActionKind::TabColorClear, fmt, channel),
        },
    }
}

fn run_pane_command(command: PaneCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        PaneCommand::List(args) => run_action_with_params(args, ActionKind::PaneList, EmptyParams {}, fmt, channel),
        PaneCommand::Inspect(args) => run_action_with_params(args, ActionKind::PaneInspect, EmptyParams {}, fmt, channel),
        PaneCommand::Split(args) => run_action_with_params(
            args.target, ActionKind::PaneSplit, DirectionParams { direction: args.direction.into() }, fmt, channel,
        ),
        PaneCommand::Focus(args) => run_action_with_params(args, ActionKind::PaneFocus, EmptyParams {}, fmt, channel),
        PaneCommand::Navigate(args) => run_action_with_params(
            args.target, ActionKind::PaneNavigate, DirectionParams { direction: args.direction.into() }, fmt, channel,
        ),
        PaneCommand::Resize(args) => run_action_with_params(
            args.target, ActionKind::PaneResize,
            ResizeParams { direction: args.direction.into(), amount: args.amount }, fmt, channel,
        ),
        PaneCommand::Maximize(args) => run_action_with_params(args, ActionKind::PaneMaximize, EmptyParams {}, fmt, channel),
        PaneCommand::Unmaximize(args) => run_action_with_params(args, ActionKind::PaneUnmaximize, EmptyParams {}, fmt, channel),
        PaneCommand::Close(args) => run_action_with_params(args, ActionKind::PaneClose, EmptyParams {}, fmt, channel),
        PaneCommand::Rename(args) => run_action_with_params(
            args.target, ActionKind::PaneRename, RenameParams { title: args.title }, fmt, channel,
        ),
        PaneCommand::ResetName(args) => run_action(args, ActionKind::PaneResetName, fmt, channel),
    }
}

fn run_session_command(command: SessionCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        SessionCommand::List(args) => run_action_with_params(args, ActionKind::SessionList, EmptyParams {}, fmt, channel),
        SessionCommand::Inspect(args) => run_action_with_params(args, ActionKind::SessionInspect, EmptyParams {}, fmt, channel),
        SessionCommand::Activate(args) => run_action_with_params(args, ActionKind::SessionActivate, EmptyParams {}, fmt, channel),
        SessionCommand::Previous(args) => run_action_with_params(args, ActionKind::SessionPrevious, EmptyParams {}, fmt, channel),
        SessionCommand::Next(args) => run_action_with_params(args, ActionKind::SessionNext, EmptyParams {}, fmt, channel),
        SessionCommand::ReopenClosed(args) => run_action_with_params(args, ActionKind::SessionReopenClosed, EmptyParams {}, fmt, channel),
    }
}

fn run_input_command(command: InputCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        InputCommand::Insert(args) => run_action_with_params(
            args.target, ActionKind::InputInsert, TextParams { text: args.text }, fmt, channel,
        ),
        InputCommand::Replace(args) => run_action_with_params(
            args.target, ActionKind::InputReplace, TextParams { text: args.text }, fmt, channel,
        ),
    }
}

fn run_theme_command(command: ThemeCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        ThemeCommand::List(args) => run_action_with_params(args, ActionKind::ThemeList, EmptyParams {}, fmt, channel),
        ThemeCommand::Get(args) => run_action_with_params(args, ActionKind::ThemeGet, EmptyParams {}, fmt, channel),
        ThemeCommand::Set(args) => run_action_with_params(
            args.target, ActionKind::ThemeSet, ThemeNameParams { theme_name: args.name }, fmt, channel,
        ),
        ThemeCommand::SystemSet(args) => run_action_with_params(
            args.target, ActionKind::ThemeSystemSet, BooleanValueParams { value: args.enabled }, fmt, channel,
        ),
        ThemeCommand::LightSet(args) => run_action_with_params(
            args.target, ActionKind::ThemeLightSet, ThemeNameParams { theme_name: args.name }, fmt, channel,
        ),
        ThemeCommand::DarkSet(args) => run_action_with_params(
            args.target, ActionKind::ThemeDarkSet, ThemeNameParams { theme_name: args.name }, fmt, channel,
        ),
    }
}

fn run_appearance_command(command: AppearanceCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        AppearanceCommand::Get(args) => run_action_with_params(args, ActionKind::AppearanceGet, EmptyParams {}, fmt, channel),
        AppearanceCommand::FontSizeIncrease(args) => run_action(args, ActionKind::AppearanceFontSizeIncrease, fmt, channel),
        AppearanceCommand::FontSizeDecrease(args) => run_action(args, ActionKind::AppearanceFontSizeDecrease, fmt, channel),
        AppearanceCommand::FontSizeReset(args) => run_action(args, ActionKind::AppearanceFontSizeReset, fmt, channel),
        AppearanceCommand::ZoomIncrease(args) => run_action(args, ActionKind::AppearanceZoomIncrease, fmt, channel),
        AppearanceCommand::ZoomDecrease(args) => run_action(args, ActionKind::AppearanceZoomDecrease, fmt, channel),
        AppearanceCommand::ZoomReset(args) => run_action(args, ActionKind::AppearanceZoomReset, fmt, channel),
    }
}

fn run_setting_command(command: SettingCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        SettingCommand::List(args) => run_action_with_params(
            args.target, ActionKind::SettingList, NamespaceParams { namespace: args.namespace }, fmt, channel,
        ),
        SettingCommand::Get(args) => run_action_with_params(
            args.target, ActionKind::SettingGet, KeyParams { key: args.key }, fmt, channel,
        ),
        SettingCommand::Set(args) => run_action_with_params(
            args.target, ActionKind::SettingSet,
            KeyValueParams { key: args.key, value: parse_json_value_or_string(args.value) }, fmt, channel,
        ),
        SettingCommand::Toggle(args) => run_action_with_params(
            args.target, ActionKind::SettingToggle, KeyParams { key: args.key }, fmt, channel,
        ),
    }
}

fn run_keybinding_command(command: KeybindingCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        KeybindingCommand::List(args) => run_action_with_params(args, ActionKind::KeybindingList, EmptyParams {}, fmt, channel),
        KeybindingCommand::Get(args) => run_action_with_params(
            args.target, ActionKind::KeybindingGet, BindingNameParams { binding_name: args.name }, fmt, channel,
        ),
    }
}

fn run_file_command(command: FileCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        FileCommand::Open(args) => run_action_with_params(
            args.target, ActionKind::FileOpen,
            FileOpenParams { path: args.path, line: args.line, column: args.column, new_tab: args.new_tab },
            fmt, channel,
        ),
    }
}

fn run_surface_command(command: SurfaceCommand, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        SurfaceCommand::List(args) => {
            run_action_with_params(args, ActionKind::SurfaceList, EmptyParams {}, fmt, channel)
        }
        SurfaceCommand::Settings(command) => match command {
            SurfaceSettingsCommand::Open(args) => run_action_with_params(
                args.target, ActionKind::SurfaceSettingsOpen,
                PageQueryParams { page: args.page, query: args.query }, fmt, channel,
            ),
        },
        SurfaceCommand::CommandPalette(command) => {
            run_surface_query(command, ActionKind::SurfaceCommandPaletteOpen, fmt, channel)
        }
        SurfaceCommand::CommandSearch(command) => {
            run_surface_query(command, ActionKind::SurfaceCommandSearchOpen, fmt, channel)
        }
        SurfaceCommand::ThemePicker(command) => {
            run_surface_open(command, ActionKind::SurfaceThemePickerOpen, fmt, channel)
        }
        SurfaceCommand::Keybindings(command) => {
            run_surface_open(command, ActionKind::SurfaceKeybindingsOpen, fmt, channel)
        }
        SurfaceCommand::WarpDrive(command) => match command {
            SurfaceOpenToggleCommand::Open(args) => run_action_with_params(args, ActionKind::SurfaceWarpDriveOpen, EmptyParams {}, fmt, channel),
            SurfaceOpenToggleCommand::Toggle(args) => run_action_with_params(args, ActionKind::SurfaceWarpDriveToggle, EmptyParams {}, fmt, channel),
        },
        SurfaceCommand::ResourceCenter(command) => {
            run_surface_toggle(command, ActionKind::SurfaceResourceCenterToggle, fmt, channel)
        }
        SurfaceCommand::AiAssistant(command) => {
            run_surface_toggle(command, ActionKind::SurfaceAiAssistantToggle, fmt, channel)
        }
        SurfaceCommand::CodeReview(command) => match command {
            SurfaceOpenToggleCommand::Open(args) => run_action_with_params(args, ActionKind::SurfaceCodeReviewOpen, EmptyParams {}, fmt, channel),
            SurfaceOpenToggleCommand::Toggle(args) => run_action_with_params(args, ActionKind::SurfaceCodeReviewToggle, EmptyParams {}, fmt, channel),
        },
        SurfaceCommand::ProjectExplorer(command) => {
            run_surface_open(command, ActionKind::SurfaceProjectExplorerOpen, fmt, channel)
        }
        SurfaceCommand::GlobalSearch(command) => {
            run_surface_open(command, ActionKind::SurfaceGlobalSearchOpen, fmt, channel)
        }
        SurfaceCommand::ConversationList(command) => {
            run_surface_open(command, ActionKind::SurfaceConversationListOpen, fmt, channel)
        }
        SurfaceCommand::LeftPanel(command) => {
            run_surface_toggle(command, ActionKind::SurfaceLeftPanelToggle, fmt, channel)
        }
        SurfaceCommand::RightPanel(command) => {
            run_surface_toggle(command, ActionKind::SurfaceRightPanelToggle, fmt, channel)
        }
        SurfaceCommand::VerticalTabs(command) => match command {
            SurfaceOpenToggleCommand::Open(args) => run_action_with_params(args, ActionKind::SurfaceVerticalTabsOpen, EmptyParams {}, fmt, channel),
            SurfaceOpenToggleCommand::Toggle(args) => run_action_with_params(args, ActionKind::SurfaceVerticalTabsToggle, EmptyParams {}, fmt, channel),
        },
        SurfaceCommand::AgentManagement(command) => {
            run_surface_open(command, ActionKind::SurfaceAgentManagementOpen, fmt, channel)
        }
    }
}

fn run_surface_query(command: SurfaceQueryCommand, action: ActionKind, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        SurfaceQueryCommand::Open(args) => {
            run_action_with_params(args.target, action, QueryParams { query: args.query }, fmt, channel)
        }
    }
}

fn run_surface_open(command: SurfaceOpenCommand, action: ActionKind, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        SurfaceOpenCommand::Open(args) => {
            run_action_with_params(args, action, EmptyParams {}, fmt, channel)
        }
    }
}

fn run_surface_toggle(command: SurfaceToggleCommand, action: ActionKind, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    match command {
        SurfaceToggleCommand::Toggle(args) => {
            run_action_with_params(args, action, EmptyParams {}, fmt, channel)
        }
    }
}

fn run_action(args: TargetArgs, action: ActionKind, fmt: OutputFormat, channel: &str) -> Result<(), ControlError> {
    run_action_with_params(args, action, EmptyParams {}, fmt, channel)
}

fn run_action_with_params<T: Serialize>(
    args: TargetArgs,
    action: ActionKind,
    params: T,
    fmt: OutputFormat,
    channel: &str,
) -> Result<(), ControlError> {
    let selector = instance_selector(&args);
    let records = crate::discovery::list_instances(channel);
    let target = target_selector(&args)?;
    let instance = crate::discovery::select_instance(&records, &selector)?;
    let mut request = RequestEnvelope::new(Action::with_params(action, params)?);
    request.target = target;
    let response = crate::client::send_request(&instance, &request)?;
    let ControlResponse::Ok { data } = response.response else {
        return Err(ControlError::new(
            ErrorCode::Internal,
            "local-control request failed without an error payload",
        ));
    };
    match fmt {
        OutputFormat::Json => write_json(&data),
        OutputFormat::Ndjson => write_json_line(&data),
        OutputFormat::Pretty | OutputFormat::Text => {
            println!("{}", render_human_readable(action, &data));
            Ok(())
        }
    }
}

fn tab_activation_mode(args: &TabActivateArgs) -> TabActivationMode {
    if args.previous {
        TabActivationMode::Previous
    } else if args.next {
        TabActivationMode::Next
    } else if args.last {
        TabActivationMode::Last
    } else {
        TabActivationMode::Target
    }
}

fn tab_close_mode(args: &TabCloseArgs) -> TabCloseMode {
    if args.others {
        TabCloseMode::Others
    } else if args.right_of {
        TabCloseMode::RightOf
    } else if args.active {
        TabCloseMode::Active
    } else {
        TabCloseMode::Target
    }
}

fn parse_json_value_or_string(value: String) -> serde_json::Value {
    serde_json::from_str(&value).unwrap_or(serde_json::Value::String(value))
}

// ---------------------------------------------------------------- selectors

fn instance_selector(args: &TargetArgs) -> InstanceSelector {
    if let Some(instance_id) = &args.instance {
        return InstanceSelector::Id(InstanceId(instance_id.clone()));
    }
    if let Some(pid) = args.pid {
        return InstanceSelector::Pid(pid);
    }
    InstanceSelector::Active
}

fn target_selector(args: &TargetArgs) -> Result<TargetSelector, ControlError> {
    Ok(TargetSelector {
        window: window_target(args)?,
        tab: tab_target(args)?,
        pane: pane_target(args)?,
        session: session_target(args)?,
    })
}

fn window_target(args: &TargetArgs) -> Result<Option<WindowTarget>, ControlError> {
    if let Some(window) = &args.window {
        if window == "active" {
            return Ok(Some(WindowTarget::Active));
        }
        return Ok(Some(WindowTarget::Id { id: WindowSelector(window.clone()) }));
    }
    if let Some(index) = args.window_index {
        return Ok(Some(WindowTarget::Index { index }));
    }
    if let Some(title) = &args.window_title {
        return Ok(Some(WindowTarget::Title { title: title.clone() }));
    }
    Ok(None)
}

fn tab_target(args: &TargetArgs) -> Result<Option<TabTarget>, ControlError> {
    if let Some(tab) = &args.tab {
        if tab == "active" {
            return Ok(Some(TabTarget::Active));
        }
        return Ok(Some(TabTarget::Id { id: TabSelector(tab.clone()) }));
    }
    if let Some(index) = args.tab_index {
        return Ok(Some(TabTarget::Index { index }));
    }
    if let Some(title) = &args.tab_title {
        return Ok(Some(TabTarget::Title { title: title.clone() }));
    }
    Ok(None)
}

fn pane_target(args: &TargetArgs) -> Result<Option<PaneTarget>, ControlError> {
    if let Some(pane) = &args.pane {
        if pane == "active" {
            return Ok(Some(PaneTarget::Active));
        }
        return Ok(Some(PaneTarget::Id { id: PaneSelector(pane.clone()) }));
    }
    if let Some(index) = args.pane_index {
        return Ok(Some(PaneTarget::Index { index }));
    }
    Ok(None)
}

fn session_target(args: &TargetArgs) -> Result<Option<SessionTarget>, ControlError> {
    if let Some(session) = &args.session {
        if session == "active" {
            return Ok(Some(SessionTarget::Active));
        }
        if session.is_empty() {
            return Err(ControlError::new(ErrorCode::InvalidSelector, "session selector cannot be empty"));
        }
        return Ok(Some(SessionTarget::Id { id: SessionSelector(session.clone()) }));
    }
    Ok(None)
}

// ------------------------------------------------------------------ output

/// JSON/NDJSON error payload emitted by `warpctrl`.
#[derive(Serialize)]
struct ErrorSummary<'a> {
    ok: bool,
    error: &'a ControlError,
}

fn write_control_error(error: &ControlError, fmt: OutputFormat) -> Result<(), ControlError> {
    match fmt {
        OutputFormat::Json => write_json(&ErrorSummary { ok: false, error }),
        OutputFormat::Ndjson => write_json_line(&ErrorSummary { ok: false, error }),
        OutputFormat::Pretty | OutputFormat::Text => {
            eprintln!("error: {}: {}", error.code, error.message);
            if let Some(details) = &error.details {
                eprintln!("details: {details}");
            }
            Ok(())
        }
    }
}

fn write_json(value: &impl Serialize) -> Result<(), ControlError> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    serde_json::to_writer_pretty(&mut lock, value).map_err(write_error)?;
    writeln!(&mut lock).map_err(write_error)?;
    Ok(())
}

fn write_json_line(value: &impl Serialize) -> Result<(), ControlError> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    serde_json::to_writer(&mut lock, value).map_err(write_error)?;
    writeln!(&mut lock).map_err(write_error)?;
    Ok(())
}

fn write_error(error: impl std::error::Error) -> ControlError {
    ControlError::with_details(ErrorCode::Internal, "failed to write local-control output", error.to_string())
}

fn render_human_readable(action: ActionKind, data: &serde_json::Value) -> String {
    match action {
        ActionKind::AppPing => format!(
            "Warp instance {} is reachable (protocol version {})",
            value_or_unknown(data, "instance_id"),
            value_or_unknown(data, "protocol_version")
        ),
        ActionKind::AppVersion => format!(
            "Warp instance {}\nchannel: {}\napp_id: {}\nprotocol_version: {}",
            value_or_unknown(data, "instance_id"),
            value_or_unknown(data, "channel"),
            value_or_unknown(data, "app_id"),
            value_or_unknown(data, "protocol_version")
        ),
        ActionKind::TabCreate => format!(
            "Created tab {} in window {} (active index {}, tab count {})",
            nested_value_or_unknown(data, &["tab", "id"]),
            nested_value_or_unknown(data, &["window", "id"]),
            nested_value_or_unknown(data, &["tab", "active_index"]),
            nested_value_or_unknown(data, &["tab", "count"])
        ),
        ActionKind::PaneSplit => format!(
            "Split created pane {}",
            nested_value_or_unknown(data, &["pane", "id"])
        ),
        _ => serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string()),
    }
}

fn value_or_unknown(data: &serde_json::Value, key: &str) -> String {
    nested_value_or_unknown(data, &[key])
}

fn nested_value_or_unknown(data: &serde_json::Value, path: &[&str]) -> String {
    let value = path
        .iter()
        .try_fold(data, |value, key| value.get(*key))
        .unwrap_or(&serde_json::Value::Null);
    match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Null => "<unknown>".to_owned(),
        value => value.to_string(),
    }
}

// -------------------------------------------------------------- completions

pub fn generate_completions_to_stdout(shell: Option<Shell>, bin_name: &str) -> Result<(), ControlError> {
    let shell = shell.or_else(Shell::from_env).ok_or_else(|| {
        ControlError::new(
            ErrorCode::InvalidParams,
            "could not determine shell from environment; provide a shell argument",
        )
    })?;
    generate_completions(shell, bin_name, &mut std::io::stdout())
}

pub fn generate_completions(shell: Shell, bin_name: &str, out: &mut impl std::io::Write) -> Result<(), ControlError> {
    let mut cmd = ControlArgs::clap_command_for(bin_name);
    generate(shell, &mut cmd, bin_name, out);
    Ok(())
}

#[cfg(test)]
pub fn generate_completion_string(shell: Shell) -> Result<String, ControlError> {
    let mut buf = Vec::new();
    generate_completions(shell, "warpctrl", &mut buf)?;
    String::from_utf8(buf).map_err(|err| {
        ControlError::with_details(ErrorCode::Internal, "failed to render local-control completions", err.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(parts: &[&str]) -> Vec<OsString> {
        parts.iter().map(OsString::from).collect()
    }

    #[test]
    fn control_mode_flag_stripping() {
        // No flag -> None (normal warp parsing continues upstream).
        assert!(ControlArgs::try_parse_control_mode_from(os_args(&["warp", "agent", "run"])).is_none());
        let parsed = ControlArgs::try_parse_control_mode_from(os_args(&["warp-oss", "--warpctrl", "instance", "list"])).unwrap().unwrap();
        assert!(matches!(parsed.command, ControlCommand::Instance(InstanceCommand::List)));
        assert_eq!(parsed.output_format, OutputFormat::Pretty);
        // Everything before the flag is dropped, even flags.
        let parsed = ControlArgs::try_parse_control_mode_from(os_args(&["warp", "--debug", "--warpctrl", "--output-format", "json", "app", "ping"]))
            .unwrap().unwrap();
        assert_eq!(parsed.output_format, OutputFormat::Json);
        assert!(matches!(parsed.command, ControlCommand::App(AppCommand::Ping(_))));
    }

    #[test]
    fn argv0_parse_and_conflicts() {
        let parsed = ControlArgs::try_parse_from(os_args(&["warpctrl", "tab", "create", "--type", "terminal", "--instance", "inst_1"]), "warpctrl").unwrap();
        assert!(matches!(parsed.command, ControlCommand::Tab(TabCommand::Create(_))));
        // --instance conflicts with --pid at the clap layer.
        assert!(ControlArgs::try_parse_from(os_args(&["warpctrl", "app", "ping", "--instance", "x", "--pid", "3"]), "warpctrl").is_err());
        // Unknown subcommand is a clap error.
        assert!(ControlArgs::try_parse_from(os_args(&["warpctrl", "bogus"]), "warpctrl").is_err());
    }

    #[test]
    fn target_selector_conversion() {
        let args = TargetArgs { window: Some("active".into()), tab: Some("t9".into()), pane_index: Some(2), session: Some("active".into()), ..Default::default() };
        let t = target_selector(&args).unwrap();
        assert_eq!(t.window, Some(WindowTarget::Active));
        assert_eq!(t.tab, Some(TabTarget::Id { id: TabSelector("t9".into()) }));
        assert_eq!(t.pane, Some(PaneTarget::Index { index: 2 }));
        assert_eq!(t.session, Some(SessionTarget::Active));

        let args = TargetArgs { window_index: Some(1), window_title: None, tab_title: Some("Build".into()), pane: Some("p1".into()), ..Default::default() };
        let t = target_selector(&args).unwrap();
        assert_eq!(t.window, Some(WindowTarget::Index { index: 1 }));
        assert_eq!(t.tab, Some(TabTarget::Title { title: "Build".into() }));
        assert_eq!(t.pane, Some(PaneTarget::Id { id: PaneSelector("p1".into()) }));

        let args = TargetArgs { session: Some(String::new()), ..Default::default() };
        let e = target_selector(&args).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidSelector);
    }

    #[test]
    fn instance_selector_precedence() {
        let by_id = TargetArgs { instance: Some("inst_7".into()), pid: None, ..Default::default() };
        assert_eq!(instance_selector(&by_id), InstanceSelector::Id(InstanceId("inst_7".into())));
        let by_pid = TargetArgs { pid: Some(42), ..Default::default() };
        assert_eq!(instance_selector(&by_pid), InstanceSelector::Pid(42));
        assert_eq!(instance_selector(&TargetArgs::default()), InstanceSelector::Active);
    }

    #[test]
    fn tab_mode_helpers() {
        let base = || TabActivateArgs { target: TargetArgs::default(), previous: false, next: false, last: false };
        let mut a = base(); a.previous = true;
        assert_eq!(tab_activation_mode(&a), TabActivationMode::Previous);
        let mut a = base(); a.next = true;
        assert_eq!(tab_activation_mode(&a), TabActivationMode::Next);
        let mut a = base(); a.last = true;
        assert_eq!(tab_activation_mode(&a), TabActivationMode::Last);
        assert_eq!(tab_activation_mode(&base()), TabActivationMode::Target);

        let cbase = || TabCloseArgs { target: TargetArgs::default(), active: false, others: false, right_of: false };
        let mut c = cbase(); c.others = true;
        assert_eq!(tab_close_mode(&c), TabCloseMode::Others);
        let mut c = cbase(); c.right_of = true;
        assert_eq!(tab_close_mode(&c), TabCloseMode::RightOf);
        let mut c = cbase(); c.active = true;
        assert_eq!(tab_close_mode(&c), TabCloseMode::Active);
        assert_eq!(tab_close_mode(&cbase()), TabCloseMode::Target);
    }

    #[test]
    fn human_readable_rendering() {
        let ping = serde_json::json!({"instance_id": "inst_1", "protocol_version": 1});
        assert_eq!(
            render_human_readable(ActionKind::AppPing, &ping),
            "Warp instance inst_1 is reachable (protocol version 1)"
        );
        let ver = serde_json::json!({"instance_id": "inst_1", "channel": "warp-oss", "app_id": "dev.warp.WarpOss", "protocol_version": 1});
        assert_eq!(
            render_human_readable(ActionKind::AppVersion, &ver),
            "Warp instance inst_1\nchannel: warp-oss\napp_id: dev.warp.WarpOss\nprotocol_version: 1"
        );
        let created = serde_json::json!({"tab": {"id": "t1", "active_index": 0, "count": 1}, "window": {"id": "w1"}});
        assert_eq!(
            render_human_readable(ActionKind::TabCreate, &created),
            "Created tab t1 in window w1 (active index 0, tab count 1)"
        );
        let split = serde_json::json!({"pane": {"id": "p2"}});
        assert_eq!(render_human_readable(ActionKind::PaneSplit, &split), "Split created pane p2");
        // Missing fields render as <unknown>; other actions fall back to pretty JSON.
        assert!(render_human_readable(ActionKind::AppPing, &serde_json::json!({})).contains("<unknown>"));
        assert_eq!(render_human_readable(ActionKind::ThemeList, &serde_json::json!({"a": 1})), "{\n  \"a\": 1\n}");
    }

    #[test]
    fn json_value_or_string_setting_values() {
        assert_eq!(parse_json_value_or_string("true".into()), serde_json::Value::Bool(true));
        assert_eq!(parse_json_value_or_string("42".into()), serde_json::json!(42));
        assert_eq!(parse_json_value_or_string("\"x\"".into()), serde_json::json!("x"));
        assert_eq!(parse_json_value_or_string("plain".into()), serde_json::Value::String("plain".into()));
    }

    #[test]
    fn completions_mention_commands() {
        let bash = generate_completion_string(Shell::Bash).unwrap();
        assert!(bash.contains("warpctrl"), "bash completions should name the binary");
        assert!(bash.contains("instance"), "bash completions should include subcommands");
    }
}
