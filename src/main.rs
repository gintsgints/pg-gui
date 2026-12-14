// Release builds on Windows must not open a console window next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod app;
mod assets;
mod config;
mod data_model;
mod db;
mod db_tree;
mod debug;
mod definitions;
mod export;
mod file_tree;
mod highlight;
mod instance;
mod logging;
mod lsp;
mod palette;
mod params;
mod plan;
mod plan_source;
mod results;
mod schema_diff;
mod snippets;
mod statement;

use gpui::{
    Action, App, AppContext as _, Bounds, Global, KeyBinding, WeakEntity, WindowBounds,
    WindowOptions, actions, px, size,
};
use gpui_component::{Root, Theme, ThemeRegistry, TitleBar};

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

actions!(
    pg_gui,
    [
        RunQuery,
        RunWithParameters,
        RunScripts,
        CompareSchemas,
        ExplainPlan,
        ExplainAnalyze,
        ToggleAutocommit,
        Commit,
        Rollback,
        CancelQuery,
        ExportCsv,
        CopyCell,
        SelectAllRows,
        ClearRowSelection,
        ExportInserts,
        AiComplete,
        NewFile,
        CloseTab,
        NextTab,
        PrevTab,
        OpenFile,
        OpenFolder,
        ToggleFilesPanel,
        ToggleResultsPanel,
        ToggleMaximize,
        MaximizeEditor,
        MaximizeResults,
        ToggleDbPanel,
        RefreshDbTree,
        SaveFile,
        OpenPalette,
        OpenSnippets,
        OpenCommands,
        OpenConfig,
        NewConnection,
        EditConnection,
        CopyConnection,
        OpenGitHub,
        FormatScript,
        ToggleFormatOnSave,
        ToggleComment,
        NextDiagnostic,
        PrevDiagnostic,
        StartDebug,
        DebugStepOver,
        DebugStepInto,
        DebugContinue,
        DebugStop,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ShowHelp,
        Quit
    ]
);

/// Connect to a specific connection string; carried by the "Recent"
/// application-menu items so each remembers which URL it reconnects to and
/// the name it was saved under (empty when unnamed).
#[derive(Clone, PartialEq, Action)]
#[action(namespace = pg_gui, no_json)]
pub struct Connect {
    pub url: String,
    pub name: String,
}

/// Open a specific folder in the files side panel; carried by the
/// File ▸ Open Recent Folder menu items.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = pg_gui, no_json)]
pub struct OpenRecentFolder(pub std::path::PathBuf);

/// Switch to a specific color theme; carried by the View ▸ Theme menu
/// items.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = pg_gui, no_json)]
pub struct SetTheme(pub config::ThemeSelection);

/// Register the vendored Catppuccin theme set (from gpui-component's
/// themes gallery) and make Mocha the app's dark theme and Latte its
/// light one; View ▸ Theme picks which of the two is active. The
/// gpui-component defaults stay in place if the JSON ever fails to parse.
fn load_catppuccin(cx: &mut App) {
    if let Err(err) = ThemeRegistry::global_mut(cx)
        .load_themes_from_str(include_str!("../themes/catppuccin.json"))
    {
        tracing::warn!("failed to load Catppuccin themes: {err:#}");
        return;
    }
    let registry = ThemeRegistry::global(cx);
    let light = registry.themes().get("Catppuccin Latte").cloned();
    let dark = registry.themes().get("Catppuccin Mocha").cloned();
    let theme = Theme::global_mut(cx);
    if let Some(light) = light {
        theme.light_theme = light;
    }
    if let Some(dark) = dark {
        theme.dark_theme = dark;
    }
}

/// The app's key bindings. `gpui_component::init` must run first: a later
/// binding wins, which the grid's escape override relies on.
/// `secondary-<key>` as a static keystroke: cmd on macOS, ctrl elsewhere.
/// gpui resolves its own `secondary-` alias only in `KeyBinding::load`;
/// `KeyBinding::new` rejects it.
macro_rules! secondary {
    ($key:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $key)
        } else {
            concat!("ctrl-", $key)
        }
    };
}

fn bind_keys(cx: &mut App) {
    // cmd-h is taken by "hide app" conventions outside macOS (and ctrl-h
    // by backspace in some Linux toolkits), so help lives on F1 there.
    let help_key = if cfg!(target_os = "macos") {
        "cmd-h"
    } else {
        "f1"
    };
    cx.bind_keys([
        KeyBinding::new(secondary!("enter"), RunQuery, None),
        KeyBinding::new("ctrl-enter", RunQuery, None),
        KeyBinding::new(secondary!("alt-enter"), RunWithParameters, None),
        KeyBinding::new(secondary!("shift-enter"), RunScripts, None),
        KeyBinding::new("ctrl-shift-enter", RunScripts, None),
        KeyBinding::new(secondary!("e"), ExplainPlan, None),
        KeyBinding::new(secondary!("shift-e"), ExplainAnalyze, None),
        KeyBinding::new(secondary!("i"), AiComplete, None),
        KeyBinding::new("ctrl-space", AiComplete, None),
        KeyBinding::new(secondary!("t"), NewFile, None),
        KeyBinding::new(secondary!("w"), CloseTab, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevTab, None),
        KeyBinding::new(secondary!("o"), OpenFile, None),
        KeyBinding::new(secondary!("b"), ToggleFilesPanel, None),
        KeyBinding::new(secondary!("1"), ToggleDbPanel, None),
        KeyBinding::new(secondary!("2"), ToggleFilesPanel, None),
        KeyBinding::new(secondary!("3"), ToggleResultsPanel, None),
        KeyBinding::new(secondary!("shift-m"), ToggleMaximize, None),
        KeyBinding::new(secondary!("s"), SaveFile, None),
        KeyBinding::new(secondary!("p"), OpenPalette, None),
        KeyBinding::new(secondary!("shift-p"), OpenCommands, None),
        KeyBinding::new(secondary!(","), OpenConfig, None),
        KeyBinding::new(secondary!("shift-f"), FormatScript, None),
        KeyBinding::new(secondary!("/"), ToggleComment, None),
        KeyBinding::new(secondary!("j"), NextDiagnostic, None),
        KeyBinding::new(secondary!("k"), PrevDiagnostic, None),
        KeyBinding::new(secondary!("shift-d"), StartDebug, None),
        KeyBinding::new("f5", DebugContinue, None),
        KeyBinding::new("f10", DebugStepOver, None),
        KeyBinding::new("f11", DebugStepInto, None),
        KeyBinding::new("shift-f5", DebugStop, None),
        KeyBinding::new(secondary!("="), ZoomIn, None),
        KeyBinding::new(secondary!("shift-="), ZoomIn, None),
        KeyBinding::new(secondary!("-"), ZoomOut, None),
        KeyBinding::new(secondary!("0"), ZoomReset, None),
        KeyBinding::new(help_key, ShowHelp, None),
        KeyBinding::new(secondary!("q"), Quit, None),
        // Scoped to the results grid's own key context, so cmd-c keeps
        // meaning "copy text" everywhere else (the editors, inputs).
        KeyBinding::new(secondary!("c"), CopyCell, Some("DataTable")),
        KeyBinding::new(secondary!("a"), SelectAllRows, Some("DataTable")),
        // Overrides the grid's own escape (later binding wins), which
        // never clears the multi-row selection pg-gui keeps beside it.
        KeyBinding::new("escape", ClearRowSelection, Some("DataTable")),
    ]);
}

/// The window's app view, for the app-wide `Quit` fallback. Read through
/// this rather than the window: an action is dispatched with its window
/// leased out of the app, so the window handle cannot be read from a global
/// listener and the check would always pass.
struct MainView(WeakEntity<app::PgGuiApp>);

impl Global for MainView {}

/// Whether the app has a tab running SQL, which refuses a quit.
fn sql_running(cx: &App) -> bool {
    cx.try_global::<MainView>()
        .and_then(|view| view.0.upgrade())
        .is_some_and(|view| view.read(cx).has_running_tabs())
}

fn main() {
    // First thing, so the instance check and everything after it can report.
    let log = logging::init();
    // Naming the file is the point of the line: a windowed launch has no
    // stderr to read, so this is what says where its diagnostics went.
    let destination = log.as_ref().map_or_else(
        || "stderr only".to_string(),
        |path| path.display().to_string(),
    );
    tracing::info!(
        "pg-gui {} starting, logging to {destination}",
        env!("CARGO_PKG_VERSION")
    );

    #[cfg(feature = "dhat-heap")]
    let profiler = std::cell::RefCell::new(Some(
        dhat::Profiler::builder()
            .trim_backtraces(Some(
                std::env::var("DHAT_TRIM")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(100),
            ))
            .build(),
    ));

    // Only one instance may run: two would race each other for
    // config.json and swap each other's tabs in through the file watcher.
    // A second launch raises the running instance's window and exits.
    let Some(instance) = instance::acquire() else {
        eprintln!("pg-gui is already running — activating its window");
        return;
    };

    // AccessKit is force-disabled for now: gpui-component's Combobox tracks
    // the same focus handle on both the trigger and the popover list while
    // open (combobox.rs `focus_handle()` returns the list's handle when
    // open; the List element tracks it too), which trips gpui's debug
    // assertion "set_focus called more than once in a single frame" the
    // moment an assistive technology activates the accessibility tree.
    // Drop back to `gpui_platform::application()` once fixed upstream.
    //
    // The asset source is the component icon bundle (plus the icons pg-gui
    // draws itself, `assets::AppAssets`): gpui-component draws
    // some of its own controls with `IconName` SVGs, which it loads through
    // the app's asset source — the editor's code-folding chevron among them
    // (built in its `set_editor_style`, so an app cannot restyle it) — and
    // without a source registered they paint nothing at all.
    let app = gpui::Application::new_inaccessible(gpui_platform::current_platform(false))
        .with_assets(assets::AppAssets);

    app.run(move |cx: &mut App| {
        #[cfg(feature = "dhat-heap")]
        cx.on_app_quit(move |_| {
            drop(profiler.borrow_mut().take());
            async {}
        })
        .detach();

        instance.install(cx);
        gpui_component::init(cx);
        load_catppuccin(cx);

        bind_keys(cx);
        // Global handlers run only when nothing in the window handled the
        // action, so this is the fallback for when the app view (which
        // confirms unsaved edits first) isn't in the dispatch path, e.g.
        // while a dialog holds focus. Running SQL still refuses the quit
        // there; the dialog already on screen is left alone.
        cx.on_action(|_: &Quit, cx| {
            if !sql_running(cx) {
                cx.quit();
            }
        });
        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);

        let bounds = Bounds::centered(None, size(px(1200.), px(800.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            // Transparent native title bar: the app draws its own
            // (`TitleBar` in `PgGuiApp::render`) with the connection
            // combobox in it.
            titlebar: Some(TitleBar::title_bar_options()),
            ..Default::default()
        };

        cx.spawn(async move |cx| {
            cx.open_window(options, |window, cx| {
                let view = app::PgGuiApp::view(window, cx);
                cx.set_global(MainView(view.downgrade()));
                cx.new(|cx| Root::new(view, window, cx))
            })
            .await?;
            Ok::<_, anyhow::Error>(())
        })
        .detach();
    });
}
