mod localization;
mod providers;
mod store;

use localization::{Language, LanguageSettings, Locale};
use providers::{DeviceCode, Provider, UsageSnapshot};
use store::{AccountRef, Store, TrayDisplay};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WindowEvent,
};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_positioner::{Position, WindowExt};
use tokio::sync::{Notify, RwLock};

const TRAY_ID: &str = "main";

#[cfg(target_os = "windows")]
struct TrayMenu {
    items: [tauri::menu::MenuItem<tauri::Wry>; 3],
}

#[cfg(target_os = "windows")]
fn update_tray_menu(app: &AppHandle, locale: Locale) {
    if let Some(menu) = app.try_state::<TrayMenu>() {
        for (item, label) in menu.items.iter().zip(locale.tray_menu_labels()) {
            let _ = item.set_text(label);
        }
    }
}

/// When the panel was last hidden by losing focus. Clicking the tray icon blurs the
/// panel before the click event arrives, so without this the click would reopen it.
static LAST_BLUR_HIDE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Tracks whether the panel WebView is alive and rendering across background suspension.
/// macOS may reclaim hidden `WKWebView` WebContent processes (at login or after idle/sleep),
/// leaving an empty vibrancy shell unless we discard and recreate the window.
struct PanelHealth {
    open_seq: AtomicU64,
    ready: AtomicBool,
    terminated: AtomicBool,
    rebuilding: AtomicBool,
}

impl PanelHealth {
    const fn new() -> Self {
        Self {
            open_seq: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            terminated: AtomicBool::new(false),
            rebuilding: AtomicBool::new(false),
        }
    }

    fn begin_open(&self) -> u64 {
        self.ready.store(false, Ordering::SeqCst);
        self.open_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn ack(&self, seq: Option<u64>) {
        let current = self.open_seq.load(Ordering::SeqCst);
        if current != 0 && seq.is_none_or(|s| s == current) {
            self.ready.store(true, Ordering::SeqCst);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn timed_out(&self, seq: u64) -> bool {
        self.open_seq.load(Ordering::SeqCst) == seq && !self.ready.load(Ordering::SeqCst)
    }

    #[cfg(any(target_os = "macos", test))]
    fn mark_terminated(&self) {
        self.terminated.store(true, Ordering::SeqCst);
        self.ready.store(false, Ordering::SeqCst);
    }

    fn take_terminated(&self) -> bool {
        self.terminated.swap(false, Ordering::SeqCst)
    }

    fn is_rebuilding(&self) -> bool {
        self.rebuilding.load(Ordering::SeqCst)
    }
}

static PANEL_HEALTH: PanelHealth = PanelHealth::new();

struct AppState {
    http: reqwest::Client,
    providers: Vec<Box<dyn Provider>>,
    snapshots: RwLock<Vec<UsageSnapshot>>,
    store: RwLock<Store>,
    refreshes: RefreshQueue,
    active_provider: std::sync::Mutex<Option<String>>,
    /// Bumped on every billing token change per account, so a slow save can't undo a later remove.
    billing_ops: std::sync::Mutex<std::collections::HashMap<String, u64>>,
}

type Shared = Arc<AppState>;

impl AppState {
    fn new(store: Store, providers: Vec<Box<dyn Provider>>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("http client"),
            providers,
            snapshots: RwLock::new(vec![]),
            store: RwLock::new(store),
            refreshes: RefreshQueue::default(),
            active_provider: Default::default(),
            billing_ops: Default::default(),
        }
    }

    fn bump_billing_op(&self, account: &str) -> u64 {
        let mut ops = self.billing_ops.lock().unwrap();
        let v = ops.entry(account.to_string()).or_default();
        *v += 1;
        *v
    }

    fn provider(&self, id: &str) -> Result<&dyn Provider, String> {
        self.providers
            .iter()
            .find(|p| p.id() == id)
            .map(|p| p.as_ref())
            .ok_or_else(|| format!("unknown provider {id}"))
    }
}

/// Providers in the user's order, then any not yet ordered in registry order.
fn ordered_providers<'a>(state: &'a AppState, order: &[String]) -> Vec<&'a dyn Provider> {
    let mut ps: Vec<&dyn Provider> = state.providers.iter().map(|p| p.as_ref()).collect();
    ps.sort_by_key(|p| order.iter().position(|id| id == p.id()).unwrap_or(usize::MAX));
    ps
}

/// Sorts snapshots by provider order, then by the stored account order. Stable, so
/// discovered accounts (not in the stored list) keep their relative order.
fn sort_snapshots(snaps: &mut [UsageSnapshot], state: &AppState, cfg: &store::Config) {
    let ps = ordered_providers(state, &cfg.provider_order);
    let rank = |s: &UsageSnapshot| {
        let p = ps.iter().position(|p| p.id() == s.provider_id).unwrap_or(usize::MAX);
        let a = cfg
            .accounts
            .iter()
            .position(|a| a.provider == s.provider_id && Some(&a.id) == s.account_id.as_ref())
            .unwrap_or(usize::MAX);
        (p, a)
    };
    snaps.sort_by_key(rank);
}

enum SnapshotUpdate {
    All(Vec<UsageSnapshot>),
    Provider(&'static str, Vec<UsageSnapshot>),
    Keep,
}

impl SnapshotUpdate {
    fn apply(self, cache: &mut Vec<UsageSnapshot>) {
        match self {
            Self::All(snaps) => *cache = snaps,
            Self::Provider(id, snaps) => {
                cache.retain(|snapshot| snapshot.provider_id != id);
                cache.extend(snaps);
            }
            Self::Keep => {}
        }
    }
}

/// Sorts and publishes full or provider-specific updates under the same lock.
/// Everything happens under the snapshots write lock so a refresh and a re-sort can't
/// interleave and publish an older copy last.
async fn publish(app: &AppHandle, state: &AppState, fresh: SnapshotUpdate) {
    // Keep settings stable through the tray update so an in-flight refresh can't
    // put an old language back after set_language has completed.
    let store = state.store.read().await;
    let cfg = &store.config;
    let mut cache = state.snapshots.write().await;
    fresh.apply(&mut cache);
    sort_snapshots(&mut cache, state, cfg);
    for s in cache.iter_mut() {
        s.hidden = is_hidden(s, cfg);
    }
    update_tray(app, &cache, &cfg.tray_display, cfg.language.settings().locale);
    let _ = app.emit("usage-updated", cache.clone());
}

// Higher scopes include all the work of lower scopes when a batch starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Refresh {
    CatchUp,
    Panel,
    Full,
}

#[derive(Default)]
struct RefreshQueue {
    pending: std::sync::Mutex<Option<Refresh>>,
    wake: Notify,
}

impl RefreshQueue {
    fn request(&self, scope: Refresh) {
        let mut pending = self.pending.lock().unwrap();
        *pending = (*pending).max(Some(scope));
        self.wake.notify_one();
    }

    fn take(&self, full_due: bool) -> Option<Refresh> {
        let pending = self.pending.lock().unwrap().take();
        if full_due { Some(Refresh::Full) } else { pending }
    }

    fn full_ready(&self) {
        // The upcoming publication satisfies panel opens and tab changes during the fetch.
        // Keep new full requests: account or billing settings may have changed mid-flight.
        let mut pending = self.pending.lock().unwrap();
        if *pending != Some(Refresh::Full) {
            *pending = None;
        }
    }
}

fn is_hidden(s: &UsageSnapshot, cfg: &store::Config) -> bool {
    cfg.hidden.iter().any(|a| a.provider == s.provider_id && Some(&a.id) == s.account_id.as_ref())
}

fn can_defer(s: &UsageSnapshot, cfg: &store::Config, active: Option<&str>) -> bool {
    active != Some(s.provider_id.as_str())
        && is_hidden(s, cfg)
        && !matches!(&cfg.tray_display, TrayDisplay::Pinned { provider, account }
            if provider == &s.provider_id && Some(account) == s.account_id.as_ref())
}

async fn fetch_provider(
    p: &dyn Provider,
    http: &reqwest::Client,
    accounts: &[AccountRef],
    cached: &[UsageSnapshot],
) -> Vec<UsageSnapshot> {
    if let Some(discovered) = p.fetch_discovered(http, cached).await {
        return discovered;
    }
    let mut snaps = Vec::new();
    for a in accounts {
        if let Some(previous) = providers::cached_account(cached, &a.id) {
            snaps.push(previous);
            continue;
        }
        let snap = match store::read_secret(&a.provider, &a.id) {
            Ok(Some(secret)) => p.fetch(http, &a.id, &secret).await,
            other => {
                let mut s = UsageSnapshot::empty(p, Some(&a.id));
                match other {
                    Err(e) => s.error = Some(format!("Couldn't read the token from the system credential store: {e}")),
                    _ => s.needs_auth = true,
                }
                // Keep the billing token manageable even when the main token is unusable.
                s.billing_configured =
                    a.provider == "copilot" && store::get_secret(providers::copilot::BILLING_KEY, &a.id).is_some();
                s
            }
        };
        snaps.push(snap);
    }
    if snaps.is_empty() {
        let mut s = UsageSnapshot::empty(p, None);
        s.needs_auth = true;
        snaps.push(s);
    }
    snaps
}

async fn fetch_batch(state: &Shared, scope: Refresh) -> Option<Vec<UsageSnapshot>> {
    let cfg = state.store.read().await.config.clone();
    let active = state.active_provider.lock().unwrap().clone();
    let previous = state.snapshots.read().await;
    let needs_catch_up = |s: &UsageSnapshot| s.deferred && !can_defer(s, &cfg, active.as_deref());
    if scope == Refresh::CatchUp && !previous.iter().any(needs_catch_up) {
        return None;
    }

    // One task per provider, still sequential within an account list. publish restores user order.
    let mut tasks = tokio::task::JoinSet::new();
    let mut snaps = Vec::new();
    for (index, provider) in state.providers.iter().enumerate() {
        let group = previous.iter().filter(|s| s.provider_id == provider.id());
        if scope == Refresh::CatchUp && !group.clone().any(needs_catch_up) {
            snaps.extend(group.cloned());
            continue;
        }
        let cached: Vec<_> = match scope {
            Refresh::Full => vec![],
            Refresh::Panel => group
                .filter(|s| can_defer(s, &cfg, active.as_deref()))
                .cloned()
                .map(|mut s| {
                    s.deferred = true;
                    s
                })
                .collect(),
            Refresh::CatchUp => group.filter(|s| !needs_catch_up(s)).cloned().collect(),
        };
        let state = state.clone();
        let accounts: Vec<_> = cfg.accounts.iter().filter(|a| a.provider == provider.id()).cloned().collect();
        tasks.spawn(async move {
            fetch_provider(state.providers[index].as_ref(), &state.http, &accounts, &cached).await
        });
    }
    drop(previous);
    for group in tasks.join_all().await {
        snaps.extend(group);
    }
    Some(snaps)
}

async fn refresh_usage(app: &AppHandle, state: &Shared, scope: Refresh) {
    if let Some(snaps) = fetch_batch(state, scope).await {
        if scope == Refresh::Full {
            state.refreshes.full_ready();
        }
        publish(app, state, SnapshotUpdate::All(snaps)).await;
    }
}

/// Re-applies order and visibility to the cached snapshots, without refetching.
async fn resort(app: &AppHandle, state: &AppState) {
    publish(app, state, SnapshotUpdate::Keep).await;
}

#[tauri::command]
/// `order` lists only the providers the user could drag (those shown in the overview).
/// They're placed into the slots they already occupy in the full order, so hidden and
/// unconnected providers keep their positions.
async fn set_provider_order(app: AppHandle, state: State<'_, Shared>, order: Vec<String>) -> Result<(), String> {
    {
        let mut st = state.store.write().await;
        let mut full: Vec<String> =
            ordered_providers(&state, &st.config.provider_order).iter().map(|p| p.id().to_string()).collect();
        let mut next = order.iter();
        for slot in full.iter_mut().filter(|id| order.contains(id)) {
            *slot = next.next().unwrap().clone();
        }
        st.config.provider_order = full;
        st.save()?;
    }
    resort(&app, &state).await;
    Ok(())
}

#[tauri::command]
async fn set_account_hidden(
    app: AppHandle,
    state: State<'_, Shared>,
    provider: String,
    account: String,
    hidden: bool,
) -> Result<(), String> {
    {
        let mut st = state.store.write().await;
        let acc = AccountRef { provider, id: account };
        st.config.hidden.retain(|a| *a != acc);
        if hidden {
            st.config.hidden.push(acc);
        }
        st.save()?;
    }
    resort(&app, &state).await;
    if !hidden {
        state.refreshes.request(Refresh::CatchUp);
    }
    Ok(())
}

/// Reorders one provider's stored accounts; `ids` lists them in the new order.
#[tauri::command]
async fn set_account_order(
    app: AppHandle,
    state: State<'_, Shared>,
    provider: String,
    ids: Vec<String>,
) -> Result<(), String> {
    {
        let mut st = state.store.write().await;
        let accounts = &mut st.config.accounts;
        // Fill this provider's slots, in place, with its accounts in the requested order.
        let mut mine: Vec<AccountRef> = accounts.iter().filter(|a| a.provider == provider).cloned().collect();
        mine.sort_by_key(|a| ids.iter().position(|id| *id == a.id).unwrap_or(usize::MAX));
        let mut next = mine.into_iter();
        for a in accounts.iter_mut().filter(|a| a.provider == provider) {
            *a = next.next().unwrap();
        }
        st.save()?;
    }
    resort(&app, &state).await;
    Ok(())
}

/// Moves tokens saved before multi-account support to `<provider>:<login>`.
async fn migrate_legacy(state: &AppState) {
    for p in &state.providers {
        let Some(secret) = store::take_legacy_secret(p.id()) else { continue };
        let snap = p.fetch(&state.http, "", &secret).await;
        let Some(login) = snap.account.filter(|a| !a.is_empty()) else { continue };
        if store::set_secret(p.id(), &login, &secret).is_ok() {
            add_account(state, p.id(), &login).await;
        }
    }
}

async fn add_account(state: &AppState, provider: &str, id: &str) {
    let mut st = state.store.write().await;
    let acc = AccountRef { provider: provider.into(), id: id.into() };
    if !st.config.accounts.contains(&acc) {
        st.config.accounts.push(acc);
        let _ = st.save();
    }
}

fn tray_title(snaps: &[UsageSnapshot], display: &TrayDisplay) -> Option<String> {
    let remaining = match display {
        TrayDisplay::IconOnly => None,
        TrayDisplay::Lowest => snaps.iter().filter(|s| !s.hidden).filter_map(|s| s.min_remaining()).reduce(f64::min),
        TrayDisplay::Pinned { provider, account } => snaps
            .iter()
            .find(|s| &s.provider_id == provider && s.account_id.as_deref() == Some(account))
            .and_then(|s| s.min_remaining()),
    };
    // Floor so the tray never rounds up past the card's big number.
    remaining.map(|r| format!("{:.0}%", (r * 100.0).floor()))
}

fn update_tray(app: &AppHandle, snaps: &[UsageSnapshot], display: &TrayDisplay, locale: Locale) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let title = tray_title(snaps, display);
    // Windows tray icons have no title; expose the same preference in the tooltip.
    #[cfg(target_os = "macos")]
    let _ = tray.set_title(title.as_deref());
    let _ = tray.set_tooltip(Some(locale.tray_tooltip(title.as_deref())));
    #[cfg(target_os = "windows")]
    update_tray_menu(app, locale);
}

#[cfg(any(target_os = "windows", test))]
fn constrain_panel_position(
    position: tauri::PhysicalPosition<i32>,
    size: tauri::PhysicalSize<u32>,
    work_area: &tauri::PhysicalRect<i32, u32>,
) -> tauri::PhysicalPosition<i32> {
    // A panel can briefly exceed the work area while the frontend adapts to a
    // smaller monitor. Anchor that axis at the work area's origin until it fits.
    let clamp_axis = |value: i32, origin: i32, available: u32, required: u32| {
        let min = i64::from(origin);
        let max = min + i64::from(available.saturating_sub(required));
        i64::from(value).clamp(min, max) as i32
    };
    tauri::PhysicalPosition::new(
        clamp_axis(position.x, work_area.position.x, work_area.size.width, size.width),
        clamp_axis(position.y, work_area.position.y, work_area.size.height, size.height),
    )
}

fn position_panel(win: &tauri::Window) -> tauri::Result<()> {
    // Use the tray's monitor even when the panel was last opened on another one.
    #[cfg(target_os = "windows")]
    let tray_monitor = win.app_handle().tray_by_id(TRAY_ID)
        .and_then(|tray| tray.rect().ok().flatten())
        .and_then(|rect| {
            // Tray rectangles use physical pixels, like window geometry and work_area.
            let position = rect.position.to_physical::<f64>(1.0);
            win.monitor_from_point(position.x, position.y).ok().flatten()
        });
    // Before the first tray event (e.g. a second launch), its position is unknown.
    if win.move_window_constrained(Position::TrayCenter).is_err() {
        win.center()?;
    }
    // Tao queues macOS moves asynchronously. Reading outer_position here would
    // see the old location and queue a second move that overwrites the tray anchor.
    // Only Windows applies this extra taskbar/work-area correction.
    #[cfg(target_os = "windows")]
    {
        let monitor = match tray_monitor {
            Some(monitor) => Some(monitor),
            None => win.current_monitor()?,
        };
        if let Some(monitor) = monitor {
            // The positioner only constrains to the full screen, including taskbars.
            let position = win.outer_position()?;
            let constrained = constrain_panel_position(position, win.outer_size()?, monitor.work_area());
            if constrained != position {
                win.set_position(constrained)?;
            }
        }
    }
    Ok(())
}

fn create_panel_window(app: &AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .expect("main window config");
    let win = tauri::WebviewWindowBuilder::from_config(app, config)?.build()?;
    #[cfg(target_os = "macos")]
    {
        use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
        let _ = apply_vibrancy(
            &win,
            NSVisualEffectMaterial::Popover,
            Some(NSVisualEffectState::Active),
            Some(14.0),
        );
    }
    #[cfg(target_os = "windows")]
    set_panel_background(&win, win.theme().unwrap_or(tauri::Theme::Light));
    Ok(win)
}

fn destroy_panel_window(win: &tauri::WebviewWindow) {
    PANEL_HEALTH.rebuilding.store(true, Ordering::SeqCst);
    let _ = win.destroy();
    PANEL_HEALTH.rebuilding.store(false, Ordering::SeqCst);
}

#[cfg(target_os = "macos")]
fn handle_webview_terminated(app: AppHandle) {
    PANEL_HEALTH.mark_terminated();
    // Defer destruction off the WKNavigationDelegate callback stack.
    tauri::async_runtime::spawn(async move {
        let app_for_main = app.clone();
        let _ = app.run_on_main_thread(move || {
            if !PANEL_HEALTH.take_terminated() {
                return;
            }
            if let Some(win) = app_for_main.get_webview_window("main") {
                let was_visible = win.is_visible().unwrap_or(false) && !win.is_minimized().unwrap_or(false);
                destroy_panel_window(&win);
                if was_visible {
                    show_panel_on_main_thread(&app_for_main, false);
                }
            }
        });
    });
}

fn show_panel_on_main_thread(app: &AppHandle, allow_watchdog_retry: bool) {
    let seq = PANEL_HEALTH.begin_open();
    if PANEL_HEALTH.take_terminated() {
        if let Some(dead) = app.get_webview_window("main") {
            destroy_panel_window(&dead);
        }
    }
    let (win, created) = match app.get_webview_window("main") {
        Some(win) => (win, false),
        None => match create_panel_window(app) {
            Ok(win) => (win, true),
            Err(_) => return,
        },
    };
    // show() preserves the minimized state, and Windows won't focus a minimized window.
    let _ = win.unminimize();
    let _ = position_panel(&win.as_ref().window());
    let _ = win.show();
    let _ = win.set_focus();
    let _ = app.emit("panel-shown", seq);
    if let Some(state) = app.try_state::<Shared>() {
        if created {
            *state.active_provider.lock().unwrap() = None;
        }
        state.refreshes.request(Refresh::Panel);
    }
    #[cfg(target_os = "macos")]
    if allow_watchdog_retry {
        let timeout = if created {
            Duration::from_millis(2000)
        } else {
            Duration::from_millis(500)
        };
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(timeout).await;
            if !PANEL_HEALTH.timed_out(seq) {
                return;
            }
            let app_for_main = app.clone();
            let _ = app.run_on_main_thread(move || {
                if !PANEL_HEALTH.timed_out(seq) {
                    return;
                }
                let Some(win) = app_for_main.get_webview_window("main") else { return };
                let still_visible = win.is_visible().unwrap_or(false) && !win.is_minimized().unwrap_or(false);
                if still_visible {
                    destroy_panel_window(&win);
                    show_panel_on_main_thread(&app_for_main, false);
                } else if !created {
                    // A warm window failed to acknowledge before hiding; discard it so the next open starts clean.
                    destroy_panel_window(&win);
                }
            });
        });
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (created, allow_watchdog_retry);
}

fn show_panel(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || show_panel_on_main_thread(&handle, true));
    }
    #[cfg(not(target_os = "macos"))]
    show_panel_on_main_thread(app, false);
}

#[cfg(target_os = "windows")]
fn set_panel_background(win: &tauri::WebviewWindow, theme: tauri::Theme) {
    // Mica only works on Windows 11. An opaque, theme-aware WebView background
    // also keeps the panel readable on Windows 10 and when effects are disabled.
    let color = match theme {
        tauri::Theme::Dark => tauri::window::Color(28, 28, 30, 255),
        _ => tauri::window::Color(245, 245, 247, 255),
    };
    let _ = win.set_background_color(Some(color));
}

fn toggle_panel(app: &AppHandle) {
    let just_hidden = LAST_BLUR_HIDE
        .lock()
        .unwrap()
        .take()
        .is_some_and(|t| t.elapsed() < Duration::from_millis(300));
    let Some(win) = app.get_webview_window("main") else {
        if !just_hidden {
            show_panel(app);
        }
        return;
    };
    if win.is_minimized().unwrap_or(false) {
        show_panel(app);
    } else if win.is_visible().unwrap_or(false) {
        let _ = win.hide();
    } else if !just_hidden {
        show_panel(app);
    }
}

#[tauri::command]
fn ack_panel_shown(seq: Option<u64>) {
    PANEL_HEALTH.ack(seq);
}

#[tauri::command]
async fn get_snapshots(state: State<'_, Shared>) -> Result<Vec<UsageSnapshot>, ()> {
    Ok(state.snapshots.read().await.clone())
}

#[tauri::command]
fn refresh(state: State<'_, Shared>) {
    state.refreshes.request(Refresh::Full);
}

#[tauri::command]
fn set_active_provider(state: State<'_, Shared>, provider: Option<String>) {
    *state.active_provider.lock().unwrap() = provider;
    state.refreshes.request(Refresh::CatchUp);
}

#[tauri::command]
async fn start_login(state: State<'_, Shared>, provider: String) -> Result<DeviceCode, String> {
    state.provider(&provider)?.start_login(&state.http).await
}

#[tauri::command]
async fn finish_login(
    state: State<'_, Shared>,
    provider: String,
    code: DeviceCode,
) -> Result<(), String> {
    let cred = state.provider(&provider)?.finish_login(&state.http, code).await?;
    store::set_secret(&provider, &cred.account_id, &cred.secret)?;
    add_account(&state, &provider, &cred.account_id).await;
    state.refreshes.request(Refresh::Full);
    Ok(())
}

#[tauri::command]
async fn logout(state: State<'_, Shared>, provider: String, account: String) -> Result<(), String> {
    // Remove the account even if the keychain refuses, so sign-out never gets stuck;
    // report the leftover entry afterwards.
    let mut leftover = store::delete_secret(&provider, &account).err();
    if provider == "copilot" {
        state.bump_billing_op(&account);
        if let Err(e) = store::delete_secret(providers::copilot::BILLING_KEY, &account) {
            leftover.get_or_insert(e);
        }
    }
    {
        let mut st = state.store.write().await;
        st.config.accounts.retain(|a| !(a.provider == provider && a.id == account));
        st.config.hidden.retain(|a| !(a.provider == provider && a.id == account));
        if matches!(&st.config.tray_display, TrayDisplay::Pinned { provider: p, account: a } if *p == provider && *a == account) {
            st.config.tray_display = TrayDisplay::Lowest;
        }
        st.save()?;
    }
    state.refreshes.request(Refresh::Full);
    match leftover {
        Some(e) => Err(format!("Signed out, but the token couldn't be removed from the system credential store: {e}")),
        None => Ok(()),
    }
}

/// Saves (or with an empty token, removes) a Copilot account's billing PAT after verifying it.
#[tauri::command]
async fn set_billing_token(state: State<'_, Shared>, account: String, token: String) -> Result<(), String> {
    let op = state.bump_billing_op(&account);
    let token = token.trim();
    if token.is_empty() {
        store::delete_secret(providers::copilot::BILLING_KEY, &account)?;
    } else {
        providers::copilot::verify_billing_token(&state.http, &account, token).await?;
        // Check and write under the lock so a remove can't slip in between.
        let ops = state.billing_ops.lock().unwrap();
        if ops.get(&account) != Some(&op) {
            return Err("Token was changed while this one was being checked".into());
        }
        store::set_secret(providers::copilot::BILLING_KEY, &account, token)?;
    }
    state.refreshes.request(Refresh::Full);
    Ok(())
}

#[tauri::command]
async fn get_tray_display(state: State<'_, Shared>) -> Result<TrayDisplay, ()> {
    Ok(state.store.read().await.config.tray_display.clone())
}

#[tauri::command]
async fn set_tray_display(
    app: AppHandle,
    state: State<'_, Shared>,
    display: TrayDisplay,
) -> Result<(), String> {
    {
        let mut st = state.store.write().await;
        st.config.tray_display = display.clone();
        st.save()?;
    }
    sync_language(&app, &state).await;
    state.refreshes.request(Refresh::CatchUp);
    Ok(())
}

async fn sync_language(app: &AppHandle, state: &AppState) -> LanguageSettings {
    let store = state.store.read().await;
    let settings = store.config.language.settings();
    update_tray(app, &state.snapshots.read().await, &store.config.tray_display, settings.locale);
    settings
}

#[tauri::command]
async fn get_language(app: AppHandle, state: State<'_, Shared>) -> Result<LanguageSettings, ()> {
    Ok(sync_language(&app, &state).await)
}

#[tauri::command]
async fn set_language(app: AppHandle, state: State<'_, Shared>, language: Language) -> Result<LanguageSettings, String> {
    state.store.write().await.set_language(language)?;
    Ok(sync_language(&app, &state).await)
}

#[tauri::command]
async fn get_refresh_secs(state: State<'_, Shared>) -> Result<u64, ()> {
    Ok(state.store.read().await.config.refresh_secs)
}

#[tauri::command]
async fn set_refresh_secs(state: State<'_, Shared>, secs: u64) -> Result<(), String> {
    let mut st = state.store.write().await;
    st.config.refresh_secs = secs.clamp(60, 3600);
    st.save()?;
    // Restart the sleep so the new interval applies right away.
    state.refreshes.request(Refresh::Full);
    Ok(())
}

#[tauri::command]
fn get_platform() -> &'static str {
    std::env::consts::OS
}

fn web_url(url: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        return Err("Only HTTP and HTTPS links can be opened".into());
    }
    Ok(url)
}

#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    let url = web_url(&url)?;
    app.opener().open_url(url.as_str(), None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.on_web_content_process_terminate(|webview| {
        if webview.label() == "main" {
            handle_webview_terminated(webview.app_handle().clone());
        }
    });

    builder
        // Register first so launching from Start or a shortcut reuses this process.
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_panel(app)))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
            ack_panel_shown,
            get_snapshots,
            refresh,
            set_active_provider,
            start_login,
            finish_login,
            logout,
            set_billing_token,
            set_provider_order,
            set_account_order,
            set_account_hidden,
            get_tray_display,
            set_tray_display,
            get_refresh_secs,
            set_refresh_secs,
            get_language,
            set_language,
            get_platform,
            open_url,
            quit
        ])
        .setup(move |app| {
            let store = Store::load(app.path().app_config_dir()?);
            let state = Arc::new(AppState::new(store, providers::registry()));
            app.manage(state.clone());
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // Windows pre-creates WebView2 on startup; macOS creates WKWebView lazily on
            // first tray open so login autostart neither spawns nor loses a hidden renderer.
            #[cfg(not(target_os = "macos"))]
            create_panel_window(app.handle())?;

            let tray = TrayIconBuilder::with_id(TRAY_ID)
                .tooltip("Agent Usage")
                .show_menu_on_left_click(false);
            #[cfg(target_os = "macos")]
            let tray = tray.icon(tauri::include_image!("icons/tray.png")).icon_as_template(true);
            #[cfg(not(target_os = "macos"))]
            let tray = tray.icon(tauri::include_image!("icons/32x32.png"));
            #[cfg(target_os = "windows")]
            let tray = {
                use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
                let locale = state.store.try_read().unwrap().config.language.settings().locale;
                let [open_label, refresh_label, quit_label] = locale.tray_menu_labels();
                let open = MenuItem::with_id(app, "open", open_label, true, None::<&str>)?;
                let refresh = MenuItem::with_id(app, "refresh", refresh_label, true, None::<&str>)?;
                let quit = MenuItem::with_id(app, "quit", quit_label, true, None::<&str>)?;
                let menu = Menu::with_items(app, &[&open, &refresh, &PredefinedMenuItem::separator(app)?, &quit])?;
                app.manage(TrayMenu { items: [open, refresh, quit] });
                tray.menu(&menu).on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_panel(app),
                    "refresh" => app.state::<Shared>().refreshes.request(Refresh::Full),
                    "quit" => app.exit(0),
                    _ => {}
                })
            };
            tray
                .on_tray_icon_event(|tray, event| {
                    tauri_plugin_positioner::on_tray_event(tray.app_handle(), &event);
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_panel(tray.app_handle());
                    }
                })
                .build(app)?;

            // One worker serializes manual, scheduled and credential-triggered requests.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // Establish the credential baseline before any request can observe a CLI change.
                for provider in &state.providers { provider.credentials_changed(); }
                migrate_legacy(&state).await;
                let mut next_full = tokio::time::Instant::now();
                let mut credentials = tokio::time::interval(Duration::from_secs(2));
                credentials.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep_until(next_full) => {}
                        _ = state.refreshes.wake.notified() => {}
                        _ = credentials.tick() => {
                            for provider in &state.providers {
                                if provider.credentials_changed() {
                                    if let Some(snaps) = provider.fetch_discovered(&state.http, &[]).await {
                                        publish(&handle, &state, SnapshotUpdate::Provider(provider.id(), snaps)).await;
                                    }
                                }
                            }
                            // Local changes must not restart other providers' refresh interval.
                            continue;
                        }
                    }
                    // A stored notification may already have been covered by a full refresh.
                    let Some(scope) = state.refreshes.take(tokio::time::Instant::now() >= next_full) else {
                        continue;
                    };
                    refresh_usage(&handle, &state, scope).await;
                    // Frequent opens must not indefinitely postpone updates to hidden accounts.
                    if scope == Refresh::Full {
                        next_full = tokio::time::Instant::now()
                            + Duration::from_secs(state.store.read().await.config.refresh_secs);
                    }
                }
            });
            Ok(())
        })
        .on_window_event(|win, event| {
            match event {
                WindowEvent::Focused(false) => {
                    if !PANEL_HEALTH.is_rebuilding() {
                        *LAST_BLUR_HIDE.lock().unwrap() = Some(std::time::Instant::now());
                        let _ = win.hide();
                    }
                }
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = win.hide();
                }
                WindowEvent::Resized(_) if win.is_visible().unwrap_or(false) && !win.is_minimized().unwrap_or(false) => {
                    // Keep the bottom-anchored Windows panel on screen as its content grows.
                    let _ = position_panel(win);
                }
                #[cfg(target_os = "windows")]
                WindowEvent::ThemeChanged(theme) => {
                    if let Some(webview) = win.app_handle().get_webview_window("main") {
                        set_panel_background(&webview, *theme);
                    }
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, event| {
            // Keep the tray app alive when no panel window exists yet or a dead one is destroyed.
            if let tauri::RunEvent::ExitRequested { api, code: None, .. } = event {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use providers::{Credential, UsageWindow};

    struct TestProvider {
        id: &'static str,
        accounts: &'static [&'static str],
        calls: Arc<std::sync::Mutex<Vec<String>>>,
        barrier: Option<Arc<tokio::sync::Barrier>>,
    }

    #[async_trait::async_trait]
    impl Provider for TestProvider {
        fn id(&self) -> &'static str { self.id }
        fn name(&self) -> &'static str { self.id }
        fn discover(&self) -> Vec<Credential> {
            self.accounts.iter().map(|id| Credential { account_id: (*id).into(), secret: String::new() }).collect()
        }
        async fn fetch(&self, _: &reqwest::Client, id: &str, _: &str) -> UsageSnapshot {
            self.calls.lock().unwrap().push(id.into());
            if let Some(barrier) = &self.barrier {
                barrier.wait().await;
            }
            UsageSnapshot::empty(self, Some(id))
        }
        async fn start_login(&self, _: &reqwest::Client) -> Result<DeviceCode, String> { unreachable!() }
        async fn finish_login(&self, _: &reqwest::Client, _: DeviceCode) -> Result<Credential, String> { unreachable!() }
    }

    fn test_store() -> Store {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        Store::load(std::env::temp_dir().join(format!("usage-refresh-{}-{id}", std::process::id())))
    }

    #[test]
    fn refresh_requests_merge_by_scope_and_scheduled_full_takes_precedence() {
        let queue = RefreshQueue::default();
        for (first, second, expected) in [
            (Refresh::CatchUp, Refresh::Panel, Refresh::Panel),
            (Refresh::Panel, Refresh::Full, Refresh::Full),
            (Refresh::Full, Refresh::Panel, Refresh::Full),
        ] {
            queue.request(first);
            queue.request(second);
            assert_eq!(queue.take(false), Some(expected));
            assert_eq!(queue.take(false), None);
        }
        queue.request(Refresh::Panel);
        assert_eq!(queue.take(true), Some(Refresh::Full));
        assert_eq!(queue.take(false), None);
    }

    #[test]
    fn full_refresh_covers_mid_fetch_opens_but_keeps_new_full_requests() {
        let queue = RefreshQueue::default();
        queue.request(Refresh::Panel);
        queue.request(Refresh::CatchUp);
        queue.full_ready();
        assert_eq!(queue.take(false), None);
        queue.request(Refresh::Full);
        queue.request(Refresh::Panel);
        queue.full_ready();
        assert_eq!(queue.take(false), Some(Refresh::Full));
    }

    #[tokio::test]
    async fn panel_reuses_only_hidden_accounts_and_details_catch_up_once() {
        let calls = Arc::new(std::sync::Mutex::new(vec![]));
        let provider = TestProvider {
            id: "copilot",
            accounts: &["visible", "hidden", "pinned", "new"],
            calls: calls.clone(),
            barrier: None,
        };
        let mut store = test_store();
        store.config.hidden = ["hidden", "pinned", "old", "new"].map(|id| AccountRef {
            provider: "copilot".into(), id: id.into(),
        }).into();
        store.config.tray_display = TrayDisplay::Pinned { provider: "copilot".into(), account: "pinned".into() };
        let state = Arc::new(AppState::new(store, vec![Box::new(provider)]));
        *state.snapshots.write().await = vec![snapshot("hidden", 25.0), snapshot("pinned", 30.0), snapshot("old", 50.0)];
        let panel = fetch_batch(&state, Refresh::Panel).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), ["visible", "pinned", "new"]);
        assert_eq!(panel.len(), 4);
        assert!(panel[1].deferred);
        assert_eq!(panel[1].windows[0].used, 25.0);
        assert!(!panel.iter().any(|s| s.account_id.as_deref() == Some("old")));
        *state.snapshots.write().await = panel;
        assert!(fetch_batch(&state, Refresh::CatchUp).await.is_none());

        calls.lock().unwrap().clear();
        *state.active_provider.lock().unwrap() = Some("copilot".into());
        let detail = fetch_batch(&state, Refresh::CatchUp).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), ["hidden"]);
        assert!(detail.iter().all(|s| !s.deferred));
        *state.snapshots.write().await = detail;
        assert!(fetch_batch(&state, Refresh::CatchUp).await.is_none());

        for scope in [Refresh::Panel, Refresh::Full] {
            if scope == Refresh::Full {
                *state.active_provider.lock().unwrap() = None;
            }
            calls.lock().unwrap().clear();
            fetch_batch(&state, scope).await.unwrap();
            assert_eq!(*calls.lock().unwrap(), ["visible", "hidden", "pinned", "new"]);
        }
    }

    #[tokio::test]
    async fn unhiding_or_pinning_catches_up_only_the_requested_account() {
        let calls = Arc::new(std::sync::Mutex::new(vec![]));
        let provider = TestProvider {
            id: "copilot", accounts: &["a", "b"], calls: calls.clone(), barrier: None,
        };
        let mut store = test_store();
        store.config.hidden.push(AccountRef { provider: "copilot".into(), id: "b".into() });
        let state = Arc::new(AppState::new(store, vec![Box::new(provider)]));
        let mut deferred = vec![snapshot("a", 10.0), snapshot("b", 30.0)];
        for s in &mut deferred { s.deferred = true; }
        *state.snapshots.write().await = deferred;
        let updated = fetch_batch(&state, Refresh::CatchUp).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), ["a"]);
        *state.snapshots.write().await = updated;
        state.store.write().await.config.tray_display = TrayDisplay::Pinned {
            provider: "copilot".into(), account: "b".into(),
        };
        fetch_batch(&state, Refresh::CatchUp).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), ["a", "b"]);
    }

    #[tokio::test]
    async fn providers_overlap_and_keep_independent_accounts() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let providers = ["first", "second"].map(|id| Box::new(TestProvider {
            id, accounts: &["same-id"], calls: Default::default(), barrier: Some(barrier.clone()),
        }) as Box<dyn Provider>);
        let state = Arc::new(AppState::new(test_store(), providers.into()));
        let mut snaps = tokio::time::timeout(Duration::from_secs(2), fetch_batch(&state, Refresh::Panel))
            .await.expect("both providers must reach the barrier concurrently").unwrap();
        sort_snapshots(&mut snaps, &state, &state.store.read().await.config);
        assert_eq!(snaps.iter().map(|s| s.provider_id.as_str()).collect::<Vec<_>>(), ["first", "second"]);
    }

    #[test]
    fn tray_overflow_panel_stays_above_bottom_taskbar() {
        // TrayCenter can place the panel below an overflow icon, then clamp it to
        // y=480 on a 1080px screen. The bottom 40px belong to the taskbar.
        let work_area = tauri::PhysicalRect {
            position: tauri::PhysicalPosition::new(0, 0),
            size: tauri::PhysicalSize::new(1920, 1040),
        };
        let position = constrain_panel_position(
            tauri::PhysicalPosition::new(1510, 480),
            tauri::PhysicalSize::new(360, 600),
            &work_area,
        );
        assert_eq!(position, tauri::PhysicalPosition::new(1510, 440));
    }

    #[test]
    fn panel_respects_top_and_side_taskbars() {
        for (origin, available, desired, expected) in [
            ((0, 40), (1920, 1040), (500, 0), (500, 40)),
            ((80, 0), (1840, 1080), (0, 400), (80, 400)),
            ((0, 0), (1840, 1080), (1560, 400), (1480, 400)),
        ] {
            let work_area = tauri::PhysicalRect {
                position: tauri::PhysicalPosition::from(origin),
                size: tauri::PhysicalSize::from(available),
            };
            assert_eq!(
                constrain_panel_position(desired.into(), (360, 600).into(), &work_area),
                tauri::PhysicalPosition::from(expected),
            );
        }
    }

    #[test]
    fn panel_uses_physical_pixels_and_signed_monitor_coordinates() {
        // A secondary monitor above/left of the primary, at 150% scale.
        let work_area = tauri::PhysicalRect {
            position: tauri::PhysicalPosition::new(-1920, -1080),
            size: tauri::PhysicalSize::new(1920, 1040),
        };
        let size = tauri::PhysicalSize::new(540, 900);
        assert_eq!(
            constrain_panel_position((-200, -900).into(), size, &work_area),
            tauri::PhysicalPosition::new(-540, -940),
        );
        let inside = tauri::PhysicalPosition::new(-1000, -1000);
        assert_eq!(constrain_panel_position(inside, size, &work_area), inside);
    }

    #[test]
    fn oversized_panel_anchors_inside_work_area_until_resized() {
        let work_area = tauri::PhysicalRect {
            position: tauri::PhysicalPosition::new(0, 40),
            size: tauri::PhysicalSize::new(320, 440),
        };
        assert_eq!(
            constrain_panel_position((-40, -120).into(), (360, 600).into(), &work_area),
            work_area.position,
        );
    }

    fn snapshot(account: &str, used: f64) -> UsageSnapshot {
        let mut snap = UsageSnapshot::empty(&providers::copilot::Copilot, Some(account));
        snap.windows.push(UsageWindow {
            label: "Monthly limit".into(),
            used,
            limit: Some(100.0),
            resets_at: None,
        });
        snap
    }

    #[test]
    fn lowest_remaining_ignores_hidden_and_unlimited_accounts() {
        let visible = snapshot("visible", 25.0);
        let mut hidden = snapshot("hidden", 99.0);
        hidden.hidden = true;
        let mut unlimited = snapshot("unlimited", 200.0);
        unlimited.windows[0].limit = None;
        assert_eq!(tray_title(&[visible, hidden, unlimited], &TrayDisplay::Lowest).as_deref(), Some("75%"));
    }

    #[test]
    fn pinned_quota_matches_provider_and_account_even_when_hidden() {
        let mut other_provider = snapshot("alice", 99.0);
        other_provider.provider_id = "codex".into();
        let mut pinned = snapshot("alice", 25.0);
        pinned.hidden = true;
        let display = TrayDisplay::Pinned { provider: "copilot".into(), account: "alice".into() };
        assert_eq!(tray_title(&[other_provider, snapshot("bob", 90.0), pinned], &display).as_deref(), Some("75%"));
        assert_eq!(tray_title(&[], &display), None);
    }

    #[test]
    fn remaining_percentage_is_floored_and_clamped() {
        for (used, expected) in [(25.1, "74%"), (110.0, "0%"), (-1.0, "100%")] {
            assert_eq!(tray_title(&[snapshot("alice", used)], &TrayDisplay::Lowest).as_deref(), Some(expected));
        }
    }

    #[test]
    fn tooltip_clears_quota_for_icon_only_or_missing_data() {
        let snaps = [snapshot("alice", 25.0)];
        let title = tray_title(&snaps, &TrayDisplay::Lowest);
        assert_eq!(Locale::English.tray_tooltip(title.as_deref()), "Agent Usage — 75% remaining");
        assert_eq!(Locale::English.tray_tooltip(tray_title(&snaps, &TrayDisplay::IconOnly).as_deref()), "Agent Usage");
        assert_eq!(Locale::English.tray_tooltip(tray_title(&[], &TrayDisplay::Lowest).as_deref()), "Agent Usage");
    }

    #[test]
    fn tray_excludes_historical_and_failed_usage_in_lowest_and_pinned_modes() {
        let mut stale = snapshot("grok-user", 99.0);
        stale.provider_id = "grok".into();
        stale.stale = true;
        let pinned = TrayDisplay::Pinned { provider: "grok".into(), account: "grok-user".into() };
        assert_eq!(tray_title(&[stale.clone()], &pinned), None);
        assert_eq!(tray_title(&[stale.clone(), snapshot("fresh", 20.0)], &TrayDisplay::Lowest).as_deref(), Some("80%"));
        // Defense in depth: failed usage cannot reach the tray even without the stale flag.
        stale.stale = false;
        stale.needs_auth = true;
        assert_eq!(tray_title(&[stale.clone()], &pinned), None);
        stale.needs_auth = false;
        stale.error = Some("network failed".into());
        assert_eq!(tray_title(&[stale], &pinned), None);
    }

    #[test]
    fn targeted_refresh_replaces_only_its_provider_and_preserves_other_snapshots() {
        let copilot = snapshot("copilot-user", 20.0);
        let mut old = snapshot("old", 30.0);
        old.provider_id = "grok".into();
        let mut current = snapshot("new", 40.0);
        current.provider_id = "grok".into();
        let mut cache = vec![copilot.clone(), old];
        SnapshotUpdate::Provider("grok", vec![current]).apply(&mut cache);
        assert_eq!(cache.len(), 2);
        assert_eq!(serde_json::to_value(&cache[0]).unwrap(), serde_json::to_value(copilot).unwrap());
        assert_eq!(cache[1].account_id.as_deref(), Some("new"));
    }

    #[test]
    fn browser_url_preserves_billing_query_parameters() {
        let url = "https://github.com/settings/tokens/new?scopes=user&description=Agent%20Usage%20billing";
        assert_eq!(web_url(url).unwrap().as_str(), url);
        assert!(web_url("http://localhost:8080/login?code=abc&state=def").is_ok());
    }

    #[test]
    fn browser_url_rejects_files_commands_and_non_web_schemes() {
        for url in ["file:///C:/Windows/system32/cmd.exe", "javascript:alert(1)", "cmd /C start", "ms-settings:privacy", ""] {
            assert!(web_url(url).is_err(), "accepted {url}");
        }
    }

    #[test]
    fn panel_health_tracks_cold_mount_warm_ping_and_stale_acks() {
        let health = PanelHealth::new();
        // Pre-open mount (e.g. Windows startup) doesn't pre-satisfy a future open.
        health.ack(None);
        let first = health.begin_open();
        assert!(health.timed_out(first));

        // Cold mount acknowledges the active open without needing the event payload.
        health.ack(None);
        assert!(!health.timed_out(first));

        // A later warm open resets readiness and rejects stale sequence numbers.
        let second = health.begin_open();
        assert!(!health.timed_out(first));
        assert!(health.timed_out(second));
        health.ack(Some(first));
        assert!(health.timed_out(second));
        health.ack(Some(second));
        assert!(!health.timed_out(second));
    }

    #[test]
    fn panel_health_clears_readiness_on_renderer_termination() {
        let health = PanelHealth::new();
        let seq = health.begin_open();
        health.ack(Some(seq));
        assert!(!health.take_terminated());

        health.mark_terminated();
        assert!(health.timed_out(seq));
        assert!(health.take_terminated());
        assert!(!health.take_terminated());
    }
}
