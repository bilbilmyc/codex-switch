import { invoke } from "@tauri-apps/api/core";
import type {
  ApplyResponse,
  BackupCenterView,
  BackupPreview,
  Bootstrap,
  ContextDraft,
  ContextView,
  DeepValidationResult,
  ModelListView,
  ModelLookup,
  ProfileDraft,
  ProfileSummary,
  RouteAuditHistoryView,
  RouteAuditSaveRequest,
  UsageView,
} from "./types";

const isTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

let previewProfiles: ProfileSummary[] = [
  {
    id: "preview-relay",
    name: "团队中转站",
    baseUrl: "https://relay.example.com/v1",
    model: "gpt-5.2-codex",
    reviewModel: "gpt-5.2",
    hasApiKey: true,
    isActive: true,
    applyState: "applied",
  },
];

let previewLiveProfile = { ...previewProfiles[0] };
let previewOfficialLoginActive = false;
const previewContexts = new Map<string, ContextView>();
const previewModels = new Map<string, string[]>();
let previewAppliedModels: string[] = [];

const previewBackups: BackupCenterView["backups"] = [
  {
    id: "preview-backup-current",
    createdAtUnixMs: new Date(2026, 8, 4, 18, 42).getTime(),
    configPresent: true,
    authPresent: true,
    statePresent: true,
    catalogPresent: true,
  },
  {
    id: "preview-backup-previous",
    createdAtUnixMs: new Date(2026, 8, 3, 23, 10).getTime(),
    configPresent: true,
    authPresent: false,
    statePresent: true,
    catalogPresent: false,
  },
];

const previewBackupPreviews: Record<string, BackupPreview> = {
  "preview-backup-current": {
    backup: previewBackups[0],
    liveRevision: "preview-live-r1",
    current: {
      providerName: "团队中转站",
      baseUrlConfigured: true,
      model: "gpt-5.2-codex",
      reviewModel: "gpt-5.2",
      contextSummary: "272K 窗口 · 输出不限 · 压缩 80%",
      hasApiKey: true,
    },
    target: {
      providerName: "稳定路由",
      baseUrlConfigured: true,
      model: "gpt-5.1-codex",
      contextSummary: "自动窗口 · 输出不限 · 自动压缩",
      hasApiKey: true,
    },
    managedChanges: {
      provider: "changed",
      baseUrl: "changed",
      model: "changed",
      reviewModel: "changed",
      context: "changed",
      apiKey: "replaced",
    },
    fileChanges: { config: true, auth: true, state: true, catalog: true },
    activeProfile: { id: "preview-relay", name: "稳定路由" },
  },
  "preview-backup-previous": {
    backup: previewBackups[1],
    liveRevision: "preview-live-r1",
    current: {
      providerName: "团队中转站",
      baseUrlConfigured: true,
      model: "gpt-5.2-codex",
      reviewModel: "gpt-5.2",
      contextSummary: "272K 窗口 · 输出不限 · 压缩 80%",
      hasApiKey: true,
    },
    target: {
      providerName: "旧中转站",
      baseUrlConfigured: true,
      model: "gpt-5",
      contextSummary: "200K 窗口 · 输出不限 · 压缩 80%",
      hasApiKey: false,
    },
    managedChanges: {
      provider: "changed",
      baseUrl: "changed",
      model: "changed",
      reviewModel: "changed",
      context: "changed",
      apiKey: "removed",
    },
    fileChanges: { config: true, auth: true, state: true, catalog: true },
  },
};

let previewRouteAuditHistory: RouteAuditHistoryView = {
  staleAfterMs: 86_400_000,
  results: [
    {
      profileId: "preview-relay",
      result: "success",
      modelCount: 4,
      modelCheckDurationMs: 36,
      checkedAtUnixMs: new Date(2026, 8, 4, 18, 30).getTime(),
      stale: false,
      staleReasons: [],
    },
    {
      profileId: "preview-removed-relay",
      result: "error",
      modelCheckDurationMs: 92,
      checkedAtUnixMs: new Date(2026, 8, 2, 20, 15).getTime(),
      errorCategory: "model_request_failed",
      errorMessage: "网络连接失败",
      stale: true,
      staleReasons: ["expired", "profile_missing"],
    },
  ],
};

function toSummary(id: string, draft: ProfileDraft, isActive = false): ProfileSummary {
  return {
    id,
    name: draft.name,
    baseUrl: draft.baseUrl,
    model: draft.model,
    reviewModel: draft.reviewModel,
    hasApiKey: Boolean(draft.apiKey),
    isActive,
    applyState: "inactive",
  };
}

function previewApplyState(
  profile: ProfileSummary,
  credentialChanged = false,
): ProfileSummary["applyState"] {
  if (profile.id !== previewLiveProfile.id) return "inactive";
  if (credentialChanged) return "pending_changes";
  return profile.name === previewLiveProfile.name
    && profile.baseUrl === previewLiveProfile.baseUrl
    && profile.model === previewLiveProfile.model
    && profile.reviewModel === previewLiveProfile.reviewModel
    && profile.hasApiKey === previewLiveProfile.hasApiKey
    ? "applied"
    : "pending_changes";
}

export const api = {
  async checkApplied(profileId: string): Promise<boolean> {
    if (isTauri) return invoke<boolean>("check_applied", { profileId });
    return previewProfiles.find((profile) => profile.id === profileId)?.applyState === "applied";
  },
  async bootstrap(): Promise<Bootstrap> {
    if (isTauri) return invoke<Bootstrap>("bootstrap");
    return { profiles: previewProfiles, canRestore: false, officialLoginActive: previewOfficialLoginActive };
  },
  async createProfile(draft: ProfileDraft): Promise<ProfileSummary> {
    if (isTauri) return invoke<ProfileSummary>("create_profile", { draft });
    const profile = toSummary(`preview-${crypto.randomUUID()}`, draft);
    if (draft.fetchedModels) previewModels.set(profile.id, draft.fetchedModels);
    previewProfiles = [...previewProfiles, profile];
    return profile;
  },
  async newProfile(): Promise<ProfileSummary> {
    if (isTauri) return invoke<ProfileSummary>("new_profile");
    const profile = toSummary(`preview-${crypto.randomUUID()}`, {
      name: "新中转站",
      baseUrl: "https://relay.example/v1",
      apiKey: "",
      model: "gpt-5",
    });
    previewProfiles = [...previewProfiles, profile];
    return profile;
  },
  async updateProfile(profileId: string, draft: ProfileDraft): Promise<ProfileSummary> {
    if (isTauri) return invoke<ProfileSummary>("update_profile", { profileId, draft });
    const previous = previewProfiles.find((profile) => profile.id === profileId);
    const profile = {
      ...toSummary(profileId, draft, previous?.isActive),
      hasApiKey: draft.clearApiKey ? false : Boolean(draft.apiKey) || Boolean(previous?.hasApiKey),
    };
    profile.applyState = previewApplyState(profile, Boolean(draft.apiKey?.trim()));
    if (draft.fetchedModels) previewModels.set(profileId, draft.fetchedModels);
    else if (previous?.baseUrl !== draft.baseUrl || draft.apiKey || draft.clearApiKey) previewModels.delete(profileId);
    previewProfiles = previewProfiles.map((item) => (item.id === profileId ? profile : item));
    return profile;
  },
  async duplicateProfile(profileId: string): Promise<ProfileSummary> {
    if (isTauri) return invoke<ProfileSummary>("duplicate_profile", { profileId });
    const source = previewProfiles.find((profile) => profile.id === profileId)!;
    const copy = {
      ...source,
      id: `preview-${crypto.randomUUID()}`,
      name: `${source.name} 副本`,
      isActive: false,
      applyState: "inactive" as const,
    };
    previewProfiles = [...previewProfiles, copy];
    return copy;
  },
  async deleteProfile(profileId: string): Promise<void> {
    if (isTauri) return invoke<void>("delete_profile", { profileId });
    previewProfiles = previewProfiles.filter((profile) => profile.id !== profileId);
    previewModels.delete(profileId);
  },
  async importProfiles(): Promise<Bootstrap> {
    if (isTauri) return invoke<Bootstrap>("import_profiles");
    return { profiles: previewProfiles, canRestore: false, officialLoginActive: previewOfficialLoginActive };
  },
  async importCurrent(): Promise<ProfileSummary> {
    if (isTauri) return invoke<ProfileSummary>("import_current");
    return previewProfiles[0];
  },
  async exportProfiles(includeKeys: boolean): Promise<void> {
    if (isTauri) return invoke<void>("export_profiles", { includeKeys });
  },
  async loadModelCache(profileId: string): Promise<ModelListView> {
    if (isTauri) return invoke<ModelListView>("load_model_cache", { profileId });
    const models = previewModels.get(profileId);
    if (models) return { models, cacheLabel: `已缓存 ${models.length} 个模型` };
    return { models: [], cacheLabel: "尚未获取模型列表" };
  },
  async refreshModels(profileId: string | undefined, draft: ModelLookup): Promise<ModelListView> {
    if (isTauri) return invoke<ModelListView>("refresh_models", { profileId: profileId ?? null, draft });
    const models = ["glm-5.3", "deepseek-v4-flash", "qwen3.8-max"];
    const saved = previewProfiles.find((profile) => profile.id === profileId);
    if (saved?.baseUrl === draft.baseUrl && !draft.apiKey && !draft.clearApiKey) previewModels.set(saved.id, models);
    return { models, cacheLabel: `已获取 ${models.length} 个模型，切换时同步到 Codex` };
  },
  async deepValidateProfile(profileId: string): Promise<DeepValidationResult> {
    if (isTauri) return invoke<DeepValidationResult>("deep_validate_profile", { profileId });
    await new Promise((resolve) => window.setTimeout(resolve, 650));
    const profile = previewProfiles.find((item) => item.id === profileId);
    if (!profile) throw new Error("中转站不存在");
    if (!profile.hasApiKey) return { status: "failed", requestDurationMs: 41, checkedAtUnixMs: Date.now(), errorCategory: "missing_api_key" };
    if (!profile.baseUrl) return { status: "failed", requestDurationMs: 38, checkedAtUnixMs: Date.now(), errorCategory: "invalid_base_url" };
    return { status: "success", requestDurationMs: 684, checkedAtUnixMs: Date.now(), usage: { inputTokens: 12, outputTokens: 3, totalTokens: 15 } };
  },
  async loadRouteAuditResults(): Promise<RouteAuditHistoryView> {
    if (isTauri) return invoke<RouteAuditHistoryView>("load_route_audit_results");
    return previewRouteAuditHistory;
  },
  async saveRouteAuditResults(request: RouteAuditSaveRequest): Promise<RouteAuditHistoryView> {
    if (isTauri) return invoke<RouteAuditHistoryView>("save_route_audit_results", { results: request.results });
    previewRouteAuditHistory = {
      staleAfterMs: previewRouteAuditHistory.staleAfterMs,
      results: request.results.map((result) => ({ ...result, stale: false, staleReasons: [] })),
    };
    return previewRouteAuditHistory;
  },
  async clearRouteAuditResults(): Promise<void> {
    if (isTauri) return invoke<void>("clear_route_audit_results");
    previewRouteAuditHistory = { ...previewRouteAuditHistory, results: [] };
  },
  async loadBackupCenter(): Promise<BackupCenterView> {
    if (isTauri) return invoke<BackupCenterView>("load_backup_center");
    return { backups: previewBackups };
  },
  async loadBackupPreview(backupId: string): Promise<BackupPreview> {
    if (isTauri) return invoke<BackupPreview>("load_backup_preview", { backupId });
    const preview = previewBackupPreviews[backupId];
    if (!preview) throw new Error("这个预览快照不存在");
    return preview;
  },
  async prepareBackupRestore(backupId: string, liveRevision: string): Promise<ApplyResponse> {
    if (isTauri) return invoke<ApplyResponse>("prepare_backup_restore", { backupId, liveRevision });
    return {
      kind: "restored",
      activeProfileId: previewProfiles.find((profile) => profile.isActive)?.id,
    };
  },
  async loadContext(profileId: string): Promise<ContextView> {
    if (isTauri) return invoke<ContextView>("load_context", { profileId });
    const isActive = previewProfiles.some((profile) => profile.id === profileId && profile.isActive);
    const modelsChanged = isActive && (previewModels.get(profileId) ?? []).some((id) => !previewAppliedModels.includes(id));
    const syncState = modelsChanged ? "unsynced" : isActive ? "synced" : "saved_for_switch";
    const status = modelsChanged ? "模型目录与当前设定不一致" : isActive ? "上下文配置 · 已同步到 Codex" : "上下文配置 · 应用中转站时生效";
    const saved = previewContexts.get(profileId);
    if (saved) return { ...saved, isActive, syncState, status, catalogPending: modelsChanged };
    return {
      useDefaults: false,
      windowK: "128",
      compactPercent: 80,
      summary: "128K 窗口 · 输出不限 · 压缩 80%",
      isActive,
      syncState,
      catalogPending: modelsChanged,
      status,
      budget: {
        recentSession: "暂无记录",
        instructionTokens: "暂无记录",
        availableBudget: "自动",
        historyRatio: 0,
        instructionRatio: 0,
        remainingRatio: 1,
        suggestedWindowK: "128",
        instructions: [],
      },
    };
  },
  async saveContext(profileId: string, draft: ContextDraft): Promise<ApplyResponse> {
    if (isTauri) return invoke<ApplyResponse>("save_context", { profileId, draft });
    const isActive = previewProfiles.some((profile) => profile.id === profileId && profile.isActive);
    const response: ApplyResponse = {
      kind: "context_saved",
      context: {
        ...draft,
        summary: draft.useDefaults
          ? "128K 窗口 · 输出不限 · 压缩 80%"
          : `${draft.windowK}K 窗口 · 输出不限 · 压缩 ${draft.compactPercent}%`,
        isActive,
        syncState: isActive ? "synced" : "saved_for_switch",
        status: isActive ? "上下文配置 · 已同步到 Codex" : "上下文配置 · 应用中转站时生效",
        budget: {
          recentSession: "暂无记录",
          instructionTokens: "暂无记录",
          availableBudget: "自动",
          historyRatio: 0,
          instructionRatio: 0,
          remainingRatio: 1,
          suggestedWindowK: "128",
          instructions: [],
        },
      },
    };
    previewContexts.set(profileId, response.context);
    return response;
  },
  async refreshUsage(profileId: string, period: string): Promise<UsageView> {
    if (isTauri) return invoke<UsageView>("refresh_usage", { profileId, period });
    const zero = { input: "0", cached: "0", output: "0", calls: "0 次" };
    return { period: period as UsageView["period"], current: zero, todaySummary: "今日暂无本地记录", periodTotal: zero, trend: [], models: [], hasData: false, status: "暂无用量数据" };
  },
  async exportUsage(profileId: string, period: string): Promise<void> {
    if (isTauri) return invoke<void>("export_usage", { profileId, period });
  },
  async prepareApply(profileId: string): Promise<ApplyResponse> {
    if (isTauri) return invoke<ApplyResponse>("prepare_apply", { profileId });
    previewOfficialLoginActive = false;
    const target = previewProfiles.find((profile) => profile.id === profileId);
    previewAppliedModels = previewModels.get(profileId) ?? [];
    if (target) previewLiveProfile = { ...target, isActive: true, applyState: "applied" };
    previewProfiles = previewProfiles.map((profile) => ({
      ...profile,
      isActive: profile.id === profileId,
      applyState: profile.id === profileId ? "applied" : "inactive",
    }));
    return { kind: "applied", activeProfileId: profileId };
  },
  async prepareOfficialLogin(): Promise<ApplyResponse> {
    if (isTauri) return invoke<ApplyResponse>("prepare_official_login");
    previewOfficialLoginActive = true;
    previewProfiles = previewProfiles.map((profile) => ({
      ...profile,
      isActive: false,
      applyState: "inactive",
    }));
    previewLiveProfile = { ...previewLiveProfile, id: "", isActive: false, applyState: "inactive" };
    return { kind: "official_login_restored" };
  },
  async continueApply(token: string, choice: string): Promise<ApplyResponse> {
    if (isTauri) return invoke<ApplyResponse>("continue_apply", { token, choice });
    previewProfiles = previewProfiles.map((profile) => ({
      ...profile,
      isActive: profile.id === "preview-relay",
      applyState: profile.id === "preview-relay" ? "applied" : "inactive",
    }));
    const target = previewProfiles.find((profile) => profile.id === "preview-relay");
    if (target) previewLiveProfile = { ...target };
    return { kind: "applied", activeProfileId: "preview-relay" };
  },
  async dismissConfirmation(token: string): Promise<void> {
    if (isTauri) return invoke<void>("dismiss_confirmation", { token });
  },
};
