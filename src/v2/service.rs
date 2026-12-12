use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::codex_config::{
    self, TOOL_PROVIDER_ID, profile_id_from_provider_id, provider_id_for_profile,
};
use crate::codex_validator::CodexStagedValidator;
use crate::context::{self, InstructionScope};
use crate::domain::{Activation, ApiKey, AutoCompactScope, Profile, ProfileContext, ProfileId};
use crate::durable_fs;
use crate::legacy_usage::{
    ProfileLegacyUsageWindow, normalize_profile_windows, reconstruct_legacy_usage,
};
use crate::models;
use crate::paths::AppPaths;
use crate::process;
use crate::profiles::{ProfileStore, ProfilesDocument};
use crate::responses_probe::{self, ProbeErrorCategory, ProbeOutcome, ProbeUsage};
use crate::route_audit_store::{
    self, RouteAuditErrorCategory, RouteAuditLoad, RouteAuditRecord, RouteAuditResultKind,
    RouteAuditStore, RouteAuditStoreError,
};
use crate::transaction::{
    BackupApiKeyChange as TransactionBackupApiKeyChange, BackupChange as TransactionBackupChange,
    BackupPreview as TransactionBackupPreview, BackupProjection as TransactionBackupProjection,
    BackupSummary as TransactionBackupSummary, ConflictPolicy, TransactionError,
    TransactionManager,
};
use crate::usage::{LegacyUsageWindow, UsagePeriod, UsageScope};
use crate::usage_store::UsageStore;

const ROUTE_AUDIT_MAX_FUTURE_SKEW_MS: u64 = 5 * 60 * 1_000;
const ROUTE_AUDIT_MAX_MODEL_COUNT: u32 = 2_000;
const ROUTE_AUDIT_MAX_DURATION_MS: u64 = 60_000;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDraft {
    pub name: String,
    pub base_url: String,
    /// New values replace the stored secret. An omitted value preserves an existing secret.
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    pub model: String,
    pub review_model: Option<String>,
    /// Results obtained before this connection had a saved profile.
    pub fetched_models: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelLookup {
    pub base_url: String,
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSummary {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub review_model: Option<String>,
    pub has_api_key: bool,
    pub is_active: bool,
    pub apply_state: ProfileApplyState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileApplyState {
    Inactive,
    Applied,
    PendingChanges,
    ExternalDrift,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub profiles: Vec<ProfileSummary>,
    pub can_restore: bool,
    pub official_login_active: bool,
    pub startup_message: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupCenterView {
    pub backups: Vec<BackupSummaryView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSummaryView {
    pub id: String,
    pub created_at_unix_ms: u64,
    pub config_present: bool,
    pub auth_present: bool,
    pub state_present: bool,
    pub catalog_present: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupProjectionView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    pub base_url_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_model: Option<String>,
    pub context_summary: String,
    pub has_api_key: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupChangeView {
    Unchanged,
    Changed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupApiKeyChangeView {
    Unchanged,
    Added,
    Removed,
    Replaced,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManagedChangesView {
    pub provider: BackupChangeView,
    pub base_url: BackupChangeView,
    pub model: BackupChangeView,
    pub review_model: BackupChangeView,
    pub context: BackupChangeView,
    pub api_key: BackupApiKeyChangeView,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileChangesView {
    pub config: bool,
    pub auth: bool,
    pub state: bool,
    pub catalog: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupActiveProfileView {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupPreviewView {
    pub backup: BackupSummaryView,
    pub live_revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<BackupProjectionView>,
    pub target: BackupProjectionView,
    pub managed_changes: BackupManagedChangesView,
    pub file_changes: BackupFileChangesView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_profile: Option<BackupActiveProfileView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelListView {
    pub models: Vec<String>,
    pub cache_label: String,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepValidationStatus {
    Success,
    Failed,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepValidationErrorCategory {
    MissingApiKey,
    InvalidBaseUrl,
    Unauthorized,
    RateLimited,
    UpstreamError,
    RequestTimeout,
    NetworkError,
    ResponseTooLarge,
    InvalidResponse,
    RequestRejected,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepValidationUsageView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepValidationView {
    pub status: DeepValidationStatus,
    pub request_duration_ms: u64,
    pub checked_at_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<DeepValidationErrorCategory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<DeepValidationUsageView>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteAuditResultDraft {
    pub profile_id: String,
    pub result: RouteAuditResultKind,
    pub model_count: Option<u32>,
    pub model_check_duration_ms: Option<u64>,
    pub checked_at_unix_ms: u64,
    pub error_category: Option<RouteAuditErrorCategory>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteAuditStaleReason {
    ProfileChanged,
    Expired,
    ProfileMissing,
    Unverifiable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteAuditStoredResultView {
    pub profile_id: String,
    pub result: RouteAuditResultKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_check_duration_ms: Option<u64>,
    pub checked_at_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<RouteAuditErrorCategory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub stale: bool,
    pub stale_reasons: Vec<RouteAuditStaleReason>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteAuditHistoryView {
    pub stale_after_ms: u64,
    pub results: Vec<RouteAuditStoredResultView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextDraft {
    pub use_defaults: bool,
    pub window_k: String,
    pub compact_percent: u8,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextView {
    pub use_defaults: bool,
    pub window_k: String,
    pub compact_percent: u8,
    pub summary: String,
    pub is_active: bool,
    pub sync_state: String,
    pub catalog_pending: bool,
    pub status: String,
    pub budget: ContextBudgetView,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextBudgetView {
    pub recent_session: String,
    pub instruction_tokens: String,
    pub available_budget: String,
    pub history_ratio: f32,
    pub instruction_ratio: f32,
    pub remaining_ratio: f32,
    pub suggested_window_k: String,
    pub instructions: Vec<InstructionView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionView {
    pub name: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageValue {
    pub input: String,
    pub cached: String,
    pub output: String,
    pub calls: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTrend {
    pub label: String,
    pub input: String,
    pub output: String,
    pub input_ratio: f32,
    pub output_ratio: f32,
    pub usage: UsageValue,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageModel {
    pub model: String,
    pub input: String,
    pub cached: String,
    pub output: String,
    pub calls: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageView {
    pub period: String,
    /// The latest day (or latest hour bucket for today), matching V1's dashboard cards.
    pub current: UsageValue,
    /// V1's relay overview uses the current calendar day's aggregate, independently of the
    /// detailed statistics period currently selected in the UI.
    pub today_summary: String,
    /// The selected period aggregate, shown separately for 7- and 30-day views.
    pub period_total: UsageValue,
    pub trend: Vec<UsageTrend>,
    pub models: Vec<UsageModel>,
    pub has_data: bool,
    pub status: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmationOption {
    pub id: String,
    pub label: String,
    pub intent: ConfirmationIntent,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationIntent {
    Primary,
    Danger,
    Neutral,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Confirmation {
    pub token: String,
    pub title: String,
    pub detail: String,
    pub options: Vec<ConfirmationOption>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ApplyResponse {
    Applied {
        active_profile_id: String,
        warning: Option<String>,
        restart_required: bool,
    },
    RequiresConfirmation {
        confirmation: Confirmation,
    },
    ImportedCurrent {
        profile: ProfileSummary,
        warning: Option<String>,
    },
    Restored {
        active_profile_id: Option<String>,
        warning: Option<String>,
    },
    OfficialLoginRestored {
        warning: Option<String>,
        restart_required: bool,
    },
    ContextSaved {
        context: ContextView,
        warning: Option<String>,
    },
}

#[derive(Debug)]
enum PendingConfirmation {
    OfficialLoginProcess {
        live_revision: String,
        desktop_executable: Option<PathBuf>,
        desktop_only: bool,
    },
    Process {
        activation: Activation,
        desktop_executable: Option<PathBuf>,
        desktop_only: bool,
    },
    RestoreProcess {
        backup_id: crate::transaction::BackupId,
        live_revision: String,
        desktop_executable: Option<PathBuf>,
        desktop_only: bool,
    },
    ContextProcess {
        profile_id: ProfileId,
        settings: crate::codex_config::ContextSettings,
        desktop_executable: Option<PathBuf>,
        desktop_only: bool,
    },
    ContextConflict {
        profile_id: ProfileId,
        settings: crate::codex_config::ContextSettings,
        desktop_executable: Option<PathBuf>,
        desktop_was_closed: bool,
    },
}

pub struct AppService {
    paths: AppPaths,
    legacy_paths: AppPaths,
    /// Serializes IPC operations that read-modify-write the shared V1/V2 state.
    operations: Mutex<()>,
    /// Keep cache writes in request order without holding `operations` during HTTP.
    model_refresh: Mutex<()>,
    pending: Mutex<HashMap<Uuid, PendingConfirmation>>,
}

impl AppService {
    pub fn discover() -> Result<Self, ServiceError> {
        let paths = AppPaths::discover().map_err(ServiceError::paths)?;
        // The Tauri shell holds the shared V1/V2 lifecycle lock after its same-instance plugin
        // initializes. The service itself remains lock-free so it cannot acquire that lock twice.
        durable_fs::ensure_private_dir(&paths.tool_dir).map_err(ServiceError::filesystem)?;
        Ok(Self::with_paths(paths.clone(), paths))
    }

    pub fn with_paths(paths: AppPaths, legacy_paths: AppPaths) -> Self {
        Self {
            paths,
            legacy_paths,
            operations: Mutex::new(()),
            model_refresh: Mutex::new(()),
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn bootstrap(&self) -> Result<Bootstrap, ServiceError> {
        let _operation = self.operation_guard()?;
        self.bootstrap_inner()
    }

    fn bootstrap_inner(&self) -> Result<Bootstrap, ServiceError> {
        durable_fs::ensure_private_dir(&self.paths.tool_dir).map_err(ServiceError::filesystem)?;
        durable_fs::ensure_private_dir(&self.paths.model_cache_dir)
            .map_err(ServiceError::filesystem)?;
        durable_fs::ensure_private_dir(&self.paths.backups_dir)
            .map_err(ServiceError::filesystem)?;
        let recovery = TransactionManager::new(self.paths.clone())
            .recover_if_needed()
            .map_err(ServiceError::transaction)?;
        self.migrate_legacy_profiles_if_needed()?;
        let first_run = !self.paths.profiles.exists();
        let official_login_active = self.official_login_active();
        let mut startup_message = match recovery {
            crate::transaction::RecoveryOutcome::None => None,
            crate::transaction::RecoveryOutcome::RolledBack { .. } => {
                Some("检测到未完成的切换，已恢复原配置".to_owned())
            }
        };
        if first_run {
            match self.import_current_profile() {
                Ok(ApplyResponse::ImportedCurrent { warning, .. }) => {
                    startup_message =
                        Some(warning.unwrap_or_else(|| "已导入当前 Codex 配置".to_owned()));
                }
                Ok(_) => unreachable!("importing the current profile has one response variant"),
                Err(_) => {
                    self.store()
                        .save(&ProfilesDocument::default())
                        .map_err(ServiceError::profiles)?;
                    if !official_login_active {
                        startup_message = Some("未能自动导入当前配置，可手动新建中转站".to_owned());
                    }
                }
            }
        }
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let active_profile_id = self.active_profile_id(&document);
        let (live_profile, baseline_matches, auth_ready) = self.live_apply_context();

        Ok(Bootstrap {
            profiles: document
                .profiles
                .iter()
                .map(|profile| {
                    ProfileSummary::from_profile(
                        profile,
                        active_profile_id,
                        live_profile.as_ref(),
                        baseline_matches,
                        auth_ready,
                    )
                })
                .collect(),
            can_restore: TransactionManager::new(self.paths.clone())
                .has_backup()
                .unwrap_or(false),
            official_login_active,
            startup_message,
        })
    }

    fn official_login_active(&self) -> bool {
        let config = match durable_fs::read_optional(&self.paths.codex_config) {
            Ok(Some(raw)) => match std::str::from_utf8(&raw)
                .ok()
                .and_then(|raw| raw.parse::<toml::Table>().ok())
            {
                Some(config) => config,
                None => return false,
            },
            Ok(None) => toml::Table::new(),
            Err(_) => return false,
        };
        let provider = config.get("model_provider").and_then(toml::Value::as_str);
        let login = config
            .get("forced_login_method")
            .and_then(toml::Value::as_str);
        if !matches!(provider, None | Some("openai"))
            || !matches!(login, None | Some("chatgpt"))
            || [
                "openai_base_url",
                "chatgpt_base_url",
                "chatgpt_auth_base_url",
                "profile",
            ]
            .iter()
            .any(|key| config.contains_key(*key))
            || config
                .get("model_providers")
                .and_then(|providers| providers.get("openai"))
                .is_some()
        {
            return false;
        }
        if login == Some("chatgpt") {
            return true;
        }
        durable_fs::read_optional(&self.paths.codex_auth)
            .ok()
            .is_some_and(|auth| {
                codex_config::inspect_auth_api_key(auth.as_deref()).is_ok_and(|key| key.is_none())
            })
    }

    fn operation_guard(&self) -> Result<MutexGuard<'_, ()>, ServiceError> {
        self.operations.lock().map_err(|_| ServiceError::internal())
    }

    fn relay_auth_ready(&self) -> bool {
        let Some(config) = fs::read_to_string(&self.paths.codex_config)
            .ok()
            .and_then(|raw| raw.parse::<toml::Table>().ok())
        else {
            return false;
        };
        let uses_file = match config.get("cli_auth_credentials_store") {
            None => true,
            Some(toml::Value::String(store)) => store == "file",
            _ => false,
        };
        let allows_api_key = match config.get("forced_login_method") {
            None => true,
            Some(toml::Value::String(method)) => method == "api",
            _ => false,
        };
        if !uses_file || !allows_api_key {
            return false;
        }
        let Some(auth) = fs::read(&self.paths.codex_auth)
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .filter(serde_json::Value::is_object)
        else {
            return false;
        };
        match auth.get("auth_mode") {
            None | Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::String(mode)) => mode == "apikey",
            _ => false,
        }
    }

    pub fn new_profile(&self) -> Result<ProfileSummary, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        let profile = Profile::without_api_key(
            unique_name(&document, "新中转站"),
            "https://relay.example/v1",
            "gpt-5",
            None,
        )
        .map_err(ServiceError::domain)?;
        document
            .insert(profile.clone())
            .map_err(ServiceError::profiles)?;
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;
        Ok(self.profile_summary(&profile, &document))
    }

    pub fn create_profile(&self, mut draft: ProfileDraft) -> Result<ProfileSummary, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        let fetched = draft.fetched_models.take();
        let profile = profile_from_draft(ProfileId::new(), None, draft)?;
        document
            .insert(profile.clone())
            .map_err(ServiceError::profiles)?;
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;
        self.save_draft_models(&profile, fetched);
        Ok(self.profile_summary(&profile, &document))
    }

    fn save_draft_models(&self, profile: &Profile, fetched: Option<Vec<String>>) {
        // A failed cache write must not turn a committed profile save into a failed create.
        if profile.api_key.is_some()
            && let Some(ids) = fetched
            && let Ok(ids) = models::normalize_model_ids(ids)
        {
            let cache = models::ModelCache::new(profile.id, ids);
            let _ = models::save_cache(&self.paths.model_cache_dir, &cache);
        }
    }

    pub fn update_profile(
        &self,
        profile_id: String,
        mut draft: ProfileDraft,
    ) -> Result<ProfileSummary, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        let existing = document
            .get(profile_id)
            .cloned()
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        let fetched = draft.fetched_models.take();
        let profile = profile_from_draft(profile_id, Some(&existing), draft)?;
        let invalidate_model_cache = !same_model_catalog(&existing, &profile);
        *document
            .get_mut(profile_id)
            .expect("profile was just found in this document") = profile.clone();
        document.validate().map_err(ServiceError::profiles)?;
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;
        if invalidate_model_cache {
            let _ = models::remove_cache(&self.paths.model_cache_dir, profile_id);
            self.save_draft_models(&profile, fetched);
        }
        Ok(self.profile_summary(&profile, &document))
    }

    pub fn duplicate_profile(&self, profile_id: String) -> Result<ProfileSummary, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        let source = document
            .get(profile_id)
            .cloned()
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        let mut duplicate = source;
        duplicate.id = ProfileId::new();
        duplicate.name = unique_name(&document, &format!("{} 副本", duplicate.name));
        document
            .insert(duplicate.clone())
            .map_err(ServiceError::profiles)?;
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;
        Ok(self.profile_summary(&duplicate, &document))
    }

    pub fn delete_profile(&self, profile_id: String) -> Result<(), ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        document
            .remove(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;
        let _ = models::remove_cache(&self.paths.model_cache_dir, profile_id);
        Ok(())
    }

    pub fn import_profiles_interactive(&self) -> Result<Bootstrap, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Codex Switch profiles", &["toml"])
            .pick_file()
        else {
            return self.bootstrap_inner();
        };
        let bytes = fs::read(path).map_err(ServiceError::filesystem)?;
        let imported = ProfileStore::deserialize(&bytes).map_err(ServiceError::profiles)?;
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        for mut profile in imported.profiles {
            if document.get(profile.id).is_some() {
                profile.id = ProfileId::new();
            }
            profile.name = unique_name(&document, &profile.name);
            document.insert(profile).map_err(ServiceError::profiles)?;
        }
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;
        self.bootstrap_inner()
    }

    pub fn import_current(&self) -> Result<ProfileSummary, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        match self.import_current_profile()? {
            ApplyResponse::ImportedCurrent { profile, .. } => Ok(profile),
            _ => Err(ServiceError::internal()),
        }
    }

    pub fn export_profiles_interactive(&self, include_keys: bool) -> Result<(), ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Codex Switch profiles", &["toml"])
            .set_file_name("codex-switch-profiles.toml")
            .save_file()
        else {
            return Ok(());
        };
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        if !include_keys {
            for profile in &mut document.profiles {
                profile.api_key = None;
            }
        }
        let bytes = ProfileStore::serialize(&document).map_err(ServiceError::profiles)?;
        durable_fs::atomic_write(&path, &bytes).map_err(ServiceError::filesystem)
    }

    pub fn load_model_cache(&self, profile_id: String) -> Result<ModelListView, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let profile = document
            .get(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        match models::load_cache(&self.paths.model_cache_dir, profile_id) {
            Ok(Some(cache)) => Ok(ModelListView {
                models: models_with_current(&cache.models, &profile.model),
                cache_label: format!(
                    "已缓存 {} 个模型，可从列表选择或手动输入",
                    cache.models.len()
                ),
            }),
            Ok(None) => Ok(ModelListView {
                models: Vec::new(),
                cache_label: "尚未获取模型列表".to_owned(),
            }),
            Err(_) => Ok(ModelListView {
                models: Vec::new(),
                cache_label: "模型缓存不可用，请重新获取".to_owned(),
            }),
        }
    }

    pub fn refresh_models(
        &self,
        profile_id: Option<String>,
        draft: ModelLookup,
    ) -> Result<ModelListView, ServiceError> {
        let profile_id = profile_id.as_deref().map(parse_profile_id).transpose()?;
        let _refresh = profile_id
            .map(|_| self.model_refresh.lock())
            .transpose()
            .map_err(|_| ServiceError::internal())?;
        let existing = if let Some(id) = profile_id {
            let _operation = self.operation_guard()?;
            self.migrate_legacy_profiles_if_needed()?;
            let document = self.store().load().map_err(ServiceError::profiles)?;
            Some(
                document
                    .get(id)
                    .cloned()
                    .ok_or_else(|| ServiceError::not_found(id))?,
            )
        } else {
            None
        };
        let base_url = draft.base_url.trim();
        let saved = existing
            .as_ref()
            .filter(|profile| profile.base_url == base_url);
        let key = resolve_api_key(draft.api_key, draft.clear_api_key, saved)?
            .ok_or_else(|| ServiceError::models(models::ModelError::MissingApiKey))?;
        let ids = models::fetch_model_ids(base_url, &key).map_err(ServiceError::models)?;
        // The profile may have changed during the HTTP request. Never write draft
        // results into a saved connection with a different URL or key.
        if let Some(id) = profile_id {
            let _operation = self.operation_guard()?;
            let current = self.store().load().map_err(ServiceError::profiles)?;
            if current.get(id).is_some_and(|saved| {
                saved.base_url == base_url && saved.api_key.as_ref() == Some(&key)
            }) {
                let cache = models::ModelCache::new(id, ids.clone());
                models::save_cache(&self.paths.model_cache_dir, &cache)
                    .map_err(ServiceError::models)?;
            }
        }
        Ok(ModelListView {
            cache_label: format!("已获取 {} 个模型，切换时同步到 Codex", ids.len()),
            models: ids,
        })
    }

    pub fn deep_validate_profile(
        &self,
        profile_id: String,
    ) -> Result<DeepValidationView, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let profile = document
            .get(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        Ok(DeepValidationView::from(responses_probe::probe(profile)))
    }

    pub fn load_route_audit_results(&self) -> Result<RouteAuditHistoryView, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let store = self.route_audit_store();
        let loaded = store.load().map_err(ServiceError::route_audit)?;
        self.route_audit_history_view(&store, &document, loaded)
    }

    pub fn save_route_audit_results(
        &self,
        results: Vec<RouteAuditResultDraft>,
    ) -> Result<RouteAuditHistoryView, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        validate_route_audit_drafts(&results, current_unix_time_ms())?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let store = self.route_audit_store();
        if matches!(
            store.load().map_err(ServiceError::route_audit)?,
            RouteAuditLoad::FutureSchema
        ) {
            return Err(ServiceError::route_audit_future_schema());
        }
        let revision_key = store
            .ensure_revision_key()
            .map_err(ServiceError::route_audit)?;
        let mut records = Vec::with_capacity(results.len());
        for draft in results {
            let profile_id = parse_profile_id(&draft.profile_id)?;
            let Some(profile) = document.get(profile_id) else {
                continue;
            };
            records.push(RouteAuditRecord {
                profile_id,
                profile_revision: route_audit_store::profile_revision(&revision_key, profile)
                    .map_err(ServiceError::route_audit)?,
                result: draft.result,
                model_count: draft.model_count,
                model_check_duration_ms: draft.model_check_duration_ms,
                checked_at_unix_ms: draft.checked_at_unix_ms,
                error_category: draft.error_category,
            });
        }
        match store.save(records, &revision_key) {
            Err(RouteAuditStoreError::FutureSchema) => {
                return Err(ServiceError::route_audit_future_schema());
            }
            Err(error) => return Err(ServiceError::route_audit(error)),
            Ok(()) => {}
        }
        let loaded = store.load().map_err(ServiceError::route_audit)?;
        self.route_audit_history_view(&store, &document, loaded)
    }

    pub fn clear_route_audit_results(&self) -> Result<(), ServiceError> {
        let _operation = self.operation_guard()?;
        self.route_audit_store()
            .clear()
            .map_err(ServiceError::route_audit)
    }

    pub fn load_backup_center(&self) -> Result<BackupCenterView, ServiceError> {
        let _operation = self.operation_guard()?;
        let backups = TransactionManager::new(self.paths.clone())
            .list_backups()
            .map_err(ServiceError::backup)?
            .into_iter()
            .take(10)
            .map(BackupSummaryView::from)
            .collect();
        Ok(BackupCenterView { backups })
    }

    pub fn load_backup_preview(
        &self,
        backup_id: String,
    ) -> Result<BackupPreviewView, ServiceError> {
        let _operation = self.operation_guard()?;
        let backup_id = parse_backup_id(&backup_id)?;
        let preview = TransactionManager::new(self.paths.clone())
            .preview_backup(backup_id)
            .map_err(ServiceError::backup)?;
        self.backup_preview_view(preview)
    }

    pub fn prepare_restore(&self) -> Result<ApplyResponse, ServiceError> {
        let _operation = self.operation_guard()?;
        let manager = TransactionManager::new(self.paths.clone());
        let backup_id = manager
            .list_backups()
            .map_err(ServiceError::backup)?
            .into_iter()
            .next()
            .map(|backup| backup.id)
            .ok_or_else(ServiceError::no_backup)?;
        let preview = manager
            .preview_backup(backup_id)
            .map_err(ServiceError::backup)?;
        self.prepare_restore_inner(backup_id, preview.live_revision)
    }

    pub fn prepare_backup_restore(
        &self,
        backup_id: String,
        live_revision: String,
    ) -> Result<ApplyResponse, ServiceError> {
        let _operation = self.operation_guard()?;
        let backup_id = parse_backup_id(&backup_id)?;
        self.prepare_restore_inner(backup_id, live_revision)
    }

    fn prepare_restore_inner(
        &self,
        backup_id: crate::transaction::BackupId,
        live_revision: String,
    ) -> Result<ApplyResponse, ServiceError> {
        self.ensure_backup_preview_current(backup_id, &live_revision)?;
        let report = process::detect_codex_processes();
        if report.is_clear() {
            return self.restore_backup(backup_id, &live_revision, false, None);
        }
        let desktop_only = report.has_desktop() && !report.has_command_line();
        let token = self.remember(PendingConfirmation::RestoreProcess {
            backup_id,
            live_revision,
            desktop_executable: report.desktop_executable(),
            desktop_only,
        });
        Ok(ApplyResponse::RequiresConfirmation {
            confirmation: Confirmation {
                token,
                title: "Codex 正在运行".to_owned(),
                detail: if desktop_only {
                    "推荐先退出 Codex Desktop，恢复完成后工具会重新打开它。".to_owned()
                } else {
                    "请先结束 Codex 命令行任务，再恢复配置。".to_owned()
                },
                options: if desktop_only {
                    vec![
                        option(
                            "quit_desktop_and_restore",
                            "退出并恢复",
                            ConfirmationIntent::Primary,
                        ),
                        option("restore_anyway", "仍然恢复", ConfirmationIntent::Danger),
                    ]
                } else {
                    vec![
                        option("recheck_restore", "重新检测", ConfirmationIntent::Primary),
                        option("restore_anyway", "仍然恢复", ConfirmationIntent::Danger),
                    ]
                },
            },
        })
    }

    pub fn check_applied(&self, profile_id: String) -> Result<bool, ServiceError> {
        let _operation = self.operation_guard()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let profile = document
            .get(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        let live = read_live_profile(&self.paths)?;
        Ok(same_connection(profile, &live)
            && live.context == Some(configured_context(profile.context))
            && catalog_matches_context(&self.paths, profile)
            && self.relay_auth_ready())
    }

    pub fn load_context(&self, profile_id: String) -> Result<ContextView, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let profile = document
            .get(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        Ok(self.context_view(
            profile,
            self.active_profile_id(&document) == Some(profile_id),
            &document,
        ))
    }

    pub fn save_context(
        &self,
        profile_id: String,
        draft: ContextDraft,
    ) -> Result<ApplyResponse, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let context = context_from_draft(draft)?;
        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        let active = self.active_profile_id(&document) == Some(profile_id);
        let profile = document
            .get_mut(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        profile.context = Some(context);
        document.validate().map_err(ServiceError::profiles)?;
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;

        if active {
            return self.prepare_context_sync(profile_id, context.into());
        }

        let profile = document
            .get(profile_id)
            .expect("profile was just updated in this document");
        Ok(ApplyResponse::ContextSaved {
            context: self.context_view(profile, false, &document),
            warning: None,
        })
    }

    pub fn refresh_usage(
        &self,
        profile_id: String,
        period: String,
    ) -> Result<UsageView, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        document
            .get(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        let period = usage_period_from_name(&period)?;
        let scope = profile_usage_scope(&self.paths, &document, profile_id)?;
        let store = UsageStore::new(self.paths.usage_database.clone());
        let report = store
            .refresh_scoped(
                &self.paths.codex_sessions,
                &self.paths.codex_archived_sessions,
                period,
                &scope,
            )
            .map_err(ServiceError::usage)?;
        Ok(UsageView::from_report(&report))
    }

    pub fn export_usage(&self, profile_id: String, period: String) -> Result<(), ServiceError> {
        let _operation = self.operation_guard()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let period = usage_period_from_name(&period)?;
        let Some(path) = rfd::FileDialog::new()
            .add_filter("CSV", &["csv"])
            .set_file_name(format!(
                "codex-switch-usage-{}.csv",
                usage_period_name(period)
            ))
            .save_file()
        else {
            return Ok(());
        };
        let document = self.store().load().map_err(ServiceError::profiles)?;
        document
            .get(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        let scope = profile_usage_scope(&self.paths, &document, profile_id)?;
        let store = UsageStore::new(self.paths.usage_database.clone());
        let report = store
            .refresh_scoped(
                &self.paths.codex_sessions,
                &self.paths.codex_archived_sessions,
                period,
                &scope,
            )
            .map_err(ServiceError::usage)?;
        durable_fs::atomic_write(&path, report.model_distribution_csv().as_bytes())
            .map_err(ServiceError::filesystem)
    }

    pub fn prepare_official_login(&self) -> Result<ApplyResponse, ServiceError> {
        let _operation = self.operation_guard()?;
        let revision = TransactionManager::new(self.paths.clone())
            .live_revision()
            .map_err(ServiceError::backup)?;
        self.prepare_official_login_inner(revision)
    }

    fn prepare_official_login_inner(
        &self,
        live_revision: String,
    ) -> Result<ApplyResponse, ServiceError> {
        let report = process::detect_codex_processes();
        if report.is_clear() {
            return self.restore_official_login(&live_revision, false, None);
        }
        let desktop_only = report.has_desktop() && !report.has_command_line();
        let token = self.remember(PendingConfirmation::OfficialLoginProcess {
            live_revision,
            desktop_executable: report.desktop_executable(),
            desktop_only,
        });
        Ok(ApplyResponse::RequiresConfirmation {
            confirmation: Confirmation {
                token,
                title: "切换到官方登录".to_owned(),
                detail: if desktop_only {
                    "Codex Desktop 正在运行。退出后将备份当前配置、恢复官方登录并重新打开 Codex。已保存的中转站和已有官方登录凭据会保留。".to_owned()
                } else {
                    "检测到正在运行的 Codex 任务。请先结束任务，再恢复官方登录；当前配置会自动备份，已保存的中转站会保留。".to_owned()
                },
                options: if desktop_only {
                    vec![
                        option(
                            "quit_desktop_and_restore_official",
                            "重启 Codex 并切换",
                            ConfirmationIntent::Primary,
                        ),
                        option(
                            "restore_official_anyway",
                            "仅修改配置，稍后重启",
                            ConfirmationIntent::Neutral,
                        ),
                    ]
                } else {
                    vec![
                        option("recheck_official", "重新检测", ConfirmationIntent::Primary),
                        option(
                            "restore_official_anyway",
                            "仅修改配置，稍后重启",
                            ConfirmationIntent::Neutral,
                        ),
                    ]
                },
            },
        })
    }

    fn restore_official_login(
        &self,
        live_revision: &str,
        desktop_was_closed: bool,
        desktop_executable: Option<PathBuf>,
    ) -> Result<ApplyResponse, ServiceError> {
        let result =
            TransactionManager::new(self.paths.clone()).restore_official_login(live_revision);
        let relaunch_error = desktop_was_closed
            .then(|| process::relaunch_desktop(desktop_executable.as_deref()).err())
            .flatten();
        match result {
            Ok(_) => Ok(ApplyResponse::OfficialLoginRestored {
                restart_required: relaunch_error.is_some()
                    || (!desktop_was_closed && !process::detect_codex_processes().is_clear()),
                warning: relaunch_error
                    .map(|error| format!("已恢复官方登录，但 Codex Desktop 未能重新打开：{error}")),
            }),
            Err(TransactionError::StaleBackupPreview { .. }) => {
                Err(ServiceError::StaleOfficialLogin)
            }
            Err(error) => Err(ServiceError::backup(error)),
        }
    }

    pub fn prepare_apply(&self, profile_id: String) -> Result<ApplyResponse, ServiceError> {
        let _operation = self.operation_guard()?;
        self.migrate_legacy_profiles_if_needed()?;
        let profile_id = parse_profile_id(&profile_id)?;
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let profile = document
            .get(profile_id)
            .ok_or_else(|| ServiceError::not_found(profile_id))?;
        let activation = profile.activation().map_err(ServiceError::domain)?;
        let report = process::detect_codex_processes();

        if report.is_clear() {
            return self.apply_activation(activation, false, None);
        }

        let desktop_only = report.has_desktop() && !report.has_command_line();
        let pending = PendingConfirmation::Process {
            activation,
            desktop_executable: report.desktop_executable(),
            desktop_only,
        };
        Ok(ApplyResponse::RequiresConfirmation {
            confirmation: self.remember_process_confirmation(pending, desktop_only),
        })
    }

    pub fn continue_apply(
        &self,
        token: String,
        choice: String,
    ) -> Result<ApplyResponse, ServiceError> {
        let _operation = self.operation_guard()?;
        let token = Uuid::parse_str(&token).map_err(|_| ServiceError::invalid_confirmation())?;
        let pending = self
            .pending
            .lock()
            .map_err(|_| ServiceError::internal())?
            .remove(&token)
            .ok_or_else(ServiceError::invalid_confirmation)?;

        match pending {
            PendingConfirmation::OfficialLoginProcess {
                live_revision,
                desktop_executable,
                desktop_only,
            } => match choice.as_str() {
                "quit_desktop_and_restore_official" if desktop_only => {
                    process::quit_desktop_safely(Duration::from_secs(8))
                        .map_err(ServiceError::process)?;
                    self.restore_official_login(&live_revision, true, desktop_executable)
                }
                "recheck_official" if !desktop_only => {
                    self.prepare_official_login_inner(live_revision)
                }
                "restore_official_anyway" => {
                    self.restore_official_login(&live_revision, false, None)
                }
                _ => Err(ServiceError::invalid_confirmation()),
            },
            PendingConfirmation::Process {
                activation,
                desktop_executable,
                desktop_only,
            } => match choice.as_str() {
                "quit_desktop_and_apply" if desktop_only => {
                    process::quit_desktop_safely(Duration::from_secs(8))
                        .map_err(ServiceError::process)?;
                    self.apply_activation(activation, true, desktop_executable)
                }
                "recheck" if !desktop_only => {
                    let report = process::detect_codex_processes();
                    if report.is_clear() {
                        self.apply_activation(activation, false, None)
                    } else {
                        let next_desktop_only = report.has_desktop() && !report.has_command_line();
                        let pending = PendingConfirmation::Process {
                            activation,
                            desktop_executable: report.desktop_executable(),
                            desktop_only: next_desktop_only,
                        };
                        Ok(ApplyResponse::RequiresConfirmation {
                            confirmation: self
                                .remember_process_confirmation(pending, next_desktop_only),
                        })
                    }
                }
                "apply_anyway" => self.apply_activation(activation, false, None),
                _ => Err(ServiceError::invalid_confirmation()),
            },
            PendingConfirmation::RestoreProcess {
                backup_id,
                live_revision,
                desktop_executable,
                desktop_only,
            } => match choice.as_str() {
                "quit_desktop_and_restore" if desktop_only => {
                    process::quit_desktop_safely(Duration::from_secs(8))
                        .map_err(ServiceError::process)?;
                    self.restore_backup(backup_id, &live_revision, true, desktop_executable)
                }
                "recheck_restore" if !desktop_only => {
                    self.prepare_restore_inner(backup_id, live_revision)
                }
                "restore_anyway" => self.restore_backup(backup_id, &live_revision, false, None),
                _ => Err(ServiceError::invalid_confirmation()),
            },
            PendingConfirmation::ContextProcess {
                profile_id,
                settings,
                desktop_executable,
                desktop_only,
            } => match choice.as_str() {
                "quit_desktop_and_sync" if desktop_only => {
                    process::quit_desktop_safely(Duration::from_secs(8))
                        .map_err(ServiceError::process)?;
                    self.sync_context(
                        profile_id,
                        settings,
                        ConflictPolicy::Reject,
                        true,
                        desktop_executable,
                    )
                }
                "recheck_sync" if !desktop_only => self.prepare_context_sync(profile_id, settings),
                "sync_anyway" => {
                    self.sync_context(profile_id, settings, ConflictPolicy::Reject, false, None)
                }
                _ => Err(ServiceError::invalid_confirmation()),
            },
            PendingConfirmation::ContextConflict {
                profile_id,
                settings,
                desktop_executable,
                desktop_was_closed,
            } => match choice.as_str() {
                "preserve_external_and_sync" => self.sync_context(
                    profile_id,
                    settings,
                    ConflictPolicy::Overwrite,
                    desktop_was_closed,
                    desktop_executable,
                ),
                "import_current" => self
                    .import_current_profile_with_relaunch(desktop_was_closed, desktop_executable),
                _ => Err(ServiceError::invalid_confirmation()),
            },
        }
    }

    pub fn dismiss_confirmation(&self, token: String) -> Result<(), ServiceError> {
        let _operation = self.operation_guard()?;
        let token = Uuid::parse_str(&token).map_err(|_| ServiceError::invalid_confirmation())?;
        self.pending
            .lock()
            .map_err(|_| ServiceError::internal())?
            .remove(&token);
        Ok(())
    }

    fn store(&self) -> ProfileStore {
        ProfileStore::new(self.paths.profiles.clone())
    }

    fn route_audit_store(&self) -> RouteAuditStore {
        RouteAuditStore::new(
            self.paths.route_audit_results.clone(),
            self.paths.route_audit_revision_key.clone(),
        )
    }

    fn route_audit_history_view(
        &self,
        store: &RouteAuditStore,
        profiles: &ProfilesDocument,
        loaded: RouteAuditLoad,
    ) -> Result<RouteAuditHistoryView, ServiceError> {
        let (snapshot, warning) = match loaded {
            RouteAuditLoad::Missing => {
                return Ok(RouteAuditHistoryView {
                    stale_after_ms: route_audit_store::STALE_AFTER_MS,
                    results: Vec::new(),
                    warning: None,
                });
            }
            RouteAuditLoad::Corrupt => {
                return Ok(RouteAuditHistoryView {
                    stale_after_ms: route_audit_store::STALE_AFTER_MS,
                    results: Vec::new(),
                    warning: Some("巡检历史损坏或超过安全上限，已忽略".to_owned()),
                });
            }
            RouteAuditLoad::FutureSchema => {
                return Ok(RouteAuditHistoryView {
                    stale_after_ms: route_audit_store::STALE_AFTER_MS,
                    results: Vec::new(),
                    warning: Some("巡检历史由较新版本创建，当前版本未加载且不会覆盖".to_owned()),
                });
            }
            RouteAuditLoad::Ready(snapshot) => (snapshot, None),
        };
        let revision_key = store
            .load_revision_key()
            .map_err(ServiceError::route_audit)?;
        let revision_key_matches = revision_key
            .as_ref()
            .is_some_and(|key| route_audit_store::revision_key_id(key) == snapshot.revision_key_id);
        let now = current_unix_time_ms();
        let results = snapshot
            .results
            .into_iter()
            .map(|record| {
                let mut stale_reasons = Vec::new();
                match profiles.get(record.profile_id) {
                    None => stale_reasons.push(RouteAuditStaleReason::ProfileMissing),
                    Some(_) if !revision_key_matches => {
                        stale_reasons.push(RouteAuditStaleReason::Unverifiable);
                    }
                    Some(profile) => {
                        let current_revision = revision_key
                            .as_ref()
                            .and_then(|key| route_audit_store::profile_revision(key, profile).ok());
                        match current_revision {
                            Some(revision) if revision != record.profile_revision => {
                                stale_reasons.push(RouteAuditStaleReason::ProfileChanged);
                            }
                            Some(_) => {}
                            None => stale_reasons.push(RouteAuditStaleReason::Unverifiable),
                        }
                    }
                }
                if now.saturating_sub(record.checked_at_unix_ms)
                    >= route_audit_store::STALE_AFTER_MS
                {
                    stale_reasons.push(RouteAuditStaleReason::Expired);
                }
                RouteAuditStoredResultView {
                    profile_id: record.profile_id.to_string(),
                    result: record.result,
                    model_count: record.model_count,
                    model_check_duration_ms: record.model_check_duration_ms,
                    checked_at_unix_ms: record.checked_at_unix_ms,
                    error_category: record.error_category,
                    error_message: record.error_category.map(route_audit_error_message),
                    stale: !stale_reasons.is_empty(),
                    stale_reasons,
                }
            })
            .collect();
        Ok(RouteAuditHistoryView {
            stale_after_ms: route_audit_store::STALE_AFTER_MS,
            results,
            warning,
        })
    }

    fn profile_summary(&self, profile: &Profile, document: &ProfilesDocument) -> ProfileSummary {
        let active_profile_id = self.active_profile_id(document);
        let (live_profile, baseline_matches, auth_ready) = self.live_apply_context();
        ProfileSummary::from_profile(
            profile,
            active_profile_id,
            live_profile.as_ref(),
            baseline_matches,
            auth_ready,
        )
    }

    fn live_apply_context(&self) -> (Option<Profile>, RelevantFingerprintMatch, bool) {
        let live_profile = read_live_profile(&self.paths).ok();
        let baseline_matches = match TransactionManager::new(self.paths.clone()).load_state() {
            Ok(Some(state)) => current_fingerprint_match(&self.paths, &state.relevant_fingerprint),
            Ok(None) | Err(_) => RelevantFingerprintMatch::Unknown,
        };
        (live_profile, baseline_matches, self.relay_auth_ready())
    }

    fn migrate_legacy_profiles_if_needed(&self) -> Result<(), ServiceError> {
        if self.paths.profiles.exists() {
            return Ok(());
        }
        let legacy = ProfileStore::new(self.legacy_paths.profiles.clone());
        let document = legacy.load().map_err(ServiceError::profiles)?;
        if !document.profiles.is_empty() {
            self.store()
                .save(&document)
                .map_err(ServiceError::profiles)?;
        }
        Ok(())
    }

    fn active_profile_id(&self, document: &ProfilesDocument) -> Option<ProfileId> {
        // A current managed provider carries the stable profile UUID. For imported or legacy
        // configurations, validate the transaction fingerprint before trusting saved state.
        if let Some(profile_id) = managed_live_profile_id(&self.paths) {
            return document.get(profile_id).map(|_| profile_id);
        }

        let live_profile = read_live_profile(&self.paths).ok()?;
        let transaction = TransactionManager::new(self.paths.clone());
        if let Ok(Some(state)) = transaction.load_state()
            && current_fingerprint_matches(&self.paths, &state.relevant_fingerprint)
            && let Some(profile_id) = state.active_profile_id
            && document
                .get(profile_id)
                .is_some_and(|profile| same_connection(profile, &live_profile))
        {
            return Some(profile_id);
        }

        document
            .profiles
            .iter()
            .find(|profile| same_connection(profile, &live_profile))
            .map(|profile| profile.id)
    }

    fn remember_process_confirmation(
        &self,
        pending: PendingConfirmation,
        desktop_only: bool,
    ) -> Confirmation {
        let token = self.remember(pending);
        let (detail, options) = if desktop_only {
            (
                "重启 Codex 后使用新的中转站。切换前会自动备份当前配置，请先保存正在进行的工作。"
                    .to_owned(),
                vec![
                    option(
                        "quit_desktop_and_apply",
                        "重启 Codex 并切换",
                        ConfirmationIntent::Primary,
                    ),
                    option(
                        "apply_anyway",
                        "仅修改配置，稍后重启",
                        ConfirmationIntent::Neutral,
                    ),
                ],
            )
        } else {
            (
                "检测到 Codex 命令行任务或多个 Codex 进程。请先结束相关任务，避免会话继续使用旧配置。".to_owned(),
                vec![
                    option("recheck", "重新检测", ConfirmationIntent::Primary),
                    option("apply_anyway", "仅修改配置，稍后重启", ConfirmationIntent::Neutral),
                ],
            )
        };

        Confirmation {
            token,
            title: "Codex 正在运行".to_owned(),
            detail,
            options,
        }
    }

    fn apply_activation(
        &self,
        mut activation: Activation,
        desktop_was_closed: bool,
        desktop_executable: Option<PathBuf>,
    ) -> Result<ApplyResponse, ServiceError> {
        activation.context = Some(configured_context(activation.context));
        let manager = TransactionManager::new(self.paths.clone());
        let validator = CodexStagedValidator::discover_for_desktop(desktop_executable.as_deref());
        let staged_validator = validator
            .as_ref()
            .map(|validator| validator as &dyn crate::transaction::StagedValidator);
        // Switching is an explicit request to use this saved relay. The transaction
        // backs up the live files and patches only managed fields, so external edits
        // need not turn a normal switch into an import/overwrite decision.
        match manager.apply_validated(&activation, ConflictPolicy::Overwrite, staged_validator) {
            Ok(outcome) => {
                let relaunch_warning = desktop_was_closed
                    .then(|| process::relaunch_desktop(desktop_executable.as_deref()).err())
                    .flatten()
                    .map(|error| format!("切换完成，但 Codex Desktop 未能重新打开：{error}"));
                let restart_required = relaunch_warning.is_some()
                    || (!desktop_was_closed && !process::detect_codex_processes().is_clear());
                let warnings: Vec<String> = [relaunch_warning, outcome.catalog_warning]
                    .into_iter()
                    .flatten()
                    .collect();
                let warning = (!warnings.is_empty()).then(|| warnings.join("；"));
                Ok(ApplyResponse::Applied {
                    active_profile_id: outcome
                        .state
                        .active_profile_id
                        .map_or_else(String::new, |id| id.to_string()),
                    warning,
                    restart_required,
                })
            }
            Err(error) => {
                let _ = desktop_was_closed
                    .then(|| process::relaunch_desktop(desktop_executable.as_deref()));
                Err(ServiceError::transaction(error))
            }
        }
    }

    fn prepare_context_sync(
        &self,
        profile_id: ProfileId,
        settings: crate::codex_config::ContextSettings,
    ) -> Result<ApplyResponse, ServiceError> {
        let report = process::detect_codex_processes();
        if report.is_clear() {
            return self.sync_context(profile_id, settings, ConflictPolicy::Reject, false, None);
        }
        let desktop_only = report.has_desktop() && !report.has_command_line();
        let token = self.remember(PendingConfirmation::ContextProcess {
            profile_id,
            settings,
            desktop_executable: report.desktop_executable(),
            desktop_only,
        });
        Ok(ApplyResponse::RequiresConfirmation {
            confirmation: Confirmation {
                token,
                title: "Codex 正在运行".to_owned(),
                detail: if desktop_only {
                    "推荐先退出 Codex Desktop。上下文同步完成后工具会重新打开它。".to_owned()
                } else {
                    "检测到 Codex 命令行任务或多个 Codex 进程。请先结束相关任务，避免会话继续使用旧上下文配置。".to_owned()
                },
                options: if desktop_only {
                    vec![
                        option(
                            "quit_desktop_and_sync",
                            "退出并同步",
                            ConfirmationIntent::Primary,
                        ),
                        option("sync_anyway", "仍然同步", ConfirmationIntent::Danger),
                    ]
                } else {
                    vec![
                        option("recheck_sync", "重新检测", ConfirmationIntent::Primary),
                        option("sync_anyway", "仍然同步", ConfirmationIntent::Danger),
                    ]
                },
            },
        })
    }

    fn sync_context(
        &self,
        profile_id: ProfileId,
        settings: crate::codex_config::ContextSettings,
        policy: ConflictPolicy,
        desktop_was_closed: bool,
        desktop_executable: Option<PathBuf>,
    ) -> Result<ApplyResponse, ServiceError> {
        let validator = CodexStagedValidator::discover_for_desktop(desktop_executable.as_deref());
        let staged_validator = validator
            .as_ref()
            .map(|validator| validator as &dyn crate::transaction::StagedValidator);
        let validation_skipped = staged_validator.is_none();
        match TransactionManager::new(self.paths.clone()).update_context_with_policy(
            settings,
            policy,
            staged_validator,
        ) {
            Ok(_) => {
                let warning = desktop_was_closed
                    .then(|| process::relaunch_desktop(desktop_executable.as_deref()).err())
                    .flatten()
                    .map(|error| format!("上下文已同步，但 Codex Desktop 未能重新打开：{error}"))
                    .or_else(|| {
                        validation_skipped.then_some(
                            "上下文已同步；未找到 Codex 校验器，仅完成结构校验".to_owned(),
                        )
                    });
                let document = self.store().load().map_err(ServiceError::profiles)?;
                let profile = document
                    .get(profile_id)
                    .ok_or_else(|| ServiceError::not_found(profile_id))?;
                Ok(ApplyResponse::ContextSaved {
                    context: self.context_view(profile, true, &document),
                    warning,
                })
            }
            Err(TransactionError::ExternalConflict(conflict)) => {
                let token = self.remember(PendingConfirmation::ContextConflict {
                    profile_id,
                    settings,
                    desktop_executable,
                    desktop_was_closed,
                });
                Ok(ApplyResponse::RequiresConfirmation {
                    confirmation: Confirmation {
                        token,
                        title: "检测到外部修改".to_owned(),
                        detail: format!(
                            "Codex 的中转站或模型配置已在工具外发生变化。{}",
                            if conflict.to_string().is_empty() {
                                String::new()
                            } else {
                                "请选择如何继续。".to_owned()
                            }
                        ),
                        options: vec![
                            option("import_current", "导入当前", ConfirmationIntent::Primary),
                            option(
                                "preserve_external_and_sync",
                                "保留外部并同步",
                                ConfirmationIntent::Danger,
                            ),
                        ],
                    },
                })
            }
            Err(error) => {
                let _ = desktop_was_closed
                    .then(|| process::relaunch_desktop(desktop_executable.as_deref()));
                Err(ServiceError::transaction(error))
            }
        }
    }

    fn context_view(
        &self,
        profile: &Profile,
        is_active: bool,
        profiles: &ProfilesDocument,
    ) -> ContextView {
        let live = is_active
            .then(|| live_context_settings(&self.paths))
            .flatten();
        let budget = self.context_budget(profile.id, profile.context, is_active, profiles);
        let mut view = ContextView::from_profile(profile, is_active, live, budget);
        if is_active && !catalog_matches_context(&self.paths, profile) {
            view.sync_state = "unsynced".to_owned();
            view.catalog_pending = true;
            view.status = "模型目录待同步，请更新当前配置".to_owned();
        }
        view
    }

    fn context_budget(
        &self,
        profile_id: ProfileId,
        context: Option<ProfileContext>,
        is_active: bool,
        profiles: &ProfilesDocument,
    ) -> ContextBudgetView {
        let live_config = durable_fs::read_optional(&self.paths.codex_config)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default();
        let report = is_active.then(|| {
            profile_usage_scope(&self.paths, profiles, profile_id)
                .ok()
                .and_then(|scope| {
                    UsageStore::new(self.paths.usage_database.clone())
                        .refresh_scoped(
                            &self.paths.codex_sessions,
                            &self.paths.codex_archived_sessions,
                            UsagePeriod::Today,
                            &scope,
                        )
                        .ok()
                })
        });
        let latest = report.flatten().and_then(|report| report.latest_context);
        let instructions = context::discover_instruction_sources(
            &self.paths.codex_dir,
            latest.as_ref().and_then(|usage| usage.cwd.as_deref()),
            &live_config,
        );
        let effective_window = configured_context(context).model_context_window;
        let active_context = latest.as_ref().map(|usage| usage.total_tokens).unwrap_or(0);
        let estimated_instructions = instructions.estimated_tokens.min(active_context);
        let other_input = active_context.saturating_sub(estimated_instructions);
        let (history_ratio, instruction_ratio, remaining_ratio) = match effective_window {
            Some(window) if window > 0 => {
                let capacity = window as f64;
                let history = (other_input as f64 / capacity).clamp(0.0, 1.0);
                let instruction =
                    (estimated_instructions as f64 / capacity).clamp(0.0, 1.0 - history);
                (
                    history as f32,
                    instruction as f32,
                    (1.0 - history - instruction) as f32,
                )
            }
            _ => (0.0, 0.0, 1.0),
        };
        ContextBudgetView {
            recent_session: latest
                .as_ref()
                .map(|usage| format_compact_tokens(usage.total_tokens))
                .unwrap_or_else(|| "暂无记录".to_owned()),
            instruction_tokens: if instructions.sources.is_empty() {
                "暂无记录".to_owned()
            } else {
                format_compact_tokens(instructions.estimated_tokens)
            },
            available_budget: effective_window
                .map(|window| format_compact_tokens(window.saturating_sub(active_context)))
                .unwrap_or_else(|| "自动".to_owned()),
            history_ratio,
            instruction_ratio,
            remaining_ratio,
            suggested_window_k: effective_window
                .map(format_context_window_k)
                .unwrap_or_else(|| "128".to_owned()),
            instructions: instructions
                .sources
                .iter()
                .map(|source| InstructionView {
                    name: source.name.clone(),
                    detail: format!(
                        "约 {} tokens · {}",
                        format_compact_tokens(source.estimated_tokens),
                        instruction_source_label(source.scope, &source.path, &self.paths)
                    ),
                })
                .collect(),
        }
    }

    fn ensure_backup_preview_current(
        &self,
        backup_id: crate::transaction::BackupId,
        expected_live_revision: &str,
    ) -> Result<(), ServiceError> {
        let preview = TransactionManager::new(self.paths.clone())
            .preview_backup(backup_id)
            .map_err(ServiceError::backup)?;
        if preview.live_revision != expected_live_revision {
            return Err(ServiceError::stale_backup_preview());
        }
        Ok(())
    }

    fn backup_preview_view(
        &self,
        preview: TransactionBackupPreview,
    ) -> Result<BackupPreviewView, ServiceError> {
        let document = self.store().load().map_err(ServiceError::profiles)?;
        let active_profile = preview.active_profile_id.map(|profile_id| {
            let name = document
                .get(profile_id)
                .map(|profile| profile.name.clone())
                .or_else(|| preview.target.provider_name.clone())
                .unwrap_or_else(|| "未知中转站".to_owned());
            BackupActiveProfileView {
                id: profile_id.to_string(),
                name,
            }
        });

        Ok(BackupPreviewView {
            backup: BackupSummaryView::from(preview.backup),
            live_revision: preview.live_revision,
            current: preview.current.map(BackupProjectionView::from),
            target: BackupProjectionView::from(preview.target),
            managed_changes: BackupManagedChangesView {
                provider: preview.managed_changes.provider.into(),
                base_url: preview.managed_changes.base_url.into(),
                model: preview.managed_changes.model.into(),
                review_model: preview.managed_changes.review_model.into(),
                context: preview.managed_changes.context.into(),
                api_key: preview.managed_changes.api_key.into(),
            },
            file_changes: BackupFileChangesView {
                config: preview.file_changes.config,
                auth: preview.file_changes.auth,
                state: preview.file_changes.state,
                catalog: preview.file_changes.catalog,
            },
            active_profile,
        })
    }

    fn restore_backup(
        &self,
        backup_id: crate::transaction::BackupId,
        expected_live_revision: &str,
        desktop_was_closed: bool,
        desktop_executable: Option<PathBuf>,
    ) -> Result<ApplyResponse, ServiceError> {
        let result = TransactionManager::new(self.paths.clone())
            .restore_backup(backup_id, expected_live_revision);
        match result {
            Ok(outcome) => {
                let warning = desktop_was_closed
                    .then(|| process::relaunch_desktop(desktop_executable.as_deref()).err())
                    .flatten()
                    .map(|error| format!("恢复完成，但 Codex Desktop 未能重新打开：{error}"));
                Ok(ApplyResponse::Restored {
                    active_profile_id: outcome.state.active_profile_id.map(|id| id.to_string()),
                    warning,
                })
            }
            Err(TransactionError::StaleBackupPreview { .. }) => {
                let _ = desktop_was_closed
                    .then(|| process::relaunch_desktop(desktop_executable.as_deref()));
                Err(ServiceError::stale_backup_preview())
            }
            Err(error) => {
                let _ = desktop_was_closed
                    .then(|| process::relaunch_desktop(desktop_executable.as_deref()));
                Err(ServiceError::backup(error))
            }
        }
    }

    fn import_current_profile(&self) -> Result<ApplyResponse, ServiceError> {
        let config_bytes = durable_fs::read_optional(&self.paths.codex_config)
            .map_err(ServiceError::filesystem)?
            .ok_or_else(ServiceError::missing_config)?;
        let config = std::str::from_utf8(&config_bytes)
            .map_err(|_| ServiceError::invalid_config_encoding())?;
        let auth =
            durable_fs::read_optional(&self.paths.codex_auth).map_err(ServiceError::filesystem)?;
        let mut profile = codex_config::import_current_profile(config, auth.as_deref())
            .map_err(ServiceError::config)?;

        let mut document = self.store().load().map_err(ServiceError::profiles)?;
        let invalidate_model_cache = document
            .remove(profile.id)
            .is_some_and(|previous| !same_model_catalog(&previous, &profile));
        profile.name = unique_name(&document, &profile.name);
        document
            .insert(profile.clone())
            .map_err(ServiceError::profiles)?;
        if invalidate_model_cache {
            models::remove_cache(&self.paths.model_cache_dir, profile.id)
                .map_err(ServiceError::models)?;
        }
        self.store()
            .save(&document)
            .map_err(ServiceError::profiles)?;
        let warning = TransactionManager::new(self.paths.clone())
            .adopt_current(Some(profile.id))
            .err()
            .map(|error| format!("已导入当前配置，但无法建立冲突检测基线：{error}"));

        Ok(ApplyResponse::ImportedCurrent {
            profile: self.profile_summary(&profile, &document),
            warning,
        })
    }

    fn import_current_profile_with_relaunch(
        &self,
        desktop_was_closed: bool,
        desktop_executable: Option<PathBuf>,
    ) -> Result<ApplyResponse, ServiceError> {
        let response = self.import_current_profile()?;
        let relaunch_warning = desktop_was_closed
            .then(|| process::relaunch_desktop(desktop_executable.as_deref()).err())
            .flatten()
            .map(|error| format!("已导入当前 Codex 配置，但 Codex Desktop 未能重新打开：{error}"));
        match response {
            ApplyResponse::ImportedCurrent { profile, warning } => {
                Ok(ApplyResponse::ImportedCurrent {
                    profile,
                    warning: relaunch_warning.or(warning),
                })
            }
            _ => unreachable!("importing the current profile has one response variant"),
        }
    }

    fn remember(&self, pending: PendingConfirmation) -> String {
        let token = Uuid::new_v4();
        self.pending
            .lock()
            .expect("pending confirmation mutex poisoned")
            .insert(token, pending);
        token.to_string()
    }
}

impl ProfileSummary {
    fn from_profile(
        profile: &Profile,
        active_profile_id: Option<ProfileId>,
        live_profile: Option<&Profile>,
        baseline_matches: RelevantFingerprintMatch,
        auth_ready: bool,
    ) -> Self {
        let is_active = active_profile_id == Some(profile.id);
        let apply_state = if !is_active {
            ProfileApplyState::Inactive
        } else if !auth_ready && live_profile.is_some() {
            ProfileApplyState::ExternalDrift
        } else {
            match live_profile {
                Some(live) if same_connection(profile, live) => ProfileApplyState::Applied,
                Some(_) => match baseline_matches {
                    RelevantFingerprintMatch::Exact => ProfileApplyState::PendingChanges,
                    RelevantFingerprintMatch::Mismatch => ProfileApplyState::ExternalDrift,
                    RelevantFingerprintMatch::LegacyPreContext
                    | RelevantFingerprintMatch::Unknown => ProfileApplyState::Unknown,
                },
                None => ProfileApplyState::Unknown,
            }
        };
        Self {
            id: profile.id.to_string(),
            name: profile.name.clone(),
            base_url: profile.base_url.clone(),
            model: profile.model.clone(),
            review_model: profile.review_model.clone(),
            has_api_key: profile.api_key.is_some(),
            is_active,
            apply_state,
        }
    }
}

impl From<TransactionBackupSummary> for BackupSummaryView {
    fn from(summary: TransactionBackupSummary) -> Self {
        Self {
            id: summary.id.to_string(),
            created_at_unix_ms: summary.created_at_unix_ms,
            config_present: summary.config_present,
            auth_present: summary.auth_present,
            state_present: summary.state_present,
            catalog_present: summary.catalog_present,
        }
    }
}

impl From<TransactionBackupProjection> for BackupProjectionView {
    fn from(projection: TransactionBackupProjection) -> Self {
        Self {
            provider_name: projection.provider_name,
            base_url_configured: projection.base_url.is_some(),
            model: projection.model,
            review_model: projection.review_model,
            context_summary: context_summary(projection.context.into()),
            has_api_key: projection.has_api_key,
        }
    }
}

impl From<TransactionBackupChange> for BackupChangeView {
    fn from(change: TransactionBackupChange) -> Self {
        match change {
            TransactionBackupChange::Unchanged => Self::Unchanged,
            TransactionBackupChange::Changed => Self::Changed,
            TransactionBackupChange::Unknown => Self::Unknown,
        }
    }
}

impl From<TransactionBackupApiKeyChange> for BackupApiKeyChangeView {
    fn from(change: TransactionBackupApiKeyChange) -> Self {
        match change {
            TransactionBackupApiKeyChange::Unchanged => Self::Unchanged,
            TransactionBackupApiKeyChange::Added => Self::Added,
            TransactionBackupApiKeyChange::Removed => Self::Removed,
            TransactionBackupApiKeyChange::Replaced => Self::Replaced,
            TransactionBackupApiKeyChange::Unknown => Self::Unknown,
        }
    }
}

impl From<ProbeOutcome> for DeepValidationView {
    fn from(outcome: ProbeOutcome) -> Self {
        Self {
            status: if outcome.error.is_none() {
                DeepValidationStatus::Success
            } else {
                DeepValidationStatus::Failed
            },
            request_duration_ms: outcome.request_duration_ms,
            checked_at_unix_ms: outcome.checked_at_unix_ms,
            error_category: outcome.error.map(DeepValidationErrorCategory::from),
            usage: outcome.usage.map(DeepValidationUsageView::from),
        }
    }
}

impl From<ProbeErrorCategory> for DeepValidationErrorCategory {
    fn from(category: ProbeErrorCategory) -> Self {
        match category {
            ProbeErrorCategory::MissingApiKey => Self::MissingApiKey,
            ProbeErrorCategory::InvalidBaseUrl => Self::InvalidBaseUrl,
            ProbeErrorCategory::Unauthorized => Self::Unauthorized,
            ProbeErrorCategory::RateLimited => Self::RateLimited,
            ProbeErrorCategory::UpstreamError => Self::UpstreamError,
            ProbeErrorCategory::RequestTimeout => Self::RequestTimeout,
            ProbeErrorCategory::NetworkError => Self::NetworkError,
            ProbeErrorCategory::ResponseTooLarge => Self::ResponseTooLarge,
            ProbeErrorCategory::InvalidResponse => Self::InvalidResponse,
            ProbeErrorCategory::RequestRejected => Self::RequestRejected,
        }
    }
}

impl From<ProbeUsage> for DeepValidationUsageView {
    fn from(usage: ProbeUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
        }
    }
}

impl ContextView {
    fn from_profile(
        profile: &Profile,
        is_active: bool,
        live_context: Option<crate::codex_config::ContextSettings>,
        budget: ContextBudgetView,
    ) -> Self {
        let saved_context = profile.context;
        let context = configured_context(saved_context);
        let use_defaults = false;
        let window_k = context
            .model_context_window
            .map(format_context_window_k)
            .unwrap_or_default();
        let compact_percent = context
            .model_auto_compact_token_limit
            .zip(context.model_context_window)
            .and_then(|(limit, window)| rounded_percent(limit, window))
            .and_then(|percent| u8::try_from(percent).ok())
            .map(|percent| percent.clamp(50, 95))
            .unwrap_or(80);
        Self {
            use_defaults,
            window_k,
            compact_percent,
            summary: context_summary(context),
            is_active,
            catalog_pending: false,
            sync_state: if !is_active {
                "saved_for_switch".to_owned()
            } else if live_context.is_some_and(|live| ProfileContext::from(live) == context) {
                "synced".to_owned()
            } else {
                "unsynced".to_owned()
            },
            status: if !is_active {
                "上下文配置 · 已保存，切换后生效".to_owned()
            } else if live_context.is_some_and(|live| ProfileContext::from(live) == context) {
                "上下文配置 · 已同步到 Codex".to_owned()
            } else {
                "上下文配置 · 尚未同步到 Codex".to_owned()
            },
            budget,
        }
    }
}

impl UsageView {
    fn from_report(report: &crate::usage::UsageReport) -> Self {
        let input_peak = report
            .trend
            .iter()
            .map(|point| point.usage.input_tokens)
            .max()
            .unwrap_or(0);
        let output_peak = report
            .trend
            .iter()
            .map(|point| point.usage.output_tokens)
            .max()
            .unwrap_or(0);
        let selected_day = report.daily.last().map(|day| day.usage).unwrap_or_default();
        Self {
            period: usage_period_name(report.period).to_owned(),
            current: UsageValue::from_usage(selected_day),
            today_summary: if selected_day.calls == 0 {
                "今日暂无本地记录".to_owned()
            } else {
                format!(
                    "{} tokens · {} 次调用",
                    format_compact_tokens(selected_day.total_tokens()),
                    selected_day.calls
                )
            },
            period_total: UsageValue::from_usage(report.current),
            trend: report
                .trend
                .iter()
                .map(|point| UsageTrend {
                    label: point.label.clone(),
                    input: format_compact_tokens(point.usage.input_tokens),
                    output: format_compact_tokens(point.usage.output_tokens),
                    input_ratio: ratio(point.usage.input_tokens, input_peak),
                    output_ratio: ratio(point.usage.output_tokens, output_peak),
                    usage: UsageValue::from_usage(point.usage),
                })
                .collect(),
            models: report
                .model_distribution
                .iter()
                .map(|model| UsageModel {
                    model: model.model.clone(),
                    input: format_compact_tokens(model.usage.input_tokens),
                    cached: format_compact_tokens(model.usage.cached_input_tokens),
                    output: format_compact_tokens(model.usage.output_tokens),
                    calls: format!("{} 次", model.usage.calls),
                })
                .collect(),
            has_data: report.current.calls > 0,
            status: if report.current.calls == 0 {
                "暂无用量数据".to_owned()
            } else {
                "本地用量数据已读取".to_owned()
            },
        }
    }
}

fn ratio(value: u64, peak: u64) -> f32 {
    if peak == 0 {
        0.0
    } else {
        (value as f64 / peak as f64).clamp(0.0, 1.0) as f32
    }
}

impl UsageValue {
    fn from_usage(usage: crate::usage::TokenUsage) -> Self {
        Self {
            input: format_compact_tokens(usage.input_tokens),
            cached: format_compact_tokens(usage.cached_input_tokens),
            output: format_compact_tokens(usage.output_tokens),
            calls: format!("{} 次", usage.calls),
        }
    }
}

fn resolve_api_key(
    api_key: Option<String>,
    clear: bool,
    existing: Option<&Profile>,
) -> Result<Option<ApiKey>, ServiceError> {
    if clear {
        Ok(None)
    } else if let Some(value) = api_key.filter(|value| !value.is_empty()) {
        ApiKey::new(value).map(Some).map_err(ServiceError::domain)
    } else {
        Ok(existing.and_then(|profile| profile.api_key.clone()))
    }
}

fn profile_from_draft(
    profile_id: ProfileId,
    existing: Option<&Profile>,
    draft: ProfileDraft,
) -> Result<Profile, ServiceError> {
    if !draft.clear_api_key
        && draft.api_key.as_deref().is_none_or(str::is_empty)
        && existing.is_some_and(|p| p.api_key.is_some() && p.base_url != draft.base_url.trim())
    {
        return Err(ServiceError::domain(
            "接口地址已更改，请重新填写 API Key 或清除原密钥",
        ));
    }
    let api_key = resolve_api_key(draft.api_key, draft.clear_api_key, existing)?;
    let review_model = draft
        .review_model
        .and_then(|value| (!value.trim().is_empty()).then_some(value.trim().to_owned()));
    let profile = Profile {
        id: profile_id,
        name: draft.name.trim().to_owned(),
        base_url: draft.base_url.trim().to_owned(),
        api_key,
        model: draft.model.trim().to_owned(),
        review_model,
        context: Some(configured_context(
            existing.and_then(|profile| profile.context),
        )),
    };
    profile.validate().map_err(ServiceError::domain)?;
    Ok(profile)
}

fn parse_profile_id(value: &str) -> Result<ProfileId, ServiceError> {
    value
        .parse()
        .map_err(|_| ServiceError::invalid_profile_id())
}

fn current_unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn validate_route_audit_drafts(
    results: &[RouteAuditResultDraft],
    now_unix_ms: u64,
) -> Result<(), ServiceError> {
    let mut profile_ids = HashSet::with_capacity(results.len());
    for draft in results {
        let profile_id = parse_profile_id(&draft.profile_id)?;
        if !profile_ids.insert(profile_id) {
            return Err(ServiceError::route_audit("duplicate profile"));
        }
        if draft.checked_at_unix_ms == 0
            || draft.checked_at_unix_ms > now_unix_ms.saturating_add(ROUTE_AUDIT_MAX_FUTURE_SKEW_MS)
            || draft
                .model_count
                .is_some_and(|count| count == 0 || count > ROUTE_AUDIT_MAX_MODEL_COUNT)
            || draft
                .model_check_duration_ms
                .is_some_and(|duration| duration > ROUTE_AUDIT_MAX_DURATION_MS)
        {
            return Err(ServiceError::route_audit("invalid result bounds"));
        }
        let valid_shape = match draft.result {
            RouteAuditResultKind::Success => {
                draft.model_count.is_some()
                    && draft.model_check_duration_ms.is_some()
                    && draft.error_category.is_none()
            }
            RouteAuditResultKind::Error => {
                draft.model_count.is_none() && draft.error_category.is_some()
            }
            RouteAuditResultKind::Incomplete => {
                draft.model_count.is_none()
                    && draft.model_check_duration_ms.is_none()
                    && draft.error_category.is_some()
            }
            RouteAuditResultKind::Stopped => {
                draft.model_count.is_none()
                    && draft.model_check_duration_ms.is_none()
                    && draft.error_category.is_none()
            }
        };
        if !valid_shape {
            return Err(ServiceError::route_audit("invalid result shape"));
        }
    }
    Ok(())
}

fn route_audit_error_message(category: RouteAuditErrorCategory) -> String {
    match category {
        RouteAuditErrorCategory::ModelRequestFailed => "模型目录检查失败".to_owned(),
        RouteAuditErrorCategory::MissingBaseUrl => "缺少中转站地址".to_owned(),
        RouteAuditErrorCategory::MissingApiKey => "缺少 API Key".to_owned(),
        RouteAuditErrorCategory::MissingModel => "缺少默认模型".to_owned(),
        RouteAuditErrorCategory::MissingMultipleFields => "中转站配置不完整".to_owned(),
        RouteAuditErrorCategory::Unknown => "巡检未完成".to_owned(),
    }
}

fn parse_backup_id(value: &str) -> Result<crate::transaction::BackupId, ServiceError> {
    value.parse().map_err(|_| ServiceError::invalid_backup_id())
}

fn managed_live_profile_id(paths: &AppPaths) -> Option<ProfileId> {
    let config = durable_fs::read_optional(&paths.codex_config)
        .ok()
        .flatten()?;
    let config = std::str::from_utf8(&config).ok()?;
    codex_config::inspect_model_provider_id_ignoring_context(config)
        .ok()?
        .as_deref()
        .and_then(profile_id_from_provider_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelevantFingerprintMatch {
    Exact,
    LegacyPreContext,
    Mismatch,
    Unknown,
}

fn current_fingerprint_match(paths: &AppPaths, expected: &str) -> RelevantFingerprintMatch {
    let config_bytes = match durable_fs::read_optional(&paths.codex_config) {
        Ok(Some(config)) => config,
        Ok(None) | Err(_) => return RelevantFingerprintMatch::Unknown,
    };
    let config = match std::str::from_utf8(&config_bytes) {
        Ok(config) => config,
        Err(_) => return RelevantFingerprintMatch::Unknown,
    };
    let auth = match durable_fs::read_optional(&paths.codex_auth) {
        Ok(auth) => auth,
        Err(_) => return RelevantFingerprintMatch::Unknown,
    };
    let projection = match codex_config::relevant_projection(config, auth.as_deref()) {
        Ok(projection) => projection,
        Err(_) => return RelevantFingerprintMatch::Unknown,
    };
    let fingerprint = match codex_config::relevant_fingerprint(config, auth.as_deref()) {
        Ok(fingerprint) => fingerprint,
        Err(_) => return RelevantFingerprintMatch::Unknown,
    };
    if fingerprint == expected {
        return RelevantFingerprintMatch::Exact;
    }
    match codex_config::pre_context_relevant_fingerprint(&projection) {
        Ok(fingerprint) if fingerprint == expected => RelevantFingerprintMatch::LegacyPreContext,
        Ok(_) => RelevantFingerprintMatch::Mismatch,
        Err(_) => RelevantFingerprintMatch::Unknown,
    }
}

fn current_fingerprint_matches(paths: &AppPaths, expected: &str) -> bool {
    matches!(
        current_fingerprint_match(paths, expected),
        RelevantFingerprintMatch::Exact | RelevantFingerprintMatch::LegacyPreContext
    )
}

fn same_connection(left: &Profile, right: &Profile) -> bool {
    left.name == right.name
        && left.base_url == right.base_url
        && left.api_key == right.api_key
        && left.model == right.model
        && left.review_model == right.review_model
        && configured_context(left.context) == configured_context(right.context)
}

fn unique_name(document: &ProfilesDocument, preferred: &str) -> String {
    if !document
        .profiles
        .iter()
        .any(|profile| profile.name.eq_ignore_ascii_case(preferred))
    {
        return preferred.to_owned();
    }

    for suffix in 2.. {
        let candidate = format!("{preferred} {suffix}");
        if !document
            .profiles
            .iter()
            .any(|profile| profile.name.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    unreachable!("an infinite sequence of profile names cannot all be occupied")
}

fn same_model_catalog(left: &Profile, right: &Profile) -> bool {
    left.base_url == right.base_url && left.api_key == right.api_key
}

fn models_with_current(models: &[String], current: &str) -> Vec<String> {
    let mut result = models.to_vec();
    if !current.is_empty() && !result.iter().any(|model| model == current) {
        result.push(current.to_owned());
        result.sort();
    }
    result
}

fn profile_usage_scope(
    paths: &AppPaths,
    profiles: &ProfilesDocument,
    selected: ProfileId,
) -> Result<UsageScope, ServiceError> {
    let transaction = TransactionManager::new(paths.clone());
    let timeline = transaction
        .legacy_usage_history()
        .map(|history| reconstruct_legacy_usage(&history))
        .unwrap_or_default();
    let store = UsageStore::new(paths.usage_database.clone());
    let durable_windows = store
        .remember_legacy_windows(&timeline.durable_windows)
        .unwrap_or_else(|_| timeline.durable_windows.clone());
    let mut windows = durable_windows;
    windows.extend(timeline.live_windows.iter().copied());
    windows = normalize_profile_windows(windows);
    if timeline.live_windows.is_empty()
        && let Some(window) = inferred_live_legacy_window(paths, &transaction, profiles, &windows)
    {
        windows.push(window);
    }
    let windows = normalize_profile_windows(windows);
    let known_windows = windows
        .iter()
        .map(|window| LegacyUsageWindow::new(window.start_unix_ms, window.end_exclusive_unix_ms))
        .collect();
    let selected_windows = windows
        .iter()
        .filter(|window| window.profile_id == selected)
        .map(|window| LegacyUsageWindow::new(window.start_unix_ms, window.end_exclusive_unix_ms))
        .collect();
    Ok(UsageScope::profile(
        provider_id_for_profile(selected),
        TOOL_PROVIDER_ID,
        selected_windows,
        known_windows,
    ))
}

fn inferred_live_legacy_window(
    paths: &AppPaths,
    transaction: &TransactionManager,
    profiles: &ProfilesDocument,
    known_windows: &[ProfileLegacyUsageWindow],
) -> Option<ProfileLegacyUsageWindow> {
    let config_bytes = durable_fs::read_optional(&paths.codex_config)
        .ok()
        .flatten()?;
    let config = std::str::from_utf8(&config_bytes).ok()?;
    if codex_config::inspect_codex_config(config)
        .ok()?
        .model_provider
        .as_deref()
        != Some(TOOL_PROVIDER_ID)
    {
        return None;
    }
    let active_profile_id = transaction.load_state().ok().flatten()?.active_profile_id?;
    let live_profile = read_live_profile(paths).ok()?;
    let config_modified_at_unix_ms = config_modified_unix_ms(&paths.codex_config)?;
    infer_unvalidated_live_legacy_window(
        active_profile_id,
        Some(&live_profile),
        profiles,
        config_modified_at_unix_ms,
        known_windows,
    )
}

fn infer_unvalidated_live_legacy_window(
    active_profile_id: ProfileId,
    live_profile: Option<&Profile>,
    profiles: &ProfilesDocument,
    config_modified_at_unix_ms: u64,
    known_windows: &[ProfileLegacyUsageWindow],
) -> Option<ProfileLegacyUsageWindow> {
    if known_windows
        .iter()
        .any(|window| window.end_exclusive_unix_ms == u64::MAX)
    {
        return None;
    }
    let live_profile = live_profile?;
    let matching_profiles: Vec<_> = profiles
        .profiles
        .iter()
        .filter(|profile| same_legacy_usage_relay(profile, live_profile))
        .collect();
    let [matching_profile] = matching_profiles.as_slice() else {
        return None;
    };
    if matching_profile.id != active_profile_id {
        return None;
    }
    let known_history_end = known_windows
        .iter()
        .map(|window| window.end_exclusive_unix_ms)
        .max()
        .unwrap_or_default();
    Some(ProfileLegacyUsageWindow {
        profile_id: active_profile_id,
        start_unix_ms: config_modified_at_unix_ms.max(known_history_end),
        end_exclusive_unix_ms: u64::MAX,
    })
}

fn read_live_profile(paths: &AppPaths) -> Result<Profile, ServiceError> {
    let config_bytes = durable_fs::read_optional(&paths.codex_config)
        .map_err(ServiceError::filesystem)?
        .ok_or_else(ServiceError::missing_config)?;
    let config =
        std::str::from_utf8(&config_bytes).map_err(|_| ServiceError::invalid_config_encoding())?;
    let auth = durable_fs::read_optional(&paths.codex_auth).map_err(ServiceError::filesystem)?;
    codex_config::import_current_profile(config, auth.as_deref()).map_err(ServiceError::config)
}

fn live_context_settings(paths: &AppPaths) -> Option<crate::codex_config::ContextSettings> {
    let bytes = durable_fs::read_optional(&paths.codex_config)
        .ok()
        .flatten()?;
    let config = std::str::from_utf8(&bytes).ok()?;
    codex_config::inspect_context_settings(config).ok()
}

fn config_modified_unix_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn same_legacy_usage_relay(left: &Profile, right: &Profile) -> bool {
    left.name == right.name && left.base_url == right.base_url && left.api_key == right.api_key
}

fn instruction_source_label(scope: InstructionScope, path: &Path, paths: &AppPaths) -> String {
    match scope {
        InstructionScope::Global => path
            .strip_prefix(&paths.home_dir)
            .map(|relative| format!("~/{}", relative.display()))
            .unwrap_or_else(|_| "全局生效".to_owned()),
        InstructionScope::Project => path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| format!("项目 · {name}"))
            .unwrap_or_else(|| "项目指令".to_owned()),
    }
}

fn context_from_draft(draft: ContextDraft) -> Result<ProfileContext, ServiceError> {
    if draft.use_defaults {
        return Ok(configured_context(None));
    }
    let window = parse_context_window_k(&draft.window_k)?;
    let percent = u64::from(draft.compact_percent.clamp(50, 95));
    let context = ProfileContext {
        model_context_window: Some(window),
        model_auto_compact_token_limit: Some(compact_limit_for_percent(window, percent)),
        model_auto_compact_token_limit_scope: Some(AutoCompactScope::Total),
    };
    context.validate().map_err(ServiceError::domain)?;
    Ok(context)
}

fn configured_context(context: Option<ProfileContext>) -> ProfileContext {
    let mut context = context.unwrap_or_default();
    if context.model_context_window.is_none() {
        context.model_context_window = Some(crate::model_catalog::DEFAULT_CONTEXT_WINDOW);
        context
            .model_auto_compact_token_limit
            .get_or_insert(compact_limit_for_percent(
                crate::model_catalog::DEFAULT_CONTEXT_WINDOW,
                80,
            ));
        context
            .model_auto_compact_token_limit_scope
            .get_or_insert(AutoCompactScope::Total);
    }
    context
}

fn catalog_matches_context(paths: &AppPaths, profile: &Profile) -> bool {
    let expected = configured_context(profile.context)
        .model_context_window
        .unwrap();
    let matches = || -> Option<bool> {
        let config = fs::read_to_string(&paths.codex_config).ok()?;
        let document = config.parse::<toml_edit::DocumentMut>().ok()?;
        let path = document.get("model_catalog_json")?.as_str()?;
        let bytes = fs::read(paths.codex_dir.join(path)).ok()?;
        let catalog: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let ids = models::cached_model_ids(&paths.model_cache_dir, profile.id);
        Some(crate::model_catalog::matches_relay_catalog(
            &catalog,
            &profile.model,
            &ids,
            expected,
        ))
    };
    matches().unwrap_or(false)
}

fn parse_context_window_k(input: &str) -> Result<u64, ServiceError> {
    const MIN_CONTEXT_WINDOW_TOKENS: u64 = 20;
    let input = input.trim();
    let mut parts = input.split('.');
    let whole = parts.next().ok_or_else(ServiceError::invalid_context)?;
    let fraction = parts.next();
    if parts.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ServiceError::invalid_context());
    }
    let whole_tokens = whole
        .parse::<u64>()
        .map_err(|_| ServiceError::invalid_context())?
        .checked_mul(1_000)
        .ok_or_else(ServiceError::invalid_context)?;
    let fraction_tokens = match fraction {
        None => 0,
        Some(fraction)
            if !fraction.is_empty()
                && fraction.len() <= 3
                && fraction.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            let value = fraction
                .parse::<u64>()
                .map_err(|_| ServiceError::invalid_context())?;
            value
                * match fraction.len() {
                    1 => 100,
                    2 => 10,
                    3 => 1,
                    _ => unreachable!(),
                }
        }
        Some(_) => return Err(ServiceError::invalid_context()),
    };
    let tokens = whole_tokens
        .checked_add(fraction_tokens)
        .ok_or_else(ServiceError::invalid_context)?;
    (tokens >= MIN_CONTEXT_WINDOW_TOKENS)
        .then_some(tokens)
        .ok_or_else(ServiceError::invalid_context)
}

fn format_context_window_k(tokens: u64) -> String {
    let whole = tokens / 1_000;
    let remainder = tokens % 1_000;
    if remainder == 0 {
        return whole.to_string();
    }
    let fraction = format!("{remainder:03}");
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

fn rounded_percent(value: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let percent = (u128::from(value) * 100 + u128::from(total) / 2) / u128::from(total);
    u64::try_from(percent).ok()
}

fn compact_limit_for_percent(window: u64, percent: u64) -> u64 {
    (u128::from(window) * u128::from(percent) / 100) as u64
}

fn context_summary(context: ProfileContext) -> String {
    let window = context
        .model_context_window
        .map(|value| format!("{}K 窗口", format_context_window_k(value)))
        .unwrap_or_else(|| "自动窗口".to_owned());
    let compact = match (
        context.model_auto_compact_token_limit,
        context.model_context_window,
    ) {
        (Some(limit), Some(window)) if window > 0 => {
            format!("压缩 {}%", rounded_percent(limit, window).unwrap_or(0))
        }
        _ => "自动压缩".to_owned(),
    };
    format!("{window} · 输出不限 · {compact}")
}

fn usage_period_from_name(value: &str) -> Result<UsagePeriod, ServiceError> {
    match value {
        "today" => Ok(UsagePeriod::Today),
        "last_7_days" => Ok(UsagePeriod::Last7Days),
        "last_30_days" => Ok(UsagePeriod::Last30Days),
        _ => Err(ServiceError::invalid_usage_period()),
    }
}

fn usage_period_name(period: UsagePeriod) -> &'static str {
    match period {
        UsagePeriod::Today => "today",
        UsagePeriod::Last7Days => "last_7_days",
        UsagePeriod::Last30Days => "last_30_days",
    }
}

fn format_compact_tokens(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    if value < 1_000_000 {
        return format!("{:.1}K", value as f64 / 1_000.0)
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned();
    }
    format!("{:.1}M", value as f64 / 1_000_000.0)
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn option(id: &str, label: &str, intent: ConfirmationIntent) -> ConfirmationOption {
    ConfirmationOption {
        id: id.to_owned(),
        label: label.to_owned(),
        intent,
    }
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("无法确定当前用户目录")]
    Paths,
    #[error("中转站数据无法读取或保存")]
    Profiles,
    #[error("中转站信息不完整：{0}")]
    Domain(String),
    #[error("找不到所选中转站")]
    NotFound,
    #[error("中转站标识无效")]
    InvalidProfileId,
    #[error("备份标识无效")]
    InvalidBackupId,
    #[error("没有可用的备份")]
    NoBackup,
    #[error("备份无法读取或恢复")]
    Backup,
    #[error("备份预览已过期，请重新读取后再恢复")]
    StaleBackupPreview,
    #[error("Codex 配置在操作期间发生变化，请重新点击“恢复官方登录”。")]
    StaleOfficialLogin,
    #[error("确认请求已失效，请重新操作")]
    InvalidConfirmation,
    #[error("内部状态暂时不可用，请重新操作")]
    Internal,
    #[error("Codex 配置不存在")]
    MissingConfig,
    #[error("Codex 配置不是有效的 UTF-8")]
    InvalidConfigEncoding,
    #[error("无法读取 Codex 配置")]
    Filesystem,
    #[error("当前 Codex 配置无法导入")]
    Config,
    #[error("无法安全地结束或重新打开 Codex Desktop")]
    Process,
    #[error("切换失败，未提交新配置")]
    Transaction,
    #[error("上下文窗口请输入不小于 0.02K 的有效数值")]
    InvalidContext,
    #[error("统计范围无效")]
    InvalidUsagePeriod,
    #[error("无法读取本地用量数据：{0}")]
    Usage(String),
    #[error("模型列表无法读取或刷新")]
    Models,
    #[error("巡检历史无法读取或保存")]
    RouteAudit,
    #[error("巡检历史由较新版本创建，当前版本不会覆盖")]
    RouteAuditFutureSchema,
}

impl ServiceError {
    fn paths(_error: impl std::fmt::Display) -> Self {
        Self::Paths
    }

    fn profiles(_error: impl std::fmt::Display) -> Self {
        Self::Profiles
    }

    fn domain(error: impl std::fmt::Display) -> Self {
        Self::Domain(error.to_string())
    }

    fn not_found(_profile_id: ProfileId) -> Self {
        Self::NotFound
    }

    fn invalid_profile_id() -> Self {
        Self::InvalidProfileId
    }

    fn invalid_backup_id() -> Self {
        Self::InvalidBackupId
    }

    fn no_backup() -> Self {
        Self::NoBackup
    }

    fn backup(_error: impl std::fmt::Display) -> Self {
        Self::Backup
    }

    fn stale_backup_preview() -> Self {
        Self::StaleBackupPreview
    }

    fn invalid_confirmation() -> Self {
        Self::InvalidConfirmation
    }

    fn internal() -> Self {
        Self::Internal
    }

    fn missing_config() -> Self {
        Self::MissingConfig
    }

    fn invalid_config_encoding() -> Self {
        Self::InvalidConfigEncoding
    }

    fn filesystem(_error: impl std::fmt::Display) -> Self {
        Self::Filesystem
    }

    fn config(_error: impl std::fmt::Display) -> Self {
        Self::Config
    }

    fn process(_error: impl std::fmt::Display) -> Self {
        Self::Process
    }

    fn transaction(_error: impl std::fmt::Display) -> Self {
        Self::Transaction
    }

    fn invalid_context() -> Self {
        Self::InvalidContext
    }

    fn invalid_usage_period() -> Self {
        Self::InvalidUsagePeriod
    }

    fn usage(error: impl std::fmt::Display) -> Self {
        Self::Usage(error.to_string())
    }

    fn models(_error: impl std::fmt::Display) -> Self {
        Self::Models
    }

    fn route_audit(_error: impl std::fmt::Display) -> Self {
        Self::RouteAudit
    }

    fn route_audit_future_schema() -> Self {
        Self::RouteAuditFutureSchema
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> (tempfile::TempDir, AppService) {
        let home = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_home(home.path());
        (home, AppService::with_paths(paths.clone(), paths))
    }

    fn draft(name: &str) -> ProfileDraft {
        ProfileDraft {
            name: name.to_owned(),
            base_url: "https://relay.example/v1".to_owned(),
            api_key: Some("sk-v2-test".to_owned()),
            clear_api_key: false,
            model: "gpt-5.2-codex".to_owned(),
            review_model: None,
            fetched_models: None,
        }
    }

    fn route_audit_success(profile_id: &str, checked_at_unix_ms: u64) -> RouteAuditResultDraft {
        RouteAuditResultDraft {
            profile_id: profile_id.to_owned(),
            result: RouteAuditResultKind::Success,
            model_count: Some(3),
            model_check_duration_ms: Some(25),
            checked_at_unix_ms,
            error_category: None,
        }
    }

    #[test]
    fn switching_relays_backs_up_external_edits_without_an_import_or_overwrite_prompt() {
        let (_home, service) = service();
        let first = service.create_profile(draft("Relay A")).unwrap();
        let second = service.create_profile(draft("Relay B")).unwrap();
        let document = service.store().load().unwrap();
        let activation_for = |id: &str| {
            document
                .get(id.parse().unwrap())
                .unwrap()
                .activation()
                .unwrap()
        };
        let manager = TransactionManager::new(service.paths.clone());
        manager
            .apply(&activation_for(&first.id), ConflictPolicy::Reject)
            .unwrap();
        let external = fs::read_to_string(&service.paths.codex_config)
            .unwrap()
            .replace("gpt-5.2-codex", "externally-selected-model");
        let external = format!("approval_policy = \"on-request\"\n{external}");
        durable_fs::atomic_write(&service.paths.codex_config, external.as_bytes()).unwrap();

        // Exercise the same continuation used when Codex is running, without controlling
        // any real desktop or CLI process in the test environment.
        let token = service.remember(PendingConfirmation::Process {
            activation: activation_for(&second.id),
            desktop_executable: None,
            desktop_only: false,
        });
        let response = service
            .continue_apply(token, "apply_anyway".to_owned())
            .unwrap();
        assert!(
            matches!(response, ApplyResponse::Applied { .. }),
            "a switch must not ask the user to import or overwrite the current configuration"
        );
        let response = serde_json::to_value(response).unwrap();
        assert_eq!(response["activeProfileId"], second.id);
        assert!(response["restartRequired"].is_boolean());
        let config = fs::read_to_string(&service.paths.codex_config).unwrap();
        assert!(config.contains("approval_policy = \"on-request\""));
        assert!(config.contains(&provider_id_for_profile(second.id.parse().unwrap())));
        assert!(!config.contains("externally-selected-model"));
        assert!(manager.list_backups().unwrap().iter().any(|backup| {
            fs::read(
                service
                    .paths
                    .backups_dir
                    .join(backup.id.to_string())
                    .join("config.toml"),
            )
            .is_ok_and(|contents| contents == external.as_bytes())
        }));
    }

    #[test]
    fn official_login_keeps_saved_profiles_and_clears_active_status() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Saved relay")).unwrap();
        let manager = TransactionManager::new(service.paths.clone());
        let profiles = fs::read(&service.paths.profiles).unwrap();
        let response = service
            .restore_official_login(&manager.live_revision().unwrap(), false, None)
            .unwrap();
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["kind"], "official_login_restored");
        assert!(!value.to_string().contains("sk-v2-test"));
        assert_eq!(fs::read(&service.paths.profiles).unwrap(), profiles);
        let bootstrap = service.bootstrap().unwrap();
        assert!(bootstrap.official_login_active);
        assert_eq!(bootstrap.profiles[0].id, created.id);
        assert!(!bootstrap.profiles[0].is_active);
        assert!(bootstrap.profiles[0].has_api_key);
    }

    #[test]
    fn official_login_confirmation_can_be_cancelled_or_continued_without_process_control() {
        let (_home, service) = service();
        let manager = TransactionManager::new(service.paths.clone());
        let pending = || PendingConfirmation::OfficialLoginProcess {
            live_revision: manager.live_revision().unwrap(),
            desktop_executable: None,
            desktop_only: false,
        };
        let token = service.remember(pending());
        service.dismiss_confirmation(token.clone()).unwrap();
        assert!(matches!(
            service.continue_apply(token, "restore_official_anyway".to_owned()),
            Err(ServiceError::InvalidConfirmation)
        ));
        assert!(!service.paths.codex_config.exists());
        let token = service.remember(pending());
        assert!(matches!(
            service
                .continue_apply(token, "restore_official_anyway".to_owned())
                .unwrap(),
            ApplyResponse::OfficialLoginRestored { .. }
        ));
    }

    #[test]
    fn saved_profiles_never_expose_api_keys_in_bootstrap() {
        let (_home, service) = service();

        let created = service.create_profile(draft("Relay A")).unwrap();
        let bootstrap = service.bootstrap().unwrap();

        assert!(created.has_api_key);
        assert_eq!(bootstrap.profiles.len(), 1);
        assert!(bootstrap.profiles[0].has_api_key);
        assert!(!format!("{bootstrap:?}").contains("sk-v2-test"));
    }

    #[test]
    fn updating_without_a_key_preserves_the_saved_secret() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let mut update = draft("Relay B");
        update.api_key = None;

        let updated = service.update_profile(created.id, update).unwrap();

        assert_eq!(updated.name, "Relay B");
        assert!(updated.has_api_key);
    }

    #[test]
    fn a_new_relay_url_cannot_inherit_a_saved_key() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let mut update = draft("Relay A");
        update.api_key = None;
        update.base_url = "http://127.0.0.1:1/v1".into();
        let lookup = ModelLookup {
            base_url: update.base_url.clone(),
            api_key: None,
            clear_api_key: false,
        };
        assert!(
            service
                .refresh_models(Some(created.id.clone()), lookup)
                .is_err()
        );
        assert!(
            service
                .update_profile(created.id.clone(), update.clone())
                .is_err()
        );
        update.clear_api_key = true;
        assert!(
            !service
                .update_profile(created.id, update)
                .unwrap()
                .has_api_key
        );
    }

    #[test]
    fn explicit_clear_removes_a_saved_api_key() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let mut update = draft("Relay A");
        update.api_key = None;
        update.clear_api_key = true;

        let updated = service.update_profile(created.id.clone(), update).unwrap();

        assert!(!updated.has_api_key);
        let document = service.store().load().unwrap();
        let profile = document.get(created.id.parse().unwrap()).unwrap();
        assert!(profile.api_key.is_none());
    }

    #[test]
    fn bootstrap_reads_profiles_from_the_shared_v1_data_directory() {
        let (home, service) = service();
        let legacy = ProfileStore::new(home.path().join(".codex-switch/profiles.toml"));
        let mut document = ProfilesDocument::default();
        document
            .insert(profile_from_draft(ProfileId::new(), None, draft("Legacy")).unwrap())
            .unwrap();
        legacy.save(&document).unwrap();

        let bootstrap = service.bootstrap().unwrap();

        assert_eq!(bootstrap.profiles[0].name, "Legacy");
        assert!(home.path().join(".codex-switch/profiles.toml").exists());
    }

    #[test]
    fn live_connection_beats_a_stale_but_matching_transaction_state() {
        let (_home, service) = service();
        let mut first = profile_from_draft(ProfileId::new(), None, draft("Relay A")).unwrap();
        let mut second = profile_from_draft(ProfileId::new(), None, draft("Relay B")).unwrap();
        first.context = None;
        second.context = None;

        let mut document = ProfilesDocument::default();
        document.insert(first.clone()).unwrap();
        document.insert(second.clone()).unwrap();
        service.store().save(&document).unwrap();

        let config = r#"
model_provider = "relay"
model = "gpt-5.2-codex"

[model_providers.relay]
name = "Relay B"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        durable_fs::atomic_write(&service.paths.codex_config, config.as_bytes()).unwrap();
        durable_fs::atomic_write(
            &service.paths.codex_auth,
            br#"{"OPENAI_API_KEY":"sk-v2-test"}"#,
        )
        .unwrap();
        TransactionManager::new(service.paths.clone())
            .adopt_current(Some(first.id))
            .unwrap();

        assert_eq!(service.active_profile_id(&document), Some(second.id));
    }

    #[test]
    fn active_profile_reports_saved_changes_as_pending_until_reapplied() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        TransactionManager::new(service.paths.clone())
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();

        let applied = service.bootstrap().unwrap().profiles.remove(0);
        assert!(applied.is_active);
        assert_eq!(applied.apply_state, ProfileApplyState::Applied);

        let mut update = draft("Relay A");
        update.model = "gpt-5.6-sol".to_owned();
        let pending = service.update_profile(created.id, update).unwrap();
        assert!(pending.is_active);
        assert_eq!(pending.apply_state, ProfileApplyState::PendingChanges);

        let document = service.store().load().unwrap();
        TransactionManager::new(service.paths.clone())
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        let reapplied = service.bootstrap().unwrap().profiles.remove(0);
        assert_eq!(reapplied.apply_state, ProfileApplyState::Applied);
    }

    #[test]
    fn active_profile_distinguishes_external_drift_from_saved_changes() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        TransactionManager::new(service.paths.clone())
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        let external_config = fs::read_to_string(&service.paths.codex_config)
            .unwrap()
            .replace("model = \"gpt-5.2-codex\"", "model = \"external-model\"");
        durable_fs::atomic_write(&service.paths.codex_config, external_config.as_bytes()).unwrap();

        let drifted = service.bootstrap().unwrap().profiles.remove(0);

        assert!(drifted.is_active);
        assert_eq!(drifted.apply_state, ProfileApplyState::ExternalDrift);
    }

    #[test]
    fn legacy_pre_context_state_reports_context_differences_as_unknown() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        let manager = TransactionManager::new(service.paths.clone());
        manager
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();

        let config = fs::read_to_string(&service.paths.codex_config).unwrap();
        let auth = fs::read(&service.paths.codex_auth).unwrap();
        let projection = codex_config::relevant_projection(&config, Some(&auth)).unwrap();
        let mut state = manager.load_state().unwrap().unwrap();
        state.relevant_fingerprint =
            codex_config::pre_context_relevant_fingerprint(&projection).unwrap();
        durable_fs::atomic_write(
            &service.paths.state,
            &serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();

        let external_config = codex_config::patch_context_settings(
            &config,
            codex_config::ContextSettings {
                model_context_window: Some(272_000),
                model_auto_compact_token_limit: Some(217_600),
                model_auto_compact_token_limit_scope: Some(AutoCompactScope::Total),
            },
        )
        .unwrap();
        durable_fs::atomic_write(&service.paths.codex_config, external_config.as_bytes()).unwrap();

        let summary = service.bootstrap().unwrap().profiles.remove(0);

        assert!(summary.is_active);
        assert_eq!(summary.apply_state, ProfileApplyState::Unknown);
    }

    #[test]
    fn unreadable_live_credentials_report_an_unknown_apply_state() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        TransactionManager::new(service.paths.clone())
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        durable_fs::atomic_write(&service.paths.codex_auth, b"not-json").unwrap();

        let summary = service.bootstrap().unwrap().profiles.remove(0);

        assert!(summary.is_active);
        assert_eq!(summary.apply_state, ProfileApplyState::Unknown);
    }

    #[test]
    fn profile_summary_serializes_the_apply_state_contract() {
        for (apply_state, expected) in [
            (ProfileApplyState::Inactive, "inactive"),
            (ProfileApplyState::Applied, "applied"),
            (ProfileApplyState::PendingChanges, "pending_changes"),
            (ProfileApplyState::ExternalDrift, "external_drift"),
            (ProfileApplyState::Unknown, "unknown"),
        ] {
            let value = serde_json::to_value(ProfileSummary {
                id: "profile-id".to_owned(),
                name: "Relay A".to_owned(),
                base_url: "https://relay.example/v1".to_owned(),
                model: "gpt-5.2-codex".to_owned(),
                review_model: None,
                has_api_key: true,
                is_active: apply_state != ProfileApplyState::Inactive,
                apply_state,
            })
            .unwrap();

            assert_eq!(value["applyState"], expected);
            assert!(value.get("isApplied").is_none());
        }
    }

    #[test]
    fn backup_preview_json_is_redacted_and_has_a_stable_shape() {
        let (_home, service) = service();
        let mut first_draft = draft("Relay Secret");
        first_draft.base_url = "https://secret-url-sentinel.example/v1".to_owned();
        first_draft.api_key = Some("sk-secret-preview-sentinel".to_owned());
        let first = service.create_profile(first_draft).unwrap();
        let second = service.create_profile(draft("Relay B")).unwrap();
        let document = service.store().load().unwrap();
        let manager = TransactionManager::new(service.paths.clone());
        manager
            .apply(
                &document
                    .get(first.id.parse().unwrap())
                    .unwrap()
                    .activation()
                    .unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        let captured_first = manager
            .apply(
                &document
                    .get(second.id.parse().unwrap())
                    .unwrap()
                    .activation()
                    .unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap()
            .backup;

        let view = service
            .load_backup_preview(captured_first.id.to_string())
            .unwrap();
        let value = serde_json::to_value(&view).unwrap();
        let serialized = serde_json::to_string(&value).unwrap();
        let key_hash = codex_config::relevant_projection(
            "",
            Some(br#"{"OPENAI_API_KEY":"sk-secret-preview-sentinel"}"#),
        )
        .unwrap()
        .auth_api_key_sha256
        .unwrap();

        assert!(!serialized.contains("sk-secret-preview-sentinel"));
        assert!(!serialized.contains("secret-url-sentinel"));
        assert!(!serialized.contains(&key_hash));
        assert_eq!(value["target"]["baseUrlConfigured"], true);
        assert!(value["target"].get("baseUrl").is_none());
        for field in ["config", "auth", "state", "catalog"] {
            assert!(value["fileChanges"][field].is_boolean());
        }
        assert_eq!(value["activeProfile"]["id"], first.id);
        assert_eq!(value["activeProfile"]["name"], "Relay Secret");
        assert!(value["liveRevision"].is_string());

        let center = serde_json::to_value(service.load_backup_center().unwrap()).unwrap();
        let summary = &center["backups"][0];
        assert!(summary["configPresent"].is_boolean());
        assert!(summary["authPresent"].is_boolean());
        assert!(summary["statePresent"].is_boolean());
        assert!(summary["catalogPresent"].is_boolean());
    }

    #[test]
    fn backup_restore_confirmation_keeps_the_selected_id() {
        let (_home, service) = service();
        let original_config = b"model = \"original-model\"\n";
        durable_fs::atomic_write(&service.paths.codex_config, original_config).unwrap();
        let first = service.create_profile(draft("Relay A")).unwrap();
        let second = service.create_profile(draft("Relay B")).unwrap();
        let third = service.create_profile(draft("Relay C")).unwrap();
        let document = service.store().load().unwrap();
        let manager = TransactionManager::new(service.paths.clone());
        let selected = manager
            .apply(
                &document
                    .get(first.id.parse().unwrap())
                    .unwrap()
                    .activation()
                    .unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap()
            .backup;
        manager
            .apply(
                &document
                    .get(second.id.parse().unwrap())
                    .unwrap()
                    .activation()
                    .unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        let preview = manager.preview_backup(selected.id).unwrap();
        let live_before_confirmation = [
            service.paths.codex_config.clone(),
            service.paths.codex_auth.clone(),
            service.paths.state.clone(),
            service.paths.managed_model_catalog.clone(),
        ]
        .map(|path| {
            let contents = durable_fs::read_optional(&path).unwrap();
            (path, contents)
        });
        let token = service.remember(PendingConfirmation::RestoreProcess {
            backup_id: selected.id,
            live_revision: preview.live_revision,
            desktop_executable: None,
            desktop_only: false,
        });

        manager
            .apply(
                &document
                    .get(third.id.parse().unwrap())
                    .unwrap()
                    .activation()
                    .unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        for (path, contents) in live_before_confirmation {
            match contents {
                Some(contents) => durable_fs::atomic_write(&path, &contents).unwrap(),
                None => durable_fs::atomic_remove(&path).unwrap(),
            }
        }

        let response = service
            .continue_apply(token, "restore_anyway".to_owned())
            .unwrap();

        assert!(matches!(response, ApplyResponse::Restored { .. }));
        assert_eq!(
            fs::read(&service.paths.codex_config).unwrap(),
            original_config
        );
    }

    #[test]
    fn selected_restore_rejects_a_stale_backup_preview() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        let backup = TransactionManager::new(service.paths.clone())
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap()
            .backup;
        let preview = service.load_backup_preview(backup.id.to_string()).unwrap();
        durable_fs::atomic_write(
            &service.paths.codex_config,
            b"model = \"changed-after-preview\"\n",
        )
        .unwrap();

        let error = service
            .prepare_backup_restore(backup.id.to_string(), preview.live_revision)
            .unwrap_err();

        assert!(matches!(error, ServiceError::StaleBackupPreview));
    }

    #[test]
    fn prepare_restore_accepts_legacy_backup_without_catalog_metadata() {
        let (_home, service) = service();
        let original_config = b"model = \"gpt-5.6-sol\"\n";
        let original_auth = br#"{"OPENAI_API_KEY":"sk-old"}"#;
        durable_fs::atomic_write(&service.paths.codex_config, original_config).unwrap();
        durable_fs::atomic_write(&service.paths.codex_auth, original_auth).unwrap();

        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        let activation = document.get(profile_id).unwrap().activation().unwrap();
        let applied = TransactionManager::new(service.paths.clone())
            .apply(&activation, ConflictPolicy::Reject)
            .unwrap();
        let manifest_path = service
            .paths
            .backups_dir
            .join(applied.backup.id.to_string())
            .join("manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        manifest
            .as_object_mut()
            .expect("backup manifest must be an object")
            .remove("catalog");
        durable_fs::atomic_write(
            &manifest_path,
            &serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let response = service.prepare_restore().unwrap();
        let response = match response {
            ApplyResponse::RequiresConfirmation { confirmation } => service
                .continue_apply(confirmation.token, "restore_anyway".to_owned())
                .unwrap(),
            response => response,
        };

        assert!(matches!(response, ApplyResponse::Restored { .. }));
        assert_eq!(
            fs::read(&service.paths.codex_config).unwrap(),
            original_config
        );
        assert_eq!(fs::read(&service.paths.codex_auth).unwrap(), original_auth);
        assert!(!service.paths.managed_model_catalog.exists());
    }

    #[test]
    fn context_draft_uses_explicit_window_and_compact_limit() {
        let context = context_from_draft(ContextDraft {
            use_defaults: false,
            window_k: "272".to_owned(),
            compact_percent: 80,
        })
        .unwrap();

        assert_eq!(context.model_context_window, Some(272_000));
        assert_eq!(context.model_auto_compact_token_limit, Some(217_600));
        assert_eq!(
            context.model_auto_compact_token_limit_scope,
            Some(AutoCompactScope::Total)
        );
    }

    #[test]
    fn active_profile_can_restore_defaults_from_malformed_context_fields() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        TransactionManager::new(service.paths.clone())
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        let config = fs::read_to_string(&service.paths.codex_config).unwrap();
        let malformed = config
            .replace(
                "model_context_window = 128000",
                "model_context_window = \"large\"",
            )
            .replace(
                "model_auto_compact_token_limit = 102400",
                "model_auto_compact_token_limit = false",
            )
            .replace(
                "model_auto_compact_token_limit_scope = \"total\"",
                "model_auto_compact_token_limit_scope = 42",
            );
        durable_fs::atomic_write(&service.paths.codex_config, malformed.as_bytes()).unwrap();

        let response = service
            .save_context(
                created.id,
                ContextDraft {
                    use_defaults: true,
                    window_k: String::new(),
                    compact_percent: 80,
                },
            )
            .unwrap();
        // CI may go straight to the conflict prompt when Codex is not running.
        let response = match response {
            ApplyResponse::RequiresConfirmation { confirmation }
                if confirmation
                    .options
                    .iter()
                    .any(|option| option.id == "sync_anyway") =>
            {
                service
                    .continue_apply(confirmation.token, "sync_anyway".to_owned())
                    .unwrap()
            }
            response => response,
        };
        let response = match response {
            ApplyResponse::RequiresConfirmation { confirmation } => service
                .continue_apply(confirmation.token, "preserve_external_and_sync".to_owned())
                .unwrap(),
            response => response,
        };
        let ApplyResponse::ContextSaved { context, .. } = response else {
            panic!("expected restored context to be saved");
        };
        assert!(!context.use_defaults);
        assert_eq!(context.window_k, "128");
        assert!(context.is_active);
        assert_eq!(context.sync_state, "synced");
        let restored = fs::read_to_string(&service.paths.codex_config).unwrap();
        assert!(restored.contains("model_context_window = 128000"));
        assert!(restored.contains("model_auto_compact_token_limit = 102400"));
        assert!(restored.contains("model_auto_compact_token_limit_scope = \"total\""));
    }

    #[test]
    fn a_new_profile_explicitly_restores_codex_context_defaults_on_apply() {
        let profile = profile_from_draft(ProfileId::new(), None, draft("Relay A")).unwrap();

        assert_eq!(profile.context, Some(configured_context(None)));
    }

    #[test]
    fn credential_store_drift_does_not_report_a_relay_as_applied() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        TransactionManager::new(service.paths.clone())
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        let original = fs::read_to_string(&service.paths.codex_config).unwrap();
        let auth = fs::read(&service.paths.codex_auth).unwrap();
        for store in ["keyring", "auto"] {
            let config = original.replace(
                "cli_auth_credentials_store = \"file\"",
                &format!("cli_auth_credentials_store = \"{store}\""),
            );
            fs::write(&service.paths.codex_config, config).unwrap();
            assert!(
                !service.check_applied(created.id.clone()).unwrap(),
                "{store}"
            );
            assert_eq!(
                service.bootstrap().unwrap().profiles[0].apply_state,
                ProfileApplyState::ExternalDrift,
                "{store}"
            );
        }
        fs::write(&service.paths.codex_config, original).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&auth).unwrap();
        value["auth_mode"] = serde_json::json!("chatgpt");
        fs::write(
            &service.paths.codex_auth,
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(!service.check_applied(created.id).unwrap());
        assert_eq!(
            service.bootstrap().unwrap().profiles[0].apply_state,
            ProfileApplyState::ExternalDrift
        );
    }

    #[test]
    fn check_applied_is_read_only_and_detects_context_catalog_and_model_drift() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        let manager = TransactionManager::new(service.paths.clone());
        manager
            .apply(
                &document.get(profile_id).unwrap().activation().unwrap(),
                ConflictPolicy::Reject,
            )
            .unwrap();
        let files = [
            &service.paths.codex_config,
            &service.paths.codex_auth,
            &service.paths.managed_model_catalog,
            &service.paths.profiles,
            &service.paths.state,
        ];
        let before: Vec<_> = files
            .iter()
            .map(|path| {
                (
                    fs::read(path).unwrap(),
                    fs::metadata(path).unwrap().modified().unwrap(),
                )
            })
            .collect();
        let backups = fs::read_dir(&service.paths.backups_dir).unwrap().count();
        for _ in 0..2 {
            assert!(service.check_applied(created.id.clone()).unwrap());
        }
        for (path, (bytes, modified)) in files.iter().zip(before.iter()) {
            assert_eq!(fs::read(path).unwrap(), *bytes);
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), *modified);
        }
        assert_eq!(
            fs::read_dir(&service.paths.backups_dir).unwrap().count(),
            backups
        );

        let mut catalog: serde_json::Value = serde_json::from_slice(&before[2].0).unwrap();
        catalog["models"][0]["effective_context_window_percent"] = serde_json::json!(90);
        fs::write(
            &service.paths.managed_model_catalog,
            serde_json::to_vec(&catalog).unwrap(),
        )
        .unwrap();
        assert!(!service.check_applied(created.id.clone()).unwrap());
        fs::write(&service.paths.managed_model_catalog, &before[2].0).unwrap();

        for field in ["input_modalities", "supported_reasoning_levels"] {
            let mut catalog: serde_json::Value = serde_json::from_slice(&before[2].0).unwrap();
            catalog["models"][0][field]
                .as_array_mut()
                .unwrap()
                .retain(|value| {
                    if field == "input_modalities" {
                        value != "image"
                    } else {
                        value["effort"] != "ultra"
                    }
                });
            fs::write(
                &service.paths.managed_model_catalog,
                serde_json::to_vec(&catalog).unwrap(),
            )
            .unwrap();
            assert!(
                !service.check_applied(created.id.clone()).unwrap(),
                "{field}"
            );
            assert_eq!(
                service.load_context(created.id.clone()).unwrap().sync_state,
                "unsynced"
            );
        }
        fs::write(&service.paths.managed_model_catalog, &before[2].0).unwrap();

        let config = String::from_utf8(before[0].0.clone()).unwrap();
        fs::write(
            &service.paths.codex_config,
            config.replace("128000", "512000"),
        )
        .unwrap();
        assert!(!service.check_applied(created.id.clone()).unwrap());
        fs::write(
            &service.paths.codex_config,
            config.replace("gpt-5.2-codex", "other-model"),
        )
        .unwrap();
        assert!(!service.check_applied(created.id).unwrap());
    }

    #[test]
    fn model_discovery_needs_only_a_connection_and_caches_on_save() {
        let (_home, service) = service();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", server.server_addr().to_ip().unwrap());
        let handle = std::thread::spawn(move || {
            for (key, ids) in [
                (
                    "Bearer sk-v2-test",
                    r#"{"data":[{"id":"second"},{"id":"first"}]}"#,
                ),
                (
                    "Bearer sk-v2-test",
                    r#"{"data":[{"id":"second"},{"id":"third"}]}"#,
                ),
                ("Bearer sk-new", r#"{"data":[{"id":"other"}]}"#),
            ] {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/v1/models");
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|h| h.field.equiv("Authorization") && h.value.as_str() == key)
                );
                request
                    .respond(tiny_http::Response::from_string(ids))
                    .unwrap();
            }
        });
        let lookup = |key: Option<&str>| ModelLookup {
            base_url: base_url.clone(),
            api_key: key.map(str::to_owned),
            clear_api_key: false,
        };
        let result = service
            .refresh_models(None, lookup(Some("sk-v2-test")))
            .unwrap();
        assert_eq!(result.models, ["first", "second"]);
        assert!(!service.paths.profiles.exists());
        assert!(!service.paths.model_cache_dir.exists());
        let mut form = draft("Relay");
        form.base_url = base_url.clone();
        form.model = "second".into();
        form.fetched_models = Some(result.models);
        let created = service.create_profile(form.clone()).unwrap();
        let cached = || {
            models::cached_model_ids(&service.paths.model_cache_dir, created.id.parse().unwrap())
        };
        assert_eq!(cached(), ["first", "second"]);
        assert!(!service.paths.codex_config.exists());
        let id = Some(created.id.clone());
        let mut cleared = lookup(None);
        cleared.clear_api_key = true;
        assert!(service.refresh_models(id.clone(), cleared).is_err());
        service.refresh_models(id.clone(), lookup(None)).unwrap();
        assert_eq!(cached(), ["second", "third"]);
        let result = service.refresh_models(id, lookup(Some("sk-new"))).unwrap();
        assert_eq!(cached(), ["second", "third"]);
        form.api_key = Some("sk-new".into());
        form.fetched_models = Some(result.models);
        service.update_profile(created.id.clone(), form).unwrap();
        assert_eq!(cached(), ["other"]);
        handle.join().unwrap();
    }

    #[test]
    fn relay_model_cache_is_selectable_after_apply_and_context_changes() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id = created.id.parse().unwrap();
        let activation = service
            .store()
            .load()
            .unwrap()
            .get(profile_id)
            .unwrap()
            .activation()
            .unwrap();
        let manager = TransactionManager::new(service.paths.clone());
        manager.apply(&activation, ConflictPolicy::Reject).unwrap();
        assert!(service.check_applied(created.id.clone()).unwrap());
        let ids = vec![
            "second".to_owned(),
            "third".to_owned(),
            activation.model.clone(),
        ];
        models::save_cache(
            &service.paths.model_cache_dir,
            &models::ModelCache::new(profile_id, ids),
        )
        .unwrap();
        let pending = service.load_context(created.id.clone()).unwrap();
        assert_eq!(pending.sync_state, "unsynced");
        assert!(pending.catalog_pending);
        assert!(!service.check_applied(created.id.clone()).unwrap());
        manager.apply(&activation, ConflictPolicy::Reject).unwrap();
        let catalog = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(&service.paths.managed_model_catalog).unwrap())
                .unwrap()
        };
        let applied = catalog();
        let entries = applied["models"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["slug"], activation.model);
        assert_eq!(entries[1]["slug"], "second");
        assert_eq!(entries[2]["slug"], "third");
        assert!(
            entries
                .iter()
                .all(|entry| entry["visibility"] == "list" && entry["supported_in_api"] == true)
        );
        assert!(service.check_applied(created.id).unwrap());
        manager
            .update_context(codex_config::ContextSettings {
                model_context_window: Some(256_000),
                ..Default::default()
            })
            .unwrap();
        assert!(
            catalog()["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["context_window"] == 256_000)
        );
    }

    #[test]
    fn model_cache_on_import_tracks_the_connection_not_just_the_uuid() {
        let (_home, service) = service();
        let mut original = draft("Relay");
        original.fetched_models = Some(vec!["original".into()]);
        let created = service.create_profile(original).unwrap();
        let id = created.id.parse().unwrap();
        let saved = service.store().load().unwrap();
        let activation = saved.get(id).unwrap().activation().unwrap();
        TransactionManager::new(service.paths.clone())
            .apply(&activation, ConflictPolicy::Reject)
            .unwrap();
        let cached = || models::cached_model_ids(&service.paths.model_cache_dir, id);
        service.import_current().unwrap();
        assert_eq!(cached(), ["original"]);

        for change_url in [true, false] {
            let mut edited = draft("Relay");
            if change_url {
                edited.base_url = "https://other.example/v1".into();
            } else {
                edited.api_key = Some("sk-other".into());
            }
            edited.fetched_models = Some(vec!["other".into()]);
            service.update_profile(created.id.clone(), edited).unwrap();
            assert_eq!(cached(), ["other"]);
            assert_eq!(service.import_current().unwrap().id, created.id);
            assert!(
                models::load_cache(&service.paths.model_cache_dir, id)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn model_cache_refreshes_cannot_finish_out_of_order() {
        let (_home, service) = service();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut form = draft("Relay");
        form.base_url = format!("http://{}/v1", server.server_addr().to_ip().unwrap());
        let profile = service.create_profile(form).unwrap();
        let refresh = || {
            let lookup = ModelLookup {
                base_url: profile.base_url.clone(),
                api_key: None,
                clear_api_key: false,
            };
            service
                .refresh_models(Some(profile.id.clone()), lookup)
                .unwrap()
        };
        let receive = || {
            server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(refresh);
            let pending = receive();
            assert!(service.operations.try_lock().is_ok());
            let second = scope.spawn(refresh);
            assert!(
                server
                    .recv_timeout(Duration::from_millis(200))
                    .unwrap()
                    .is_none()
            );
            pending
                .respond(tiny_http::Response::from_string(
                    r#"{"data":[{"id":"old"}]}"#,
                ))
                .unwrap();
            receive()
                .respond(tiny_http::Response::from_string(
                    r#"{"data":[{"id":"new"}]}"#,
                ))
                .unwrap();
            assert_eq!(first.join().unwrap().models, ["old"]);
            assert_eq!(second.join().unwrap().models, ["new"]);
        });
        let id = profile.id.parse().unwrap();
        assert_eq!(
            models::cached_model_ids(&service.paths.model_cache_dir, id),
            ["new"]
        );
    }

    #[test]
    fn changing_a_saved_connection_invalidates_its_model_cache() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        models::save_cache(
            &service.paths.model_cache_dir,
            &models::ModelCache {
                schema_version: 1,
                profile_id,
                fetched_at_ms: 1,
                models: vec!["glm-5.3".to_owned()],
            },
        )
        .unwrap();

        let mut update = draft("Relay A");
        update.base_url = "https://changed.example/v1".to_owned();
        service.update_profile(created.id, update).unwrap();

        assert!(
            models::load_cache(&service.paths.model_cache_dir, profile_id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn deep_validation_serializes_only_safe_result_metadata_and_does_not_mutate_state() {
        let (_home, service) = service();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            request
                .respond(tiny_http::Response::from_string(
                    r#"{"id":"secret-response-id","object":"response","status":"completed","output":[{"text":"secret-generated-output"}],"usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}"#,
                ))
                .unwrap();
        });
        let mut profile = draft("Relay A");
        profile.base_url = format!("http://{address}/v1/");
        profile.api_key = Some("sk-service-probe-secret".to_owned());
        profile.model = "secret-model-sentinel".to_owned();
        let created = service.create_profile(profile).unwrap();

        let view = service.deep_validate_profile(created.id).unwrap();
        handle.join().unwrap();
        let value = serde_json::to_value(&view).unwrap();
        let serialized = serde_json::to_string(&value).unwrap();

        assert_eq!(value["status"], "success");
        assert!(value["requestDurationMs"].is_u64());
        assert!(value["checkedAtUnixMs"].as_u64().unwrap() > 0);
        assert!(value.get("errorCategory").is_none());
        assert_eq!(value["usage"]["inputTokens"], 3);
        assert_eq!(value["usage"]["outputTokens"], 1);
        assert_eq!(value["usage"]["totalTokens"], 4);
        for secret in [
            "sk-service-probe-secret",
            &address.to_string(),
            "secret-response-id",
            "secret-generated-output",
            "secret-model-sentinel",
        ] {
            assert!(!serialized.contains(secret));
            assert!(!format!("{view:?}").contains(secret));
        }
        assert!(!service.paths.state.exists());
        assert!(!service.paths.model_cache_dir.exists());
    }

    #[test]
    fn failed_deep_validation_has_a_safe_category_and_no_usage() {
        let (_home, service) = service();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            request
                .respond(
                    tiny_http::Response::from_string("secret unauthorized response")
                        .with_status_code(401),
                )
                .unwrap();
        });
        let mut profile = draft("Relay A");
        profile.base_url = format!("http://{address}/v1");
        let created = service.create_profile(profile).unwrap();

        let view = service.deep_validate_profile(created.id).unwrap();
        handle.join().unwrap();
        let value = serde_json::to_value(&view).unwrap();
        let serialized = serde_json::to_string(&value).unwrap();

        assert_eq!(value["status"], "failed");
        assert_eq!(value["errorCategory"], "unauthorized");
        assert!(value.get("usage").is_none());
        assert!(!serialized.contains("secret unauthorized response"));
    }

    #[test]
    fn route_audit_results_round_trip_without_secrets_and_detect_profile_changes() {
        let (_home, service) = service();
        let mut saved = draft("Relay Audit");
        saved.base_url = "https://secret-audit-route.example/v1".to_owned();
        saved.api_key = Some("sk-secret-audit-key".to_owned());
        saved.model = "secret-audit-model".to_owned();
        let created = service.create_profile(saved).unwrap();
        let now = current_unix_time_ms();
        let missing_profile_id = ProfileId::new().to_string();

        let history = service
            .save_route_audit_results(vec![
                route_audit_success(&created.id, now),
                RouteAuditResultDraft {
                    profile_id: missing_profile_id,
                    result: RouteAuditResultKind::Stopped,
                    model_count: None,
                    model_check_duration_ms: None,
                    checked_at_unix_ms: now,
                    error_category: None,
                },
            ])
            .unwrap();

        assert_eq!(history.stale_after_ms, route_audit_store::STALE_AFTER_MS);
        assert_eq!(history.results.len(), 1);
        assert!(!history.results[0].stale);
        let serialized = serde_json::to_string(&history).unwrap();
        let raw = fs::read_to_string(&service.paths.route_audit_results).unwrap();
        for secret in [
            "secret-audit-route",
            "sk-secret-audit-key",
            "secret-audit-model",
        ] {
            assert!(!serialized.contains(secret));
            assert!(!raw.contains(secret));
        }
        assert!(!serialized.contains("profileRevision"));
        assert!(!serialized.contains("revisionKeyId"));

        let mut renamed = ProfileDraft {
            name: "Relay Audit Renamed".to_owned(),
            base_url: "https://secret-audit-route.example/v1".to_owned(),
            api_key: None,
            clear_api_key: false,
            model: "secret-audit-model".to_owned(),
            review_model: None,
            fetched_models: None,
        };
        service
            .update_profile(created.id.clone(), renamed.clone())
            .unwrap();
        assert!(!service.load_route_audit_results().unwrap().results[0].stale);

        renamed.model = "changed-model".to_owned();
        service.update_profile(created.id, renamed).unwrap();
        let changed = service.load_route_audit_results().unwrap();
        assert!(changed.results[0].stale);
        assert!(matches!(
            changed.results[0].stale_reasons.as_slice(),
            [RouteAuditStaleReason::ProfileChanged]
        ));
    }

    #[test]
    fn route_audit_results_mark_expired_unverifiable_and_missing_profiles() {
        let (_home, service) = service();
        let first = service.create_profile(draft("Relay A")).unwrap();
        let second = service.create_profile(draft("Relay B")).unwrap();
        let now = current_unix_time_ms();
        let expired_at = now.saturating_sub(route_audit_store::STALE_AFTER_MS + 1);
        service
            .save_route_audit_results(vec![
                route_audit_success(&first.id, now),
                RouteAuditResultDraft {
                    profile_id: second.id.clone(),
                    result: RouteAuditResultKind::Incomplete,
                    model_count: None,
                    model_check_duration_ms: None,
                    checked_at_unix_ms: expired_at,
                    error_category: Some(RouteAuditErrorCategory::MissingApiKey),
                },
            ])
            .unwrap();
        fs::remove_file(&service.paths.route_audit_revision_key).unwrap();

        let unverifiable = service.load_route_audit_results().unwrap();
        assert!(
            unverifiable.results[0]
                .stale_reasons
                .contains(&RouteAuditStaleReason::Unverifiable)
        );
        assert!(
            unverifiable.results[1]
                .stale_reasons
                .contains(&RouteAuditStaleReason::Unverifiable)
        );
        assert!(
            unverifiable.results[1]
                .stale_reasons
                .contains(&RouteAuditStaleReason::Expired)
        );
        assert_eq!(
            unverifiable.results[1].error_message.as_deref(),
            Some("缺少 API Key")
        );

        service.delete_profile(first.id).unwrap();
        let missing = service.load_route_audit_results().unwrap();
        assert!(
            missing.results[0]
                .stale_reasons
                .contains(&RouteAuditStaleReason::ProfileMissing)
        );
    }

    #[test]
    fn route_audit_validation_and_future_schema_protection_are_tolerant_and_safe() {
        let (_home, service) = service();
        let created = service.create_profile(draft("Relay A")).unwrap();
        let now = current_unix_time_ms();
        let valid = route_audit_success(&created.id, now);

        assert!(matches!(
            service.save_route_audit_results(vec![valid.clone(), valid.clone()]),
            Err(ServiceError::RouteAudit)
        ));
        let mut invalid = valid.clone();
        invalid.model_count = None;
        assert!(matches!(
            service.save_route_audit_results(vec![invalid]),
            Err(ServiceError::RouteAudit)
        ));
        let mut future = valid.clone();
        future.checked_at_unix_ms = now + ROUTE_AUDIT_MAX_FUTURE_SKEW_MS + 1;
        assert!(matches!(
            validate_route_audit_drafts(&[future.clone()], now),
            Err(ServiceError::RouteAudit)
        ));
        future.checked_at_unix_ms = u64::MAX;
        assert!(matches!(
            service.save_route_audit_results(vec![future]),
            Err(ServiceError::RouteAudit)
        ));
        let mut unreasonable = valid.clone();
        unreasonable.model_count = Some(ROUTE_AUDIT_MAX_MODEL_COUNT + 1);
        assert!(matches!(
            service.save_route_audit_results(vec![unreasonable]),
            Err(ServiceError::RouteAudit)
        ));

        durable_fs::atomic_write(
            &service.paths.route_audit_results,
            br#"{"schema_version":99,"results":[]}"#,
        )
        .unwrap();
        let future_bytes = fs::read(&service.paths.route_audit_results).unwrap();
        let future = service.load_route_audit_results().unwrap();
        assert!(future.results.is_empty());
        assert!(future.warning.is_some());
        assert!(matches!(
            service.save_route_audit_results(vec![valid.clone()]),
            Err(ServiceError::RouteAuditFutureSchema)
        ));
        assert_eq!(
            fs::read(&service.paths.route_audit_results).unwrap(),
            future_bytes
        );

        durable_fs::atomic_write(&service.paths.route_audit_results, b"truncated {").unwrap();
        let corrupt = service.load_route_audit_results().unwrap();
        assert!(corrupt.results.is_empty());
        assert!(corrupt.warning.is_some());
        service.save_route_audit_results(vec![valid]).unwrap();
        assert_eq!(service.load_route_audit_results().unwrap().results.len(), 1);

        service.clear_route_audit_results().unwrap();
        assert!(
            service
                .load_route_audit_results()
                .unwrap()
                .results
                .is_empty()
        );
        assert!(!service.paths.route_audit_results.exists());
    }

    #[test]
    fn cached_models_keep_a_manually_entered_current_model_selectable() {
        assert_eq!(
            models_with_current(&["glm-5.3".to_owned()], "custom-relay-model"),
            vec!["custom-relay-model".to_owned(), "glm-5.3".to_owned()]
        );
    }

    #[test]
    fn glm_profile_uses_the_shared_transaction_catalog() {
        let (_home, service) = service();
        let mut glm = draft("GLM Relay");
        glm.model = "glm-5.3".to_owned();
        let created = service.create_profile(glm).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        let activation = document.get(profile_id).unwrap().activation().unwrap();

        TransactionManager::new(service.paths.clone())
            .apply(&activation, ConflictPolicy::Reject)
            .unwrap();

        let config = fs::read_to_string(&service.paths.codex_config).unwrap();
        assert!(
            config.contains("model_catalog_json = \"model-catalogs/codex-switch-models.json\"")
        );
        let catalog: serde_json::Value =
            serde_json::from_slice(&fs::read(&service.paths.managed_model_catalog).unwrap())
                .unwrap();
        assert_eq!(catalog["models"][0]["slug"], "glm-5.3");
    }

    #[test]
    fn v2_apply_registers_unknown_gpt_without_a_compatibility_warning() {
        let (_home, service) = service();
        let mut profile = draft("Future GPT Relay");
        profile.model = "gpt-99-test".to_owned();
        let created = service.create_profile(profile).unwrap();
        let profile_id: ProfileId = created.id.parse().unwrap();
        let document = service.store().load().unwrap();
        let activation = document.get(profile_id).unwrap().activation().unwrap();

        let response = service.apply_activation(activation, false, None).unwrap();
        let ApplyResponse::Applied {
            active_profile_id,
            warning,
            ..
        } = response
        else {
            panic!("expected the V2 apply flow to complete");
        };
        assert_eq!(active_profile_id, created.id);
        assert!(!warning.unwrap_or_default().contains("兼容模式"));
        let catalog: serde_json::Value =
            serde_json::from_slice(&fs::read(&service.paths.managed_model_catalog).unwrap())
                .unwrap();
        assert_eq!(catalog["models"][0]["slug"], "gpt-99-test");
        assert_eq!(catalog["models"][0]["visibility"], "list");
        assert_eq!(catalog["models"][0]["context_window"], 128_000);
        assert_eq!(
            catalog["models"][0]["effective_context_window_percent"],
            100
        );
        let config = fs::read_to_string(&service.paths.codex_config).unwrap();
        assert!(config.contains("model-catalogs/codex-switch-models.json"));
    }
}
