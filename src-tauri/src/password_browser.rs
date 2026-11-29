use crate::browser_bridge::BrowserFamily;
use crate::browser_secret_bridge::{BrowserSecretBridge, BrowserSecretEvent, DiagEntry};
use crate::error::{AppError, AppResult};
use crate::mfa::MfaStore;
use crate::passkeys::{
    PasskeyAssertionOutcome, PasskeyAssertionRequest, PasskeyCreateRequest, PasskeyUser,
    ES256_ALG,
};
use crate::passwords::{
    PasswordCaptureAccount, PasswordCaptureAction, PasswordCaptureCandidate, PasswordEntryInput,
    PasswordEntrySummary, PasswordEntryUpdateInput, PasswordStore, PasswordTemplateDefinition,
    SensitiveText,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use url::Url;
use uuid::Uuid;
use zeroize::Zeroize;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const FILL_TTL: Duration = Duration::from_secs(5 * 60);
const TEMPLATE_RECORDING_TTL: Duration = Duration::from_secs(5 * 60);
const TEMPLATE_RECORDING_TIMEOUT: Duration = Duration::from_secs(15);
const SECOND_FACTOR_TTL: Duration = Duration::from_secs(5 * 60);
const SECOND_FACTOR_CHALLENGE_TTL: Duration = Duration::from_secs(30);
const SECOND_FACTOR_MIN_VALIDITY_SECONDS: u64 = 5;
const BADGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BADGE_ACCOUNTS: usize = 16;
const STATUS_DIAGNOSTIC_LIMIT: usize = 20;
const PASSWORD_BROWSER_PRIORITY: [BrowserFamily; 3] = [
    BrowserFamily::Chrome,
    BrowserFamily::Firefox,
    BrowserFamily::Edge,
];
/// The native host rewrites its session heartbeat every 2s; anything older is
/// treated as a dead stdio layer.
const STDIO_SESSION_MAX_AGE: Duration = Duration::from_secs(6);
#[cfg(windows)]
const FIREFOX_AMO_URL: &str = "https://starsliao.github.io/PetalDesk/firefox.html";
#[cfg(windows)]
const CHROMIUM_EXTENSION_URL: &str = "https://starsliao.github.io/PetalDesk/chrome.html";
#[cfg(windows)]
const EDGE_EXTENSION_URL: &str = "https://starsliao.github.io/PetalDesk/chrome.html#edge-install";
static EVENT_DISPATCHER_STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasswordConnectionSelectionError {
    Missing(Option<BrowserFamily>),
    Ambiguous(BrowserFamily),
}

fn browser_display_name(browser: BrowserFamily) -> &'static str {
    match browser {
        BrowserFamily::Chrome => "Chrome",
        BrowserFamily::Firefox => "Firefox",
        BrowserFamily::Edge => "Edge",
    }
}

#[cfg(windows)]
fn browser_install_url(browser: BrowserFamily) -> &'static str {
    match browser {
        BrowserFamily::Firefox => FIREFOX_AMO_URL,
        BrowserFamily::Chrome => CHROMIUM_EXTENSION_URL,
        BrowserFamily::Edge => EDGE_EXTENSION_URL,
    }
}

fn preferred_password_browser(
    requested: Option<BrowserFamily>,
    mut is_connected: impl FnMut(BrowserFamily) -> bool,
) -> BrowserFamily {
    requested.unwrap_or_else(|| {
        PASSWORD_BROWSER_PRIORITY
            .into_iter()
            .find(|browser| is_connected(*browser))
            .unwrap_or(BrowserFamily::Chrome)
    })
}

fn select_password_connection(
    requested: Option<BrowserFamily>,
    mut connection_ids: impl FnMut(BrowserFamily) -> Vec<String>,
) -> Result<(BrowserFamily, String), PasswordConnectionSelectionError> {
    let select = |browser: BrowserFamily, connections: Vec<String>| match connections.as_slice() {
        [] => Ok(None),
        [connection_id] => Ok(Some((browser, connection_id.clone()))),
        _ => Err(PasswordConnectionSelectionError::Ambiguous(browser)),
    };

    if let Some(browser) = requested {
        return select(browser, connection_ids(browser))?
            .ok_or(PasswordConnectionSelectionError::Missing(Some(browser)));
    }
    for browser in PASSWORD_BROWSER_PRIORITY {
        if let Some(selected) = select(browser, connection_ids(browser))? {
            return Ok(selected);
        }
    }
    Err(PasswordConnectionSelectionError::Missing(None))
}

fn supports_password_browser(browser: BrowserFamily) -> bool {
    matches!(
        browser,
        BrowserFamily::Chrome | BrowserFamily::Firefox | BrowserFamily::Edge
    )
}

#[derive(Clone)]
struct FillSession {
    connection_id: String,
    entry_id: String,
    origin: String,
    offer_id: Option<String>,
    tab_id: Option<i64>,
    frame_id: Option<i64>,
    document_id: Option<String>,
    expires_at: Instant,
}

#[derive(Clone)]
struct SecondFactorChallenge {
    challenge_id: String,
    top_origin: String,
    frame_origin: String,
    frame_id: i64,
    document_id: String,
    digits: u32,
    requires_origin_confirmation: bool,
    generating: bool,
    expires_at: Instant,
}

#[derive(Clone)]
struct SecondFactorSession {
    connection_id: String,
    entry_id: String,
    login_origin: String,
    tab_id: i64,
    challenge: Option<SecondFactorChallenge>,
    expires_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum TemplateRecordingState {
    Opening,
    Recording,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Clone)]
struct TemplateRecordingSession {
    connection_id: String,
    entry_id: String,
    origin: String,
    tab_id: Option<i64>,
    frame_id: Option<i64>,
    document_id: Option<String>,
    state: TemplateRecordingState,
    expires_at: Instant,
}

struct PendingCapture {
    connection_id: String,
    entry_id: Option<String>,
    account_choices: Vec<PasswordCaptureAccount>,
    matched_action: String,
    origin: String,
    username: String,
    password: String,
    allow_insecure_http: bool,
    tab_id: i64,
    frame_id: i64,
    document_id: String,
    prompt_origin: String,
    save_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CaptureSyncState {
    enabled: bool,
    desired_enabled: bool,
    available: bool,
    insecure_origins: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupOpenTarget {
    Main,
    Passwords,
    Mfa,
    Notes,
}

impl PopupOpenTarget {
    fn from_payload(payload: &Value) -> Option<Self> {
        let object = payload.as_object()?;
        if object.len() != 1 {
            return None;
        }
        match object.get("target").and_then(Value::as_str) {
            Some("main") => Some(Self::Main),
            Some("passwords") => Some(Self::Passwords),
            Some("mfa") => Some(Self::Mfa),
            Some("notes") => Some(Self::Notes),
            _ => None,
        }
    }
}

impl Drop for PendingCapture {
    fn drop(&mut self) {
        self.username.zeroize();
        self.password.zeroize();
    }
}

pub struct PasswordBrowserService {
    bridge: BrowserSecretBridge,
    fills: Mutex<HashMap<String, FillSession>>,
    captures: Mutex<HashMap<String, PendingCapture>>,
    recordings: Mutex<HashMap<String, TemplateRecordingSession>>,
    second_factors: Mutex<HashMap<String, SecondFactorSession>>,
    // Serializes final TOTP publication with explicit lock/disconnect
    // revocation. Code generation happens outside this guard.
    second_factor_publish: Mutex<()>,
    // Last setCaptureEnabled payload sent per connection; suppresses duplicate
    // broadcasts triggered by password-status polling. The persisted user
    // preference is separate from effective availability so a disconnect or
    // vault lock can never masquerade as the user turning detection off.
    synced_capture: Mutex<HashMap<String, CaptureSyncState>>,
    // Active tab origins per connection, reported by the extension for badge
    // account counts.
    badge_tabs: Mutex<HashMap<String, HashMap<i64, String>>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PasswordBrowserStatus {
    browser: &'static str,
    connection: &'static str,
    extension_installed: bool,
    native_host_installed: bool,
    extension_version: Option<String>,
    install_url: Option<String>,
    capture_permission: &'static str,
    authentication_consent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_desired_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_available: Option<bool>,
    stdio_connected: bool,
    pipe_connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    connection_id: Option<String>,
    diagnostics: Vec<DiagEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_request_outcome: Option<DiagEntry>,
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PasswordFillTicket {
    session_id: String,
    entry_id: String,
    browser: &'static str,
    origin: String,
    expires_at: u128,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PasswordTemplateRecordingTicket {
    session_id: String,
    entry_id: String,
    origin: String,
    state: TemplateRecordingState,
    expires_at: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl PasswordBrowserService {
    pub fn start() -> Self {
        let bridge = BrowserSecretBridge::start().unwrap_or_else(|error| {
            eprintln!("密码浏览器安全通道未启动: {error}");
            BrowserSecretBridge::disabled()
        });
        Self {
            bridge,
            fills: Mutex::new(HashMap::new()),
            captures: Mutex::new(HashMap::new()),
            recordings: Mutex::new(HashMap::new()),
            second_factors: Mutex::new(HashMap::new()),
            second_factor_publish: Mutex::new(()),
            synced_capture: Mutex::new(HashMap::new()),
            badge_tabs: Mutex::new(HashMap::new()),
        }
    }

    fn status(&self, requested_browser: Option<BrowserFamily>) -> PasswordBrowserStatus {
        let browser = preferred_password_browser(requested_browser, |candidate| {
            self.bridge.is_connected(candidate)
        });
        #[cfg(windows)]
        let browser_name = browser_display_name(browser);
        #[cfg(not(windows))]
        {
            return PasswordBrowserStatus {
                browser: browser.as_str(),
                connection: "unsupported",
                extension_installed: false,
                native_host_installed: false,
                extension_version: None,
                install_url: None,
                capture_permission: "unavailable",
                authentication_consent: false,
                capture_enabled: None,
                capture_desired_enabled: None,
                capture_available: None,
                stdio_connected: false,
                pipe_connected: false,
                connection_id: None,
                diagnostics: Vec::new(),
                last_request_outcome: None,
                message: Some("密码浏览器集成首版仅支持 Windows。".to_string()),
            };
        }
        // The stdio layer health comes from the native host's session
        // heartbeat file; the pipe layer from this process's secret bridge.
        #[cfg(windows)]
        let bridge_session = latest_bridge_session(browser);
        #[cfg(windows)]
        let stdio_connected = bridge_session.as_ref().is_some_and(|session| {
            unix_time_ms().saturating_sub(session.last_seen_unix_ms)
                <= STDIO_SESSION_MAX_AGE.as_millis()
        });
        #[cfg(windows)]
        let connection_id = self.bridge.latest_connection_id(browser);
        #[cfg(windows)]
        let had_connection = connection_id.is_some();
        #[cfg(windows)]
        let extension_status_result = connection_id.as_deref().map(|connection_id| {
            self.bridge.request_connection(
                connection_id,
                "password.getStatus",
                Value::Object(Default::default()),
                Duration::from_secs(2),
            )
        });
        #[cfg(windows)]
        let (extension_status, status_error) = match extension_status_result {
            Some(Ok(status)) => (Some(status), None),
            Some(Err(error)) => {
                eprintln!("读取 {browser_name} 密码扩展状态失败: {error}");
                (None, Some(error))
            }
            None => (None, None),
        };
        // A failed send may retire a half-open connection, so check this after
        // the request instead of preserving a stale pre-request snapshot.
        #[cfg(windows)]
        let connected = self.bridge.is_connected(browser);
        #[cfg(windows)]
        let authentication_consent = extension_status
            .as_ref()
            .and_then(|status| status.get("authenticationConsent"))
            .and_then(Value::as_bool);
        #[cfg(windows)]
        let capture_enabled = extension_status
            .as_ref()
            .and_then(|status| status.get("captureEnabled"))
            .and_then(Value::as_bool);
        #[cfg(windows)]
        let capture_desired_enabled = extension_status
            .as_ref()
            .and_then(|status| status.get("desiredEnabled"))
            .and_then(Value::as_bool)
            .or(capture_enabled);
        #[cfg(windows)]
        let capture_available = extension_status
            .as_ref()
            .and_then(|status| status.get("available"))
            .and_then(Value::as_bool);
        #[cfg(windows)]
        let unsupported = status_error
            .as_deref()
            .is_some_and(password_status_error_is_unsupported);
        #[cfg(windows)]
        let known_extension = had_connection || connected;
        #[cfg(windows)]
        PasswordBrowserStatus {
            browser: browser.as_str(),
            connection: if connected {
                "connected"
            } else {
                "disconnected"
            },
            extension_installed: known_extension,
            native_host_installed: known_extension,
            extension_version: bridge_session.and_then(|session| session.extension_version),
            install_url: (!known_extension).then(|| browser_install_url(browser).to_string()),
            capture_permission: match (authentication_consent, known_extension, unsupported) {
                (_, _, true) => "unavailable",
                (Some(true), _, _) => "granted",
                (Some(false), _, _) => "unknown",
                (None, true, _) => "unknown",
                _ => "unavailable",
            },
            authentication_consent: authentication_consent.unwrap_or(false),
            capture_enabled,
            capture_desired_enabled,
            capture_available,
            stdio_connected,
            pipe_connected: connected,
            connection_id,
            diagnostics: self.bridge.diag_snapshot(STATUS_DIAGNOSTIC_LIMIT),
            last_request_outcome: self.bridge.last_request_outcome(),
            message: if unsupported {
                Some(format!(
                    "当前 {browser_name} 扩展不支持密码功能，请更新扩展。"
                ))
            } else if status_error.is_some() {
                Some(format!(
                    "{browser_name} 密码通道通信异常；请稍后重试，必要时重启飞花或 {browser_name}。"
                ))
            } else if !connected {
                Some(format!(
                    "{browser_name} 扩展或本机通信组件尚未连接；仍可复制账号和密码。"
                ))
            } else if authentication_consent == Some(false) {
                Some(format!(
                    "{browser_name} 扩展的密码权限状态异常；请更新或重新安装扩展。"
                ))
            } else {
                None
            },
        }
    }

    fn start_fill(
        &self,
        app: &AppHandle,
        entry_id: &str,
        requested_browser: Option<BrowserFamily>,
    ) -> AppResult<PasswordFillTicket> {
        let data = app.state::<PasswordStore>().browser_fill_data(entry_id)?;
        let (browser, connection_id) = self.single_browser_connection(requested_browser)?;
        let session_id = Uuid::new_v4().to_string();
        let expires_at = Instant::now() + FILL_TTL;
        lock_unpoisoned(&self.fills).insert(
            session_id.clone(),
            FillSession {
                connection_id: connection_id.clone(),
                entry_id: data.entry_id.clone(),
                origin: data.origin.clone(),
                offer_id: None,
                tab_id: None,
                frame_id: None,
                document_id: None,
                expires_at,
            },
        );
        let result = self.bridge.request_connection(
            &connection_id,
            "password.open",
            serde_json::json!({
                "sessionId": session_id,
                "entryId": data.entry_id,
                "url": data.login_url,
                "origin": data.origin,
                "allowedOrigins": [data.origin],
                "allowInsecureHttp": data.allow_insecure_http,
            }),
            REQUEST_TIMEOUT,
        );
        result.map_err(|error| {
            lock_unpoisoned(&self.fills).remove(&session_id);
            browser_error("password_fill_start_failed", error)
        })?;
        Ok(PasswordFillTicket {
            session_id,
            entry_id: entry_id.to_string(),
            browser: browser.as_str(),
            origin: data.origin.clone(),
            expires_at: unix_time_ms().saturating_add(FILL_TTL.as_millis()),
        })
    }

    fn cancel_fill(&self, session_id: &str) -> AppResult<()> {
        let session = lock_unpoisoned(&self.fills).remove(session_id);
        let Some(session) = session else {
            return Ok(());
        };
        self.bridge
            .request_connection(
                &session.connection_id,
                "password.cancelFill",
                serde_json::json!({ "sessionId": session_id }),
                REQUEST_TIMEOUT,
            )
            .map(|_| ())
            .map_err(|error| browser_error("password_fill_cancel_failed", error))
    }

    fn start_template_recording(
        &self,
        app: &AppHandle,
        entry_id: &str,
        requested_browser: Option<BrowserFamily>,
    ) -> AppResult<PasswordTemplateRecordingTicket> {
        let data = app.state::<PasswordStore>().browser_fill_data(entry_id)?;
        let (browser, connection_id) = self.single_browser_connection(requested_browser)?;
        let session_id = Uuid::new_v4().to_string();
        let expires_at = Instant::now() + TEMPLATE_RECORDING_TTL;
        let session = TemplateRecordingSession {
            connection_id: connection_id.clone(),
            entry_id: data.entry_id.clone(),
            origin: data.origin.clone(),
            tab_id: None,
            frame_id: None,
            document_id: None,
            state: TemplateRecordingState::Opening,
            expires_at,
        };
        lock_unpoisoned(&self.recordings).insert(session_id.clone(), session);
        let response = self.bridge.request_connection(
            &connection_id,
            "password.startTemplateRecording",
            serde_json::json!({
                "sessionId": session_id,
                "entryId": data.entry_id,
                "url": data.login_url,
                "origin": data.origin,
                "allowInsecureHttp": data.allow_insecure_http,
            }),
            TEMPLATE_RECORDING_TIMEOUT,
        );
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                lock_unpoisoned(&self.recordings).remove(&session_id);
                return Err(browser_error("password_template_recording_failed", error));
            }
        };
        if response
            .get("sessionId")
            .and_then(Value::as_str)
            .is_some_and(|value| value != session_id)
            || response
                .get("origin")
                .and_then(Value::as_str)
                .is_some_and(|value| value != data.origin)
        {
            lock_unpoisoned(&self.recordings).remove(&session_id);
            return Err(browser_error(
                "password_template_recording_binding",
                format!(
                    "{} 返回了不匹配的模板录制会话。",
                    browser_display_name(browser)
                ),
            ));
        }
        let tab_id = response.get("tabId").and_then(Value::as_i64);
        let frame_id = response.get("frameId").and_then(Value::as_i64);
        if tab_id.is_some_and(|value| value < 0) || frame_id.is_some_and(|value| value != 0) {
            lock_unpoisoned(&self.recordings).remove(&session_id);
            return Err(browser_error(
                "password_template_recording_binding",
                format!(
                    "模板只能绑定 {} 的有效标签页和顶层文档。",
                    browser_display_name(browser)
                ),
            ));
        }
        let mut recordings = lock_unpoisoned(&self.recordings);
        let recording = recordings.get_mut(&session_id).ok_or_else(|| {
            browser_error(
                "password_template_recording_expired",
                "模板录制会话已失效。",
            )
        })?;
        if let Some(tab_id) = tab_id {
            recording.tab_id = Some(tab_id);
        }
        if let Some(frame_id) = frame_id {
            recording.frame_id = Some(frame_id);
        }
        recording.state = match response.get("state").and_then(Value::as_str) {
            Some("recording") => TemplateRecordingState::Recording,
            _ => TemplateRecordingState::Opening,
        };
        Ok(template_recording_ticket(&session_id, recording, None))
    }

    fn cancel_template_recording(&self, session_id: &str) -> AppResult<()> {
        let session = lock_unpoisoned(&self.recordings).remove(session_id);
        let Some(session) = session else {
            return Ok(());
        };
        self.bridge
            .request_connection(
                &session.connection_id,
                "password.cancelTemplateRecording",
                serde_json::json!({ "sessionId": session_id }),
                REQUEST_TIMEOUT,
            )
            .map(|_| ())
            .map_err(|error| browser_error("password_template_cancel_failed", error))
    }

    pub(crate) fn suspend_capture(&self, store: &PasswordStore) {
        let desired_enabled = store.capture_preference().1;
        self.broadcast_capture_state(CaptureSyncState {
            enabled: false,
            desired_enabled,
            available: false,
            insecure_origins: Vec::new(),
        });
        lock_unpoisoned(&self.captures).clear();
        let fills = lock_unpoisoned(&self.fills).drain().collect::<Vec<_>>();
        for (session_id, session) in fills {
            let _ = self.bridge.request_connection(
                &session.connection_id,
                "password.cancelFill",
                serde_json::json!({ "sessionId": session_id }),
                Duration::from_secs(2),
            );
        }
        let recordings = lock_unpoisoned(&self.recordings)
            .drain()
            .collect::<Vec<_>>();
        for (session_id, session) in recordings {
            let _ = self.bridge.request_connection(
                &session.connection_id,
                "password.cancelTemplateRecording",
                serde_json::json!({ "sessionId": session_id }),
                Duration::from_secs(2),
            );
        }
        self.cancel_all_second_factors();
    }

    /// Completes a normal password-manager window close without revoking the
    /// independent browser-extension background lease. Security-driven shutdown paths
    /// (explicit vault lock, remote-session protection, or an unusable vault)
    /// must call `suspend_capture` themselves before clearing the UI session.
    pub(crate) fn finish_password_window_close(&self, store: &PasswordStore, closing_epoch: u64) {
        store.clear_deactivated_state(closing_epoch);
    }

    pub(crate) fn cancel_all_second_factors(&self) {
        let sessions = {
            let _publish = lock_unpoisoned(&self.second_factor_publish);
            self.drain_second_factors()
        };
        self.notify_second_factor_revocations(sessions);
    }

    pub(crate) fn lock_password_vault_and_cancel_second_factors(
        &self,
        store: &PasswordStore,
    ) -> AppResult<()> {
        let publish = lock_unpoisoned(&self.second_factor_publish);
        store.lock_current_session()?;
        let sessions = self.drain_second_factors();
        drop(publish);
        self.notify_second_factor_revocations(sessions);
        Ok(())
    }

    pub(crate) fn lock_mfa_vault_and_cancel_second_factors(
        &self,
        store: &MfaStore,
    ) -> AppResult<()> {
        let publish = lock_unpoisoned(&self.second_factor_publish);
        store.lock_current_session()?;
        let sessions = self.drain_second_factors();
        drop(publish);
        self.notify_second_factor_revocations(sessions);
        Ok(())
    }

    fn drain_second_factors(&self) -> Vec<(String, SecondFactorSession)> {
        lock_unpoisoned(&self.second_factors)
            .drain()
            .collect::<Vec<_>>()
    }

    fn notify_second_factor_revocations(&self, sessions: Vec<(String, SecondFactorSession)>) {
        for (flow_id, session) in sessions {
            let _ = self.bridge.request_connection(
                &session.connection_id,
                "password.cancelSecondFactor",
                serde_json::json!({
                    "flowId": flow_id,
                    "tabId": session.tab_id,
                    "reason": "desktop-revoked",
                }),
                Duration::from_secs(2),
            );
        }
    }

    fn single_browser_connection(
        &self,
        requested_browser: Option<BrowserFamily>,
    ) -> AppResult<(BrowserFamily, String)> {
        select_password_connection(requested_browser, |browser| {
            self.bridge.connection_ids(browser)
        })
        .map_err(|error| match error {
            PasswordConnectionSelectionError::Missing(Some(browser)) => browser_error(
                "password_extension_missing",
                format!("{} 扩展尚未连接。", browser_display_name(browser)),
            ),
            PasswordConnectionSelectionError::Missing(None) => browser_error(
                "password_extension_missing",
                "Chrome、Firefox 或 Edge 扩展尚未连接。",
            ),
            PasswordConnectionSelectionError::Ambiguous(browser) => browser_error(
                "password_extension_ambiguous",
                format!(
                    "检测到多个 {} 扩展配置，请只保留一个 {} 配置后重试。",
                    browser_display_name(browser),
                    browser_display_name(browser)
                ),
            ),
        })
    }

    pub(crate) fn sync_capture_from_store(&self, store: &PasswordStore) {
        let desired_enabled = store.capture_preference().1;
        let Ok(epoch) = store.require_any_epoch() else {
            self.suspend_capture(store);
            return;
        };
        let Ok(status) = store.status_at(epoch) else {
            self.suspend_capture(store);
            return;
        };
        if status.locked
            || !status.available
            || status.recovery_state != crate::passwords::PasswordRecoveryState::Ready
        {
            self.suspend_capture(store);
            return;
        }
        let insecure_origins = if desired_enabled {
            store
                .list_entries_at(epoch)
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| entry.allow_insecure_http)
                .map(|entry| entry.origin)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if !desired_enabled {
            // Turning login detection off only revokes pending capture data.
            // Fill, copy, template recording and MFA use the same native
            // channel and must remain available.
            lock_unpoisoned(&self.captures).clear();
        }
        self.broadcast_capture_state(CaptureSyncState {
            enabled: desired_enabled,
            desired_enabled,
            available: true,
            insecure_origins,
        });
    }

    fn broadcast_capture_state(&self, desired: CaptureSyncState) {
        let connection_ids = PASSWORD_BROWSER_PRIORITY
            .into_iter()
            .flat_map(|browser| self.bridge.connection_ids(browser))
            .collect::<Vec<_>>();
        if connection_ids.is_empty() {
            return;
        }
        for connection_id in connection_ids {
            if lock_unpoisoned(&self.synced_capture).get(&connection_id) == Some(&desired) {
                continue;
            }
            let result = self.bridge.request_connection(
                &connection_id,
                "password.setCaptureEnabled",
                serde_json::json!({
                    "enabled": desired.enabled,
                    "desiredEnabled": desired.desired_enabled,
                    "available": desired.available,
                    "allowInsecureHttp": true,
                    "insecureOrigins": desired.insecure_origins.clone(),
                }),
                Duration::from_secs(2),
            );
            let mut synced = lock_unpoisoned(&self.synced_capture);
            if result.is_ok() {
                synced.insert(connection_id, desired.clone());
            } else {
                synced.remove(&connection_id);
            }
        }
    }

    fn handle_event(&self, app: &AppHandle, event: BrowserSecretEvent) {
        if !supports_password_browser(event.browser) {
            return;
        }
        self.prune(app);
        match event.event.as_str() {
            "connectionReady" => {
                // A live extension keeps the decrypted vault usable for the
                // background session even while the password window is closed.
                let store = app.state::<PasswordStore>();
                store.activate_browser_session();
                self.sync_capture_from_store(&store);
            }
            "connectionClosed" => {
                self.clear_connection_state(app, &event.connection_id, event.browser);
                if PASSWORD_BROWSER_PRIORITY
                    .into_iter()
                    .all(|browser| !self.bridge.is_connected(browser))
                {
                    app.state::<PasswordStore>().deactivate_browser_session();
                }
                self.sync_capture_from_store(&app.state());
            }
            "capturePreferenceChanged" => self.handle_capture_preference_changed(app, &event),
            "originActive" => self.handle_origin_active(&app.state(), &event),
            "fillRequest" => self.handle_fill_request(&app.state(), &event),
            "copySecret" => self.handle_copy_secret(&app.state(), &event),
            "copyMfaCode" => self.handle_copy_mfa_code(app, &event),
            "deleteEntry" => self.handle_delete_entry(app, &event),
            "openTool" => self.handle_popup_open_tool(app, &event),
            "openPasswordManager" => {
                if let Err(error) = crate::commands::open_password_window(app) {
                    eprintln!("打开密码管理器窗口失败: {error}");
                }
            }
            "tabReady" => self.handle_tab_ready(app, &event),
            "fillConfirm" => self.handle_fill_confirm(&app.state(), &event),
            "fillResult" => {
                self.maybe_arm_from_fill_result(app, &event);
                self.handle_fill_result(&event);
            }
            "secondFactorOffer" => self.handle_second_factor_offer(app, &event),
            "secondFactorConfirm" => self.handle_second_factor_confirm(app, &event),
            "secondFactorResult" => self.handle_second_factor_result(&event),
            "cancelSecondFactor" => self.handle_second_factor_cancel(&event),
            "captureCandidate" => {
                self.handle_capture_candidate(&app.state(), &event);
                self.maybe_arm_from_manual_capture(app, &event);
            }
            "passkeyRequest" => self.handle_passkey_request(app, &event),
            "pageClosed" => self.handle_page_closed(&event),
            "saveDecision" => self.handle_save_decision(app, &event),
            "templateRecordingReady" => self.handle_template_recording_ready(app, &event),
            "templateRecordingResult" => self.handle_template_recording_result(app, &event),
            "templateRecordingCancelled" => self.handle_template_recording_cancelled(app, &event),
            "consentChanged" => {
                if event.payload.get("granted").and_then(Value::as_bool) == Some(true) {
                    self.sync_capture_from_store(&app.state());
                    self.resume_pending_fills(app, &event.connection_id);
                }
            }
            _ => {}
        }
    }

    fn handle_passkey_request(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let request_id = event
            .payload
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if request_id.is_empty() || request_id.len() > 160 {
            return;
        }
        let kind = event
            .payload
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let origin = event
            .payload
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let options = event
            .payload
            .get("options")
            .cloned()
            .unwrap_or(Value::Null);
        let passkey_id = event
            .payload
            .get("passkeyId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let probe = event
            .payload
            .get("probe")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let store = app.state::<PasswordStore>();
        let epoch = match store.require_any_epoch() {
            Ok(epoch) => epoch,
            Err(_) => {
                self.send_passkey_result(
                    &event.connection_id,
                    &request_id,
                    Err(passkey_error("locked", "密码保险库已锁定，请在飞花中解锁。")),
                );
                return;
            }
        };
        let status = match store.status_at(epoch) {
            Ok(status) => status,
            Err(error) => {
                self.send_passkey_result(
                    &event.connection_id,
                    &request_id,
                    Err(passkey_error(&error.code, &error.message)),
                );
                return;
            }
        };
        if status.locked || !status.available {
            self.send_passkey_result(
                &event.connection_id,
                &request_id,
                Err(passkey_error("locked", "密码保险库已锁定，请在飞花中解锁。")),
            );
            return;
        }
        let result = match kind.as_str() {
            "create" => self.create_passkey(&store, epoch, &origin, &options),
            "get" => self.get_passkey(
                &store,
                epoch,
                &origin,
                &options,
                passkey_id.as_deref(),
                probe,
            ),
            _ => Err(passkey_error(
                "passkey_invalid_request",
                "不支持的通行密钥请求。",
            )),
        };
        self.send_passkey_result(&event.connection_id, &request_id, result);
    }

    fn create_passkey(
        &self,
        store: &PasswordStore,
        epoch: u64,
        origin: &str,
        options: &Value,
    ) -> Result<Value, Value> {
        let request = parse_passkey_create(origin, options)?;
        let result = store
            .create_passkey_at(request, epoch)
            .map_err(|error| passkey_error(&error.code, &error.message))?;
        serde_json::to_value(result).map_err(|_| {
            passkey_error("passkey_encoding_failed", "通行密钥结果编码失败。")
        })
    }

    fn get_passkey(
        &self,
        store: &PasswordStore,
        epoch: u64,
        origin: &str,
        options: &Value,
        passkey_id: Option<&str>,
        probe: bool,
    ) -> Result<Value, Value> {
        let mut request = parse_passkey_get(origin, options, passkey_id)?;
        request.probe = probe;
        match store.assert_passkey_at(request, epoch) {
            Ok(PasskeyAssertionOutcome::Result(result)) => serde_json::to_value(result)
                .map_err(|_| passkey_error("passkey_encoding_failed", "通行密钥结果编码失败。")),
            Ok(PasskeyAssertionOutcome::SelectionRequired(choices)) => {
                let choices = serde_json::to_value(choices).map_err(|_| {
                    passkey_error("passkey_encoding_failed", "通行密钥列表编码失败。")
                })?;
                Err(serde_json::json!({
                    "code": "selection-required",
                    "message": "请选择要使用的通行密钥。",
                    "choices": choices,
                }))
            }
            Err(error) => Err(passkey_error(&error.code, &error.message)),
        }
    }

    fn send_passkey_result(
        &self,
        connection_id: &str,
        request_id: &str,
        result: Result<Value, Value>,
    ) {
        let payload = match result {
            Ok(result) => serde_json::json!({
                "requestId": request_id,
                "ok": true,
                "result": result,
            }),
            Err(error) => serde_json::json!({
                "requestId": request_id,
                "ok": false,
                "error": error,
            }),
        };
        if let Err(error) = self.bridge.request_connection(
            connection_id,
            "password.passkeyResult",
            payload,
            Duration::from_secs(5),
        ) {
            self.bridge.record_event(
                "passkey",
                "result-send-failed",
                format!("requestId={request_id} error={error}"),
            );
        }
    }

    fn handle_popup_open_tool(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(target) = PopupOpenTarget::from_payload(&event.payload) else {
            self.bridge
                .record_event("popup", "open-tool-rejected", "reason=invalid-target");
            return;
        };
        let result = match target {
            PopupOpenTarget::Main => {
                crate::show_main_window(app);
                Ok(())
            }
            PopupOpenTarget::Passwords => crate::commands::open_password_window(app),
            PopupOpenTarget::Mfa => {
                crate::commands::open_mfa_window_inner(app, &app.state()).map(|_| ())
            }
            PopupOpenTarget::Notes => {
                crate::spawn_create_note(app);
                Ok(())
            }
        };
        if let Err(error) = result {
            self.bridge.record_event(
                "popup",
                "open-tool-failed",
                format!("target={target:?} code={}", error.code),
            );
        }
    }

    fn handle_capture_preference_changed(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let store = app.state::<PasswordStore>();
        let Some(enabled) = self.apply_capture_preference_changed(&store, event) else {
            return;
        };
        let _ = app.emit_to(
            "passwords",
            "password-capture-preference-changed",
            serde_json::json!({ "enabled": enabled }),
        );
    }

    fn apply_capture_preference_changed(
        &self,
        store: &PasswordStore,
        event: &BrowserSecretEvent,
    ) -> Option<bool> {
        let Some(request_id) = event
            .payload
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|value| is_safe_protocol_id(value, 160))
        else {
            self.bridge.record_event(
                "capture",
                "preference-rejected",
                "reason=invalid-request-id",
            );
            return None;
        };
        let Some(enabled) = event.payload.get("enabled").and_then(Value::as_bool) else {
            let current = store.capture_preference().1;
            self.send_capture_preference_result(
                &event.connection_id,
                request_id,
                false,
                current,
                Some(("PASSWORD_PROTOCOL_INVALID", "登录检测开关请求无效。")),
            );
            return None;
        };

        match store.set_capture_enabled_from_browser(enabled) {
            Ok(()) => {
                if !enabled {
                    // Pending candidates contain credentials and must be
                    // wiped as soon as the user disables detection.
                    lock_unpoisoned(&self.captures).clear();
                }
                // Publish the effective state before acknowledging the
                // preference. This prevents the popup from observing a saved
                // "on" preference while page capture is still running with a
                // stale availability snapshot.
                self.sync_capture_from_store(store);
                self.send_capture_preference_result(
                    &event.connection_id,
                    request_id,
                    true,
                    enabled,
                    None,
                );
                Some(enabled)
            }
            Err(error) => {
                self.bridge.record_event(
                    "capture",
                    "preference-write-failed",
                    format!("code={}", error.code),
                );
                let current = store.capture_preference().1;
                self.send_capture_preference_result(
                    &event.connection_id,
                    request_id,
                    false,
                    current,
                    Some((
                        "PASSWORD_PREFERENCE_WRITE_FAILED",
                        "登录检测设置保存失败，请重试。",
                    )),
                );
                self.sync_capture_from_store(store);
                None
            }
        }
    }

    fn send_capture_preference_result(
        &self,
        connection_id: &str,
        request_id: &str,
        success: bool,
        enabled: bool,
        error: Option<(&str, &str)>,
    ) {
        let mut payload = serde_json::json!({
            "requestId": request_id,
            "success": success,
            "enabled": enabled,
        });
        if let Some((code, message)) = error {
            payload["error"] = serde_json::json!({ "code": code, "message": message });
        }
        let _ = self.bridge.request_connection(
            connection_id,
            "password.capturePreferenceResult",
            payload,
            Duration::from_secs(2),
        );
    }

    fn clear_connection_state(&self, app: &AppHandle, connection_id: &str, browser: BrowserFamily) {
        let removed_recordings = self.clear_connection_state_data(connection_id);
        for (session_id, session) in removed_recordings {
            emit_template_recording_status(
                app,
                template_recording_ticket(
                    &session_id,
                    &session,
                    Some(format!(
                        "{} 连接已断开，模板录制已取消。",
                        browser_display_name(browser)
                    )),
                ),
                TemplateRecordingState::Failed,
            );
        }
    }

    fn clear_connection_state_data(
        &self,
        connection_id: &str,
    ) -> Vec<(String, TemplateRecordingSession)> {
        // Dropping PendingCapture immediately zeroizes its username and
        // password. Do this before rebroadcasting capture settings so a stale
        // page cannot submit a candidate after its native connection closed.
        lock_unpoisoned(&self.fills).retain(|_, session| session.connection_id != connection_id);
        let _publish = lock_unpoisoned(&self.second_factor_publish);
        lock_unpoisoned(&self.second_factors)
            .retain(|_, session| session.connection_id != connection_id);
        lock_unpoisoned(&self.captures).retain(|_, capture| capture.connection_id != connection_id);
        lock_unpoisoned(&self.badge_tabs).remove(connection_id);
        lock_unpoisoned(&self.synced_capture).remove(connection_id);

        let recording_ids = {
            let recordings = lock_unpoisoned(&self.recordings);
            recordings
                .iter()
                .filter(|(_, session)| session.connection_id == connection_id)
                .map(|(session_id, _)| session_id.clone())
                .collect::<Vec<_>>()
        };
        let mut recordings = lock_unpoisoned(&self.recordings);
        recording_ids
            .into_iter()
            .filter_map(|session_id| {
                recordings
                    .remove(&session_id)
                    .map(|session| (session_id, session))
            })
            .collect::<Vec<_>>()
    }

    fn handle_page_closed(&self, event: &BrowserSecretEvent) {
        let Some(tab_id) = event.payload.get("tabId").and_then(Value::as_i64) else {
            return;
        };
        let frame_id = event
            .payload
            .get("frameId")
            .and_then(Value::as_i64)
            .filter(|value| *value >= 0)
            .unwrap_or(0);
        let document_id = match event.payload.get("documentId") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() && value.len() <= 256 => {
                Some(value.as_str())
            }
            _ => return,
        };

        let tab_closed = event.payload.get("reason").and_then(Value::as_str) == Some("tab-closed")
            || (document_id.is_none() && event.payload.get("frameId").is_none());

        // Page navigation invalidates page-bound fill, recording and OTP field
        // references, but an actionable save prompt belongs to the tab rather
        // than the old document. Keep its native PendingCapture until the user
        // decides, the tab is really closed, capture is disabled, the vault is
        // locked, or the native connection ends. Dropping it on pagehide would
        // make a normal post-login redirect silently lose the save prompt.
        lock_unpoisoned(&self.fills).retain(|_, session| {
            !(session.connection_id == event.connection_id
                && session.tab_id == Some(tab_id)
                && (frame_id == 0
                    || (session.frame_id == Some(frame_id)
                        && document_id
                            .map_or(true, |value| session.document_id.as_deref() == Some(value)))))
        });
        if tab_closed {
            lock_unpoisoned(&self.captures).retain(|_, capture| {
                !(capture.connection_id == event.connection_id && capture.tab_id == tab_id)
            });
        }
        lock_unpoisoned(&self.recordings).retain(|_, recording| {
            !(recording.connection_id == event.connection_id
                && recording.tab_id == Some(tab_id)
                && (frame_id == 0
                    || (recording.frame_id == Some(frame_id)
                        && document_id.map_or(true, |value| {
                            recording.document_id.as_deref() == Some(value)
                        }))))
        });
        if frame_id == 0 {
            if let Some(tabs) = lock_unpoisoned(&self.badge_tabs).get_mut(&event.connection_id) {
                tabs.remove(&tab_id);
            }
        }
        let _publish = lock_unpoisoned(&self.second_factor_publish);
        for session in lock_unpoisoned(&self.second_factors).values_mut() {
            if session.connection_id != event.connection_id || session.tab_id != tab_id {
                continue;
            }
            let matches = session.challenge.as_ref().is_some_and(|challenge| {
                frame_id == 0
                    || (challenge.frame_id == frame_id
                        && document_id
                            .map(|value| challenge.document_id == value)
                            .unwrap_or(true))
            });
            if matches {
                session.challenge = None;
            }
        }
    }

    fn handle_tab_ready(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(session_id) = event.payload.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        {
            let mut fills = lock_unpoisoned(&self.fills);
            let Some(session) = fills.get_mut(session_id) else {
                return;
            };
            if session.connection_id != event.connection_id {
                return;
            }
            if !bind_fill_tab_ready(session, &event.payload) {
                fills.remove(session_id);
                return;
            }
            session.offer_id = None;
            session.expires_at = Instant::now() + FILL_TTL;
        }
        self.offer_fill(app, session_id);
    }

    fn offer_fill(&self, app: &AppHandle, session_id: &str) {
        let session = lock_unpoisoned(&self.fills).get(session_id).cloned();
        let Some(mut session) = session else { return };
        let offer_id = Uuid::new_v4().to_string();
        session.offer_id = Some(offer_id.clone());
        if let Some(current) = lock_unpoisoned(&self.fills).get_mut(session_id) {
            if current.connection_id != session.connection_id
                || current.tab_id != session.tab_id
                || current.frame_id != session.frame_id
                || current.document_id != session.document_id
            {
                return;
            }
            current.offer_id = Some(offer_id);
        } else {
            return;
        }
        let store = app.state::<PasswordStore>();
        let Ok(data) = store
            .require_any_epoch()
            .and_then(|epoch| store.browser_fill_data_at(&session.entry_id, epoch))
        else {
            lock_unpoisoned(&self.fills).remove(session_id);
            return;
        };
        let result = self.bridge.request_connection(
            &session.connection_id,
            "password.offerFill",
            serde_json::json!({
                "sessionId": session_id,
                "entryId": data.entry_id,
                "offerId": session.offer_id,
                "origin": session.origin,
                "tabId": session.tab_id,
                "frameId": session.frame_id,
                "documentId": session.document_id,
                "username": data.username,
                "userTemplate": data.user_template,
                "allowInsecureHttp": data.allow_insecure_http,
            }),
            REQUEST_TIMEOUT,
        );
        if result.is_err() {
            lock_unpoisoned(&self.fills).remove(session_id);
        }
    }

    fn resume_pending_fills(&self, app: &AppHandle, connection_id: &str) {
        let sessions = lock_unpoisoned(&self.fills)
            .iter()
            .filter(|(_, session)| {
                session.connection_id == connection_id
                    && session.offer_id.is_none()
                    && session.tab_id.is_some()
                    && session.frame_id == Some(0)
                    && session.document_id.is_some()
            })
            .map(|(session_id, _)| session_id.clone())
            .collect::<Vec<_>>();
        for session_id in sessions {
            self.offer_fill(app, &session_id);
        }
    }

    fn handle_fill_confirm(&self, store: &PasswordStore, event: &BrowserSecretEvent) {
        let Some(session_id) = event.payload.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let session = lock_unpoisoned(&self.fills).get(session_id).cloned();
        let Some(session) = session else { return };
        if session.connection_id != event.connection_id {
            return;
        }
        if event.payload.get("offerId").and_then(Value::as_str) != session.offer_id.as_deref()
            || !fill_confirmation_matches(&session, &event.payload)
        {
            lock_unpoisoned(&self.fills).remove(session_id);
            return;
        }
        let Ok(data) = store
            .require_any_epoch()
            .and_then(|epoch| store.browser_fill_data_at(&session.entry_id, epoch))
        else {
            lock_unpoisoned(&self.fills).remove(session_id);
            return;
        };
        let confirmation_document_id = event
            .payload
            .get("documentId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .map(str::to_string);
        let Some(confirmation_document_id) = confirmation_document_id else {
            lock_unpoisoned(&self.fills).remove(session_id);
            return;
        };
        // Bind the session to the frame that confirmed the fill: for a
        // trusted iframe fill this is the first moment the real frame is
        // known, and the credentials must go back to that frame.
        let frame_id = event.payload.get("frameId").and_then(Value::as_i64);
        {
            let mut fills = lock_unpoisoned(&self.fills);
            let Some(current) = fills.get_mut(session_id) else {
                return;
            };
            current.frame_id = frame_id;
        }
        let result = self.bridge.request_connection(
            &session.connection_id,
            "password.provideCredentials",
            serde_json::json!({
                "sessionId": session_id,
                "offerId": session.offer_id,
                "origin": session.origin,
                "tabId": session.tab_id,
                "frameId": frame_id,
                // Browsers assign a distinct document id to an iframe. Keep
                // the top-level id in the session, but route credentials with
                // the id of the confirming frame.
                "documentId": confirmation_document_id,
                "username": data.username,
                "password": data.password,
            }),
            REQUEST_TIMEOUT,
        );
        let needs_next_step = result
            .as_ref()
            .ok()
            .and_then(|value| value.get("needsNextStep"))
            .and_then(Value::as_bool)
            == Some(true);
        let mut fills = lock_unpoisoned(&self.fills);
        if needs_next_step {
            if let Some(current) = fills.get_mut(session_id) {
                current.offer_id = None;
                current.expires_at = Instant::now() + FILL_TTL;
            }
        } else {
            fills.remove(session_id);
        }
    }

    fn maybe_arm_from_fill_result(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        if event.payload.get("filledPassword").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let Some(session_id) = event.payload.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let session = lock_unpoisoned(&self.fills).get(session_id).cloned();
        let Some(session) = session else { return };
        let Some(tab_id) = session.tab_id else { return };
        if session.connection_id != event.connection_id
            || !fill_target_matches(&session, &event.payload)
        {
            return;
        }
        self.arm_second_factor(app, &session.connection_id, &session.entry_id, tab_id);
    }

    fn handle_fill_result(&self, event: &BrowserSecretEvent) {
        if let Some(session_id) = event.payload.get("sessionId").and_then(Value::as_str) {
            let mut fills = lock_unpoisoned(&self.fills);
            let Some(session) = fills.get_mut(session_id) else {
                return;
            };
            if session.connection_id != event.connection_id {
                return;
            }
            if !fill_target_matches(session, &event.payload) {
                fills.remove(session_id);
                return;
            }
            if event.payload.get("needsNextStep").and_then(Value::as_bool) == Some(true) {
                session.offer_id = None;
                session.expires_at = Instant::now() + FILL_TTL;
            } else {
                fills.remove(session_id);
            }
        }
    }

    fn arm_second_factor(&self, app: &AppHandle, connection_id: &str, entry_id: &str, tab_id: i64) {
        let store = app.state::<PasswordStore>();
        let data = store
            .require_any_epoch()
            .and_then(|epoch| store.browser_fill_data_at(entry_id, epoch));
        let Ok(data) = data else { return };
        let Some(link) = data.mfa_link.as_ref() else {
            return;
        };
        // Automatic OTP delivery is HTTPS-only. The MFA id is deliberately
        // checked here but never included in the extension command.
        if !data.origin.starts_with("https://") || link.entry_id.is_empty() {
            return;
        }
        let flow_id = Uuid::new_v4().to_string();
        let replaced = {
            let _publish = lock_unpoisoned(&self.second_factor_publish);
            // A password entry can remain readable while the MFA vault is
            // explicitly locked. Do not arm a journey in that state, and
            // perform this check under the publication guard so an MFA lock
            // cannot race with insertion of a new journey.
            let mfa_available = app
                .state::<MfaStore>()
                .browser_link_summaries()
                .ok()
                .is_some_and(|entries| entries.iter().any(|entry| entry.id == link.entry_id));
            if !mfa_available {
                return;
            }
            let mut sessions = lock_unpoisoned(&self.second_factors);
            let replaced = sessions
                .iter()
                .find(|(_, session)| {
                    session.connection_id == connection_id && session.tab_id == tab_id
                })
                .map(|(flow_id, _)| flow_id.clone());
            if let Some(previous) = replaced.as_ref() {
                sessions.remove(previous);
            }
            sessions.insert(
                flow_id.clone(),
                SecondFactorSession {
                    connection_id: connection_id.to_string(),
                    entry_id: data.entry_id.clone(),
                    login_origin: data.origin.clone(),
                    tab_id,
                    challenge: None,
                    expires_at: Instant::now() + SECOND_FACTOR_TTL,
                },
            );
            replaced
        };
        if let Some(previous) = replaced {
            let _ = self.bridge.request_connection(
                connection_id,
                "password.cancelSecondFactor",
                serde_json::json!({ "flowId": previous, "tabId": tab_id, "reason": "replaced" }),
                Duration::from_secs(2),
            );
        }
        let mut allowed_origins = Vec::with_capacity(link.allowed_origins.len() + 1);
        allowed_origins.push(data.origin.clone());
        allowed_origins.extend(link.allowed_origins.iter().cloned());
        let result = self.bridge.request_connection(
            connection_id,
            "password.armSecondFactor",
            serde_json::json!({
                "flowId": flow_id,
                "tabId": tab_id,
                "topOrigin": data.origin,
                "allowedOrigins": allowed_origins,
                "expiresAt": unix_time_ms().saturating_add(SECOND_FACTOR_TTL.as_millis()),
            }),
            REQUEST_TIMEOUT,
        );
        // The explicit vault lock can drain this flow while the extension is
        // still answering the arm request. Re-check under the same publish
        // guard and compensate with a cancellation if the desktop no longer
        // owns the journey, so the extension cannot retain an orphaned flow.
        let should_cancel = {
            let _publish = lock_unpoisoned(&self.second_factor_publish);
            let still_owned = lock_unpoisoned(&self.second_factors).contains_key(&flow_id);
            if result.is_err() {
                lock_unpoisoned(&self.second_factors).remove(&flow_id);
            }
            result.is_err() || !still_owned
        };
        if should_cancel {
            let _ = self.bridge.request_connection(
                connection_id,
                "password.cancelSecondFactor",
                serde_json::json!({
                    "flowId": flow_id,
                    "tabId": tab_id,
                    "reason": "desktop-revoked",
                }),
                Duration::from_secs(2),
            );
        }
    }

    fn handle_second_factor_offer(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(binding) = second_factor_binding(&event.payload) else {
            return;
        };
        let count = event
            .payload
            .get("count")
            .or_else(|| event.payload.get("candidateCount"))
            .and_then(Value::as_u64)
            .filter(|value| *value > 0 && *value <= 8)
            .unwrap_or(0);
        let digits = event
            .payload
            .get("digits")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| (6..=8).contains(value));
        let confidence = event
            .payload
            .get("confidence")
            .and_then(Value::as_str)
            .unwrap_or("low");
        let Some(digits) = digits else { return };

        let session = lock_unpoisoned(&self.second_factors)
            .get(&binding.flow_id)
            .cloned();
        let Some(session) = session else { return };
        if session.connection_id != event.connection_id
            || session.tab_id != binding.tab_id
            || session.expires_at <= Instant::now()
            || binding.frame_origin != binding.top_origin
        {
            return;
        }

        let store = app.state::<PasswordStore>();
        let data = store
            .require_any_epoch()
            .and_then(|epoch| store.browser_fill_data_at(&session.entry_id, epoch));
        let Ok(data) = data else {
            self.cancel_second_factor(&binding.flow_id, "password-vault-unavailable");
            return;
        };
        let Some(link) = data.mfa_link.as_ref() else {
            self.cancel_second_factor(&binding.flow_id, "mfa-link-removed");
            return;
        };
        if link.entry_id.is_empty() || data.origin != session.login_origin {
            self.cancel_second_factor(&binding.flow_id, "mfa-link-changed");
            return;
        }
        let origin_allowed = binding.top_origin == data.origin
            || link
                .allowed_origins
                .iter()
                .any(|origin| origin == &binding.top_origin);
        let requires_origin_confirmation = !origin_allowed;
        // A new cross-origin permission is only ever offered on a top-level
        // HTTPS document. Cross-origin OTP iframes are not delegatable.
        if requires_origin_confirmation && binding.frame_id != 0 {
            self.cancel_second_factor(&binding.flow_id, "cross-origin-frame-denied");
            return;
        }
        let prompt_required = count != 1 || confidence != "high" || requires_origin_confirmation;
        let challenge = SecondFactorChallenge {
            challenge_id: binding.challenge_id.clone(),
            top_origin: binding.top_origin.clone(),
            frame_origin: binding.frame_origin.clone(),
            frame_id: binding.frame_id,
            document_id: binding.document_id.clone(),
            digits,
            requires_origin_confirmation,
            generating: false,
            expires_at: Instant::now() + SECOND_FACTOR_CHALLENGE_TTL,
        };
        {
            let _publish = lock_unpoisoned(&self.second_factor_publish);
            let mut sessions = lock_unpoisoned(&self.second_factors);
            let Some(current) = sessions.get_mut(&binding.flow_id) else {
                return;
            };
            if current.connection_id != event.connection_id
                || current.tab_id != binding.tab_id
                || current.expires_at <= Instant::now()
            {
                return;
            }
            current.challenge = Some(challenge);
        }

        if prompt_required {
            let response = self.bridge.request_connection(
                &event.connection_id,
                "password.offerSecondFactor",
                serde_json::json!({
                    "flowId": binding.flow_id,
                    "challengeId": binding.challenge_id,
                    "tabId": binding.tab_id,
                    "topOrigin": binding.top_origin,
                    "frameId": binding.frame_id,
                    "documentId": binding.document_id,
                    "requiresOriginConfirmation": requires_origin_confirmation,
                }),
                REQUEST_TIMEOUT,
            );
            if response.is_err() {
                self.cancel_second_factor(&binding.flow_id, "offer-failed");
            }
        } else {
            self.provide_second_factor(app, &binding.flow_id, &binding.challenge_id);
        }
    }

    fn handle_second_factor_confirm(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(binding) = second_factor_binding(&event.payload) else {
            return;
        };
        let session = lock_unpoisoned(&self.second_factors)
            .get(&binding.flow_id)
            .cloned();
        let Some(session) = session else { return };
        let Some(challenge) = session.challenge.as_ref() else {
            return;
        };
        if session.connection_id != event.connection_id
            || session.tab_id != binding.tab_id
            || !second_factor_challenge_matches(challenge, &binding)
            || challenge.expires_at <= Instant::now()
            || challenge.generating
        {
            return;
        }
        if challenge.requires_origin_confirmation {
            if event
                .payload
                .get("originConfirmed")
                .and_then(Value::as_bool)
                != Some(true)
            {
                return;
            }
            let store = app.state::<PasswordStore>();
            let update = store.require_any_epoch().and_then(|epoch| {
                store.add_mfa_allowed_origin_at(&session.entry_id, &challenge.top_origin, epoch)
            });
            if update.is_err() {
                self.cancel_second_factor(&binding.flow_id, "origin-confirmation-failed");
                return;
            }
            self.refresh_badges(&store);
        }
        self.provide_second_factor(app, &binding.flow_id, &binding.challenge_id);
    }

    fn provide_second_factor(&self, app: &AppHandle, flow_id: &str, challenge_id: &str) {
        let (session, challenge) = {
            let mut sessions = lock_unpoisoned(&self.second_factors);
            let Some(session) = sessions.get_mut(flow_id) else {
                return;
            };
            let challenge = {
                let Some(challenge) = session.challenge.as_mut() else {
                    return;
                };
                if challenge.challenge_id != challenge_id
                    || challenge.generating
                    || challenge.expires_at <= Instant::now()
                    || session.expires_at <= Instant::now()
                {
                    return;
                }
                challenge.generating = true;
                challenge.clone()
            };
            (session.clone(), challenge)
        };

        let worker_app = app.clone();
        let flow_id = flow_id.to_string();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            worker_app
                .state::<PasswordBrowserService>()
                .provide_second_factor_worker(&worker_app, &flow_id, session, challenge);
        });
    }

    fn provide_second_factor_worker(
        &self,
        app: &AppHandle,
        flow_id: &str,
        session: SecondFactorSession,
        challenge: SecondFactorChallenge,
    ) {
        let store = app.state::<PasswordStore>();
        let before = store
            .require_any_epoch()
            .and_then(|epoch| store.browser_fill_data_at(&session.entry_id, epoch));
        let Ok(before) = before else {
            self.cancel_second_factor(flow_id, "password-vault-unavailable");
            return;
        };
        let Some(before_link) = before.mfa_link.as_ref() else {
            self.cancel_second_factor(flow_id, "mfa-link-removed");
            return;
        };
        let link_id = before_link.entry_id.clone();
        let origin_allowed = challenge.top_origin == before.origin
            || before_link
                .allowed_origins
                .iter()
                .any(|origin| origin == &challenge.top_origin);
        if !origin_allowed || challenge.frame_origin != challenge.top_origin {
            self.cancel_second_factor_challenge(
                flow_id,
                &challenge.challenge_id,
                "origin-not-authorized",
            );
            return;
        }

        let result = app
            .state::<MfaStore>()
            .browser_code_at(&link_id, SECOND_FACTOR_MIN_VALIDITY_SECONDS);
        let Ok(result) = result else {
            self.cancel_second_factor_challenge(
                flow_id,
                &challenge.challenge_id,
                "mfa-unavailable",
            );
            return;
        };

        // Code generation may wait for the next TOTP period. Serialize the
        // final checks and publication with explicit lock/disconnect
        // revocation, then re-read both vaults and the one-time challenge.
        let publish = lock_unpoisoned(&self.second_factor_publish);
        let current_matches = lock_unpoisoned(&self.second_factors)
            .get(flow_id)
            .is_some_and(|current| {
                current.connection_id == session.connection_id
                    && current.tab_id == session.tab_id
                    && current.entry_id == session.entry_id
                    && current.expires_at > Instant::now()
                    && current.challenge.as_ref().is_some_and(|current_challenge| {
                        second_factor_challenges_match(current_challenge, &challenge)
                            && current_challenge.generating
                            && current_challenge.expires_at > Instant::now()
                    })
            });
        if !current_matches {
            return;
        }

        let after = store
            .require_any_epoch()
            .and_then(|epoch| store.browser_fill_data_at(&session.entry_id, epoch));
        let Some(after_link) = after.as_ref().ok().and_then(|data| data.mfa_link.as_ref()) else {
            drop(publish);
            self.cancel_second_factor(flow_id, "mfa-link-removed");
            return;
        };
        if after_link.entry_id != link_id
            || after
                .as_ref()
                .is_ok_and(|data| data.origin != session.login_origin)
        {
            drop(publish);
            self.cancel_second_factor(flow_id, "mfa-binding-changed");
            return;
        }
        let origin_still_allowed = after.as_ref().is_ok_and(|data| {
            challenge.top_origin == data.origin
                || after_link
                    .allowed_origins
                    .iter()
                    .any(|origin| origin == &challenge.top_origin)
        });
        let mfa_still_current = app
            .state::<MfaStore>()
            .browser_code_is_current(&link_id, &result)
            .unwrap_or(false);
        if result.digits != challenge.digits || !origin_still_allowed || !mfa_still_current {
            drop(publish);
            self.cancel_second_factor_challenge(
                flow_id,
                &challenge.challenge_id,
                "mfa-binding-changed",
            );
            return;
        }

        let current_connection = {
            let sessions = lock_unpoisoned(&self.second_factors);
            sessions.get(flow_id).and_then(|current| {
                (current.connection_id == session.connection_id
                    && current.tab_id == session.tab_id
                    && current.entry_id == session.entry_id
                    && current.expires_at > Instant::now()
                    && current.challenge.as_ref().is_some_and(|current_challenge| {
                        second_factor_challenges_match(current_challenge, &challenge)
                            && current_challenge.generating
                            && current_challenge.expires_at > Instant::now()
                    }))
                .then(|| current.connection_id.clone())
            })
        };
        let Some(current_connection) = current_connection else {
            return;
        };

        let mut payload = serde_json::json!({
            "flowId": flow_id,
            "challengeId": challenge.challenge_id,
            "tabId": session.tab_id,
            "topOrigin": challenge.top_origin,
            "frameId": challenge.frame_id,
            "documentId": challenge.document_id,
            "code": result.code.as_str(),
        });
        let response = self.bridge.request_connection(
            &current_connection,
            "password.provideSecondFactor",
            payload.clone(),
            REQUEST_TIMEOUT,
        );
        if let Some(value) = payload.get_mut("code") {
            if let Value::String(secret) = value {
                secret.zeroize();
            }
            *value = Value::Null;
        }
        let success = response.is_ok();
        let challenge_cleared = {
            let mut sessions = lock_unpoisoned(&self.second_factors);
            if !sessions.get(flow_id).is_some_and(|current| {
                current.connection_id == session.connection_id
                    && current.tab_id == session.tab_id
                    && current.challenge.as_ref().is_some_and(|current_challenge| {
                        second_factor_challenges_match(current_challenge, &challenge)
                    })
            }) {
                false
            } else if success {
                sessions.remove(flow_id);
                false
            } else {
                if let Some(current) = sessions.get_mut(flow_id) {
                    current.challenge = None;
                }
                true
            }
        };
        drop(publish);
        if challenge_cleared {
            self.notify_second_factor_challenge_cancel(
                &current_connection,
                flow_id,
                &challenge.challenge_id,
                session.tab_id,
                "provide-failed",
            );
        }
    }

    fn handle_second_factor_result(&self, event: &BrowserSecretEvent) {
        let Some(flow_id) = event.payload.get("flowId").and_then(Value::as_str) else {
            return;
        };
        let Some(tab_id) = event.payload.get("tabId").and_then(Value::as_i64) else {
            return;
        };
        let status = event
            .payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let _publish = lock_unpoisoned(&self.second_factor_publish);
        let mut sessions = lock_unpoisoned(&self.second_factors);
        let Some(session) = sessions.get_mut(flow_id) else {
            return;
        };
        if session.connection_id != event.connection_id || session.tab_id != tab_id {
            return;
        }
        match status {
            "filled" => {
                // A successful fill consumes the complete five-minute journey.
                sessions.remove(flow_id);
            }
            "failed" => {
                // Failed delivery is retryable. The extension re-arms the
                // document, so discard only the one-shot native challenge.
                session.challenge = None;
            }
            // Explicit cancellation/expiry is reported by the separate
            // cancelSecondFactor event and must not be inferred here.
            _ => {}
        }
    }

    fn handle_second_factor_cancel(&self, event: &BrowserSecretEvent) {
        let Some(flow_id) = event.payload.get("flowId").and_then(Value::as_str) else {
            return;
        };
        let Some(tab_id) = event.payload.get("tabId").and_then(Value::as_i64) else {
            return;
        };
        let _publish = lock_unpoisoned(&self.second_factor_publish);
        let mut sessions = lock_unpoisoned(&self.second_factors);
        if sessions.get(flow_id).is_some_and(|session| {
            session.connection_id == event.connection_id && session.tab_id == tab_id
        }) {
            sessions.remove(flow_id);
        }
    }

    fn cancel_second_factor(&self, flow_id: &str, reason: &str) {
        let _publish = lock_unpoisoned(&self.second_factor_publish);
        let session = lock_unpoisoned(&self.second_factors).remove(flow_id);
        let Some(session) = session else { return };
        let _ = self.bridge.request_connection(
            &session.connection_id,
            "password.cancelSecondFactor",
            serde_json::json!({ "flowId": flow_id, "tabId": session.tab_id, "reason": reason }),
            Duration::from_secs(2),
        );
    }

    fn cancel_second_factor_challenge(&self, flow_id: &str, challenge_id: &str, reason: &str) {
        let publish = lock_unpoisoned(&self.second_factor_publish);
        let target = {
            let mut sessions = lock_unpoisoned(&self.second_factors);
            let Some(session) = sessions.get_mut(flow_id) else {
                return;
            };
            if session
                .challenge
                .as_ref()
                .is_none_or(|challenge| challenge.challenge_id != challenge_id)
            {
                return;
            }
            session.challenge = None;
            Some((session.connection_id.clone(), session.tab_id))
        };
        drop(publish);
        if let Some((connection_id, tab_id)) = target {
            self.notify_second_factor_challenge_cancel(
                &connection_id,
                flow_id,
                challenge_id,
                tab_id,
                reason,
            );
        }
    }

    fn notify_second_factor_challenge_cancel(
        &self,
        connection_id: &str,
        flow_id: &str,
        challenge_id: &str,
        tab_id: i64,
        reason: &str,
    ) {
        let _ = self.bridge.request_connection(
            connection_id,
            "password.cancelSecondFactor",
            serde_json::json!({
                "flowId": flow_id,
                "challengeId": challenge_id,
                "tabId": tab_id,
                "reason": reason,
                "preserveJourney": true,
            }),
            Duration::from_secs(2),
        );
    }

    /// The popup asks to fill one entry into the current tab. Unlike
    /// `password.open` the page is already known, so the session is bound to
    /// the reported tab/document before the offer is sent.
    fn handle_fill_request(&self, store: &PasswordStore, event: &BrowserSecretEvent) {
        let Some(entry_id) = event
            .payload
            .get("entryId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
        else {
            return;
        };
        let Some(tab_id) = event
            .payload
            .get("tabId")
            .and_then(Value::as_i64)
            .filter(|value| *value >= 0)
        else {
            return;
        };
        // Popup fills always target the top-level document.
        if event
            .payload
            .get("frameId")
            .and_then(Value::as_i64)
            .is_some_and(|value| value != 0)
        {
            return;
        }
        let Some(document_id) = event
            .payload
            .get("documentId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .map(str::to_string)
        else {
            return;
        };
        let Some(origin) = event
            .payload
            .get("origin")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 2048)
        else {
            return;
        };
        let data = store
            .require_any_epoch()
            .and_then(|epoch| store.browser_fill_data_at(entry_id, epoch));
        let data = match data {
            Ok(data) => data,
            Err(error) => {
                self.bridge.record_event(
                    "fill",
                    "fill-request-rejected",
                    format!("tabId={tab_id} origin={origin} reason={}", error.code),
                );
                // Locked vault or a stale entry id: push a locked badge so the
                // popup re-reads the state instead of waiting for the fill.
                self.push_badge(&event.connection_id, tab_id, origin, true, Vec::new());
                return;
            }
        };
        if data.origin != origin {
            self.bridge.record_event(
                "fill",
                "fill-request-rejected",
                format!("tabId={tab_id} origin={origin} reason=origin-mismatch"),
            );
            return;
        }
        let session_id = Uuid::new_v4().to_string();
        let offer_id = Uuid::new_v4().to_string();
        lock_unpoisoned(&self.fills).insert(
            session_id.clone(),
            FillSession {
                connection_id: event.connection_id.clone(),
                entry_id: data.entry_id.clone(),
                origin: data.origin.clone(),
                offer_id: Some(offer_id.clone()),
                tab_id: Some(tab_id),
                frame_id: Some(0),
                document_id: Some(document_id.clone()),
                expires_at: Instant::now() + FILL_TTL,
            },
        );
        let result = self.bridge.request_connection(
            &event.connection_id,
            "password.offerFillDirect",
            serde_json::json!({
                "sessionId": session_id,
                "entryId": data.entry_id,
                "offerId": offer_id,
                "tabId": tab_id,
                "frameId": 0,
                "documentId": document_id,
                "origin": data.origin,
                "username": data.username,
                "userTemplate": data.user_template,
                "allowInsecureHttp": data.allow_insecure_http,
            }),
            REQUEST_TIMEOUT,
        );
        self.bridge.record_event(
            "fill",
            "offer-fill-direct",
            format!("tabId={tab_id} origin={origin} ok={}", result.is_ok()),
        );
        if result.is_err() {
            lock_unpoisoned(&self.fills).remove(&session_id);
        }
    }

    /// The popup's account menu asks to copy one entry field into the system
    /// clipboard. `copy_field_at` validates the entry id format and
    /// existence, and reuses the store's clipboard lease, so the copy keeps
    /// the same auto-clear and window-close semantics as the password
    /// window's copy commands. Failures only land in the diagnostic log and
    /// never contain secret material.
    fn handle_copy_secret(&self, store: &PasswordStore, event: &BrowserSecretEvent) {
        let Some(entry_id) = event
            .payload
            .get("entryId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
        else {
            self.bridge
                .record_event("popup", "copy-secret-failed", "reason=invalid-entry-id");
            return;
        };
        let password = match event.payload.get("field").and_then(Value::as_str) {
            Some("username") => false,
            Some("password") => true,
            _ => {
                self.bridge
                    .record_event("popup", "copy-secret-failed", "reason=invalid-field");
                return;
            }
        };
        let result = store
            .require_any_epoch()
            .and_then(|epoch| store.copy_field_at(entry_id, password, epoch));
        if let Err(error) = result {
            self.bridge.record_event(
                "popup",
                "copy-secret-failed",
                format!(
                    "field={} reason={}",
                    if password { "password" } else { "username" },
                    error.code
                ),
            );
        }
    }

    fn handle_copy_mfa_code(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let worker_app = app.clone();
        let event = event.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            worker_app
                .state::<PasswordBrowserService>()
                .handle_copy_mfa_code_worker(&worker_app, &event);
        });
    }

    fn handle_copy_mfa_code_worker(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(request_id) = event
            .payload
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|value| is_safe_protocol_id(value, 160))
            .map(str::to_string)
        else {
            return;
        };
        let result = (|| -> AppResult<(u64, u64)> {
            let entry_id = event
                .payload
                .get("entryId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty() && value.len() <= 128)
                .ok_or_else(|| browser_error("password_entry_invalid", "站点账户标识无效。"))?;
            let tab_id = event
                .payload
                .get("tabId")
                .and_then(Value::as_i64)
                .filter(|value| *value >= 0)
                .ok_or_else(|| browser_error("password_target_invalid", "当前标签页无效。"))?;
            let origin = event
                .payload
                .get("origin")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty() && value.len() <= 2_048)
                .ok_or_else(|| browser_error("password_target_invalid", "当前站点无效。"))?;
            let tracked = lock_unpoisoned(&self.badge_tabs)
                .get(&event.connection_id)
                .and_then(|tabs| tabs.get(&tab_id))
                .is_some_and(|tracked| tracked == origin);
            if !tracked {
                return Err(browser_error(
                    "password_target_mismatch",
                    "当前标签页的站点账户已变化，请重新打开扩展。",
                ));
            }
            let store = app.state::<PasswordStore>();
            let before = store
                .require_any_epoch()
                .and_then(|epoch| store.browser_fill_data_at(entry_id, epoch))?;
            if before.origin != origin {
                return Err(browser_error(
                    "password_origin_mismatch",
                    "此账户不属于当前站点。",
                ));
            }
            let link_id = before
                .mfa_link
                .as_ref()
                .map(|link| link.entry_id.clone())
                .ok_or_else(|| browser_error("password_mfa_unlinked", "此账户未关联 MFA。"))?;

            let code = app
                .state::<MfaStore>()
                .browser_code_at(&link_id, SECOND_FACTOR_MIN_VALIDITY_SECONDS)?;

            // Ask the extension to re-read the live active tab after any TOTP
            // wait. This confirmation contains no MFA id or code and closes
            // the gap before a newly navigated page reports originActive.
            let live_confirmation = self.bridge.request_connection(
                &event.connection_id,
                "password.confirmMfaCopy",
                serde_json::json!({
                    "requestId": request_id.as_str(),
                    "tabId": tab_id,
                    "origin": origin,
                }),
                Duration::from_secs(3),
            );
            if !mfa_copy_confirmation_matches(live_confirmation.as_ref().ok(), &request_id, tab_id)
            {
                return Err(browser_error(
                    "password_target_mismatch",
                    "当前标签页已变化，请重新打开扩展后重试。",
                ));
            }

            // Generation can wait for a fresh period. Recheck the active tab,
            // exact account origin, both vault bindings and manual-lock state
            // before touching the clipboard. The event dispatcher remains
            // free to apply originActive/pageClosed events while we wait.
            let _publish = lock_unpoisoned(&self.second_factor_publish);
            let still_tracked = lock_unpoisoned(&self.badge_tabs)
                .get(&event.connection_id)
                .and_then(|tabs| tabs.get(&tab_id))
                .is_some_and(|tracked| tracked == origin);
            let after = store
                .require_any_epoch()
                .and_then(|epoch| store.browser_fill_data_at(entry_id, epoch))?;
            if !still_tracked
                || after.origin != origin
                || after
                    .mfa_link
                    .as_ref()
                    .is_none_or(|link| link.entry_id != link_id)
            {
                return Err(browser_error(
                    "password_target_mismatch",
                    "账户或标签页已变化，请重试。",
                ));
            }
            if !app
                .state::<MfaStore>()
                .browser_code_is_current(&link_id, &code)?
            {
                return Err(browser_error(
                    "password_mfa_changed",
                    "关联的 MFA 账户已变化，请重试。",
                ));
            }
            let expires_in_seconds = app
                .state::<MfaStore>()
                .write_browser_code_to_clipboard_persistent(&code)?;
            Ok((code.valid_until.saturating_mul(1_000), expires_in_seconds))
        })();

        let payload = match result {
            Ok((expires_at, expires_in_seconds)) => {
                mfa_copy_success_payload(&request_id, expires_at, expires_in_seconds)
            }
            Err(error) => serde_json::json!({
                "requestId": request_id,
                "success": false,
                "error": { "code": error.code, "message": error.message },
            }),
        };
        let _ = self.bridge.request_connection(
            &event.connection_id,
            "password.copyMfaResult",
            payload,
            REQUEST_TIMEOUT,
        );
    }

    /// The popup's account menu asks to delete one vault entry. On success
    /// the password window is notified and badges are recomputed, mirroring
    /// the save-decision flow.
    fn handle_delete_entry(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let request_id = event
            .payload
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|value| is_safe_protocol_id(value, 160))
            .map(str::to_string);
        let store = app.state::<PasswordStore>();
        let deleted = self.delete_entry_from_event(&store, event);
        if let Some(entry_id) = deleted.as_ref() {
            let _ = app.emit_to(
                "passwords",
                "password_entries_changed",
                serde_json::json!({ "entryId": entry_id, "action": "delete" }),
            );
            self.refresh_badges(&store);
            let flows = lock_unpoisoned(&self.second_factors)
                .iter()
                .filter(|(_, session)| session.entry_id == entry_id.as_str())
                .map(|(flow_id, _)| flow_id.clone())
                .collect::<Vec<_>>();
            for flow_id in flows {
                self.cancel_second_factor(&flow_id, "password-entry-deleted");
            }
        }
        if let Some(request_id) = request_id {
            let payload = if deleted.is_some() {
                serde_json::json!({ "requestId": request_id, "success": true })
            } else {
                serde_json::json!({
                    "requestId": request_id,
                    "success": false,
                    "error": {
                        "code": "password_delete_failed",
                        "message": "删除账户失败，请刷新后重试。",
                    },
                })
            };
            let _ = self.bridge.request_connection(
                &event.connection_id,
                "password.deleteResult",
                payload,
                REQUEST_TIMEOUT,
            );
        }
    }

    /// Applies the popup's delete request. Returns the deleted entry id so
    /// the dispatcher can notify the password window and refresh badges.
    fn delete_entry_from_event(
        &self,
        store: &PasswordStore,
        event: &BrowserSecretEvent,
    ) -> Option<String> {
        let Some(entry_id) = event
            .payload
            .get("entryId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
        else {
            self.bridge
                .record_event("popup", "delete-entry-failed", "reason=invalid-entry-id");
            return None;
        };
        match store
            .require_any_epoch()
            .and_then(|epoch| store.delete_entry_at(entry_id, epoch))
        {
            Ok(()) => Some(entry_id.to_string()),
            Err(error) => {
                self.bridge.record_event(
                    "popup",
                    "delete-entry-failed",
                    format!("reason={}", error.code),
                );
                None
            }
        }
    }

    fn handle_origin_active(&self, store: &PasswordStore, event: &BrowserSecretEvent) {
        let Some(tab_id) = event
            .payload
            .get("tabId")
            .and_then(Value::as_i64)
            .filter(|value| *value >= 0)
        else {
            return;
        };
        let origin = event
            .payload
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if origin.is_empty() {
            // The tab has no fillable origin (about: pages, the new-tab page,
            // ...), so only the tracking entry is dropped.
            if let Some(tabs) = lock_unpoisoned(&self.badge_tabs).get_mut(&event.connection_id) {
                tabs.remove(&tab_id);
            }
            return;
        }
        if origin.len() > 2048 || !(origin.starts_with("https://") || origin.starts_with("http://"))
        {
            return;
        }
        lock_unpoisoned(&self.badge_tabs)
            .entry(event.connection_id.clone())
            .or_default()
            .insert(tab_id, origin.to_string());
        let (locked, accounts) = badge_accounts(store, origin);
        self.bridge.record_event(
            "badge",
            "origin-active",
            format!(
                "tabId={tab_id} origin={origin} locked={locked} accounts={}",
                accounts.len()
            ),
        );
        let result = self.push_badge_result(&event.connection_id, tab_id, origin, locked, accounts);
        self.bridge.record_event(
            "badge",
            "push",
            format!("tabId={tab_id} ok={}", result.is_ok()),
        );
    }

    fn push_badge(
        &self,
        connection_id: &str,
        tab_id: i64,
        origin: &str,
        locked: bool,
        accounts: Vec<PasswordCaptureAccount>,
    ) {
        let _ = self.push_badge_result(connection_id, tab_id, origin, locked, accounts);
    }

    fn push_badge_result(
        &self,
        connection_id: &str,
        tab_id: i64,
        origin: &str,
        locked: bool,
        accounts: Vec<PasswordCaptureAccount>,
    ) -> Result<Value, String> {
        self.bridge.request_connection(
            connection_id,
            "password.updateBadge",
            serde_json::json!({
                "tabId": tab_id,
                "origin": origin,
                "locked": locked,
                "accounts": accounts,
            }),
            BADGE_REQUEST_TIMEOUT,
        )
    }

    /// Recomputes and pushes the badge for every tracked tab. Called after
    /// vault mutations (entry create/update/delete, lock, unlock).
    pub fn refresh_badges(&self, store: &PasswordStore) {
        let tracked = lock_unpoisoned(&self.badge_tabs)
            .iter()
            .flat_map(|(connection_id, tabs)| {
                tabs.iter()
                    .map(|(tab_id, origin)| (connection_id.clone(), *tab_id, origin.clone()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        if tracked.is_empty() {
            return;
        }
        for (connection_id, tab_id, origin) in tracked {
            let (locked, accounts) = badge_accounts(store, &origin);
            self.push_badge(&connection_id, tab_id, &origin, locked, accounts);
        }
    }

    fn handle_capture_candidate(&self, store: &PasswordStore, event: &BrowserSecretEvent) {
        let Some(candidate_id) = event.payload.get("candidateId").and_then(Value::as_str) else {
            return;
        };
        let origin = event
            .payload
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let username = event
            .payload
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let password = event
            .payload
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let Some(tab_id) = event
            .payload
            .get("tabId")
            .and_then(Value::as_i64)
            .filter(|value| *value >= 0)
        else {
            return;
        };
        let Some(frame_id) = event.payload.get("frameId").and_then(Value::as_i64) else {
            return;
        };
        if frame_id < 0 {
            return;
        }
        let frame_origin = event
            .payload
            .get("frameOrigin")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 2_048)
            .map(str::to_string);
        let frame_origin = if frame_id == 0 {
            // Top-frame messages historically omitted frameOrigin; bind them
            // to the already validated top-level origin in that case.
            frame_origin.unwrap_or_else(|| origin.clone())
        } else {
            // A child frame must identify its own origin. Falling back to the
            // top-level origin would make a missing binding indistinguishable
            // from an explicitly trusted iframe.
            let Some(frame_origin) = frame_origin else {
                return;
            };
            frame_origin
        };
        if frame_id == 0 {
            if frame_origin != origin {
                return;
            }
        } else if !frame_origin_allowed(&origin, &frame_origin) {
            // A candidate submitted inside an iframe is only acceptable when
            // the frame reports an origin explicitly delegated by the
            // top-level one; anything else is dropped silently.
            return;
        }
        let Some(document_id) = event
            .payload
            .get("documentId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .map(str::to_string)
        else {
            return;
        };
        let prompt_origin = event
            .payload
            .get("promptOrigin")
            .and_then(Value::as_str)
            // Older extensions did not include promptOrigin. For an iframe,
            // the submitting frame is the only trustworthy prompt surface.
            .unwrap_or(if frame_id > 0 {
                frame_origin.as_str()
            } else {
                origin.as_str()
            })
            .to_string();
        let prompt_matches = prompt_origin == origin
            || (frame_id > 0
                && prompt_origin == frame_origin
                && frame_origin_allowed(&origin, &prompt_origin));
        if !prompt_matches {
            return;
        }
        let allow_insecure_http = origin.starts_with("http://");
        let decision = store.require_any_epoch().and_then(|epoch| {
            store.capture_decision_at(
                PasswordCaptureCandidate {
                    origin: origin.clone(),
                    username: SensitiveText::new(username.clone()),
                    password: SensitiveText::new(password.clone()),
                    allow_insecure_http,
                },
                epoch,
            )
        });
        let (action, entry_id, account_choices, decision_origin, decision_insecure) = match decision
        {
            Ok(decision) => match decision.action {
                PasswordCaptureAction::Create => (
                    "new",
                    decision.entry_id,
                    decision.account_choices,
                    decision.origin,
                    decision.insecure_http,
                ),
                PasswordCaptureAction::Update => (
                    "update",
                    decision.entry_id,
                    decision.account_choices,
                    decision.origin,
                    decision.insecure_http,
                ),
                PasswordCaptureAction::SelectAccount => (
                    "select",
                    None,
                    decision.account_choices,
                    decision.origin,
                    decision.insecure_http,
                ),
                PasswordCaptureAction::UsernameRequired => (
                    "username-required",
                    None,
                    decision.account_choices,
                    decision.origin,
                    decision.insecure_http,
                ),
                PasswordCaptureAction::Disabled | PasswordCaptureAction::NoPrompt => (
                    "same",
                    None,
                    decision.account_choices,
                    decision.origin,
                    decision.insecure_http,
                ),
            },
            Err(error) if error.code == "password_vault_locked" => (
                // A manually locked vault is a definite answer, not a sync
                // failure: tell the popup so it can offer unlock instead of
                // pretending the login is already saved.
                "locked",
                None,
                Vec::new(),
                origin.clone(),
                allow_insecure_http,
            ),
            Err(_) => (
                "same",
                None,
                Vec::new(),
                origin.clone(),
                allow_insecure_http,
            ),
        };
        if !matches!(action, "same" | "username-required" | "locked") {
            let mut captures = lock_unpoisoned(&self.captures);
            // A tab can expose only one unresolved save/update prompt. Replace
            // an older candidate from that same tab and connection so secrets
            // cannot accumulate indefinitely while the user keeps navigating.
            captures.retain(|_, capture| {
                capture.connection_id != event.connection_id || capture.tab_id != tab_id
            });
            captures.insert(
                candidate_id.to_string(),
                PendingCapture {
                    connection_id: event.connection_id.clone(),
                    entry_id,
                    account_choices: account_choices.clone(),
                    matched_action: action.to_string(),
                    origin: decision_origin.clone(),
                    username: username.clone(),
                    password: password.clone(),
                    allow_insecure_http: decision_insecure,
                    tab_id,
                    frame_id,
                    document_id,
                    prompt_origin,
                    save_pending: false,
                },
            );
        }
        let _ = self.bridge.request_connection(
            &event.connection_id,
            "password.captureMatch",
            serde_json::json!({
                "candidateId": candidate_id,
                "action": action,
                "origin": decision_origin,
                "accounts": account_choices,
                "username": if username.is_empty() { Value::Null } else { Value::String(username.clone()) },
            }),
            REQUEST_TIMEOUT,
        );
    }

    fn maybe_arm_from_manual_capture(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(candidate_id) = event
            .payload
            .get("candidateId")
            .and_then(Value::as_str)
            .filter(|value| is_safe_protocol_id(value, 160))
        else {
            return;
        };
        let _ = candidate_id;
        let Some(tab_id) = event
            .payload
            .get("tabId")
            .and_then(Value::as_i64)
            .filter(|value| *value >= 0)
        else {
            return;
        };
        let Some(frame_id) = event
            .payload
            .get("frameId")
            .and_then(Value::as_i64)
            .filter(|value| *value >= 0)
        else {
            return;
        };
        let Some(origin) = event
            .payload
            .get("origin")
            .and_then(Value::as_str)
            .and_then(exact_https_origin)
        else {
            return;
        };
        let frame_origin = event
            .payload
            .get("frameOrigin")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 2_048)
            .unwrap_or(if frame_id == 0 { origin.as_str() } else { "" });
        if frame_origin.is_empty()
            || (frame_id == 0 && frame_origin != origin.as_str())
            || (frame_id > 0 && !frame_origin_allowed(&origin, frame_origin))
        {
            return;
        }
        let prompt_origin = event
            .payload
            .get("promptOrigin")
            .and_then(Value::as_str)
            .unwrap_or(if frame_id > 0 {
                frame_origin
            } else {
                origin.as_str()
            });
        if (prompt_origin != origin.as_str()
            && !(frame_id > 0
                && prompt_origin == frame_origin
                && frame_origin_allowed(&origin, prompt_origin)))
            || event
                .payload
                .get("documentId")
                .and_then(Value::as_str)
                .is_none_or(|value| value.is_empty() || value.len() > 256)
        {
            return;
        }
        let username = event
            .payload
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let password = event
            .payload
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if username.is_empty() || password.is_empty() {
            return;
        }
        let store = app.state::<PasswordStore>();
        let decision = store.require_any_epoch().and_then(|epoch| {
            store.capture_decision_at(
                PasswordCaptureCandidate {
                    origin,
                    username: SensitiveText::new(username.to_string()),
                    password: SensitiveText::new(password.to_string()),
                    allow_insecure_http: false,
                },
                epoch,
            )
        });
        let Some(entry_id) = decision.ok().and_then(|decision| {
            (decision.action == PasswordCaptureAction::NoPrompt)
                .then_some(decision.entry_id)
                .flatten()
        }) else {
            return;
        };
        self.arm_second_factor(app, &event.connection_id, &entry_id, tab_id);
    }

    fn handle_save_decision(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let store = app.state::<PasswordStore>();
        if let Some((entry_id, action)) = self.save_decision_from_event(&store, event) {
            let _ = app.emit_to(
                "passwords",
                "password_entries_changed",
                serde_json::json!({ "entryId": entry_id, "action": action }),
            );
            self.refresh_badges(&store);
        }
    }

    /// Applies the popup's save decision. On a successful write the entry id
    /// and action come back so the dispatcher can notify the password window
    /// and refresh badges.
    fn save_decision_from_event(
        &self,
        store: &PasswordStore,
        event: &BrowserSecretEvent,
    ) -> Option<(String, String)> {
        let Some(candidate_id) = event.payload.get("candidateId").and_then(Value::as_str) else {
            return None;
        };
        let action = event
            .payload
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("ignore");

        let mut captures = lock_unpoisoned(&self.captures);
        let Some(candidate) = captures.get_mut(candidate_id) else {
            return None;
        };
        if candidate.connection_id != event.connection_id {
            return None;
        }
        if !capture_decision_matches(candidate, &event.payload) {
            captures.remove(candidate_id);
            return None;
        }
        if action == "ignore" {
            captures.remove(candidate_id);
            return None;
        }

        let selected_entry_id = event
            .payload
            .get("entryId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let valid_action = match (candidate.matched_action.as_str(), action) {
            ("new", "new") => candidate.entry_id.is_none() && !candidate.username.is_empty(),
            ("update", "update") => candidate.entry_id.is_some(),
            ("new", "replace") | ("select", "replace") => {
                selected_entry_id.as_ref().is_some_and(|entry_id| {
                    candidate
                        .account_choices
                        .iter()
                        .any(|choice| &choice.entry_id == entry_id)
                })
            }
            _ => false,
        };
        if !valid_action {
            let payload = save_result_payload(
                candidate_id,
                action,
                false,
                None,
                Some((
                    "PASSWORD_PROTOCOL_INVALID",
                    "保存操作与当前账户匹配结果不一致。",
                )),
            );
            drop(captures);
            let _ = self.bridge.request_connection(
                &event.connection_id,
                "password.saveResult",
                payload,
                REQUEST_TIMEOUT,
            );
            return None;
        }
        if candidate.save_pending {
            let payload = save_result_payload(
                candidate_id,
                action,
                false,
                None,
                Some(("PASSWORD_SAVE_BUSY", "该登录信息正在保存，请稍候。")),
            );
            drop(captures);
            let _ = self.bridge.request_connection(
                &event.connection_id,
                "password.saveResult",
                payload,
                REQUEST_TIMEOUT,
            );
            return None;
        }
        candidate.save_pending = true;
        let pending = captures.remove(candidate_id);
        drop(captures);
        let Some(pending) = pending else { return None };
        let epoch = store.require_any_epoch();
        let result: AppResult<PasswordEntrySummary> = match epoch {
            Err(error) => Err(error),
            Ok(epoch) if action == "update" || action == "replace" => {
                let target_id = if action == "replace" {
                    selected_entry_id.as_deref()
                } else {
                    pending.entry_id.as_deref()
                };
                match target_id {
                    Some(target_id) => match store.list_entries_at(epoch) {
                        Ok(entries) => {
                            match entries.into_iter().find(|entry| entry.id == target_id) {
                                Some(entry) if entry.origin == pending.origin => {
                                    // A replace adopts the candidate username
                                    // together with the password; a candidate
                                    // without a username (password-change
                                    // pages) keeps the stored one.
                                    let username = if pending.username.is_empty() {
                                        entry.username.clone()
                                    } else {
                                        pending.username.clone()
                                    };
                                    store.update_entry_at(
                                        PasswordEntryUpdateInput {
                                            id: entry.id,
                                            site_name: entry.site_name,
                                            login_url: entry.login_url,
                                            username: SensitiveText::new(username),
                                            password: Some(SensitiveText::new(
                                                pending.password.clone(),
                                            )),
                                            notes: entry.notes,
                                            template_id: entry.template_id,
                                            mfa_link: None,
                                            allow_insecure_http: entry.allow_insecure_http,
                                        },
                                        epoch,
                                    )
                                }
                                Some(_) => Err(browser_error(
                                    "PASSWORD_ORIGIN_MISMATCH",
                                    "所选账户不属于当前登录 origin。",
                                )),
                                None => Err(browser_error(
                                    "PASSWORD_ENTRY_NOT_FOUND",
                                    "没有找到要更新的站点账户。",
                                )),
                            }
                        }
                        Err(error) => Err(error),
                    },
                    None => Err(browser_error(
                        "PASSWORD_ENTRY_NOT_FOUND",
                        "没有找到要更新的站点账户。",
                    )),
                }
            }
            Ok(epoch) => {
                let site_name = Url::parse(&pending.origin)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_string))
                    .unwrap_or_else(|| pending.origin.clone());
                store.create_entry_at(
                    PasswordEntryInput {
                        site_name,
                        login_url: format!("{}/", pending.origin.trim_end_matches('/')),
                        username: SensitiveText::new(pending.username.clone()),
                        password: SensitiveText::new(pending.password.clone()),
                        notes: String::new(),
                        template_id: None,
                        mfa_link: None,
                        allow_insecure_http: pending.allow_insecure_http,
                    },
                    epoch,
                )
            }
        };

        match result {
            Ok(entry) => {
                let receipt = self.bridge.request_connection(
                    &event.connection_id,
                    "password.saveResult",
                    save_result_payload(candidate_id, action, true, Some(&entry.id), None),
                    REQUEST_TIMEOUT,
                );
                // A legacy extension does not know password.saveResult.  The
                // write has already completed, so discard the in-memory secret
                // even when that old extension rejects the receipt command.
                let _ = receipt;
                Some((entry.id, action.to_string()))
            }
            Err(error) => {
                let receipt = self.bridge.request_connection(
                    &event.connection_id,
                    "password.saveResult",
                    save_result_payload(
                        candidate_id,
                        action,
                        false,
                        None,
                        Some((&error.code, &error.message)),
                    ),
                    REQUEST_TIMEOUT,
                );
                if receipt.is_ok() {
                    let mut captures = lock_unpoisoned(&self.captures);
                    if !captures.contains_key(candidate_id) {
                        let mut retry = pending;
                        retry.save_pending = false;
                        captures.insert(candidate_id.to_string(), retry);
                    }
                }
                // If the connection disappeared or the old extension rejected
                // the command, dropping `pending` clears the secret promptly.
                None
            }
        }
    }

    fn handle_template_recording_ready(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(session_id) = event.payload.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let mut recordings = lock_unpoisoned(&self.recordings);
        let Some(session) = recordings.get_mut(session_id) else {
            return;
        };
        if session.connection_id != event.connection_id {
            return;
        }
        if !bind_recording_event(session, &event.payload) {
            let failed = recordings
                .remove(session_id)
                .expect("recording session disappeared");
            drop(recordings);
            emit_template_recording_status(
                app,
                template_recording_ticket(
                    session_id,
                    &failed,
                    Some(format!(
                        "{} 返回了不匹配的模板录制页面。",
                        browser_display_name(event.browser)
                    )),
                ),
                TemplateRecordingState::Failed,
            );
            return;
        }
        session.state = TemplateRecordingState::Recording;
        session.expires_at = Instant::now() + TEMPLATE_RECORDING_TTL;
        let ticket = template_recording_ticket(session_id, session, None);
        drop(recordings);
        emit_template_recording_status(app, ticket, TemplateRecordingState::Recording);
    }

    fn handle_template_recording_result(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(session_id) = event.payload.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let mut recordings = lock_unpoisoned(&self.recordings);
        let Some(session) = recordings.get_mut(session_id) else {
            return;
        };
        if session.connection_id != event.connection_id {
            return;
        }
        if !bind_recording_event(session, &event.payload) {
            let failed = recordings
                .remove(session_id)
                .expect("recording session disappeared");
            drop(recordings);
            emit_template_recording_status(
                app,
                template_recording_ticket(
                    session_id,
                    &failed,
                    Some("模板录制结果来自错误的标签页或站点。".to_string()),
                ),
                TemplateRecordingState::Failed,
            );
            return;
        }
        let session = recordings
            .remove(session_id)
            .expect("recording session disappeared");
        drop(recordings);
        if event.payload.get("status").and_then(Value::as_str) == Some("failed") {
            let message = event
                .payload
                .get("error")
                .and_then(Value::as_str)
                .map(|value| value.chars().take(512).collect())
                .unwrap_or_else(|| {
                    format!("{} 未能完成模板录制。", browser_display_name(event.browser))
                });
            emit_template_recording_status(
                app,
                template_recording_ticket(session_id, &session, Some(message)),
                TemplateRecordingState::Failed,
            );
            return;
        }
        let template = event
            .payload
            .get("template")
            .cloned()
            .ok_or_else(|| browser_error("password_template_invalid", "模板录制结果缺少模板定义。"))
            .and_then(|value| {
                serde_json::from_value::<PasswordTemplateDefinition>(value).map_err(|_| {
                    browser_error("password_template_invalid", "模板录制结果格式无效。")
                })
            });
        let result = template.and_then(|template| {
            let store = app.state::<PasswordStore>();
            let epoch = store.require_active_epoch()?;
            store.set_recorded_template_at(&session.entry_id, template, epoch)
        });
        match result {
            Ok(entry) => {
                let _ = app.emit_to(
                    "passwords",
                    "password_entries_changed",
                    serde_json::json!({ "entryId": entry.id, "action": "template" }),
                );
                emit_template_recording_status(
                    app,
                    template_recording_ticket(session_id, &session, None),
                    TemplateRecordingState::Completed,
                );
            }
            Err(error) => emit_template_recording_status(
                app,
                template_recording_ticket(session_id, &session, Some(error.message)),
                TemplateRecordingState::Failed,
            ),
        }
    }

    fn handle_template_recording_cancelled(&self, app: &AppHandle, event: &BrowserSecretEvent) {
        let Some(session_id) = event.payload.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let mut recordings = lock_unpoisoned(&self.recordings);
        let Some(session) = recordings.get_mut(session_id) else {
            return;
        };
        if session.connection_id != event.connection_id {
            return;
        }
        if !bind_recording_event(session, &event.payload) {
            return;
        }
        let session = recordings
            .remove(session_id)
            .expect("recording session disappeared");
        drop(recordings);
        emit_template_recording_status(
            app,
            template_recording_ticket(session_id, &session, None),
            TemplateRecordingState::Cancelled,
        );
    }

    fn prune(&self, app: &AppHandle) {
        let now = Instant::now();
        lock_unpoisoned(&self.fills).retain(|_, session| session.expires_at > now);
        let expired = {
            let mut recordings = lock_unpoisoned(&self.recordings);
            let ids = recordings
                .iter()
                .filter(|(_, session)| session.expires_at <= now)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| recordings.remove(&id).map(|session| (id, session)))
                .collect::<Vec<_>>()
        };
        for (session_id, session) in expired {
            let _ = self.bridge.request_connection(
                &session.connection_id,
                "password.cancelTemplateRecording",
                serde_json::json!({ "sessionId": session_id }),
                Duration::from_secs(2),
            );
            emit_template_recording_status(
                app,
                template_recording_ticket(
                    &session_id,
                    &session,
                    Some("模板录制会话已超时。".to_string()),
                ),
                TemplateRecordingState::Failed,
            );
        }
        let (expired_second_factors, expired_challenges) = self.prune_second_factor_state(now);
        for (flow_id, session) in expired_second_factors {
            let _ = self.bridge.request_connection(
                &session.connection_id,
                "password.cancelSecondFactor",
                serde_json::json!({
                    "flowId": flow_id,
                    "tabId": session.tab_id,
                    "reason": "expired",
                }),
                Duration::from_secs(2),
            );
        }
        for (flow_id, challenge_id, connection_id, tab_id) in expired_challenges {
            self.notify_second_factor_challenge_cancel(
                &connection_id,
                &flow_id,
                &challenge_id,
                tab_id,
                "challenge-expired",
            );
        }
    }

    fn prune_second_factor_state(
        &self,
        now: Instant,
    ) -> (
        Vec<(String, SecondFactorSession)>,
        Vec<(String, String, String, i64)>,
    ) {
        let _publish = lock_unpoisoned(&self.second_factor_publish);
        let mut sessions = lock_unpoisoned(&self.second_factors);
        let expired_ids = sessions
            .iter()
            .filter(|(_, session)| session.expires_at <= now)
            .map(|(flow_id, _)| flow_id.clone())
            .collect::<Vec<_>>();
        let expired_sessions = expired_ids
            .into_iter()
            .filter_map(|flow_id| sessions.remove(&flow_id).map(|session| (flow_id, session)))
            .collect::<Vec<_>>();
        let mut expired_challenges = Vec::new();
        for (flow_id, session) in sessions.iter_mut() {
            let expired = session
                .challenge
                .as_ref()
                .is_some_and(|challenge| challenge.expires_at <= now);
            if expired {
                if let Some(challenge) = session.challenge.take() {
                    expired_challenges.push((
                        flow_id.clone(),
                        challenge.challenge_id,
                        session.connection_id.clone(),
                        session.tab_id,
                    ));
                }
            }
        }
        (expired_sessions, expired_challenges)
    }
}

fn password_status_error_is_unsupported(error: &str) -> bool {
    let normalized = error.to_ascii_lowercase();
    normalized.contains("unsupported") || normalized.contains("does not support")
}

pub fn start_event_dispatcher(app: AppHandle) {
    if EVENT_DISPATCHER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("petaldesk-password-events".to_string())
        .spawn(move || loop {
            let service = app.state::<PasswordBrowserService>();
            if let Some(event) = service.bridge.receive_event(Duration::from_secs(1)) {
                service.handle_event(&app, event);
            }
            service.prune(&app);
        });
}

pub(crate) fn sync_capture_from_store(app: &AppHandle) {
    let store = app.state::<PasswordStore>();
    app.state::<PasswordBrowserService>()
        .sync_capture_from_store(&store);
}

pub(crate) fn refresh_password_badges(app: &AppHandle) {
    let store = app.state::<PasswordStore>();
    app.state::<PasswordBrowserService>().refresh_badges(&store);
}

/// Counts the vault accounts bound to one origin for the extension badge. Any
/// store error (locked vault, closed session, ...) maps to the locked badge so
/// the popup offers unlock instead of an empty account list.
fn badge_accounts(store: &PasswordStore, origin: &str) -> (bool, Vec<PasswordCaptureAccount>) {
    let entries = store
        .require_any_epoch()
        .and_then(|epoch| store.list_entries_at(epoch));
    match entries {
        Ok(entries) => (
            false,
            entries
                .into_iter()
                .filter(|entry| entry.origin == origin)
                .take(MAX_BADGE_ACCOUNTS)
                .map(|entry| PasswordCaptureAccount {
                    entry_id: entry.id,
                    site_name: entry.site_name,
                    username: entry.username,
                    has_mfa: entry.mfa_link.is_some(),
                })
                .collect(),
        ),
        Err(_) => (true, Vec::new()),
    }
}

/// Newest native-host session file for one browser. The host rewrites the
/// heartbeat every couple of seconds and deletes the file on exit, so its
/// freshness describes the stdio layer's health.
#[cfg(windows)]
struct BrowserBridgeSession {
    extension_version: Option<String>,
    last_seen_unix_ms: u128,
}

#[cfg(windows)]
fn latest_bridge_session(browser: BrowserFamily) -> Option<BrowserBridgeSession> {
    let sessions = crate::browser_secret_bridge::bridge_root()
        .ok()?
        .join("sessions");
    let mut latest: Option<BrowserBridgeSession> = None;
    for entry in std::fs::read_dir(sessions).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if value.get("browser").and_then(Value::as_str) != Some(browser.as_str()) {
            continue;
        }
        let Some(last_seen_unix_ms) = value.get("lastSeenUnixMs").and_then(Value::as_u64) else {
            continue;
        };
        let session = BrowserBridgeSession {
            extension_version: value
                .get("extensionVersion")
                .and_then(Value::as_str)
                .map(str::to_string),
            last_seen_unix_ms: u128::from(last_seen_unix_ms),
        };
        if latest
            .as_ref()
            .is_none_or(|current| session.last_seen_unix_ms >= current.last_seen_unix_ms)
        {
            latest = Some(session);
        }
    }
    latest
}

fn ensure_password_window(window: &WebviewWindow) -> AppResult<()> {
    if window.label() == "passwords" || window.label() == "password-manager" {
        Ok(())
    } else {
        Err(browser_error(
            "password_window_required",
            "此操作只能在密码管理器窗口中执行。",
        ))
    }
}

fn passkey_error(code: &str, message: &str) -> Value {
    serde_json::json!({ "code": code, "message": message })
}

fn parse_passkey_create(origin: &str, options: &Value) -> Result<PasskeyCreateRequest, Value> {
    let rp_id = options
        .get("rp")
        .and_then(|rp| rp.get("id"))
        .and_then(Value::as_str)
        .or_else(|| options.get("rpId").and_then(Value::as_str))
        .ok_or_else(|| passkey_error("passkey_invalid_request", "通行密钥请求缺少网站标识。"))?;
    let user = options
        .get("user")
        .ok_or_else(|| passkey_error("passkey_invalid_request", "通行密钥请求缺少账户信息。"))?;
    let user_id = user
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| passkey_error("passkey_invalid_request", "通行密钥请求缺少账户标识。"))?;
    let challenge = options
        .get("challenge")
        .and_then(Value::as_str)
        .ok_or_else(|| passkey_error("passkey_invalid_request", "通行密钥请求缺少挑战。"))?;
    let params = options
        .get("pubKeyCredParams")
        .and_then(Value::as_array)
        .ok_or_else(|| passkey_error("passkey_invalid_request", "通行密钥请求缺少算法列表。"))?;
    let algorithm = params
        .iter()
        .find_map(|param| {
            let alg = param.get("alg").and_then(Value::as_i64)?;
            let kind = param.get("type").and_then(Value::as_str)?;
            (kind == "public-key" && alg == i64::from(ES256_ALG)).then_some(ES256_ALG)
        })
        .ok_or_else(|| {
            passkey_error(
                "passkey_algorithm_unsupported",
                "网站要求的通行密钥算法不受支持。",
            )
        })?;
    let selection = options
        .get("authenticatorSelection")
        .cloned()
        .unwrap_or(Value::Null);
    let resident_key = selection
        .get("requireResidentKey")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            matches!(
                selection.get("residentKey").and_then(Value::as_str),
                Some("required" | "preferred")
            )
        });
    let user_verification = selection
        .get("userVerification")
        .and_then(Value::as_str)
        .unwrap_or("preferred")
        .to_string();
    let exclude_credentials = options
        .get("excludeCredentials")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(PasskeyCreateRequest {
        rp_id: rp_id.to_string(),
        origin: origin.to_string(),
        challenge: challenge.to_string(),
        user: PasskeyUser {
            id: user_id.to_string(),
            name: user
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            display_name: user
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        },
        resident_key,
        user_verification,
        algorithm,
        exclude_credentials,
    })
}

fn parse_passkey_get(
    origin: &str,
    options: &Value,
    passkey_id: Option<&str>,
) -> Result<PasskeyAssertionRequest, Value> {
    let rp_id = options
        .get("rpId")
        .and_then(Value::as_str)
        .ok_or_else(|| passkey_error("passkey_invalid_request", "通行密钥请求缺少网站标识。"))?;
    let challenge = options
        .get("challenge")
        .and_then(Value::as_str)
        .ok_or_else(|| passkey_error("passkey_invalid_request", "通行密钥请求缺少挑战。"))?;
    let allow_credentials = options
        .get("allowCredentials")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let user_verification = options
        .get("userVerification")
        .and_then(Value::as_str)
        .unwrap_or("preferred")
        .to_string();
    Ok(PasskeyAssertionRequest {
        rp_id: rp_id.to_string(),
        origin: origin.to_string(),
        challenge: challenge.to_string(),
        passkey_id: passkey_id.map(str::to_string),
        allow_credentials,
        probe: false,
        user_verification,
    })
}

fn browser_error(code: &str, message: impl Into<String>) -> AppError {
    AppError::new(code, message)
}

fn unix_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn mfa_copy_success_payload(request_id: &str, expires_at: u64, expires_in_seconds: u64) -> Value {
    serde_json::json!({
        "requestId": request_id,
        "success": true,
        "expiresAt": expires_at,
        "expiresInSeconds": expires_in_seconds,
    })
}

struct SecondFactorBinding {
    flow_id: String,
    challenge_id: String,
    tab_id: i64,
    top_origin: String,
    frame_origin: String,
    frame_id: i64,
    document_id: String,
}

fn second_factor_binding(payload: &Value) -> Option<SecondFactorBinding> {
    let flow_id = payload
        .get("flowId")
        .and_then(Value::as_str)
        .filter(|value| is_safe_protocol_id(value, 160))?
        .to_string();
    let challenge_id = payload
        .get("challengeId")
        .and_then(Value::as_str)
        .filter(|value| is_safe_protocol_id(value, 160))?
        .to_string();
    let tab_id = payload
        .get("tabId")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)?;
    let frame_id = payload
        .get("frameId")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)?;
    let top_origin = exact_https_origin(
        payload
            .get("topOrigin")
            .or_else(|| payload.get("origin"))
            .and_then(Value::as_str)?,
    )?;
    let frame_origin = exact_https_origin(
        payload
            .get("frameOrigin")
            .and_then(Value::as_str)
            .unwrap_or(&top_origin),
    )?;
    let document_id = payload
        .get("documentId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256)?
        .to_string();
    Some(SecondFactorBinding {
        flow_id,
        challenge_id,
        tab_id,
        top_origin,
        frame_origin,
        frame_id,
        document_id,
    })
}

fn second_factor_challenge_matches(
    challenge: &SecondFactorChallenge,
    binding: &SecondFactorBinding,
) -> bool {
    challenge.challenge_id == binding.challenge_id
        && challenge.top_origin == binding.top_origin
        && challenge.frame_origin == binding.frame_origin
        && challenge.frame_id == binding.frame_id
        && challenge.document_id == binding.document_id
}

fn second_factor_challenges_match(
    current: &SecondFactorChallenge,
    expected: &SecondFactorChallenge,
) -> bool {
    current.challenge_id == expected.challenge_id
        && current.top_origin == expected.top_origin
        && current.frame_origin == expected.frame_origin
        && current.frame_id == expected.frame_id
        && current.document_id == expected.document_id
        && current.digits == expected.digits
}

/// The confirmation response is part of the copy authorization boundary. A
/// bare `confirmed: true` is not sufficient: accepting a response for a
/// different request or tab could let a delayed popup response authorize a
/// newly navigated tab. The extension echoes both routing fields after it
/// re-reads the live active tab and cached account summary.
fn mfa_copy_confirmation_matches(response: Option<&Value>, request_id: &str, tab_id: i64) -> bool {
    response
        .and_then(|value| value.get("confirmed"))
        .and_then(Value::as_bool)
        == Some(true)
        && response
            .and_then(|value| value.get("requestId"))
            .and_then(Value::as_str)
            == Some(request_id)
        && response
            .and_then(|value| value.get("tabId"))
            .and_then(Value::as_i64)
            == Some(tab_id)
}

fn exact_https_origin(value: &str) -> Option<String> {
    if value.is_empty() || value.len() > 2_048 {
        return None;
    }
    let url = Url::parse(value).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.cannot_be_a_base()
    {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    (value == origin).then_some(origin)
}

fn is_safe_protocol_id(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Returns whether a top-level origin may delegate password handling to a
/// frame origin. The policy is directional and deny-by-default: equal origins
/// work everywhere, while cross-origin frames require an explicit audited
/// pair. Do not replace this with registrable-domain or public-suffix guesses.
fn frame_origin_allowed(top_origin: &str, frame_origin: &str) -> bool {
    top_origin == frame_origin
        || matches!(
            (top_origin, frame_origin),
            ("https://mail.163.com", "https://dl.reg.163.com")
        )
}

/// Frame policy for fill events: the top-level frame (0) keeps the exact
/// binding; any other frame must report its own explicitly delegated origin.
/// A session still bound to the top level adopts the confirming frame; once
/// bound, only that frame matches.
fn fill_frame_origin_allowed(session: &FillSession, payload: &Value) -> bool {
    match payload.get("frameId").and_then(Value::as_i64) {
        Some(0) => session.frame_id == Some(0),
        Some(frame_id) if frame_id > 0 => {
            matches!(session.frame_id, Some(current) if current == 0 || current == frame_id)
                && payload
                    .get("frameOrigin")
                    .and_then(Value::as_str)
                    .is_some_and(|frame_origin| frame_origin_allowed(&session.origin, frame_origin))
        }
        _ => false,
    }
}

fn fill_target_matches(session: &FillSession, payload: &Value) -> bool {
    payload.get("origin").and_then(Value::as_str) == Some(session.origin.as_str())
        && payload.get("tabId").and_then(Value::as_i64) == session.tab_id
        && payload.get("frameId").and_then(Value::as_i64) == session.frame_id
        && fill_frame_origin_allowed(session, payload)
}

fn bind_fill_tab_ready(session: &mut FillSession, payload: &Value) -> bool {
    let tab_id = payload.get("tabId").and_then(Value::as_i64);
    let frame_id = payload.get("frameId").and_then(Value::as_i64);
    let document_id = payload
        .get("documentId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256);
    if payload.get("origin").and_then(Value::as_str) != Some(session.origin.as_str())
        || tab_id.is_none_or(|value| value < 0)
        || frame_id != Some(0)
        || document_id.is_none()
        || session
            .tab_id
            .is_some_and(|expected| Some(expected) != tab_id)
        || session
            .frame_id
            .is_some_and(|expected| Some(expected) != frame_id)
    {
        return false;
    }
    session.tab_id = tab_id;
    session.frame_id = frame_id;
    session.document_id = document_id.map(str::to_string);
    true
}

fn fill_confirmation_matches(session: &FillSession, payload: &Value) -> bool {
    let Some(frame_id) = payload.get("frameId").and_then(Value::as_i64) else {
        return false;
    };
    let Some(document_id) = payload
        .get("documentId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256)
    else {
        return false;
    };
    let document_matches = if frame_id == 0 {
        session.document_id.as_deref() == Some(document_id)
    } else if frame_id > 0 {
        // A trusted iframe has its own browser document id. The session's
        // top-level id remains the navigation binding; frame origin/id checks
        // below ensure the confirmation still belongs to this tab session.
        session.frame_id == Some(0) || session.frame_id == Some(frame_id)
    } else {
        false
    };
    payload.get("origin").and_then(Value::as_str) == Some(session.origin.as_str())
        && payload.get("tabId").and_then(Value::as_i64) == session.tab_id
        && document_matches
        && fill_frame_origin_allowed(session, payload)
}

fn capture_decision_matches(capture: &PendingCapture, payload: &Value) -> bool {
    payload.get("origin").and_then(Value::as_str) == Some(capture.origin.as_str())
        && payload.get("promptOrigin").and_then(Value::as_str)
            == Some(capture.prompt_origin.as_str())
        && payload.get("tabId").and_then(Value::as_i64) == Some(capture.tab_id)
        && payload.get("frameId").and_then(Value::as_i64) == Some(capture.frame_id)
        && payload.get("documentId").and_then(Value::as_str) == Some(capture.document_id.as_str())
}

fn save_result_payload(
    candidate_id: &str,
    action: &str,
    success: bool,
    entry_id: Option<&str>,
    error: Option<(&str, &str)>,
) -> Value {
    let mut payload = serde_json::json!({
        "candidateId": candidate_id,
        "action": action,
        "success": success,
    });
    if let Some(entry_id) = entry_id {
        payload["entryId"] = Value::String(entry_id.to_string());
    }
    if let Some((code, message)) = error {
        payload["error"] = serde_json::json!({ "code": code, "message": message });
    }
    payload
}

fn bind_recording_event(session: &mut TemplateRecordingSession, payload: &Value) -> bool {
    if payload.get("origin").and_then(Value::as_str) != Some(session.origin.as_str()) {
        return false;
    }
    let tab_id = payload.get("tabId").and_then(Value::as_i64);
    if tab_id.is_none_or(|value| value < 0)
        || session
            .tab_id
            .is_some_and(|expected| Some(expected) != tab_id)
    {
        return false;
    }
    let frame_id = payload.get("frameId").and_then(Value::as_i64);
    if frame_id.is_some_and(|value| value != 0)
        || session
            .frame_id
            .is_some_and(|expected| frame_id.is_some() && Some(expected) != frame_id)
    {
        return false;
    }
    let document_id = match payload.get("documentId") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() && value.len() <= 256 => Some(value),
        _ => return false,
    };
    if session.document_id.is_some()
        && session.document_id.as_deref() != document_id.map(String::as_str)
    {
        return false;
    }
    session.tab_id = tab_id;
    if frame_id.is_some() {
        session.frame_id = frame_id;
    }
    if let Some(document_id) = document_id {
        session.document_id = Some(document_id.to_string());
    }
    session.frame_id.is_none_or(|value| value == 0)
}

fn template_recording_ticket(
    session_id: &str,
    session: &TemplateRecordingSession,
    message: Option<String>,
) -> PasswordTemplateRecordingTicket {
    let remaining = session.expires_at.saturating_duration_since(Instant::now());
    PasswordTemplateRecordingTicket {
        session_id: session_id.to_string(),
        entry_id: session.entry_id.clone(),
        origin: session.origin.clone(),
        state: session.state,
        expires_at: unix_time_ms().saturating_add(remaining.as_millis()),
        message,
    }
}

fn emit_template_recording_status(
    app: &AppHandle,
    mut ticket: PasswordTemplateRecordingTicket,
    state: TemplateRecordingState,
) {
    ticket.state = state;
    let _ = app.emit_to("passwords", "password-template-recording-status", ticket);
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[tauri::command]
pub async fn get_password_browser_status(
    app: AppHandle,
    window: WebviewWindow,
    browser: Option<BrowserFamily>,
) -> AppResult<PasswordBrowserStatus> {
    ensure_password_window(&window)?;
    crate::commands::run_background("读取浏览器扩展状态", move || {
        Ok(app.state::<PasswordBrowserService>().status(browser))
    })
    .await
}

#[tauri::command]
pub async fn start_password_fill(
    app: AppHandle,
    window: WebviewWindow,
    entry_id: String,
    browser: Option<BrowserFamily>,
) -> AppResult<PasswordFillTicket> {
    ensure_password_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<PasswordBrowserService>()
            .start_fill(&app, &entry_id, browser)
    })
    .await
    .map_err(|error| {
        browser_error(
            "password_task_error",
            format!("打开并填充任务异常结束: {error}"),
        )
    })?
}

#[tauri::command]
pub async fn cancel_password_fill(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> AppResult<()> {
    ensure_password_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<PasswordBrowserService>()
            .cancel_fill(&session_id)
    })
    .await
    .map_err(|error| {
        browser_error(
            "password_task_error",
            format!("取消填充任务异常结束: {error}"),
        )
    })?
}

#[tauri::command]
pub async fn start_password_template_recording(
    app: AppHandle,
    window: WebviewWindow,
    entry_id: String,
    browser: Option<BrowserFamily>,
) -> AppResult<PasswordTemplateRecordingTicket> {
    ensure_password_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<PasswordBrowserService>()
            .start_template_recording(&app, &entry_id, browser)
    })
    .await
    .map_err(|error| {
        browser_error(
            "password_task_error",
            format!("开始模板录制任务异常结束: {error}"),
        )
    })?
}

#[tauri::command]
pub async fn cancel_password_template_recording(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> AppResult<()> {
    ensure_password_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<PasswordBrowserService>()
            .cancel_template_recording(&session_id)
    })
    .await
    .map_err(|error| {
        browser_error(
            "password_task_error",
            format!("取消模板录制任务异常结束: {error}"),
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> PasswordBrowserService {
        PasswordBrowserService {
            bridge: BrowserSecretBridge::disabled(),
            fills: Mutex::new(HashMap::new()),
            captures: Mutex::new(HashMap::new()),
            recordings: Mutex::new(HashMap::new()),
            second_factors: Mutex::new(HashMap::new()),
            second_factor_publish: Mutex::new(()),
            synced_capture: Mutex::new(HashMap::new()),
            badge_tabs: Mutex::new(HashMap::new()),
        }
    }

    fn fill_session() -> FillSession {
        FillSession {
            connection_id: "connection-a".to_string(),
            entry_id: "entry-a".to_string(),
            origin: "https://accounts.google.com".to_string(),
            offer_id: Some("offer-a".to_string()),
            tab_id: None,
            frame_id: None,
            document_id: None,
            expires_at: Instant::now() + FILL_TTL,
        }
    }

    fn second_factor_session() -> SecondFactorSession {
        SecondFactorSession {
            connection_id: "connection-a".to_string(),
            entry_id: "password-entry-a".to_string(),
            login_origin: "https://login.example.com".to_string(),
            tab_id: 42,
            challenge: None,
            expires_at: Instant::now() + SECOND_FACTOR_TTL,
        }
    }

    fn second_factor_challenge(expires_at: Instant) -> SecondFactorChallenge {
        SecondFactorChallenge {
            challenge_id: "challenge-a".to_string(),
            top_origin: "https://mfa.example.com".to_string(),
            frame_origin: "https://mfa.example.com".to_string(),
            frame_id: 0,
            document_id: "document-a".to_string(),
            digits: 6,
            requires_origin_confirmation: false,
            generating: false,
            expires_at,
        }
    }

    #[test]
    fn popup_open_target_accepts_only_the_four_exact_allowlisted_values() {
        for (value, expected) in [
            ("main", PopupOpenTarget::Main),
            ("passwords", PopupOpenTarget::Passwords),
            ("mfa", PopupOpenTarget::Mfa),
            ("notes", PopupOpenTarget::Notes),
        ] {
            assert_eq!(
                PopupOpenTarget::from_payload(&serde_json::json!({ "target": value })),
                Some(expected)
            );
        }

        for payload in [
            serde_json::json!({}),
            serde_json::json!({ "target": "password" }),
            serde_json::json!({ "target": "MFA" }),
            serde_json::json!({ "target": "notes", "extra": true }),
            serde_json::json!("main"),
        ] {
            assert_eq!(PopupOpenTarget::from_payload(&payload), None);
        }
    }

    #[test]
    fn second_factor_binding_requires_exact_https_and_all_page_ids() {
        let valid = serde_json::json!({
            "flowId": "flow-a",
            "challengeId": "challenge-a",
            "tabId": 42,
            "topOrigin": "https://mfa.example.com",
            "frameOrigin": "https://mfa.example.com",
            "frameId": 0,
            "documentId": "document-a",
        });
        let parsed = second_factor_binding(&valid).unwrap();
        assert_eq!(parsed.top_origin, "https://mfa.example.com");
        assert_eq!(parsed.document_id, "document-a");

        let mut http = valid.clone();
        http["topOrigin"] = serde_json::json!("http://mfa.example.com");
        let mut path = valid.clone();
        path["topOrigin"] = serde_json::json!("https://mfa.example.com/path");
        let mut missing_document = valid.clone();
        missing_document["documentId"] = Value::Null;
        let mut negative_frame = valid.clone();
        negative_frame["frameId"] = serde_json::json!(-1);
        for invalid in [http, path, missing_document, negative_frame] {
            assert!(second_factor_binding(&invalid).is_none());
        }
    }

    #[test]
    fn mfa_copy_confirmation_requires_the_exact_request_and_tab() {
        let valid = serde_json::json!({
            "confirmed": true,
            "requestId": "copy-request",
            "tabId": 42,
        });
        assert!(mfa_copy_confirmation_matches(
            Some(&valid),
            "copy-request",
            42
        ));

        let mut wrong_request = valid.clone();
        wrong_request["requestId"] = serde_json::json!("other-request");
        let mut wrong_tab = valid.clone();
        wrong_tab["tabId"] = serde_json::json!(43);
        let mut bare_confirmation = valid.clone();
        bare_confirmation
            .as_object_mut()
            .unwrap()
            .remove("requestId");
        for response in [wrong_request, wrong_tab, bare_confirmation] {
            assert!(!mfa_copy_confirmation_matches(
                Some(&response),
                "copy-request",
                42
            ));
        }
        assert!(!mfa_copy_confirmation_matches(None, "copy-request", 42));
    }

    #[test]
    fn mfa_copy_success_reports_lifetime_without_secret_material() {
        let payload = mfa_copy_success_payload("copy-request", 1_755_000_030_000, 27);

        assert_eq!(payload["requestId"], "copy-request");
        assert_eq!(payload["success"], true);
        assert_eq!(payload["expiresAt"], 1_755_000_030_000_u64);
        assert_eq!(payload["expiresInSeconds"], 27);
        assert!(payload.get("code").is_none());
        assert!(payload.get("entryId").is_none());
        assert!(payload.get("mfaEntryId").is_none());
    }

    #[test]
    fn page_close_clears_field_sessions_but_preserves_second_factor_journey() {
        let service = service();
        lock_unpoisoned(&service.second_factors)
            .insert("flow-a".to_string(), second_factor_session());

        service.handle_page_closed(&secret_event(
            "connection-a",
            "pageClosed",
            serde_json::json!({ "tabId": 42, "documentId": "old-document" }),
        ));

        assert!(lock_unpoisoned(&service.second_factors).contains_key("flow-a"));
    }

    #[test]
    fn top_level_page_close_clears_badge_and_child_challenge_but_keeps_journey() {
        let service = service();
        let mut session = second_factor_session();
        session.challenge = Some(SecondFactorChallenge {
            challenge_id: "child-challenge".to_string(),
            top_origin: "https://login.example.com".to_string(),
            frame_origin: "https://login.example.com".to_string(),
            frame_id: 9,
            document_id: "child-document".to_string(),
            digits: 6,
            requires_origin_confirmation: false,
            generating: false,
            expires_at: Instant::now() + SECOND_FACTOR_CHALLENGE_TTL,
        });
        lock_unpoisoned(&service.second_factors).insert("flow-a".to_string(), session);
        lock_unpoisoned(&service.badge_tabs)
            .entry("connection-a".to_string())
            .or_default()
            .insert(42, "https://login.example.com".to_string());

        service.handle_page_closed(&secret_event(
            "connection-a",
            "pageClosed",
            serde_json::json!({
                "tabId": 42,
                "frameId": 0,
                "documentId": "top-document",
            }),
        ));

        let sessions = lock_unpoisoned(&service.second_factors);
        assert!(sessions.contains_key("flow-a"));
        assert!(sessions["flow-a"].challenge.is_none());
        drop(sessions);
        assert!(!lock_unpoisoned(&service.badge_tabs)
            .get("connection-a")
            .is_some_and(|tabs| tabs.contains_key(&42)));
    }

    #[test]
    fn challenge_expiry_clears_only_the_challenge_and_keeps_the_journey() {
        let service = service();
        let now = Instant::now();
        let mut session = second_factor_session();
        session.challenge = Some(second_factor_challenge(now - Duration::from_secs(1)));
        lock_unpoisoned(&service.second_factors).insert("flow-a".to_string(), session);

        let (expired_sessions, expired_challenges) = service.prune_second_factor_state(now);

        assert!(expired_sessions.is_empty());
        assert_eq!(expired_challenges.len(), 1);
        let sessions = lock_unpoisoned(&service.second_factors);
        assert!(sessions.contains_key("flow-a"));
        assert!(sessions["flow-a"].challenge.is_none());
    }

    #[test]
    fn journey_expiry_removes_the_whole_second_factor_session() {
        let service = service();
        let now = Instant::now();
        let mut session = second_factor_session();
        session.expires_at = now - Duration::from_secs(1);
        session.challenge = Some(second_factor_challenge(now - Duration::from_secs(1)));
        lock_unpoisoned(&service.second_factors).insert("flow-a".to_string(), session);

        let (expired_sessions, expired_challenges) = service.prune_second_factor_state(now);

        assert_eq!(expired_sessions.len(), 1);
        assert!(expired_challenges.is_empty());
        assert!(lock_unpoisoned(&service.second_factors).is_empty());
    }

    #[test]
    fn stale_second_factor_document_and_frame_cannot_match_a_challenge() {
        let challenge = SecondFactorChallenge {
            challenge_id: "challenge-a".to_string(),
            top_origin: "https://mfa.example.com".to_string(),
            frame_origin: "https://mfa.example.com".to_string(),
            frame_id: 3,
            document_id: "document-a".to_string(),
            digits: 6,
            requires_origin_confirmation: false,
            generating: false,
            expires_at: Instant::now() + SECOND_FACTOR_CHALLENGE_TTL,
        };
        let mut binding = SecondFactorBinding {
            flow_id: "flow-a".to_string(),
            challenge_id: "challenge-a".to_string(),
            tab_id: 42,
            top_origin: "https://mfa.example.com".to_string(),
            frame_origin: "https://mfa.example.com".to_string(),
            frame_id: 3,
            document_id: "document-a".to_string(),
        };
        assert!(second_factor_challenge_matches(&challenge, &binding));
        binding.document_id = "stale-document".to_string();
        assert!(!second_factor_challenge_matches(&challenge, &binding));
        binding.document_id = "document-a".to_string();
        binding.frame_id = 0;
        assert!(!second_factor_challenge_matches(&challenge, &binding));
    }

    #[test]
    fn password_browser_selection_prefers_chrome_and_honors_explicit_choice() {
        assert_eq!(browser_install_url(BrowserFamily::Firefox), FIREFOX_AMO_URL);
        assert_eq!(
            browser_install_url(BrowserFamily::Chrome),
            CHROMIUM_EXTENSION_URL
        );
        assert_eq!(browser_install_url(BrowserFamily::Edge), EDGE_EXTENSION_URL);

        assert_eq!(
            preferred_password_browser(None, |_| false),
            BrowserFamily::Chrome
        );
        assert_eq!(
            preferred_password_browser(None, |browser| {
                matches!(browser, BrowserFamily::Firefox | BrowserFamily::Edge)
            }),
            BrowserFamily::Firefox
        );
        assert_eq!(
            preferred_password_browser(Some(BrowserFamily::Edge), |_| false),
            BrowserFamily::Edge
        );

        let selected = select_password_connection(None, |browser| match browser {
            BrowserFamily::Chrome => vec!["chrome-a".to_string()],
            BrowserFamily::Firefox => vec!["firefox-a".to_string()],
            BrowserFamily::Edge => vec!["edge-a".to_string()],
        })
        .unwrap();
        assert_eq!(selected, (BrowserFamily::Chrome, "chrome-a".to_string()));

        let selected = select_password_connection(Some(BrowserFamily::Edge), |browser| {
            (browser == BrowserFamily::Edge)
                .then(|| vec!["edge-a".to_string()])
                .unwrap_or_default()
        })
        .unwrap();
        assert_eq!(selected, (BrowserFamily::Edge, "edge-a".to_string()));

        assert_eq!(
            select_password_connection(None, |browser| {
                (browser == BrowserFamily::Chrome)
                    .then(|| vec!["chrome-a".to_string(), "chrome-b".to_string()])
                    .unwrap_or_default()
            }),
            Err(PasswordConnectionSelectionError::Ambiguous(
                BrowserFamily::Chrome
            ))
        );
    }

    #[test]
    fn password_event_filter_accepts_chrome_firefox_and_edge() {
        for browser in PASSWORD_BROWSER_PRIORITY {
            let event = secret_event_for_browser(
                browser,
                "connection-a",
                "captureCandidate",
                Value::Object(Default::default()),
            );
            assert!(supports_password_browser(event.browser));
        }
    }

    #[test]
    fn status_errors_only_mark_explicitly_unsupported_extensions() {
        assert!(password_status_error_is_unsupported(
            "Unsupported password command: password.getStatus"
        ));
        assert!(password_status_error_is_unsupported(
            "firefox browser extension does not support command password.getStatus"
        ));
        assert!(!password_status_error_is_unsupported(
            "password browser request timed out after 2000 ms"
        ));
        assert!(!password_status_error_is_unsupported(
            "password browser connection is busy"
        ));
    }

    #[test]
    fn fill_binding_allows_a_new_document_only_in_the_same_top_level_tab() {
        let mut session = fill_session();
        assert!(bind_fill_tab_ready(
            &mut session,
            &serde_json::json!({
                "origin": "https://accounts.google.com",
                "tabId": 42,
                "frameId": 0,
                "documentId": "document-1",
            }),
        ));
        assert!(fill_confirmation_matches(
            &session,
            &serde_json::json!({
                "origin": session.origin,
                "tabId": 42,
                "frameId": 0,
                "documentId": "document-1",
            }),
        ));
        assert!(bind_fill_tab_ready(
            &mut session,
            &serde_json::json!({
                "origin": "https://accounts.google.com",
                "tabId": 42,
                "frameId": 0,
                "documentId": "document-2",
            }),
        ));
        assert_eq!(session.document_id.as_deref(), Some("document-2"));
        for rejected in [
            serde_json::json!({
                "origin": session.origin,
                "tabId": 43,
                "frameId": 0,
                "documentId": "document-3",
            }),
            serde_json::json!({
                "origin": session.origin,
                "tabId": 42,
                "frameId": 1,
                "documentId": "document-3",
            }),
            serde_json::json!({
                "origin": "https://evil.example",
                "tabId": 42,
                "frameId": 0,
                "documentId": "document-3",
            }),
        ] {
            assert!(!bind_fill_tab_ready(&mut session, &rejected));
        }
    }

    #[test]
    fn two_step_fill_result_keeps_the_bound_session_and_cross_connection_is_ignored() {
        let service = service();
        let mut session = fill_session();
        assert!(bind_fill_tab_ready(
            &mut session,
            &serde_json::json!({
                "origin": "https://accounts.google.com",
                "tabId": 42,
                "frameId": 0,
                "documentId": "document-1",
            }),
        ));
        lock_unpoisoned(&service.fills).insert("session-a".to_string(), session);
        let payload = serde_json::json!({
            "sessionId": "session-a",
            "origin": "https://accounts.google.com",
            "tabId": 42,
            "frameId": 0,
            "needsNextStep": true,
        });
        service.handle_fill_result(&BrowserSecretEvent {
            connection_id: "connection-b".to_string(),
            browser: BrowserFamily::Firefox,
            event: "fillResult".to_string(),
            payload: payload.clone(),
        });
        assert!(lock_unpoisoned(&service.fills).contains_key("session-a"));
        service.handle_fill_result(&BrowserSecretEvent {
            connection_id: "connection-a".to_string(),
            browser: BrowserFamily::Firefox,
            event: "fillResult".to_string(),
            payload,
        });
        let fills = lock_unpoisoned(&service.fills);
        let session = fills.get("session-a").unwrap();
        assert!(session.offer_id.is_none());
        drop(fills);

        service.handle_fill_result(&BrowserSecretEvent {
            connection_id: "connection-a".to_string(),
            browser: BrowserFamily::Firefox,
            event: "fillResult".to_string(),
            payload: serde_json::json!({
                "sessionId": "session-a",
                "origin": "https://accounts.google.com",
                "tabId": 99,
                "frameId": 0,
                "needsNextStep": true,
            }),
        });
        assert!(!lock_unpoisoned(&service.fills).contains_key("session-a"));
    }

    #[test]
    fn template_recording_binding_rejects_cross_tab_frame_and_origin_and_has_a_ttl() {
        let mut session = TemplateRecordingSession {
            connection_id: "connection-a".to_string(),
            entry_id: "entry-a".to_string(),
            origin: "https://example.com".to_string(),
            tab_id: Some(7),
            frame_id: Some(0),
            document_id: None,
            state: TemplateRecordingState::Recording,
            expires_at: Instant::now() + TEMPLATE_RECORDING_TTL,
        };
        assert!(bind_recording_event(
            &mut session,
            &serde_json::json!({
                "origin": "https://example.com",
                "tabId": 7,
                "frameId": 0,
            }),
        ));
        assert!(!bind_recording_event(
            &mut session,
            &serde_json::json!({
                "origin": "https://example.com",
                "tabId": 8,
                "frameId": 0,
            }),
        ));
        assert!(!bind_recording_event(
            &mut session,
            &serde_json::json!({
                "origin": "https://example.com",
                "tabId": 7,
                "frameId": 1,
            }),
        ));
        assert!(!bind_recording_event(
            &mut session,
            &serde_json::json!({
                "origin": "https://other.example.com",
                "tabId": 7,
                "frameId": 0,
            }),
        ));
        session.expires_at = Instant::now() - Duration::from_millis(1);
        assert!(session.expires_at <= Instant::now());
    }

    #[test]
    fn capture_save_decision_is_bound_to_connection_page_and_top_frame() {
        let capture = PendingCapture {
            connection_id: "connection-a".to_string(),
            entry_id: None,
            account_choices: Vec::new(),
            matched_action: "new".to_string(),
            origin: "https://example.com".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            allow_insecure_http: false,
            tab_id: 7,
            frame_id: 0,
            document_id: "document-a".to_string(),
            prompt_origin: "https://example.com".to_string(),
            save_pending: false,
        };
        let matching = serde_json::json!({
            "origin": "https://example.com",
            "promptOrigin": "https://example.com",
            "tabId": 7,
            "frameId": 0,
            "documentId": "document-a",
        });
        assert!(capture_decision_matches(&capture, &matching));
        for (field, value) in [
            ("origin", serde_json::json!("https://other.example.com")),
            (
                "promptOrigin",
                serde_json::json!("https://other.example.com"),
            ),
            ("tabId", serde_json::json!(8)),
            ("frameId", serde_json::json!(1)),
            ("documentId", serde_json::json!("document-b")),
        ] {
            let mut rejected = matching.clone();
            rejected[field] = value;
            assert!(!capture_decision_matches(&capture, &rejected));
        }
    }

    #[test]
    fn document_close_preserves_native_capture_until_the_tab_really_closes() {
        let service = service();
        let capture = |connection_id: &str, document_id: &str, frame_id: i64| PendingCapture {
            connection_id: connection_id.to_string(),
            entry_id: None,
            account_choices: Vec::new(),
            matched_action: "new".to_string(),
            origin: "https://example.com".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            allow_insecure_http: false,
            tab_id: 7,
            frame_id,
            document_id: document_id.to_string(),
            prompt_origin: "https://example.com".to_string(),
            save_pending: false,
        };
        lock_unpoisoned(&service.captures).insert(
            "matching".to_string(),
            capture("connection-a", "document-a", 1),
        );
        lock_unpoisoned(&service.captures).insert(
            "other-document".to_string(),
            capture("connection-a", "document-b", 1),
        );
        lock_unpoisoned(&service.captures).insert(
            "other-connection".to_string(),
            capture("connection-b", "document-a", 1),
        );

        service.handle_page_closed(&BrowserSecretEvent {
            connection_id: "connection-a".to_string(),
            browser: BrowserFamily::Firefox,
            event: "pageClosed".to_string(),
            payload: serde_json::json!({
                "tabId": 7,
                "frameId": 1,
                "documentId": "document-a"
            }),
        });

        let captures = lock_unpoisoned(&service.captures);
        assert!(captures.contains_key("matching"));
        assert!(captures.contains_key("other-document"));
        assert!(captures.contains_key("other-connection"));
        drop(captures);

        service.handle_page_closed(&BrowserSecretEvent {
            connection_id: "connection-a".to_string(),
            browser: BrowserFamily::Firefox,
            event: "pageClosed".to_string(),
            payload: serde_json::json!({
                "tabId": 7,
                "documentId": null,
                "reason": "tab-closed"
            }),
        });
        let captures = lock_unpoisoned(&service.captures);
        assert!(!captures.contains_key("matching"));
        assert!(!captures.contains_key("other-document"));
        assert!(captures.contains_key("other-connection"));
    }

    const TEST_RECOVERY_PASSWORD: &str = "petaldesk-browser-test-recovery";

    /// Answers bridge requests from a background thread while recording them,
    /// so service methods that block on `request_connection` can be tested
    /// without a real extension.
    struct RecordedBridge {
        requests: std::sync::Arc<Mutex<Vec<Value>>>,
        responses: std::sync::Arc<Mutex<HashMap<String, Value>>>,
        stop: std::sync::Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl RecordedBridge {
        fn spawn(bridge: BrowserSecretBridge, receiver: std::sync::mpsc::Receiver<Value>) -> Self {
            let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
            let responses = std::sync::Arc::new(Mutex::new(HashMap::new()));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let thread = {
                let requests = requests.clone();
                let responses = responses.clone();
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match receiver.recv_timeout(Duration::from_millis(20)) {
                            Ok(request) => {
                                let command = request
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                lock_unpoisoned(&requests).push(request.clone());
                                let response = lock_unpoisoned(&responses)
                                    .get(&command)
                                    .cloned()
                                    .unwrap_or_else(|| Value::Object(Default::default()));
                                bridge.test_answer_request(&request, response);
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })
            };
            Self {
                requests,
                responses,
                stop,
                thread: Some(thread),
            }
        }

        fn set_response(&self, command: &str, response: Value) {
            lock_unpoisoned(&self.responses).insert(command.to_string(), response);
        }

        fn requests_for(&self, command: &str) -> Vec<Value> {
            lock_unpoisoned(&self.requests)
                .iter()
                .filter(|request| request.get("command").and_then(Value::as_str) == Some(command))
                .cloned()
                .collect()
        }
    }

    impl Drop for RecordedBridge {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn connected_service(connection_id: &str) -> (PasswordBrowserService, RecordedBridge) {
        let (bridge, receiver) = crate::browser_secret_bridge::test_bridge(connection_id);
        let recorded = RecordedBridge::spawn(bridge.clone(), receiver);
        (
            PasswordBrowserService {
                bridge,
                fills: Mutex::new(HashMap::new()),
                captures: Mutex::new(HashMap::new()),
                recordings: Mutex::new(HashMap::new()),
                second_factors: Mutex::new(HashMap::new()),
                second_factor_publish: Mutex::new(()),
                synced_capture: Mutex::new(HashMap::new()),
                badge_tabs: Mutex::new(HashMap::new()),
            },
            recorded,
        )
    }

    fn test_store() -> (tempfile::TempDir, PasswordStore) {
        let root = tempfile::tempdir().unwrap();
        let store = PasswordStore::load(root.path()).unwrap();
        store.activate();
        let epoch = store.require_active_epoch().unwrap();
        store
            .configure_recovery_password_at(TEST_RECOVERY_PASSWORD, None, epoch)
            .unwrap();
        (root, store)
    }

    #[test]
    fn explicit_password_lock_waits_for_and_serializes_second_factor_publish() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "secret");
        let store = std::sync::Arc::new(store);
        let service = std::sync::Arc::new(service());
        lock_unpoisoned(&service.second_factors)
            .insert("flow-a".to_string(), second_factor_session());

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_service = service.clone();
        let worker = std::thread::spawn(move || {
            let _publish = lock_unpoisoned(&worker_service.second_factor_publish);
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let lock_service = service.clone();
        let lock_store = store.clone();
        let locker = std::thread::spawn(move || {
            done_tx.send(lock_service.lock_password_vault_and_cancel_second_factors(&lock_store))
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_ok());
        assert!(locker.join().unwrap().is_ok());
        assert!(lock_unpoisoned(&service.second_factors).is_empty());
        let epoch = store.require_any_epoch().unwrap();
        let error = match store.browser_fill_data_at(&entry.id, epoch) {
            Ok(_) => panic!("a manually locked password vault must reject browser reads"),
            Err(error) => error,
        };
        assert_eq!(error.code, "password_vault_locked",);
    }

    #[test]
    fn explicit_mfa_lock_waits_for_and_serializes_second_factor_publish() {
        let root = tempfile::tempdir().unwrap();
        let mfa = MfaStore::load(root.path()).unwrap();
        let passwords = PasswordStore::load(root.path()).unwrap();
        mfa.activate();
        crate::recovery::configure_shared_recovery_password(
            &mfa,
            &passwords,
            TEST_RECOVERY_PASSWORD,
            None,
        )
        .unwrap();
        let mfa = std::sync::Arc::new(mfa);
        let service = std::sync::Arc::new(service());
        lock_unpoisoned(&service.second_factors)
            .insert("flow-a".to_string(), second_factor_session());

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_service = service.clone();
        let worker = std::thread::spawn(move || {
            let _publish = lock_unpoisoned(&worker_service.second_factor_publish);
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let lock_service = service.clone();
        let lock_store = mfa.clone();
        let locker = std::thread::spawn(move || {
            done_tx.send(lock_service.lock_mfa_vault_and_cancel_second_factors(&lock_store))
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_ok());
        assert!(locker.join().unwrap().is_ok());
        assert!(lock_unpoisoned(&service.second_factors).is_empty());
        assert_eq!(
            mfa.browser_link_summaries().unwrap_err().code,
            "mfa_vault_locked"
        );
    }

    fn create_entry(
        store: &PasswordStore,
        login_url: &str,
        username: &str,
        password: &str,
    ) -> PasswordEntrySummary {
        let epoch = store.require_active_epoch().unwrap();
        store
            .create_entry_at(
                PasswordEntryInput {
                    site_name: "Example".to_string(),
                    login_url: login_url.to_string(),
                    username: SensitiveText::new(username.to_string()),
                    password: SensitiveText::new(password.to_string()),
                    notes: String::new(),
                    template_id: None,
                    mfa_link: None,
                    allow_insecure_http: false,
                },
                epoch,
            )
            .unwrap()
    }

    fn capture_account(entry: &PasswordEntrySummary) -> PasswordCaptureAccount {
        PasswordCaptureAccount {
            entry_id: entry.id.clone(),
            site_name: entry.site_name.clone(),
            username: entry.username.clone(),
            has_mfa: entry.mfa_link.is_some(),
        }
    }

    fn secret_event(connection_id: &str, event: &str, payload: Value) -> BrowserSecretEvent {
        secret_event_for_browser(BrowserFamily::Firefox, connection_id, event, payload)
    }

    fn secret_event_for_browser(
        browser: BrowserFamily,
        connection_id: &str,
        event: &str,
        payload: Value,
    ) -> BrowserSecretEvent {
        BrowserSecretEvent {
            connection_id: connection_id.to_string(),
            browser,
            event: event.to_string(),
            payload,
        }
    }

    #[test]
    fn challenge_failure_preserves_journey_and_notifies_extension_scope() {
        let (service, recorded) = connected_service("connection-a");
        let mut session = second_factor_session();
        session.challenge = Some(second_factor_challenge(
            Instant::now() + SECOND_FACTOR_CHALLENGE_TTL,
        ));
        lock_unpoisoned(&service.second_factors).insert("flow-a".to_string(), session);

        service.cancel_second_factor_challenge("flow-a", "challenge-a", "mfa-unavailable");

        let sessions = lock_unpoisoned(&service.second_factors);
        assert!(sessions.contains_key("flow-a"));
        assert!(sessions["flow-a"].challenge.is_none());
        drop(sessions);
        let requests = recorded.requests_for("password.cancelSecondFactor");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["payload"]["flowId"], "flow-a");
        assert_eq!(requests[0]["payload"]["challengeId"], "challenge-a");
        assert_eq!(requests[0]["payload"]["preserveJourney"], true);
    }

    fn pending_capture(account_choices: Vec<PasswordCaptureAccount>) -> PendingCapture {
        PendingCapture {
            connection_id: "connection-a".to_string(),
            entry_id: None,
            account_choices,
            matched_action: "new".to_string(),
            origin: "https://example.com".to_string(),
            username: "carol".to_string(),
            password: "three".to_string(),
            allow_insecure_http: false,
            tab_id: 7,
            frame_id: 0,
            document_id: "document-1".to_string(),
            prompt_origin: "https://example.com".to_string(),
            save_pending: false,
        }
    }

    fn save_decision_event(candidate_id: &str, entry_id: Option<&str>) -> BrowserSecretEvent {
        secret_event(
            "connection-a",
            "saveDecision",
            serde_json::json!({
                "candidateId": candidate_id,
                "action": "replace",
                "entryId": entry_id,
                "origin": "https://example.com",
                "promptOrigin": "https://example.com",
                "tabId": 7,
                "frameId": 0,
                "documentId": "document-1",
            }),
        )
    }

    #[test]
    fn origin_active_pushes_badge_with_matching_accounts() {
        let (_root, store) = test_store();
        let first = create_entry(&store, "https://example.com/login", "alice", "one");
        let second = create_entry(&store, "https://example.com/signin", "bob", "two");
        create_entry(&store, "https://other.example.com/login", "carol", "three");
        let (service, recorded) = connected_service("connection-a");

        service.handle_origin_active(
            &store,
            &secret_event(
                "connection-a",
                "originActive",
                serde_json::json!({ "tabId": 7, "origin": "https://example.com" }),
            ),
        );

        let badges = recorded.requests_for("password.updateBadge");
        assert_eq!(badges.len(), 1);
        let payload = &badges[0]["payload"];
        assert_eq!(payload["tabId"], 7);
        assert_eq!(payload["origin"], "https://example.com");
        assert_eq!(payload["locked"], false);
        let accounts = payload["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2);
        let entry_ids = accounts
            .iter()
            .map(|account| account["entryId"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(entry_ids.contains(&first.id.as_str()));
        assert!(entry_ids.contains(&second.id.as_str()));
    }

    #[test]
    fn origin_active_pushes_empty_and_locked_badges() {
        let (_root, store) = test_store();
        create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, recorded) = connected_service("connection-a");

        service.handle_origin_active(
            &store,
            &secret_event(
                "connection-a",
                "originActive",
                serde_json::json!({ "tabId": 8, "origin": "https://other.example.com" }),
            ),
        );
        let badges = recorded.requests_for("password.updateBadge");
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0]["payload"]["locked"], false);
        assert_eq!(
            badges[0]["payload"]["accounts"].as_array().unwrap().len(),
            0
        );

        store.lock_current_session().unwrap();
        service.handle_origin_active(
            &store,
            &secret_event(
                "connection-a",
                "originActive",
                serde_json::json!({ "tabId": 7, "origin": "https://example.com" }),
            ),
        );
        let badges = recorded.requests_for("password.updateBadge");
        assert_eq!(badges.len(), 2);
        assert_eq!(badges[1]["payload"]["locked"], true);
        assert_eq!(
            badges[1]["payload"]["accounts"].as_array().unwrap().len(),
            0
        );

        // An empty origin only drops the tracked tab without a broadcast.
        service.handle_origin_active(
            &store,
            &secret_event(
                "connection-a",
                "originActive",
                serde_json::json!({ "tabId": 7, "origin": "" }),
            ),
        );
        assert_eq!(recorded.requests_for("password.updateBadge").len(), 2);
        assert!(!lock_unpoisoned(&service.badge_tabs)["connection-a"].contains_key(&7));
    }

    #[test]
    fn refresh_badges_pushes_updated_counts_after_entry_changes() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, recorded) = connected_service("connection-a");
        service.handle_origin_active(
            &store,
            &secret_event(
                "connection-a",
                "originActive",
                serde_json::json!({ "tabId": 7, "origin": "https://example.com" }),
            ),
        );
        assert_eq!(recorded.requests_for("password.updateBadge").len(), 1);

        create_entry(&store, "https://example.com/signin", "bob", "two");
        service.refresh_badges(&store);
        let badges = recorded.requests_for("password.updateBadge");
        assert_eq!(badges.len(), 2);
        assert_eq!(
            badges[1]["payload"]["accounts"].as_array().unwrap().len(),
            2
        );

        let epoch = store.require_active_epoch().unwrap();
        store.delete_entry_at(&entry.id, epoch).unwrap();
        service.refresh_badges(&store);
        let badges = recorded.requests_for("password.updateBadge");
        assert_eq!(badges.len(), 3);
        assert_eq!(
            badges[2]["payload"]["accounts"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn fill_request_binds_direct_offer_and_fill_confirm_provides_credentials() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, recorded) = connected_service("connection-a");

        service.handle_fill_request(
            &store,
            &secret_event(
                "connection-a",
                "fillRequest",
                serde_json::json!({
                    "entryId": entry.id,
                    "tabId": 7,
                    "origin": "https://example.com",
                    "documentId": "document-9",
                }),
            ),
        );

        let offers = recorded.requests_for("password.offerFillDirect");
        assert_eq!(offers.len(), 1);
        let payload = &offers[0]["payload"];
        assert_eq!(payload["entryId"], entry.id);
        assert_eq!(payload["tabId"], 7);
        assert_eq!(payload["frameId"], 0);
        assert_eq!(payload["documentId"], "document-9");
        assert_eq!(payload["origin"], "https://example.com");
        assert_eq!(payload["username"], "alice");
        // The offer never carries the password; that waits for fillConfirm.
        assert!(payload.get("password").is_none());
        let session_id = payload["sessionId"].as_str().unwrap().to_string();
        let offer_id = payload["offerId"].as_str().unwrap().to_string();
        {
            let fills = lock_unpoisoned(&service.fills);
            let session = fills.get(&session_id).unwrap();
            assert_eq!(session.entry_id, entry.id);
            assert_eq!(session.tab_id, Some(7));
            assert_eq!(session.frame_id, Some(0));
            assert_eq!(session.document_id.as_deref(), Some("document-9"));
            assert_eq!(session.offer_id.as_deref(), Some(offer_id.as_str()));
        }

        service.handle_fill_confirm(
            &store,
            &secret_event(
                "connection-a",
                "fillConfirm",
                serde_json::json!({
                    "sessionId": session_id,
                    "offerId": offer_id,
                    "origin": "https://example.com",
                    "tabId": 7,
                    "frameId": 0,
                    "documentId": "document-9",
                }),
            ),
        );
        let credentials = recorded.requests_for("password.provideCredentials");
        assert_eq!(credentials.len(), 1);
        assert_eq!(credentials[0]["payload"]["username"], "alice");
        assert_eq!(credentials[0]["payload"]["password"], "one");
        assert_eq!(credentials[0]["payload"]["offerId"], offer_id);
        assert!(!lock_unpoisoned(&service.fills).contains_key(&session_id));
    }

    #[test]
    fn fill_request_rejects_origin_mismatch_and_reports_locked_vault() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, recorded) = connected_service("connection-a");

        service.handle_fill_request(
            &store,
            &secret_event(
                "connection-a",
                "fillRequest",
                serde_json::json!({
                    "entryId": entry.id,
                    "tabId": 7,
                    "origin": "https://evil.example",
                    "documentId": "document-9",
                }),
            ),
        );
        assert!(recorded.requests_for("password.offerFillDirect").is_empty());
        assert!(lock_unpoisoned(&service.fills).is_empty());

        store.lock_current_session().unwrap();
        service.handle_fill_request(
            &store,
            &secret_event(
                "connection-a",
                "fillRequest",
                serde_json::json!({
                    "entryId": entry.id,
                    "tabId": 7,
                    "origin": "https://example.com",
                    "documentId": "document-9",
                }),
            ),
        );
        assert!(recorded.requests_for("password.offerFillDirect").is_empty());
        assert!(lock_unpoisoned(&service.fills).is_empty());
        let badges = recorded.requests_for("password.updateBadge");
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0]["payload"]["locked"], true);
        assert_eq!(badges[0]["payload"]["tabId"], 7);
    }

    #[test]
    fn frame_origin_policy_is_directional_and_deny_by_default() {
        for origin in [
            "https://example.com",
            "https://127.0.0.1:8080",
            "https://mail.163.com",
        ] {
            assert!(frame_origin_allowed(origin, origin));
        }

        assert!(frame_origin_allowed(
            "https://mail.163.com",
            "https://dl.reg.163.com"
        ));
        assert!(!frame_origin_allowed(
            "https://dl.reg.163.com",
            "https://mail.163.com"
        ));

        for (top_origin, frame_origin) in [
            ("https://a.example.com", "https://b.example.com"),
            ("https://example.com", "http://example.com"),
            ("https://example.com", "https://example.com:8443"),
            ("https://victim.github.io", "https://attacker.github.io"),
            ("https://victim.appspot.com", "https://attacker.appspot.com"),
            ("https://victim.pages.dev", "https://attacker.pages.dev"),
        ] {
            assert!(
                !frame_origin_allowed(top_origin, frame_origin),
                "{top_origin} must not delegate to {frame_origin}"
            );
        }
    }

    #[test]
    fn fill_confirm_accepts_explicit_163_iframe_and_binds_the_session_frame() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://mail.163.com/login", "alice", "one");
        let (service, recorded) = connected_service("connection-a");
        recorded.set_response(
            "password.provideCredentials",
            serde_json::json!({ "needsNextStep": true }),
        );

        service.handle_fill_request(
            &store,
            &secret_event(
                "connection-a",
                "fillRequest",
                serde_json::json!({
                    "entryId": entry.id,
                    "tabId": 7,
                    "origin": "https://mail.163.com",
                    "documentId": "document-9",
                }),
            ),
        );
        let offers = recorded.requests_for("password.offerFillDirect");
        assert_eq!(offers.len(), 1);
        let session_id = offers[0]["payload"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        let offer_id = offers[0]["payload"]["offerId"]
            .as_str()
            .unwrap()
            .to_string();

        // The login form lives in a trusted iframe; the confirm reports the
        // real frame together with the frame's own origin.
        service.handle_fill_confirm(
            &store,
            &secret_event(
                "connection-a",
                "fillConfirm",
                serde_json::json!({
                    "sessionId": session_id,
                    "offerId": offer_id,
                    "origin": "https://mail.163.com",
                    "tabId": 7,
                    "frameId": 9,
                    "frameOrigin": "https://dl.reg.163.com",
                    "documentId": "iframe-document-9",
                }),
            ),
        );
        let credentials = recorded.requests_for("password.provideCredentials");
        assert_eq!(credentials.len(), 1);
        let payload = &credentials[0]["payload"];
        assert_eq!(payload["tabId"], 7);
        assert_eq!(payload["frameId"], 9);
        assert_eq!(payload["documentId"], "iframe-document-9");
        assert_eq!(payload["username"], "alice");
        assert_eq!(payload["password"], "one");
        {
            let fills = lock_unpoisoned(&service.fills);
            let session = fills.get(&session_id).unwrap();
            assert_eq!(session.frame_id, Some(9));
        }

        // Subsequent results bind to the confirmed frame; the top-level frame
        // no longer matches this session.
        service.handle_fill_result(&secret_event(
            "connection-a",
            "fillResult",
            serde_json::json!({
                "sessionId": session_id,
                "origin": "https://mail.163.com",
                "tabId": 7,
                "frameId": 9,
                "frameOrigin": "https://dl.reg.163.com",
                "needsNextStep": true,
            }),
        ));
        assert!(lock_unpoisoned(&service.fills).contains_key(&session_id));
        service.handle_fill_result(&secret_event(
            "connection-a",
            "fillResult",
            serde_json::json!({
                "sessionId": session_id,
                "origin": "https://mail.163.com",
                "tabId": 7,
                "frameId": 0,
                "needsNextStep": true,
            }),
        ));
        assert!(!lock_unpoisoned(&service.fills).contains_key(&session_id));
    }

    #[test]
    fn fill_confirm_rejects_cross_site_or_missing_frame_origin() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://mail.163.com/login", "alice", "one");
        let (service, recorded) = connected_service("connection-a");

        for confirm in [
            // A cross-site frame must never receive credentials.
            serde_json::json!({
                "origin": "https://mail.163.com",
                "tabId": 7,
                "frameId": 9,
                "frameOrigin": "https://evil.example",
                "documentId": "document-9",
            }),
            // A non-zero frame without its own origin is rejected too.
            serde_json::json!({
                "origin": "https://mail.163.com",
                "tabId": 7,
                "frameId": 9,
                "documentId": "document-9",
            }),
        ] {
            service.handle_fill_request(
                &store,
                &secret_event(
                    "connection-a",
                    "fillRequest",
                    serde_json::json!({
                        "entryId": entry.id,
                        "tabId": 7,
                        "origin": "https://mail.163.com",
                        "documentId": "document-9",
                    }),
                ),
            );
            let offers = recorded.requests_for("password.offerFillDirect");
            let payload = &offers.last().unwrap()["payload"];
            let mut confirm = confirm.clone();
            confirm["sessionId"] = payload["sessionId"].clone();
            confirm["offerId"] = payload["offerId"].clone();
            let session_id = payload["sessionId"].as_str().unwrap().to_string();

            service.handle_fill_confirm(
                &store,
                &secret_event("connection-a", "fillConfirm", confirm),
            );
            assert!(!lock_unpoisoned(&service.fills).contains_key(&session_id));
        }
        assert!(recorded
            .requests_for("password.provideCredentials")
            .is_empty());
    }

    #[test]
    fn chrome_http_capture_prompts_and_persists_insecure_origin() {
        let (_root, store) = test_store();
        let (service, recorded) = connected_service("connection-a");
        let candidate = secret_event_for_browser(
            BrowserFamily::Chrome,
            "connection-a",
            "captureCandidate",
            serde_json::json!({
                "candidateId": "candidate-http-chrome",
                "origin": "http://intranet.example",
                "promptOrigin": "http://intranet.example",
                "username": "alice",
                "password": "one",
                "tabId": 7,
                "frameId": 0,
                "documentId": "document-http",
            }),
        );
        assert!(supports_password_browser(candidate.browser));

        service.handle_capture_candidate(&store, &candidate);

        let matches = recorded.requests_for("password.captureMatch");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["payload"]["action"], "new");
        {
            let captures = lock_unpoisoned(&service.captures);
            let capture = captures.get("candidate-http-chrome").unwrap();
            assert_eq!(capture.origin, "http://intranet.example");
            assert!(capture.allow_insecure_http);
        }

        let saved = service.save_decision_from_event(
            &store,
            &secret_event_for_browser(
                BrowserFamily::Chrome,
                "connection-a",
                "saveDecision",
                serde_json::json!({
                    "candidateId": "candidate-http-chrome",
                    "action": "new",
                    "origin": "http://intranet.example",
                    "promptOrigin": "http://intranet.example",
                    "tabId": 7,
                    "frameId": 0,
                    "documentId": "document-http",
                }),
            ),
        );
        let Some((entry_id, action)) = saved else {
            panic!("a Chrome HTTP capture must be saved");
        };
        assert_eq!(action, "new");
        let epoch = store.require_active_epoch().unwrap();
        let created = store.browser_fill_data_at(&entry_id, epoch).unwrap();
        assert_eq!(created.origin, "http://intranet.example");
        assert!(created.allow_insecure_http);
        assert_eq!(recorded.requests_for("password.saveResult").len(), 1);
    }

    #[test]
    fn capture_survives_document_navigation_and_saves_with_the_original_binding() {
        let (_root, store) = test_store();
        let (service, recorded) = connected_service("connection-a");
        service.handle_capture_candidate(
            &store,
            &secret_event(
                "connection-a",
                "captureCandidate",
                serde_json::json!({
                    "candidateId": "candidate-navigation",
                    "origin": "https://example.com",
                    "promptOrigin": "https://example.com",
                    "username": "alice",
                    "password": "one",
                    "tabId": 7,
                    "frameId": 0,
                    "documentId": "login-document",
                }),
            ),
        );

        service.handle_page_closed(&secret_event(
            "connection-a",
            "pageClosed",
            serde_json::json!({
                "tabId": 7,
                "frameId": 0,
                "documentId": "login-document",
                "reason": "document-unloaded",
            }),
        ));
        assert!(lock_unpoisoned(&service.captures).contains_key("candidate-navigation"));

        let saved = service.save_decision_from_event(
            &store,
            &secret_event(
                "connection-a",
                "saveDecision",
                serde_json::json!({
                    "candidateId": "candidate-navigation",
                    "action": "new",
                    "origin": "https://example.com",
                    "promptOrigin": "https://example.com",
                    "tabId": 7,
                    "frameId": 0,
                    "documentId": "login-document",
                }),
            ),
        );

        let Some((entry_id, action)) = saved else {
            panic!("a prompt restored after navigation must still save");
        };
        assert_eq!(action, "new");
        let epoch = store.require_active_epoch().unwrap();
        let entry = store.browser_fill_data_at(&entry_id, epoch).unwrap();
        assert_eq!(entry.username, "alice");
        assert_eq!(entry.password, "one");
        assert_eq!(recorded.requests_for("password.saveResult").len(), 1);
    }

    #[test]
    fn a_new_actionable_candidate_replaces_the_older_one_in_the_same_tab() {
        let (_root, store) = test_store();
        let (service, _recorded) = connected_service("connection-a");

        for (candidate_id, document_id, username) in [
            ("candidate-old", "document-old", "alice"),
            ("candidate-new", "document-new", "bob"),
        ] {
            service.handle_capture_candidate(
                &store,
                &secret_event(
                    "connection-a",
                    "captureCandidate",
                    serde_json::json!({
                        "candidateId": candidate_id,
                        "origin": "https://example.com",
                        "promptOrigin": "https://example.com",
                        "username": username,
                        "password": "one",
                        "tabId": 7,
                        "frameId": 0,
                        "documentId": document_id,
                    }),
                ),
            );
        }

        let captures = lock_unpoisoned(&service.captures);
        assert_eq!(captures.len(), 1);
        assert!(!captures.contains_key("candidate-old"));
        assert_eq!(captures["candidate-new"].username, "bob");
    }

    #[test]
    fn capture_candidate_accepts_explicit_163_iframe_and_binds_the_frame() {
        let (_root, store) = test_store();
        let (service, recorded) = connected_service("connection-a");

        service.handle_capture_candidate(
            &store,
            &secret_event(
                "connection-a",
                "captureCandidate",
                serde_json::json!({
                    "candidateId": "candidate-frame",
                    "origin": "https://mail.163.com",
                    "frameOrigin": "https://dl.reg.163.com",
                    "promptOrigin": "https://mail.163.com",
                    "username": "alice",
                    "password": "one",
                    "tabId": 7,
                    "frameId": 9,
                    "documentId": "document-1",
                }),
            ),
        );

        let matches = recorded.requests_for("password.captureMatch");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["payload"]["action"], "new");
        {
            let captures = lock_unpoisoned(&service.captures);
            let capture = captures.get("candidate-frame").unwrap();
            assert_eq!(capture.frame_id, 9);
            // The save decision must come back from the real submit frame.
            let wrong_frame = serde_json::json!({
                "origin": "https://mail.163.com",
                "promptOrigin": "https://mail.163.com",
                "tabId": 7,
                "frameId": 0,
                "documentId": "document-1",
            });
            assert!(!capture_decision_matches(capture, &wrong_frame));
        }

        let saved = service.save_decision_from_event(
            &store,
            &secret_event(
                "connection-a",
                "saveDecision",
                serde_json::json!({
                    "candidateId": "candidate-frame",
                    "action": "new",
                    "origin": "https://mail.163.com",
                    "promptOrigin": "https://mail.163.com",
                    "tabId": 7,
                    "frameId": 9,
                    "documentId": "document-1",
                }),
            ),
        );
        let Some((entry_id, action)) = saved else {
            panic!("trusted iframe save decision must succeed");
        };
        assert_eq!(action, "new");
        let epoch = store.require_active_epoch().unwrap();
        let created = store.browser_fill_data_at(&entry_id, epoch).unwrap();
        assert_eq!(created.origin, "https://mail.163.com");
        assert_eq!(created.username, "alice");
        let results = recorded.requests_for("password.saveResult");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["payload"]["success"], true);
    }

    #[test]
    fn capture_candidate_keeps_legacy_iframe_prompt_origin_compatible() {
        let (_root, store) = test_store();
        let (service, _recorded) = connected_service("connection-a");

        service.handle_capture_candidate(
            &store,
            &secret_event(
                "connection-a",
                "captureCandidate",
                serde_json::json!({
                    "candidateId": "candidate-frame-legacy",
                    "origin": "https://mail.163.com",
                    "frameOrigin": "https://dl.reg.163.com",
                    "username": "alice",
                    "password": "one",
                    "tabId": 7,
                    "frameId": 9,
                    "documentId": "document-legacy",
                }),
            ),
        );

        let captures = lock_unpoisoned(&service.captures);
        let capture = captures.get("candidate-frame-legacy").unwrap();
        assert_eq!(capture.prompt_origin, "https://dl.reg.163.com");
        assert!(capture_decision_matches(
            capture,
            &serde_json::json!({
                "origin": "https://mail.163.com",
                "promptOrigin": "https://dl.reg.163.com",
                "tabId": 7,
                "frameId": 9,
                "documentId": "document-legacy",
            }),
        ));
    }

    #[test]
    fn capture_candidate_drops_cross_site_iframe_submissions() {
        let (_root, store) = test_store();
        let (service, recorded) = connected_service("connection-a");

        for payload in [
            serde_json::json!({
                "candidateId": "candidate-cross-site",
                "origin": "https://mail.163.com",
                "frameOrigin": "https://evil.example",
                "username": "alice",
                "password": "one",
                "tabId": 7,
                "frameId": 9,
                "documentId": "document-1",
            }),
            serde_json::json!({
                "candidateId": "candidate-github-tenant",
                "origin": "https://victim.github.io",
                "frameOrigin": "https://attacker.github.io",
                "username": "alice",
                "password": "one",
                "tabId": 7,
                "frameId": 9,
                "documentId": "document-github",
            }),
            serde_json::json!({
                "candidateId": "candidate-appspot-tenant",
                "origin": "https://victim.appspot.com",
                "frameOrigin": "https://attacker.appspot.com",
                "username": "alice",
                "password": "one",
                "tabId": 7,
                "frameId": 9,
                "documentId": "document-appspot",
            }),
            serde_json::json!({
                "candidateId": "candidate-pages-tenant",
                "origin": "https://victim.pages.dev",
                "frameOrigin": "https://attacker.pages.dev",
                "username": "alice",
                "password": "one",
                "tabId": 7,
                "frameId": 9,
                "documentId": "document-pages",
            }),
            serde_json::json!({
                "candidateId": "candidate-no-frame-origin",
                "origin": "https://mail.163.com",
                "username": "alice",
                "password": "one",
                "tabId": 7,
                "frameId": 9,
                "documentId": "document-1",
            }),
            serde_json::json!({
                "candidateId": "candidate-negative-frame",
                "origin": "https://mail.163.com",
                "frameOrigin": "https://dl.reg.163.com",
                "username": "alice",
                "password": "one",
                "tabId": 7,
                "frameId": -1,
                "documentId": "document-1",
            }),
        ] {
            service.handle_capture_candidate(
                &store,
                &secret_event("connection-a", "captureCandidate", payload),
            );
        }
        assert!(recorded.requests_for("password.captureMatch").is_empty());
        assert!(lock_unpoisoned(&service.captures).is_empty());
    }

    #[test]
    fn save_decision_new_replace_adopts_candidate_credentials() {
        let (_root, store) = test_store();
        let alice = create_entry(&store, "https://example.com/login", "alice", "one");
        let bob = create_entry(&store, "https://example.com/signin", "bob", "two");
        let (service, recorded) = connected_service("connection-a");
        lock_unpoisoned(&service.captures).insert(
            "candidate-1".to_string(),
            pending_capture(vec![capture_account(&alice), capture_account(&bob)]),
        );

        let saved = service
            .save_decision_from_event(&store, &save_decision_event("candidate-1", Some(&bob.id)));
        assert_eq!(saved, Some((bob.id.clone(), "replace".to_string())));

        let results = recorded.requests_for("password.saveResult");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["payload"]["success"], true);
        assert_eq!(results[0]["payload"]["entryId"], bob.id);
        let epoch = store.require_active_epoch().unwrap();
        let updated = store.browser_fill_data_at(&bob.id, epoch).unwrap();
        assert_eq!(updated.username, "carol");
        assert_eq!(updated.password, "three");
        let entries = store.list_entries_at(epoch).unwrap();
        let untouched = entries.iter().find(|entry| entry.id == alice.id).unwrap();
        assert_eq!(untouched.username, "alice");
    }

    #[test]
    fn save_decision_new_replace_requires_a_listed_account() {
        let (_root, store) = test_store();
        let alice = create_entry(&store, "https://example.com/login", "alice", "one");
        let bob = create_entry(&store, "https://example.com/signin", "bob", "two");
        let (service, recorded) = connected_service("connection-a");
        lock_unpoisoned(&service.captures).insert(
            "candidate-2".to_string(),
            pending_capture(vec![capture_account(&alice)]),
        );

        let saved = service
            .save_decision_from_event(&store, &save_decision_event("candidate-2", Some(&bob.id)));
        assert_eq!(saved, None);

        let results = recorded.requests_for("password.saveResult");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["payload"]["success"], false);
        assert_eq!(
            results[0]["payload"]["error"]["code"],
            "PASSWORD_PROTOCOL_INVALID"
        );
        let epoch = store.require_active_epoch().unwrap();
        let unchanged = store.browser_fill_data_at(&bob.id, epoch).unwrap();
        assert_eq!(unchanged.username, "bob");
        assert_eq!(unchanged.password, "two");
    }

    #[test]
    fn capture_candidate_reports_locked_vault() {
        let (_root, store) = test_store();
        {
            let epoch = store.require_active_epoch().unwrap();
            store.set_capture_enabled_at(true, epoch).unwrap();
            store.lock_current_session().unwrap();
        }
        let (service, recorded) = connected_service("connection-a");

        service.handle_capture_candidate(
            &store,
            &secret_event(
                "connection-a",
                "captureCandidate",
                serde_json::json!({
                    "candidateId": "candidate-locked",
                    "origin": "https://example.com",
                    "username": "alice",
                    "password": "one",
                    "tabId": 7,
                    "frameId": 0,
                    "documentId": "document-1",
                }),
            ),
        );

        let matches = recorded.requests_for("password.captureMatch");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["payload"]["action"], "locked");
        assert!(!lock_unpoisoned(&service.captures).contains_key("candidate-locked"));
    }

    #[test]
    fn sync_capture_is_idempotent_until_connection_state_is_cleared() {
        let (_root, store) = test_store();
        {
            let epoch = store.require_active_epoch().unwrap();
            store.set_capture_enabled_at(true, epoch).unwrap();
        }
        let (service, recorded) = connected_service("connection-a");

        service.sync_capture_from_store(&store);
        service.sync_capture_from_store(&store);
        let syncs = recorded.requests_for("password.setCaptureEnabled");
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0]["payload"]["enabled"], true);
        assert_eq!(syncs[0]["payload"]["allowInsecureHttp"], true);
        assert!(syncs[0]["payload"]["insecureOrigins"].is_array());

        service.clear_connection_state_data("connection-a");
        service.sync_capture_from_store(&store);
        let syncs = recorded.requests_for("password.setCaptureEnabled");
        assert_eq!(syncs.len(), 2);
        assert_eq!(syncs[1]["payload"]["enabled"], true);
    }

    #[test]
    fn normal_password_window_close_keeps_browser_capture_enabled() {
        let (_root, store) = test_store();
        store.activate_browser_session();
        let (service, recorded) = connected_service("connection-a");

        service.sync_capture_from_store(&store);
        let closing_epoch = store.deactivate();
        service.finish_password_window_close(&store, closing_epoch);

        let syncs = recorded.requests_for("password.setCaptureEnabled");
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0]["payload"]["enabled"], true);
        assert!(store.require_any_epoch().is_ok());
        assert_eq!(
            store.require_active_epoch().unwrap_err().code,
            "password_session_closed"
        );
    }

    #[test]
    fn sync_capture_preserves_an_explicit_disabled_preference() {
        let (_root, store) = test_store();
        {
            let epoch = store.require_active_epoch().unwrap();
            store.set_capture_enabled_at(false, epoch).unwrap();
        }
        let (service, recorded) = connected_service("connection-a");

        service.sync_capture_from_store(&store);
        let syncs = recorded.requests_for("password.setCaptureEnabled");
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0]["payload"]["enabled"], false);
        assert_eq!(syncs[0]["payload"]["desiredEnabled"], false);
        assert_eq!(syncs[0]["payload"]["available"], true);
    }

    #[test]
    fn locked_vault_suspends_effective_capture_without_rewriting_desired_preference() {
        let (_root, store) = test_store();
        let epoch = store.require_active_epoch().unwrap();
        store.set_capture_enabled_at(false, epoch).unwrap();
        store.lock_current_session().unwrap();
        let (service, recorded) = connected_service("connection-a");

        service.sync_capture_from_store(&store);

        assert_eq!(store.capture_preference(), (true, false));
        let syncs = recorded.requests_for("password.setCaptureEnabled");
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0]["payload"]["enabled"], false);
        assert_eq!(syncs[0]["payload"]["desiredEnabled"], false);
        assert_eq!(syncs[0]["payload"]["available"], false);
    }

    #[test]
    fn browser_preference_event_is_acknowledged_and_only_clears_capture_candidates() {
        let (_root, store) = test_store();
        let (service, recorded) = connected_service("connection-a");
        lock_unpoisoned(&service.captures).insert(
            "candidate-a".to_string(),
            PendingCapture {
                connection_id: "connection-a".to_string(),
                entry_id: None,
                account_choices: Vec::new(),
                matched_action: "new".to_string(),
                origin: "https://example.com".to_string(),
                username: "alice".to_string(),
                password: "secret".to_string(),
                allow_insecure_http: false,
                tab_id: 7,
                frame_id: 0,
                document_id: "document-a".to_string(),
                prompt_origin: "https://example.com".to_string(),
                save_pending: false,
            },
        );
        lock_unpoisoned(&service.fills).insert("fill-a".to_string(), fill_session());
        lock_unpoisoned(&service.recordings).insert(
            "recording-a".to_string(),
            TemplateRecordingSession {
                connection_id: "connection-a".to_string(),
                entry_id: "entry-a".to_string(),
                origin: "https://example.com".to_string(),
                tab_id: Some(7),
                frame_id: Some(0),
                document_id: Some("document-a".to_string()),
                state: TemplateRecordingState::Recording,
                expires_at: Instant::now() + TEMPLATE_RECORDING_TTL,
            },
        );
        lock_unpoisoned(&service.second_factors)
            .insert("flow-a".to_string(), second_factor_session());

        let applied = service.apply_capture_preference_changed(
            &store,
            &secret_event(
                "connection-a",
                "capturePreferenceChanged",
                serde_json::json!({ "requestId": "capture-toggle-a", "enabled": false }),
            ),
        );

        assert_eq!(applied, Some(false));
        assert!(!store.capture_preference().1);
        assert!(lock_unpoisoned(&service.captures).is_empty());
        assert!(lock_unpoisoned(&service.fills).contains_key("fill-a"));
        assert!(lock_unpoisoned(&service.recordings).contains_key("recording-a"));
        assert!(lock_unpoisoned(&service.second_factors).contains_key("flow-a"));

        let results = recorded.requests_for("password.capturePreferenceResult");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["payload"]["requestId"], "capture-toggle-a");
        assert_eq!(results[0]["payload"]["success"], true);
        assert_eq!(results[0]["payload"]["enabled"], false);
        let syncs = recorded.requests_for("password.setCaptureEnabled");
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0]["payload"]["enabled"], false);
        assert_eq!(syncs[0]["payload"]["desiredEnabled"], false);
        assert_eq!(syncs[0]["payload"]["available"], true);
    }

    #[test]
    fn malformed_browser_preference_event_returns_failure_without_changing_preference() {
        let (_root, store) = test_store();
        let (service, recorded) = connected_service("connection-a");

        let applied = service.apply_capture_preference_changed(
            &store,
            &secret_event(
                "connection-a",
                "capturePreferenceChanged",
                serde_json::json!({ "requestId": "capture-toggle-b", "enabled": "false" }),
            ),
        );

        assert_eq!(applied, None);
        assert!(store.capture_preference().1);
        let results = recorded.requests_for("password.capturePreferenceResult");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["payload"]["success"], false);
        assert_eq!(results[0]["payload"]["enabled"], true);
        assert_eq!(
            results[0]["payload"]["error"]["code"],
            "PASSWORD_PROTOCOL_INVALID"
        );
        assert!(recorded
            .requests_for("password.setCaptureEnabled")
            .is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn copy_secret_copies_username_and_password() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, _recorded) = connected_service("connection-a");

        service.handle_copy_secret(
            &store,
            &secret_event(
                "connection-a",
                "copySecret",
                serde_json::json!({ "entryId": entry.id, "field": "username" }),
            ),
        );
        service.handle_copy_secret(
            &store,
            &secret_event(
                "connection-a",
                "copySecret",
                serde_json::json!({ "entryId": entry.id, "field": "password" }),
            ),
        );

        let diag = service.bridge.diag_snapshot(20);
        assert!(diag.iter().all(|entry| entry.event != "copy-secret-failed"));
        // The password copy replaced the username copy on the clipboard.
        assert_eq!(read_clipboard_text().as_deref(), Some("one"));
    }

    #[test]
    fn copy_secret_rejects_bad_field_unknown_entry_and_locked_vault() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, _recorded) = connected_service("connection-a");

        for payload in [
            serde_json::json!({ "entryId": entry.id, "field": "notes" }),
            serde_json::json!({ "entryId": Uuid::new_v4(), "field": "password" }),
            serde_json::json!({ "entryId": "not-a-uuid", "field": "password" }),
        ] {
            service
                .handle_copy_secret(&store, &secret_event("connection-a", "copySecret", payload));
        }
        store.lock_current_session().unwrap();
        service.handle_copy_secret(
            &store,
            &secret_event(
                "connection-a",
                "copySecret",
                serde_json::json!({ "entryId": entry.id, "field": "password" }),
            ),
        );

        let diag = service.bridge.diag_snapshot(20);
        let failures = diag
            .iter()
            .filter(|entry| entry.event == "copy-secret-failed")
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 4);
        // Diagnostics never carry secret material.
        assert!(failures
            .iter()
            .all(|entry| !entry.detail.contains("alice") && !entry.detail.contains("one")));
    }

    #[test]
    fn delete_entry_removes_the_vault_entry() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, _recorded) = connected_service("connection-a");

        let deleted = service.delete_entry_from_event(
            &store,
            &secret_event(
                "connection-a",
                "deleteEntry",
                serde_json::json!({ "entryId": entry.id }),
            ),
        );
        assert_eq!(deleted.as_deref(), Some(entry.id.as_str()));
        let epoch = store.require_active_epoch().unwrap();
        assert!(store.list_entries_at(epoch).unwrap().is_empty());
        let diag = service.bridge.diag_snapshot(20);
        assert!(diag
            .iter()
            .all(|entry| entry.event != "delete-entry-failed"));
    }

    #[test]
    fn delete_entry_rejects_unknown_malformed_and_locked_requests() {
        let (_root, store) = test_store();
        let entry = create_entry(&store, "https://example.com/login", "alice", "one");
        let (service, _recorded) = connected_service("connection-a");

        for payload in [
            serde_json::json!({ "entryId": Uuid::new_v4() }),
            serde_json::json!({ "entryId": "not-a-uuid" }),
        ] {
            let deleted = service.delete_entry_from_event(
                &store,
                &secret_event("connection-a", "deleteEntry", payload),
            );
            assert!(deleted.is_none());
        }
        // The rejected requests did not touch the vault.
        let epoch = store.require_active_epoch().unwrap();
        assert_eq!(store.list_entries_at(epoch).unwrap().len(), 1);

        store.lock_current_session().unwrap();
        let deleted = service.delete_entry_from_event(
            &store,
            &secret_event(
                "connection-a",
                "deleteEntry",
                serde_json::json!({ "entryId": entry.id }),
            ),
        );
        assert!(deleted.is_none());

        let diag = service.bridge.diag_snapshot(20);
        assert_eq!(
            diag.iter()
                .filter(|entry| entry.event == "delete-entry-failed")
                .count(),
            3
        );
    }

    /// Reads CF_UNICODETEXT from the system clipboard for the copy-secret
    /// test. Windows-only like the clipboard implementation itself.
    #[cfg(windows)]
    fn read_clipboard_text() -> Option<String> {
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        };
        use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        const CF_UNICODETEXT: u32 = 13;
        if unsafe { OpenClipboard(std::ptr::null_mut()) } == 0 {
            return None;
        }
        let result = (|| {
            if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
                return None;
            }
            let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
            if handle.is_null() {
                return None;
            }
            let size = unsafe { GlobalSize(handle) } as usize;
            let ptr = unsafe { GlobalLock(handle) } as *const u16;
            if ptr.is_null() || size < 2 {
                return None;
            }
            let units = unsafe { std::slice::from_raw_parts(ptr, size / 2) };
            let end = units
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(units.len());
            let text = String::from_utf16_lossy(&units[..end]);
            unsafe {
                let _ = GlobalUnlock(handle);
            }
            Some(text)
        })();
        unsafe {
            CloseClipboard();
        }
        result
    }

    #[test]
    fn status_reports_layered_state_without_consent_actions() {
        let disconnected = service();
        let (service, recorded) = connected_service("connection-a");
        recorded.set_response(
            "password.getStatus",
            serde_json::json!({
                "authenticationConsent": false,
                "captureEnabled": false,
                "desiredEnabled": true,
                "available": false,
            }),
        );
        let status = service.status(None);
        assert_eq!(status.browser, "firefox");
        assert_eq!(status.capture_permission, "unknown");
        assert_eq!(status.capture_enabled, Some(false));
        assert_eq!(status.capture_desired_enabled, Some(true));
        assert_eq!(status.capture_available, Some(false));
        assert!(status.message.as_deref().unwrap().contains("权限状态异常"));
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["capturePermission"], "unknown");
        assert_eq!(value["captureEnabled"], false);
        assert_eq!(value["captureDesiredEnabled"], true);
        assert_eq!(value["captureAvailable"], false);
        assert_eq!(value["pipeConnected"], true);
        assert_eq!(value["connectionId"], "connection-a");
        assert!(value.get("consentArmed").is_none());
        assert!(value.get("consentActionRequired").is_none());

        recorded.set_response(
            "password.getStatus",
            serde_json::json!({
                "authenticationConsent": true,
                "captureEnabled": true,
                "desiredEnabled": true,
                "available": true,
            }),
        );
        assert_eq!(
            service
                .status(Some(BrowserFamily::Firefox))
                .capture_permission,
            "granted"
        );

        let status = disconnected.status(None);
        assert_eq!(status.browser, "chrome");
        assert_eq!(status.capture_permission, "unavailable");
        assert!(!status.pipe_connected);
    }

    #[test]
    fn parses_passkey_create_options() {
        let options = serde_json::json!({
            "rp": { "id": "example.com", "name": "Example" },
            "user": {
                "id": "dXNlci0x",
                "name": "alice@example.com",
                "displayName": "Alice"
            },
            "challenge": "Y2hhbGxlbmdl",
            "pubKeyCredParams": [{ "type": "public-key", "alg": -7 }],
            "authenticatorSelection": {
                "residentKey": "required",
                "userVerification": "preferred"
            },
            "excludeCredentials": [
                { "type": "public-key", "id": "ZXhpc3Rpbmc" }
            ]
        });
        let request = parse_passkey_create("https://example.com", &options).unwrap();
        assert_eq!(request.rp_id, "example.com");
        assert_eq!(request.user.name, "alice@example.com");
        assert_eq!(request.user.display_name, "Alice");
        assert!(request.resident_key);
        assert_eq!(request.algorithm, ES256_ALG);
        assert_eq!(request.exclude_credentials, vec!["ZXhpc3Rpbmc"]);
    }

    #[test]
    fn rejects_passkey_create_without_es256() {
        let options = serde_json::json!({
            "rp": { "id": "example.com" },
            "user": { "id": "dXNlci0x", "name": "alice", "displayName": "Alice" },
            "challenge": "Y2hhbGxlbmdl",
            "pubKeyCredParams": [{ "type": "public-key", "alg": -257 }]
        });
        let error = parse_passkey_create("https://example.com", &options).unwrap_err();
        assert_eq!(error["code"], "passkey_algorithm_unsupported");
    }

    #[test]
    fn parses_passkey_get_options() {
        let options = serde_json::json!({
            "rpId": "example.com",
            "challenge": "Y2hhbGxlbmdl",
            "allowCredentials": [
                { "type": "public-key", "id": "Y3JlZC0x" }
            ],
            "userVerification": "preferred"
        });
        let request =
            parse_passkey_get("https://example.com", &options, Some("passkey-id")).unwrap();
        assert_eq!(request.rp_id, "example.com");
        assert_eq!(request.passkey_id.as_deref(), Some("passkey-id"));
        assert_eq!(request.allow_credentials, vec!["Y3JlZC0x"]);
    }

    #[test]
    fn passkey_probe_does_not_sign() {
        let (_root, store) = test_store();
        let service = service();
        let epoch = store.require_active_epoch().unwrap();
        store
            .create_passkey_at(
                PasskeyCreateRequest {
                    rp_id: "example.com".to_string(),
                    origin: "https://example.com".to_string(),
                    challenge: "Y2hhbGxlbmdl".to_string(),
                    user: PasskeyUser {
                        id: "dXNlci0x".to_string(),
                        name: "alice@example.com".to_string(),
                        display_name: "Alice".to_string(),
                    },
                    resident_key: true,
                    user_verification: "preferred".to_string(),
                    algorithm: ES256_ALG,
                    exclude_credentials: Vec::new(),
                },
                epoch,
            )
            .unwrap();
        let error = service
            .get_passkey(
                &store,
                epoch,
                "https://example.com",
                &serde_json::json!({
                    "rpId": "example.com",
                    "challenge": "Y2hhbGxlbmdl"
                }),
                None,
                true,
            )
            .unwrap_err();
        assert_eq!(error["code"], "selection-required");
        assert_eq!(error["choices"].as_array().unwrap().len(), 1);
        assert!(store.list_passkeys_at(epoch).unwrap()[0]
            .last_used_at
            .is_none());
    }
}
