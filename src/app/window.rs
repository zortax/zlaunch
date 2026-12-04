use crate::app::{DaemonEvent, DaemonEventSender, WindowEvent};
use crate::compositor::Compositor;
use crate::config::{ConfigModule, LauncherMode, get_combined_modules};
use crate::items::{ApplicationItem, ListItem, WindowItem};
use crate::ui::LauncherView;
use gpui_kit::base::input::Copy;
use gpui_kit::base::{TextSelection, TextSelectionLayer};
use gpui_kit::component::ActiveTheme;
use gpui_kit::{
    App, AppContext, Bounds, ClipboardItem, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Styled, Window, WindowBackgroundAppearance, WindowBounds, WindowDecorations,
    WindowHandle, WindowKind, WindowOptions, div,
    layer_shell::{Anchor, KeyboardInteractivity, LayerShellOptions},
    point, px, size,
};
use std::sync::Arc;
use tracing::warn;

/// Custom window root for layer-shell surfaces.
/// Avoids `gpui_kit::component::Root`'s `window_border()`, which draws a CSD
/// shadow/inset across transparent layer-shell backdrops.
pub struct LauncherRoot {
    view: Entity<LauncherView>,
}

impl LauncherRoot {
    fn new(view: Entity<LauncherView>) -> Self {
        Self { view }
    }

    fn on_action_copy(&mut self, _: &Copy, window: &mut Window, cx: &mut Context<Self>) {
        let text = TextSelection::selected_text(window, cx).trim().to_string();
        if text.is_empty() {
            cx.propagate();
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }
}

impl gpui_kit::Render for LauncherRoot {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(cx.theme().font_size);

        div()
            .id("root")
            .key_context("Root")
            .on_action(cx.listener(Self::on_action_copy))
            .relative()
            .size_full()
            .font_family(cx.theme().font_family.clone())
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(TextSelectionLayer)
            .child(self.view.clone())
    }
}

/// Handle to an open launcher window, containing both the window and view entity.
pub struct LauncherWindow {
    pub handle: WindowHandle<LauncherRoot>,
    pub launcher_view: Entity<LauncherView>,
}

pub fn create_and_show_window(
    applications: Vec<ApplicationItem>,
    compositor: Arc<dyn Compositor>,
    modes: Vec<LauncherMode>,
    event_tx: DaemonEventSender,
    cx: &mut App,
) -> anyhow::Result<LauncherWindow> {
    // Fetch open windows from compositor (if not disabled)
    let combined_modules = get_combined_modules();
    let windows = if combined_modules.contains(&ConfigModule::Windows) {
        fetch_windows(compositor.as_ref())
    } else {
        Vec::new()
    };
    create_and_show_window_impl(applications, compositor, windows, modes, event_tx, cx)
}

fn create_and_show_window_impl(
    applications: Vec<ApplicationItem>,
    compositor: Arc<dyn Compositor>,
    windows: Vec<WindowItem>,
    modes: Vec<LauncherMode>,
    event_tx: DaemonEventSender,
    cx: &mut App,
) -> anyhow::Result<LauncherWindow> {
    // Combine windows and applications into items list
    // Built-in actions and submenus are added by the delegate
    // Order doesn't matter here - sort_priority in delegate handles display order
    let mut items: Vec<ListItem> = Vec::with_capacity(windows.len() + applications.len());
    items.extend(windows.into_iter().map(ListItem::Window));
    items.extend(applications.into_iter().map(ListItem::Application));

    // Get display size based on config
    let config = crate::config::config();
    let (launcher_w, launcher_h) = config.get_launcher_size();

    let display_size = if !config.enable_backdrop {
        // No backdrop - window is exactly the launcher panel size
        size(px(launcher_w), px(launcher_h))
    } else if let Some((w, h)) = config.window_size {
        // User-configured window size with backdrop - ensure it's at least as large as launcher panel
        let final_w = w.max(launcher_w);
        let final_h = h.max(launcher_h);
        if final_w != w || final_h != h {
            warn!(
                "Configured window_size ({}, {}) is smaller than launcher_size ({}, {}). Using ({}, {}).",
                w, h, launcher_w, launcher_h, final_w, final_h
            );
        }
        size(px(final_w), px(final_h))
    } else if compositor.name() == "KWin" {
        // For KDE/KWin, use fixed 1920x1080
        size(px(1920.0), px(1080.0))
    } else {
        // For other compositors, 8K and hope for the best
        size(px(5680.0), px(4320.0))
    };

    let fullscreen_bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: display_size,
    };

    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(fullscreen_bounds)),
        titlebar: None,
        focus: true,
        show: true,
        app_id: Some("zlaunch".to_string()),
        window_background: WindowBackgroundAppearance::Transparent,
        window_decorations: Some(WindowDecorations::Server),
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: "zlaunch".to_string(),
            layer: config.layer_shell_layer.into(),
            // Anchor to all edges = fullscreen overlay
            anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            // Cover panels like Waybar when backdrop is enabled
            exclusive_zone: if config.enable_backdrop {
                Some(px(-1.0))
            } else {
                None
            },
            // Exclusive keyboard so typing works immediately
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            ..Default::default()
        }),
        ..Default::default()
    };

    // We need to capture the launcher view entity from inside the closure
    let launcher_view_cell: std::cell::RefCell<Option<Entity<LauncherView>>> =
        std::cell::RefCell::new(None);

    let window_handle = cx.open_window(options, |window, cx| {
        let on_hide = move || {
            let _ = event_tx.send(DaemonEvent::Window(WindowEvent::RequestHide));
        };
        let view =
            cx.new(|cx| LauncherView::new(items, compositor.clone(), modes, on_hide, window, cx));

        // Auto-focus the list/search input
        view.update(cx, |launcher: &mut LauncherView, cx| {
            launcher.focus(window, cx);
        });

        // Store the view entity for later access
        *launcher_view_cell.borrow_mut() = Some(view.clone());

        cx.new(|_cx| LauncherRoot::new(view))
    })?;

    window_handle.update(cx, |_root, window, _cx| {
        window.activate_window();
    })?;

    let launcher_view = launcher_view_cell
        .into_inner()
        .expect("Launcher view should have been created");

    Ok(LauncherWindow {
        handle: window_handle,
        launcher_view,
    })
}

pub fn close_window(handle: &WindowHandle<LauncherRoot>, cx: &mut App) {
    let _ = handle.update(cx, |_root, window, _cx| {
        window.remove_window();
    });
}

/// Fetch open windows from the compositor and convert to WindowItems.
fn fetch_windows(compositor: &dyn Compositor) -> Vec<WindowItem> {
    match compositor.list_windows() {
        Ok(windows) => windows
            .into_iter()
            .map(|info| {
                // Only resolve icon from class if compositor didn't provide icon data
                let icon_path = if info.icon_data.is_some() {
                    None
                } else {
                    resolve_window_icon(&info.class)
                };
                WindowItem::from_window_info(info, icon_path)
            })
            .collect(),
        Err(e) => {
            warn!(%e, "Failed to list windows");
            Vec::new()
        }
    }
}

/// Try to resolve an icon path for a window based on its app class.
fn resolve_window_icon(app_class: &str) -> Option<std::path::PathBuf> {
    use crate::ui::icon::resolve_icon_path;

    // Try the class name directly (most apps use this)
    if let Some(path) = resolve_icon_path(app_class) {
        return Some(path);
    }

    // Try lowercase version
    let lower = app_class.to_lowercase();
    if let Some(path) = resolve_icon_path(&lower) {
        return Some(path);
    }

    // For reverse-DNS style names (org.kde.dolphin), try the last segment
    if let Some(name) = app_class.rsplit('.').next() {
        if let Some(path) = resolve_icon_path(name) {
            return Some(path);
        }
        if let Some(path) = resolve_icon_path(&name.to_lowercase()) {
            return Some(path);
        }
    }

    None
}
