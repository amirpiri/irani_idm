mod engine;

use engine::{Manager, ProxySettings};
use chrono::{Local, NaiveTime};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager as _, State,
};

#[cfg(target_os = "windows")]
#[link(name = "PowrProf")]
extern "system" {
    fn SetSuspendState(hibernate: u8, force_critical: u8, disable_wake_event: u8) -> u8;
}

const PROJECT_URL: &str = "https://github.com/amirpiri/irani_idm";
const FIREFOX_ADDON_URL: &str =
    "https://addons.mozilla.org/en-US/firefox/addon/irani-idm-browser-integration/";
const LATEST_RELEASE_API: &str = "https://api.github.com/repos/amirpiri/irani_idm/releases/latest";

#[derive(Clone)]
struct CompletionActionState {
    value: Arc<Mutex<String>>,
    configured: Arc<AtomicBool>,
    store: PathBuf,
}

#[derive(Default)]
struct QuitState(AtomicBool);

impl QuitState {
    fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn is_requested(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
struct UiPreferencesState {
    values: Arc<Mutex<HashMap<String, String>>>,
    store: PathBuf,
}

impl UiPreferencesState {
    fn load(data_dir: &Path) -> Self {
        let store = data_dir.join("ui-preferences.json");
        let values = std::fs::read(&store)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HashMap<String, String>>(&bytes).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|(key, value)| validate_ui_preference(key, value).is_ok())
            .collect();
        Self {
            values: Arc::new(Mutex::new(values)),
            store,
        }
    }

    fn get(&self) -> Result<HashMap<String, String>, String> {
        self.values
            .lock()
            .map(|values| values.clone())
            .map_err(|_| "UI preferences are unavailable".into())
    }

    fn set(&self, updates: HashMap<String, String>) -> Result<(), String> {
        for (key, value) in &updates {
            validate_ui_preference(key, value)?;
        }

        let mut values = self
            .values
            .lock()
            .map_err(|_| "UI preferences are unavailable")?;
        let mut next = values.clone();
        next.extend(updates);
        let bytes = serde_json::to_vec_pretty(&next).map_err(|error| error.to_string())?;
        std::fs::write(&self.store, bytes).map_err(|error| error.to_string())?;
        *values = next;
        Ok(())
    }
}

fn validate_ui_preference(key: &str, value: &str) -> Result<(), String> {
    let valid = match key {
        "lang" => ["en", "fa", "zh", "ru", "ar", "ur", "nl", "es"].contains(&value),
        "theme" => ["system", "light", "dark"].contains(&value),
        "colorTheme" => [
            "ocean", "violet", "emerald", "sunset", "rose", "cyan", "amber", "indigo", "mint",
            "coral", "graphite", "pastel",
        ]
        .contains(&value),
        "appScale" => value
            .parse::<u32>()
            .map(|value| (80..=120).contains(&value))
            .unwrap_or(false),
        "appFontSize" => value
            .parse::<u32>()
            .map(|value| (12..=18).contains(&value))
            .unwrap_or(false),
        "windowOpacity" => value
            .parse::<u32>()
            .map(|value| (30..=100).contains(&value))
            .unwrap_or(false),
        "sortKey" => {
            value.is_empty()
                || [
                    "name",
                    "addedAt",
                    "size",
                    "connections",
                    "status",
                    "timeLeft",
                    "speed",
                ]
                .contains(&value)
        }
        "sortDirection" => ["ascending", "descending"].contains(&value),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(format!("Invalid UI preference: {key}"))
    }
}

impl CompletionActionState {
    fn load(data_dir: &Path) -> Self {
        let store = data_dir.join("completion-action.txt");
        let configured_action = std::fs::read_to_string(&store)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| ["none", "shutdown", "sleep"].contains(&value.as_str()));
        Self {
            value: Arc::new(Mutex::new(
                configured_action.clone().unwrap_or_else(|| "none".into()),
            )),
            configured: Arc::new(AtomicBool::new(configured_action.is_some())),
            store,
        }
    }

    fn get(&self) -> Result<String, String> {
        self.value
            .lock()
            .map(|value| value.clone())
            .map_err(|_| "Completion action settings are unavailable".into())
    }

    fn get_saved(&self) -> Result<Option<String>, String> {
        if self.configured.load(Ordering::Relaxed) {
            self.get().map(Some)
        } else {
            Ok(None)
        }
    }

    fn set(&self, action: String) -> Result<(), String> {
        if !["none", "shutdown", "sleep"].contains(&action.as_str()) {
            return Err("Unsupported download completion action".into());
        }
        std::fs::write(&self.store, action.as_bytes()).map_err(|error| error.to_string())?;
        *self
            .value
            .lock()
            .map_err(|_| "Completion action settings are unavailable")? = action;
        self.configured.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct SchedulerSettings {
    enabled: bool,
    start_time: String,
    end_time: String,
    end_action: String,
}

impl Default for SchedulerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            start_time: "02:00".into(),
            end_time: "08:00".into(),
            end_action: "none".into(),
        }
    }
}

#[derive(Clone)]
struct SchedulerState {
    settings: Arc<Mutex<SchedulerSettings>>,
    store: PathBuf,
}

impl SchedulerState {
    fn load(data_dir: &Path) -> Self {
        let store = data_dir.join("scheduler-settings.json");
        let settings = std::fs::read(&store)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SchedulerSettings>(&bytes).ok())
            .filter(|settings| validate_scheduler_settings(settings).is_ok())
            .unwrap_or_default();
        Self {
            settings: Arc::new(Mutex::new(settings)),
            store,
        }
    }

    fn get(&self) -> Result<SchedulerSettings, String> {
        self.settings
            .lock()
            .map(|settings| settings.clone())
            .map_err(|_| "Scheduler settings are unavailable".into())
    }

    fn set(&self, settings: SchedulerSettings) -> Result<(), String> {
        validate_scheduler_settings(&settings)?;
        let bytes = serde_json::to_vec_pretty(&settings).map_err(|error| error.to_string())?;
        std::fs::write(&self.store, bytes).map_err(|error| error.to_string())?;
        *self
            .settings
            .lock()
            .map_err(|_| "Scheduler settings are unavailable")? = settings;
        Ok(())
    }
}

fn validate_scheduler_settings(settings: &SchedulerSettings) -> Result<(NaiveTime, NaiveTime), String> {
    let start = NaiveTime::parse_from_str(&settings.start_time, "%H:%M")
        .map_err(|_| "Enter a valid schedule start time".to_string())?;
    let end = NaiveTime::parse_from_str(&settings.end_time, "%H:%M")
        .map_err(|_| "Enter a valid schedule end time".to_string())?;
    if start == end {
        return Err("Schedule start and end times must be different".into());
    }
    if !["none", "shutdown", "sleep"].contains(&settings.end_action.as_str()) {
        return Err("Unsupported scheduler end action".into());
    }
    Ok((start, end))
}

fn schedule_is_active(settings: &SchedulerSettings, now: NaiveTime) -> Result<bool, String> {
    if !settings.enabled {
        return Ok(false);
    }
    let (start, end) = validate_scheduler_settings(settings)?;
    Ok(if start < end {
        now >= start && now < end
    } else {
        now >= start || now < end
    })
}

fn schedule_ended(previously_active: bool, active: bool) -> bool {
    previously_active && !active
}

fn scheduler_end_action<'a>(
    settings: &'a SchedulerSettings,
    previously_active: bool,
    active: bool,
) -> Option<&'a str> {
    (settings.enabled && schedule_ended(previously_active, active) && settings.end_action != "none")
        .then_some(settings.end_action.as_str())
}

#[derive(Default)]
struct CompletionTracker {
    known_ids: HashSet<u64>,
    pending_ids: HashSet<u64>,
    batch_had_success: bool,
}

impl CompletionTracker {
    fn seed<'a>(&mut self, downloads: impl IntoIterator<Item = (u64, &'a str)>) {
        for (id, status) in downloads {
            self.known_ids.insert(id);
            if matches!(status, "preparing" | "downloading") {
                self.pending_ids.insert(id);
            }
        }
    }

    fn observe<'a>(&mut self, downloads: impl IntoIterator<Item = (u64, &'a str)>) -> bool {
        let statuses: HashMap<u64, &str> = downloads.into_iter().collect();

        for (&id, &status) in &statuses {
            let is_new = self.known_ids.insert(id);
            if is_new || matches!(status, "preparing" | "downloading") {
                self.pending_ids.insert(id);
            }
        }

        let finished: Vec<u64> = self
            .pending_ids
            .iter()
            .copied()
            .filter(|id| {
                matches!(statuses.get(id), Some(&"completed") | Some(&"error"))
                    || !statuses.contains_key(id)
            })
            .collect();
        for id in finished {
            if statuses.get(&id) == Some(&"completed") {
                self.batch_had_success = true;
            }
            self.pending_ids.remove(&id);
        }

        if self.pending_ids.is_empty() && self.batch_had_success {
            self.batch_had_success = false;
            return true;
        }
        false
    }
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Serialize)]
struct UpdateInfo {
    current_version: String,
    latest_version: String,
    download_url: String,
    release_notes: String,
}

fn release_version(tag: &str) -> Result<Version, String> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|error| format!("Invalid release version '{tag}': {error}"))
}

#[tauri::command]
fn open_project_page() -> Result<(), String> {
    open::that(PROJECT_URL).map_err(|error| error.to_string())
}

#[tauri::command]
fn open_firefox_addon_page() -> Result<(), String> {
    open::that(FIREFOX_ADDON_URL)
        .map_err(|error| format!("Could not open Firefox Add-ons: {error}"))
}

#[tauri::command]
fn open_browser_install_guide(browser: String, language: String) -> Result<(), String> {
    let guide_url = browser_install_guide_url(&browser, &language)?;
    open::that(guide_url).map_err(|error| format!("Could not open the installation guide: {error}"))
}

fn browser_install_guide_url(browser: &str, language: &str) -> Result<String, String> {
    if !["chrome", "edge", "firefox"].contains(&browser) {
        return Err("Unsupported browser".into());
    }
    if !["en", "fa", "zh", "ru", "ar", "ur", "nl", "es"].contains(&language) {
        return Err("Unsupported guide language".into());
    }
    let guide_language = if language == "fa" { "fa" } else { "en" };
    Ok(format!(
        "{PROJECT_URL}/blob/main/docs/extensions/{browser}/README.{guide_language}.md"
    ))
}

#[tauri::command]
fn open_release_page(url: String) -> Result<(), String> {
    let parsed = url::Url::parse(&url).map_err(|error| error.to_string())?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("github.com")
        || !parsed
            .path()
            .starts_with("/amirpiri/irani_idm/releases/tag/")
    {
        return Err("Invalid release page URL".into());
    }
    open::that(parsed.as_str()).map_err(|error| error.to_string())
}

#[tauri::command]
fn app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn run_completion_action(action: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        match action.as_str() {
            "shutdown" => {
                let status = std::process::Command::new("shutdown.exe")
                    .args(["/s", "/t", "0"])
                    .status()
                    .map_err(|error| format!("Could not start shutdown: {error}"))?;
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("shutdown.exe failed with status {status}"))
                }
            }
            "sleep" => {
                // SetSuspendState is a Win32 API, not a rundll32 entry point.
                // Call it directly to use its actual Windows function signature.
                let result = unsafe { SetSuspendState(0, 0, 0) };
                if result == 0 {
                    Err("Windows could not enter sleep mode".into())
                } else {
                    Ok(())
                }
            }
            "none" => Ok(()),
            _ => return Err("Unsupported download completion action".into()),
        }
    }
    #[cfg(target_os = "linux")]
    {
        let Some(command) = linux_completion_command(&action)? else {
            return Ok(());
        };
        let status = std::process::Command::new("systemctl")
            .arg(command)
            .status()
            .map_err(|error| format!("Could not start systemctl {command}: {error}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("systemctl {command} failed with status {status}"))
        }
    }
    #[cfg(target_os = "macos")]
    {
        let Some((program, args)) = macos_completion_command(&action)? else {
            return Ok(());
        };
        let status = std::process::Command::new(program)
            .args(args)
            .status()
            .map_err(|error| format!("Could not start {program}: {error}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{program} failed with status {status}"))
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        match action.as_str() {
            "none" => Ok(()),
            "shutdown" | "sleep" => {
                Err("Download completion actions are not supported on this platform".into())
            }
            _ => Err("Unsupported download completion action".into()),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_completion_command(
    action: &str,
) -> Result<Option<(&'static str, &'static [&'static str])>, String> {
    match action {
        "none" => Ok(None),
        // System Events requests a normal macOS shutdown and handles the logged-in session.
        "shutdown" => Ok(Some((
            "osascript",
            &["-e", "tell application \"System Events\" to shut down"],
        ))),
        "sleep" => Ok(Some(("pmset", &["sleepnow"]))),
        _ => Err("Unsupported download completion action".into()),
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_completion_command(action: &str) -> Result<Option<&'static str>, String> {
    match action {
        "none" => Ok(None),
        "shutdown" => Ok(Some("poweroff")),
        "sleep" => Ok(Some("suspend")),
        _ => Err("Unsupported download completion action".into()),
    }
}

#[tauri::command]
fn set_completion_action(
    state: State<CompletionActionState>,
    action: String,
) -> Result<(), String> {
    state.set(action)
}

#[tauri::command]
fn get_completion_action(state: State<CompletionActionState>) -> Result<Option<String>, String> {
    state.get_saved()
}

#[tauri::command]
fn get_scheduler_settings(state: State<SchedulerState>) -> Result<SchedulerSettings, String> {
    state.get()
}

#[tauri::command]
fn set_scheduler_settings(
    state: State<SchedulerState>,
    settings: SchedulerSettings,
) -> Result<(), String> {
    state.set(settings)
}

#[tauri::command]
fn get_ui_preferences(state: State<UiPreferencesState>) -> Result<HashMap<String, String>, String> {
    state.get()
}

#[tauri::command]
fn set_ui_preferences(
    state: State<UiPreferencesState>,
    preferences: HashMap<String, String>,
) -> Result<(), String> {
    state.set(preferences)
}

#[tauri::command]
fn get_max_parallel_downloads(m: State<Manager>) -> u32 {
    m.max_parallel()
}

#[tauri::command]
fn set_max_parallel_downloads(m: State<Manager>, count: u32) -> Result<(), String> {
    m.set_max_parallel(count)
}

#[tauri::command]
async fn check_for_update(app: tauri::AppHandle) -> Result<Option<UpdateInfo>, String> {
    let current_version = app.package_info().version.to_string();
    let current = release_version(&current_version)?;
    let client = reqwest::Client::builder()
        .user_agent(concat!("Irani-IDM/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let release: GitHubRelease = client
        .get(LATEST_RELEASE_API)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())?;
    let latest = release_version(&release.tag_name)?;
    if latest <= current {
        return Ok(None);
    }

    let parsed_url = url::Url::parse(&release.html_url).map_err(|error| error.to_string())?;
    if parsed_url.scheme() != "https"
        || parsed_url.host_str() != Some("github.com")
        || !parsed_url
            .path()
            .starts_with("/amirpiri/irani_idm/releases/tag/")
    {
        return Err("GitHub returned an invalid release page URL".into());
    }

    Ok(Some(UpdateInfo {
        current_version,
        latest_version: release.tag_name,
        download_url: release.html_url,
        release_notes: release.body.unwrap_or_default(),
    }))
}

fn downloads_dir() -> Option<PathBuf> {
    dirs::download_dir().or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
}

#[derive(Clone)]
struct DownloadDirectory(Arc<Mutex<PathBuf>>);

impl DownloadDirectory {
    fn get(&self) -> Result<PathBuf, String> {
        self.0
            .lock()
            .map(|path| path.clone())
            .map_err(|_| "Download directory settings are unavailable".into())
    }
}

#[derive(Clone)]
struct ConnectionSettings {
    value: Arc<AtomicU32>,
    configured: Arc<AtomicBool>,
    store: PathBuf,
}

impl ConnectionSettings {
    fn load(data_dir: &Path) -> Self {
        let store = data_dir.join("download-connections.txt");
        let configured_value = std::fs::read_to_string(&store)
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            .filter(|value| (1..=32).contains(value));
        Self {
            value: Arc::new(AtomicU32::new(configured_value.unwrap_or(8))),
            configured: Arc::new(AtomicBool::new(configured_value.is_some())),
            store,
        }
    }

    fn get(&self) -> u32 {
        self.value.load(Ordering::Relaxed).clamp(1, 32)
    }

    fn is_configured(&self) -> bool {
        self.configured.load(Ordering::Relaxed)
    }

    fn set(&self, connections: u32) -> Result<(), String> {
        let connections = connections.clamp(1, 32);
        std::fs::write(&self.store, connections.to_string()).map_err(|error| error.to_string())?;
        self.value.store(connections, Ordering::Relaxed);
        self.configured.store(true, Ordering::Relaxed);
        Ok(())
    }
}

fn load_download_directory(data_dir: &Path) -> PathBuf {
    let settings_file = data_dir.join("download-directory.txt");
    std::fs::read_to_string(settings_file)
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(downloads_dir)
        .unwrap_or_else(|| data_dir.join("Downloads"))
}

#[cfg(windows)]
fn install_native_messaging_host(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
        io::ErrorKind,
    };
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    const HOST_NAME: &str = "com.iranidm.browser";
    const EXTENSION_NAME: &str = "Irani IDM Browser Integration";
    const EXTENSION_HOMEPAGE: &str = "https://github.com/amirpiri/irani_idm";

    let Some(local_data) = dirs::data_local_dir() else {
        return Err("Could not locate the local application data directory".into());
    };
    let native_dir = local_data
        .join("com.iranidm.desktop")
        .join("native-messaging");
    std::fs::create_dir_all(&native_dir)?;

    let bundled_host = app.path().resource_dir()?.join("irani-idm-native-host.exe");
    if !bundled_host.is_file() {
        return Err(format!(
            "Bundled Native Messaging host was not found at {}",
            bundled_host.display()
        )
        .into());
    }
    let bundled_bytes = std::fs::read(&bundled_host)?;
    let mut hasher = DefaultHasher::new();
    bundled_bytes.hash(&mut hasher);
    let installed_host = native_dir.join(format!(
        "irani-idm-native-host-{:016x}.exe",
        hasher.finish()
    ));
    if !installed_host.is_file() {
        std::fs::write(&installed_host, bundled_bytes)?;
    }
    for entry in std::fs::read_dir(&native_dir)?.flatten() {
        let path = entry.path();
        let is_old_host = entry
            .file_name()
            .to_string_lossy()
            .starts_with("irani-idm-native-host-");
        if is_old_host && path != installed_host {
            let _ = std::fs::remove_file(path);
        }
    }

    let executable = std::env::current_exe()?;
    std::fs::write(
        native_dir.join("app-path.txt"),
        executable.to_string_lossy().as_bytes(),
    )?;

    let browsers = [
        (
            "Google\\Chrome\\User Data",
            "Software\\Google\\Chrome\\NativeMessagingHosts",
        ),
        (
            "Microsoft\\Edge\\User Data",
            "Software\\Microsoft\\Edge\\NativeMessagingHosts",
        ),
    ];
    let mut allowed_origins = Vec::new();
    let mut browser_registry_paths = Vec::new();
    for (profile_root, registry_root) in browsers {
        let Some(local_app_data) = dirs::data_local_dir() else {
            continue;
        };
        let profiles_dir = local_app_data.join(profile_root);
        let Ok(profiles) = std::fs::read_dir(profiles_dir) else {
            continue;
        };
        let mut browser_has_extension = false;
        for profile in profiles.flatten().filter(|entry| entry.path().is_dir()) {
            let preferences = profile.path().join("Secure Preferences");
            let Ok(contents) = std::fs::read_to_string(preferences) else {
                continue;
            };
            let Ok(settings) = serde_json::from_str::<serde_json::Value>(&contents) else {
                continue;
            };
            let Some(extensions) = settings
                .pointer("/extensions/settings")
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            for (extension_id, extension) in extensions {
                let Some(install_path) = extension.get("path").and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let installed_manifest = Path::new(install_path).join("manifest.json");
                let Ok(manifest_text) = std::fs::read_to_string(installed_manifest) else {
                    continue;
                };
                let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&manifest_text) else {
                    continue;
                };
                if manifest.get("name").and_then(serde_json::Value::as_str) == Some(EXTENSION_NAME)
                    && manifest
                        .get("homepage_url")
                        .and_then(serde_json::Value::as_str)
                        == Some(EXTENSION_HOMEPAGE)
                {
                    let origin = format!("chrome-extension://{extension_id}/");
                    if !allowed_origins.contains(&origin) {
                        allowed_origins.push(origin);
                    }
                    browser_has_extension = true;
                }
            }
        }
        if browser_has_extension {
            browser_registry_paths.push(registry_root);
        }
    }

    if !allowed_origins.is_empty() {
        let host_manifest = native_dir.join(format!("{HOST_NAME}.json"));
        let manifest = serde_json::json!({
            "name": HOST_NAME,
            "description": "Passes explicitly enabled browser downloads to Irani IDM on this computer.",
            "path": installed_host,
            "type": "stdio",
            "allowed_origins": allowed_origins
        });
        let temporary_manifest = host_manifest.with_extension("json.tmp");
        std::fs::write(&temporary_manifest, serde_json::to_vec_pretty(&manifest)?)?;
        match std::fs::rename(&temporary_manifest, &host_manifest) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                std::fs::remove_file(&host_manifest)?;
                std::fs::rename(&temporary_manifest, &host_manifest)?;
            }
            Err(error) => return Err(error.into()),
        }

        let registry = RegKey::predef(HKEY_CURRENT_USER);
        for registry_root in &browser_registry_paths {
            let key = registry
                .create_subkey(format!("{registry_root}\\{HOST_NAME}"))?
                .0;
            key.set_value("", &host_manifest.to_string_lossy().to_string())?;
        }
    }

    if browser_registry_paths.is_empty() {
        eprintln!("Irani IDM Native Messaging host installed; no matching Chrome or Edge extension was found yet.");
    } else {
        eprintln!(
            "Irani IDM Native Messaging host registered for {} browser(s).",
            browser_registry_paths.len()
        );
    }
    Ok(())
}

#[cfg(windows)]
const NATIVE_MESSAGING_PIPE: &str = r"\\.\pipe\irani-idm-native-messaging-v1";

#[cfg(windows)]
#[derive(Deserialize)]
struct NativeDownloadRequest {
    url: String,
}

#[cfg(windows)]
#[derive(Serialize)]
struct NativeDownloadResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[cfg(windows)]
fn start_native_messaging_server(
    app: tauri::AppHandle,
    manager: Manager,
    download_dir: DownloadDirectory,
    connection_settings: ConnectionSettings,
) {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::windows::named_pipe::ServerOptions,
    };

    tauri::async_runtime::spawn(async move {
        loop {
            let mut pipe = match ServerOptions::new().create(NATIVE_MESSAGING_PIPE) {
                Ok(pipe) => pipe,
                Err(error) => {
                    eprintln!("Could not create the Irani IDM native-messaging pipe: {error}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            if let Err(error) = pipe.connect().await {
                eprintln!("Native-messaging client connection failed: {error}");
                continue;
            }

            let result = async {
                let length = pipe.read_u32_le().await? as usize;
                if length == 0 || length > 1024 * 1024 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Invalid native message length",
                    ));
                }
                let mut bytes = vec![0; length];
                pipe.read_exact(&mut bytes).await?;
                let request: NativeDownloadRequest = serde_json::from_slice(&bytes)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                let parsed = url::Url::parse(request.url.trim()).map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, error)
                })?;
                if !["http", "https"].contains(&parsed.scheme()) || parsed.host_str().is_none() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Only HTTP and HTTPS download URLs are supported",
                    ));
                }
                let directory = download_dir
                    .get()
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
                let id = manager
                    .add(parsed.to_string(), directory, connection_settings.get())
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
                let _ = app.emit("downloads", manager.views(0.5));
                if let Err(error) =
                    open_download_window(app.clone(), app.state::<Manager>(), id).await
                {
                    eprintln!("Could not open browser download details: {error}");
                }
                eprintln!("Accepted browser download through Native Messaging (download id {id}).");
                Ok::<(), std::io::Error>(())
            }
            .await;

            let response = match result {
                Ok(()) => NativeDownloadResponse {
                    ok: true,
                    error: None,
                },
                Err(error) => NativeDownloadResponse {
                    ok: false,
                    error: Some(error.to_string()),
                },
            };
            let bytes = serde_json::to_vec(&response).unwrap_or_else(|_| {
                br#"{"ok":false,"error":"Could not encode response"}"#.to_vec()
            });
            let write_result = async {
                pipe.write_u32_le(bytes.len() as u32).await?;
                pipe.write_all(&bytes).await?;
                pipe.flush().await
            }
            .await;
            if let Err(error) = write_result {
                eprintln!("Could not reply to native-messaging client: {error}");
            }
        }
    });
}

fn handle_download_link(app: &tauri::AppHandle, raw_url: &str) -> Result<(), String> {
    let link = url::Url::parse(raw_url).map_err(|error| error.to_string())?;
    if link.scheme() != "iranidm" || link.host_str() != Some("download") {
        return Err("Unsupported Irani IDM link".into());
    }
    let target = link
        .query_pairs()
        .find(|(key, _)| key == "url")
        .map(|(_, value)| value.into_owned())
        .ok_or("Download link does not contain a URL")?;
    let target_url = url::Url::parse(&target).map_err(|error| error.to_string())?;
    if !["http", "https"].contains(&target_url.scheme()) || target_url.host_str().is_none() {
        return Err("Only HTTP and HTTPS downloads are supported".into());
    }

    let manager = app.state::<Manager>();
    let id = manager.add(
        target_url.to_string(),
        app.state::<DownloadDirectory>().get()?,
        app.state::<ConnectionSettings>().get(),
    )?;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(error) = open_download_window(app.clone(), app.state::<Manager>(), id).await {
            eprintln!("Could not open download details: {error}");
        }
    });
    Ok(())
}

fn migrate_download_history(old_data_dir: &Path, new_data_dir: &Path) -> std::io::Result<()> {
    let old_store = old_data_dir.join("downloads.json");
    let new_store = new_data_dir.join("downloads.json");
    if !new_store.exists() && old_store.is_file() {
        std::fs::create_dir_all(new_data_dir)?;
        std::fs::copy(old_store, new_store)?;
    }
    Ok(())
}

#[tauri::command]
fn add_download(
    m: State<'_, Manager>,
    download_dir: State<'_, DownloadDirectory>,
    connection_settings: State<'_, ConnectionSettings>,
    url: String,
    dir: Option<String>,
    connections: Option<u32>,
) -> Result<u64, String> {
    let dir = dir
        .filter(|d| !d.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| download_dir.get().ok())
        .ok_or("no download directory")?;
    m.add(url, dir, connections.unwrap_or_else(|| connection_settings.get()))
}

#[tauri::command]
fn get_download_connections(settings: State<'_, ConnectionSettings>) -> Option<u32> {
    settings.is_configured().then(|| settings.get())
}

#[tauri::command]
fn set_download_connections(
    settings: State<'_, ConnectionSettings>,
    connections: u32,
) -> Result<(), String> {
    settings.set(connections)
}

#[tauri::command]
fn pause(m: State<Manager>, id: u64) {
    m.pause(id)
}

#[tauri::command]
fn resume(m: State<Manager>, id: u64) {
    m.resume(id)
}

#[tauri::command]
fn pause_all(m: State<Manager>) {
    m.pause_all()
}

#[tauri::command]
fn resume_all(m: State<Manager>) {
    m.resume_all()
}

#[tauri::command]
fn set_limit(m: State<Manager>, id: u64, kbps: u64) {
    m.set_limit(id, kbps)
}

#[tauri::command]
async fn remove(m: State<'_, Manager>, id: u64, delete_file: bool) -> Result<(), String> {
    m.remove(id, delete_file).await
}

#[tauri::command]
fn download_view(m: State<Manager>, id: u64) -> Result<engine::View, String> {
    m.view(id).ok_or_else(|| "Download not found".into())
}

fn restore_app_windows(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn tray_activity_icon(base: &Image<'_>, active: bool) -> Image<'static> {
    let mut rgba = base.rgba().to_vec();
    if active {
        let width = base.width() as i32;
        let height = base.height() as i32;
        let center_x = width - 7;
        let center_y = height - 7;
        for y in (center_y - 6).max(0)..=(center_y + 6).min(height - 1) {
            for x in (center_x - 6).max(0)..=(center_x + 6).min(width - 1) {
                let dx = x - center_x;
                let dy = y - center_y;
                let distance = dx * dx + dy * dy;
                if distance <= 36 {
                    let offset = ((y * width + x) * 4) as usize;
                    let color = if distance <= 20 {
                        [38, 190, 92, 255]
                    } else {
                        [255, 255, 255, 255]
                    };
                    rgba[offset..offset + 4].copy_from_slice(&color);
                }
            }
        }
    }
    Image::new_owned(rgba, base.width(), base.height())
}

#[tauri::command]
async fn open_download_window(
    app: tauri::AppHandle,
    m: State<'_, Manager>,
    id: u64,
) -> Result<(), String> {
    let download = m.view(id).ok_or_else(|| "Download not found".to_string())?;
    let label = format!("download-{id}");
    if let Some(window) = app.get_webview_window(&label) {
        window.show().map_err(|e| e.to_string())?;
        return window.set_focus().map_err(|e| e.to_string());
    }

    let (screen_width, screen_height): (f64, f64) = app
        .primary_monitor()
        .map_err(|e| e.to_string())?
        .map(|monitor| {
            let scale_factor = monitor.scale_factor();
            let work_area = monitor.work_area().size;
            (
                work_area.width as f64 / scale_factor,
                work_area.height as f64 / scale_factor,
            )
        })
        .unwrap_or((1024.0, 768.0));
    let min_width = screen_width.min(560.0);
    let min_height = screen_height.min(480.0);
    let window_width = 820.0_f64.min((screen_width * 0.9).max(min_width));
    let max_height = (screen_height * 0.9).max(min_height);
    let content_height: f64 = 640.0;
    let window_height = content_height.clamp(min_height, max_height);
    let title = format!("{} - Irani IDM", download.name);
    let window_app = app.clone();
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let result = if let Some(window) = window_app.get_webview_window(&label) {
            window
                .show()
                .map_err(|e| e.to_string())
                .and_then(|()| window.set_focus().map_err(|e| e.to_string()))
        } else {
            tauri::WebviewWindowBuilder::new(
                &window_app,
                &label,
                tauri::WebviewUrl::App("download.html".into()),
            )
            .title(title)
            .resizable(true)
            .maximizable(false)
            .inner_size(window_width, window_height)
            .min_inner_size(min_width, min_height)
            .build()
            .map(|_| ())
            .map_err(|e| e.to_string())
        };
        let _ = result_tx.send(result);
    })
    .map_err(|e| e.to_string())?;

    result_rx.await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn open_item(m: State<Manager>, id: u64, folder: bool) -> Result<(), String> {
    let p = m.path_of(id).ok_or("not found")?;
    #[cfg(target_os = "windows")]
    if folder {
        use std::os::windows::process::CommandExt;

        let mut command = std::process::Command::new("explorer.exe");
        command.raw_arg(format!("/select,\"{}\"", p.display()));
        return command.spawn().map(|_| ()).map_err(|e| e.to_string());
    }
    let target = if folder {
        p.parent().map(|x| x.to_path_buf()).ok_or("no parent")?
    } else {
        p
    };
    open::that(target).map_err(|e| e.to_string())
}

#[tauri::command]
fn default_dir(download_dir: State<DownloadDirectory>) -> String {
    download_dir
        .get()
        .map(|path| path.to_string_lossy().into())
        .unwrap_or_default()
}

#[tauri::command]
fn set_download_dir(
    download_dir: State<'_, DownloadDirectory>,
    path: String,
    app: tauri::AppHandle,
) -> Result<String, String> {
    let path = if path.trim().is_empty() {
        downloads_dir().ok_or("Could not find the Downloads folder")?
    } else {
        PathBuf::from(path.trim())
    };
    if !path.is_dir() {
        return Err(format!(
            "Download folder does not exist: {}",
            path.display()
        ));
    }
    let settings_file = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join("download-directory.txt");
    std::fs::write(settings_file, path.to_string_lossy().as_bytes())
        .map_err(|error| error.to_string())?;
    *download_dir
        .0
        .lock()
        .map_err(|_| "Download directory settings are unavailable")? = path;
    download_dir
        .get()
        .map(|path| path.to_string_lossy().into_owned())
}

#[tauri::command]
fn get_proxy_settings(m: State<Manager>) -> ProxySettings {
    m.proxy_settings()
}

#[tauri::command]
fn set_proxy_settings(
    app: tauri::AppHandle,
    m: State<Manager>,
    settings: ProxySettings,
) -> Result<(), String> {
    let enabled = settings.enabled;
    m.set_proxy_settings(settings)?;
    let downloads = m.views(0.5);
    let _ = app.emit("downloads", downloads.clone());
    for download in downloads {
        let label = format!("download-{}", download.id);
        let _ = app.emit_to(
            tauri::EventTarget::webview_window(label),
            "proxy-settings-changed",
            enabled,
        );
    }
    Ok(())
}

#[tauri::command]
async fn test_proxy_settings(settings: ProxySettings) -> Result<String, String> {
    Manager::test_proxy_settings(settings).await
}

pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            restore_app_windows(app);
        }))
        .plugin(tauri_plugin_deep_link::init());
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            if let Some(config_dir) = dirs::config_dir() {
                migrate_download_history(&config_dir.join("com.example.rustdm"), &dir)?;
            }
            std::fs::create_dir_all(&dir)?;
            #[cfg(windows)]
            {
                if let Err(error) = install_native_messaging_host(app) {
                    eprintln!("Could not install the Irani IDM Native Messaging host: {error}");
                }
            }
            let mgr = Manager::load(&dir);
            let scheduler_state = SchedulerState::load(&dir);
            let ui_preferences = UiPreferencesState::load(&dir);
            let initial_scheduler_settings = scheduler_state
                .get()
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
            let initial_schedule_active = schedule_is_active(
                &initial_scheduler_settings,
                Local::now().time(),
            )
            .unwrap_or(false);
            mgr.set_queue_enabled(!initial_scheduler_settings.enabled || initial_schedule_active);
            if initial_scheduler_settings.enabled && initial_schedule_active {
                mgr.resume_all();
            }
            app.manage(mgr.clone());
            app.manage(scheduler_state.clone());
            app.manage(ui_preferences);
            app.manage(QuitState::default());
            let download_dir =
                DownloadDirectory(Arc::new(Mutex::new(load_download_directory(&dir))));
            app.manage(download_dir.clone());
            let connection_settings = ConnectionSettings::load(&dir);
            app.manage(connection_settings.clone());
            #[cfg(windows)]
            start_native_messaging_server(
                app.handle().clone(),
                mgr.clone(),
                download_dir,
                connection_settings,
            );
            let completion_action = CompletionActionState::load(&dir);
            app.manage(completion_action.clone());

            let show = MenuItem::with_id(app, "show", "Open Irani IDM", true, None::<&str>)?;
            let pause_downloads = MenuItem::with_id(
                app,
                "pause-downloads",
                "Pause all downloads",
                false,
                None::<&str>,
            )?;
            let resume_downloads = MenuItem::with_id(
                app,
                "resume-downloads",
                "Resume all downloads",
                false,
                None::<&str>,
            )?;
            let quit = MenuItem::with_id(app, "quit", "Exit", true, None::<&str>)?;
            let tray_menu =
                Menu::with_items(app, &[&show, &pause_downloads, &resume_downloads, &quit])?;
            let base_tray_icon = app
                .default_window_icon()
                .map(|icon| Image::new_owned(icon.rgba().to_vec(), icon.width(), icon.height()));
            let mut tray = TrayIconBuilder::new()
                .menu(&tray_menu)
                // On macOS, Tauri otherwise opens the menu on a left click by default.
                // Keep left click consistent with Windows: restore the main window.
                .show_menu_on_left_click(false)
                .tooltip("Irani IDM")
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => {
                        restore_app_windows(app);
                    }
                    "pause-downloads" => app.state::<Manager>().pause_all(),
                    "resume-downloads" => app.state::<Manager>().resume_all(),
                    "quit" => {
                        app.state::<QuitState>().request();
                        let windows = app.webview_windows().into_values().collect::<Vec<_>>();
                        if windows.is_empty() {
                            app.exit(0);
                        }
                        for window in windows {
                            if let Err(error) = window.close() {
                                eprintln!("Could not close window during exit: {error}");
                                app.exit(0);
                                break;
                            }
                        }
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        restore_app_windows(&tray.app_handle());
                    }
                });
            if let Some(icon) = &base_tray_icon {
                tray = tray.icon(icon.clone());
            }
            let tray = tray.build(app)?;

            use tauri_plugin_deep_link::DeepLinkExt;
            if let Some(urls) = app.deep_link().get_current()? {
                for url in urls {
                    if let Err(error) = handle_download_link(app.handle(), url.as_str()) {
                        eprintln!("Rejected browser download link: {error}");
                    }
                }
            }
            let deep_link_app = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    if let Err(error) = handle_download_link(&deep_link_app, url.as_str()) {
                        eprintln!("Rejected browser download link: {error}");
                    }
                }
            });
            #[cfg(any(windows, target_os = "linux"))]
            app.deep_link().register_all()?;
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let (mut last, mut ticks) = (Instant::now(), 0u32);
                let mut last_tray_active = None;
                let mut last_tray_counts = None;
                let mut scheduler_was_active = initial_schedule_active;
                let mut previous_scheduler_settings = initial_scheduler_settings;
                // Seed persisted history so it is not mistaken for new work,
                // while enrolling any downloads already active at startup.
                let initial_downloads = mgr.views(0.5);
                let mut completion_tracker = CompletionTracker::default();
                completion_tracker.seed(
                    initial_downloads
                        .iter()
                        .map(|download| (download.id, download.status)),
                );
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let dt = last.elapsed().as_secs_f64();
                    last = Instant::now();
                    match scheduler_state.get() {
                        Ok(settings) => {
                            if !settings.enabled {
                                mgr.set_queue_enabled(true);
                                if previous_scheduler_settings.enabled {
                                    mgr.resume_all();
                                }
                                scheduler_was_active = false;
                            } else {
                                match schedule_is_active(&settings, Local::now().time()) {
                                    Ok(active) => {
                                        if active && !scheduler_was_active {
                                            mgr.set_queue_enabled(true);
                                            mgr.resume_all();
                                        } else if schedule_ended(scheduler_was_active, active) {
                                            mgr.set_queue_enabled(false);
                                            mgr.pause_all();
                                            if let Some(action) = scheduler_end_action(
                                                &settings,
                                                scheduler_was_active,
                                                active,
                                            ) {
                                                if let Err(error) =
                                                    run_completion_action(action.into())
                                                {
                                                    eprintln!("Scheduler end action failed: {error}");
                                                    let _ = handle.emit("completion-action-error", error);
                                                }
                                            }
                                        } else if !active {
                                            mgr.set_queue_enabled(false);
                                            if !previous_scheduler_settings.enabled && settings.enabled {
                                                mgr.pause_all();
                                            }
                                        }
                                        scheduler_was_active = active;
                                    }
                                    Err(error) => {
                                        eprintln!("Invalid scheduler settings: {error}");
                                    }
                                }
                            }
                            previous_scheduler_settings = settings;
                        }
                        Err(error) => eprintln!("Could not read scheduler settings: {error}"),
                    }
                    mgr.pump_queue();
                    let downloads = mgr.views(dt);
                    let active_count = downloads
                        .iter()
                        .filter(|download| matches!(download.status, "preparing" | "downloading"))
                        .count();
                    let resumable_count = downloads
                        .iter()
                        .filter(|download| matches!(download.status, "paused" | "error"))
                        .count();
                    if last_tray_counts != Some((active_count, resumable_count)) {
                        let _ = pause_downloads.set_enabled(active_count > 0);
                        let _ = resume_downloads.set_enabled(resumable_count > 0);
                        let tooltip = if active_count > 0 {
                            format!("Irani IDM — {active_count} active download(s)")
                        } else if resumable_count > 0 {
                            format!("Irani IDM — {resumable_count} paused download(s)")
                        } else {
                            "Irani IDM — No active downloads".to_string()
                        };
                        let _ = tray.set_tooltip(Some(tooltip));
                        last_tray_counts = Some((active_count, resumable_count));
                    }
                    let is_active = active_count > 0;
                    if last_tray_active != Some(is_active) {
                        if let Some(icon) = &base_tray_icon {
                            let _ = tray.set_icon(Some(tray_activity_icon(icon, is_active)));
                        }
                        last_tray_active = Some(is_active);
                    }
                    let should_run_action = completion_tracker.observe(
                        downloads
                            .iter()
                            .map(|download| (download.id, download.status)),
                    );
                    if should_run_action {
                        let action = completion_action.get().unwrap_or_else(|_| "none".into());
                        if action != "none" {
                            if let Err(error) = run_completion_action(action) {
                                eprintln!("Download completion action failed: {error}");
                                let _ = handle.emit("completion-action-error", error);
                            }
                        }
                    }
                    let _ = handle.emit("downloads", downloads);
                    ticks += 1;
                    if ticks % 10 == 0 {
                        mgr.save();
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            open_project_page,
            open_firefox_addon_page,
            open_browser_install_guide,
            open_release_page,
            app_version,
            run_completion_action,
            get_completion_action,
            set_completion_action,
            get_scheduler_settings,
            set_scheduler_settings,
            get_ui_preferences,
            set_ui_preferences,
            get_max_parallel_downloads,
            set_max_parallel_downloads,
            check_for_update,
            add_download,
            get_download_connections,
            set_download_connections,
            pause,
            resume,
            pause_all,
            resume_all,
            set_limit,
            remove,
            download_view,
            open_download_window,
            open_item,
            default_dir,
            set_download_dir,
            get_proxy_settings,
            set_proxy_settings,
            test_proxy_settings
        ])
        .build(tauri::generate_context!())
        .expect("error while building app")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                app.state::<Manager>().save();
            }
            if let tauri::RunEvent::WindowEvent { label, event, .. } = event {
                match event {
                    tauri::WindowEvent::CloseRequested { api, .. }
                        if !app.state::<QuitState>().is_requested() =>
                    {
                        api.prevent_close();
                        if let Some(window) = app.get_webview_window(&label) {
                            let _ = window.hide();
                        }
                    }
                    tauri::WindowEvent::Destroyed
                        if app.state::<QuitState>().is_requested()
                            && app.webview_windows().is_empty() =>
                    {
                        app.exit(0);
                    }
                    _ => {}
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::{
        browser_install_guide_url, release_version, schedule_ended, schedule_is_active,
        load_download_directory, scheduler_end_action, validate_scheduler_settings,
        CompletionActionState, CompletionTracker, ConnectionSettings, SchedulerSettings,
        SchedulerState, UiPreferencesState, FIREFOX_ADDON_URL,
    };
    use chrono::NaiveTime;
    use std::collections::HashMap;

    #[test]
    fn completion_action_persists_and_rejects_invalid_values() {
        let data_dir = std::env::temp_dir().join(format!(
            "irani-idm-completion-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();

        let state = CompletionActionState::load(&data_dir);
        assert_eq!(state.get_saved().unwrap(), None);
        state.set("sleep".into()).unwrap();
        assert_eq!(
            CompletionActionState::load(&data_dir).get_saved().unwrap(),
            Some("sleep".into())
        );
        assert!(state.set("invalid".into()).is_err());
        assert_eq!(state.get().unwrap(), "sleep");

        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn connection_setting_persists_and_is_clamped_to_supported_range() {
        let data_dir = std::env::temp_dir().join(format!(
            "irani-idm-connection-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();

        let settings = ConnectionSettings::load(&data_dir);
        assert!(!settings.is_configured());
        assert_eq!(settings.get(), 8);
        settings.set(19).unwrap();

        let reloaded = ConnectionSettings::load(&data_dir);
        assert!(reloaded.is_configured());
        assert_eq!(reloaded.get(), 19);
        reloaded.set(99).unwrap();
        assert_eq!(reloaded.get(), 32);

        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn scheduler_supports_daytime_and_overnight_windows() {
        let daytime = SchedulerSettings {
            enabled: true,
            start_time: "02:00".into(),
            end_time: "08:00".into(),
            end_action: "none".into(),
        };
        assert!(schedule_is_active(
            &daytime,
            NaiveTime::from_hms_opt(2, 0, 0).unwrap()
        )
        .unwrap());
        assert!(schedule_is_active(
            &daytime,
            NaiveTime::from_hms_opt(7, 59, 0).unwrap()
        )
        .unwrap());
        assert!(!schedule_is_active(
            &daytime,
            NaiveTime::from_hms_opt(8, 0, 0).unwrap()
        )
        .unwrap());

        let overnight = SchedulerSettings {
            start_time: "22:00".into(),
            end_time: "06:00".into(),
            ..daytime
        };
        assert!(schedule_is_active(
            &overnight,
            NaiveTime::from_hms_opt(23, 30, 0).unwrap()
        )
        .unwrap());
        assert!(schedule_is_active(
            &overnight,
            NaiveTime::from_hms_opt(5, 59, 0).unwrap()
        )
        .unwrap());
        assert!(!schedule_is_active(
            &overnight,
            NaiveTime::from_hms_opt(12, 0, 0).unwrap()
        )
        .unwrap());
    }

    #[test]
    fn scheduler_end_transition_runs_once_after_an_active_window() {
        assert!(schedule_ended(true, false));
        assert!(!schedule_ended(false, false));
        assert!(!schedule_ended(true, true));

        let settings = SchedulerSettings {
            enabled: true,
            end_action: "shutdown".into(),
            ..SchedulerSettings::default()
        };
        assert_eq!(
            scheduler_end_action(&settings, true, false),
            Some("shutdown")
        );
        assert_eq!(scheduler_end_action(&settings, true, true), None);
        assert_eq!(scheduler_end_action(&settings, false, false), None);
        let no_action = SchedulerSettings {
            end_action: "none".into(),
            ..settings
        };
        assert_eq!(scheduler_end_action(&no_action, true, false), None);
    }

    #[test]
    fn scheduler_settings_are_validated_and_persisted() {
        let data_dir = std::env::temp_dir().join(format!(
            "irani-idm-scheduler-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        let state = SchedulerState::load(&data_dir);
        assert_eq!(state.get().unwrap().start_time, "02:00");

        let settings = SchedulerSettings {
            enabled: true,
            start_time: "22:00".into(),
            end_time: "06:00".into(),
            end_action: "sleep".into(),
        };
        state.set(settings).unwrap();
        assert_eq!(SchedulerState::load(&data_dir).get().unwrap().end_action, "sleep");

        let invalid = SchedulerSettings {
            start_time: "08:00".into(),
            end_time: "08:00".into(),
            ..SchedulerSettings::default()
        };
        assert!(validate_scheduler_settings(&invalid).is_err());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn ui_preferences_persist_and_reject_invalid_values() {
        let data_dir = std::env::temp_dir().join(format!(
            "irani-idm-ui-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();

        let settings = UiPreferencesState::load(&data_dir);
        settings
            .set(HashMap::from([
                ("theme".into(), "dark".into()),
                ("colorTheme".into(), "violet".into()),
            ]))
            .unwrap();
        let reloaded = UiPreferencesState::load(&data_dir).get().unwrap();
        assert_eq!(reloaded.get("theme").map(String::as_str), Some("dark"));
        assert_eq!(
            reloaded.get("colorTheme").map(String::as_str),
            Some("violet")
        );
        assert!(settings
            .set(HashMap::from([("theme".into(), "invalid".into())]))
            .is_err());

        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn download_directory_loads_the_saved_path() {
        let data_dir = std::env::temp_dir().join(format!(
            "irani-idm-download-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let download_dir = data_dir.join("chosen-downloads");
        std::fs::create_dir_all(&download_dir).unwrap();
        std::fs::write(
            data_dir.join("download-directory.txt"),
            download_dir.to_string_lossy().as_bytes(),
        )
        .unwrap();

        assert_eq!(load_download_directory(&data_dir), download_dir);
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn browser_install_guide_uses_the_selected_browser_and_language() {
        assert_eq!(
            browser_install_guide_url("chrome", "fa").unwrap(),
            "https://github.com/amirpiri/irani_idm/blob/main/docs/extensions/chrome/README.fa.md"
        );
        assert_eq!(
            browser_install_guide_url("firefox", "en").unwrap(),
            "https://github.com/amirpiri/irani_idm/blob/main/docs/extensions/firefox/README.en.md"
        );
        assert_eq!(
            browser_install_guide_url("edge", "zh").unwrap(),
            "https://github.com/amirpiri/irani_idm/blob/main/docs/extensions/edge/README.en.md"
        );
        assert!(browser_install_guide_url("unknown", "en").is_err());
        assert!(browser_install_guide_url("edge", "de").is_err());
    }

    #[test]
    fn firefox_addon_page_uses_the_published_amo_listing() {
        assert_eq!(
            FIREFOX_ADDON_URL,
            "https://addons.mozilla.org/en-US/firefox/addon/irani-idm-browser-integration/"
        );
    }

    #[test]
    fn linux_completion_actions_map_to_systemctl_commands() {
        assert_eq!(super::linux_completion_command("none").unwrap(), None);
        assert_eq!(
            super::linux_completion_command("shutdown").unwrap(),
            Some("poweroff")
        );
        assert_eq!(
            super::linux_completion_command("sleep").unwrap(),
            Some("suspend")
        );
        assert!(super::linux_completion_command("invalid").is_err());
    }

    #[test]
    fn macos_completion_actions_map_to_native_commands() {
        assert_eq!(super::macos_completion_command("none").unwrap(), None);
        assert_eq!(
            super::macos_completion_command("shutdown").unwrap(),
            Some((
                "osascript",
                &["-e", "tell application \"System Events\" to shut down"][..]
            ))
        );
        assert_eq!(
            super::macos_completion_command("sleep").unwrap(),
            Some(("pmset", &["sleepnow"][..]))
        );
        assert!(super::macos_completion_command("invalid").is_err());
    }

    #[test]
    fn release_versions_accept_v_prefix_and_compare_semantically() {
        assert!(release_version("v1.10.0").unwrap() > release_version("1.9.9").unwrap());
        assert!(release_version("v2.0.0-beta.1").unwrap() < release_version("2.0.0").unwrap());
    }

    #[test]
    fn release_versions_reject_invalid_tags() {
        assert!(release_version("release-next").is_err());
    }

    #[test]
    fn paused_download_history_does_not_block_a_new_batch() {
        let mut tracker = CompletionTracker::default();
        tracker.seed([(1, "paused"), (2, "completed")]);

        assert!(tracker.observe([(1, "paused"), (2, "completed"), (3, "completed")]));
    }

    #[test]
    fn waits_for_every_download_in_the_active_batch() {
        let mut tracker = CompletionTracker::default();

        assert!(!tracker.observe([(10, "downloading")]));
        assert!(!tracker.observe([(10, "completed"), (11, "downloading")]));
        assert!(tracker.observe([(10, "completed"), (11, "completed")]));
        assert!(!tracker.observe([(10, "completed"), (11, "completed")]));
    }

    #[test]
    fn observes_a_download_that_finishes_between_monitor_ticks() {
        let mut tracker = CompletionTracker::default();
        tracker.seed([]);

        assert!(tracker.observe([(20, "completed")]));
    }

    #[test]
    fn failed_batch_does_not_run_the_completion_action() {
        let mut tracker = CompletionTracker::default();

        assert!(!tracker.observe([(30, "downloading")]));
        assert!(!tracker.observe([(30, "error")]));
    }
}
