import type {
  ChainPage, TrafficExport, ExportPage,
  ChainMemberPage,
  FlagMatches,
  Session,
  SessionFilters,
  SessionPage,
  Source,
  SourceInput,
  CollectorsResponse,
  PayloadSearchLimits,
  AttackRule, RuleInput, HttpEvent, RuleHighlights,
} from "./types";

export class ApiError extends Error {
  constructor(public status: number, message: string) { super(message); }
}

const unauthorizedListeners = new Set<() => void>();
let authGeneration = 0;

export function onUnauthorized(listener: () => void) {
  unauthorizedListeners.add(listener);
  return () => { unauthorizedListeners.delete(listener); };
}

async function fetchApi(path: string, init?: RequestInit, anonymous = false) {
  const generation = authGeneration;
  const response = await fetch(path, { ...init, credentials: "same-origin", cache: "no-store" });
  if (response.status === 401 && !anonymous && generation === authGeneration) {
    authGeneration++;
    unauthorizedListeners.forEach((listener) => listener());
  }
  return response;
}

async function request<T>(path: string, init?: RequestInit, anonymous = false): Promise<T> {
  const response = await fetchApi(path, init, anonymous);
  if (!response.ok) {
    const body = await response.json().catch(() => null);
    throw new ApiError(response.status, body?.error ?? `Request failed with ${response.status}`);
  }
  if (response.status === 204) return undefined as T;
  return response.json() as Promise<T>;
}

export const api = {
  listExports: (before: number | null, signal?: AbortSignal) =>
    request<ExportPage>(before === null ? "/api/exports" : `/api/exports?before=${before}`, { signal }),
  createExport: (sourceId: number, minutes: number | null) =>
    request<TrafficExport>("/api/exports", {
      method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ source_id: sourceId, minutes }),
    }),
  async checkExportDownload(id: number) {
    const response = await fetchApi(`/api/exports/${id}/download`, { method: "HEAD" });
    if (!response.ok) throw new ApiError(response.status, `HTTP ${response.status}`);
  },
  deleteExport: (id: number) => request<void>(`/api/exports/${id}`, { method: "DELETE" }),
  listRules: () => request<AttackRule[]>("/api/attack-rules"),
  saveRule: (input: RuleInput, id?: number) => request<AttackRule>(id ? `/api/attack-rules/${id}` : "/api/attack-rules", {
    method: id ? "PUT" : "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(input),
  }),
  deleteRule: (id: number) => request<void>(`/api/attack-rules/${id}`, { method: "DELETE" }),
  me: () => request<{ authenticated: true; username: string }>("/api/auth/me", undefined, true),

  login: async (username: string, password: string) => {
    const identity = await request<{ authenticated: true; username: string }>("/api/auth/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ username, password }),
    }, true);
    authGeneration++;
    return identity;
  },

  logout: () => request<void>("/api/auth/logout", { method: "POST" }),

  health: () => request<{ status: string }>("/api/health"),

  listSources: () => request<Source[]>("/api/sources"),

  listCollectors: () => request<CollectorsResponse>("/api/collectors"),

  payloadSearchLimits: () => request<PayloadSearchLimits>("/api/payload-search/limits"),

  createSource: (input: SourceInput) =>
    request<Source>("/api/sources", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    }),

  updateSource: (id: number, input: SourceInput) =>
    request<Source>(`/api/sources/${id}`, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    }),

  deleteSource: (id: number) =>
    request<void>(`/api/sources/${id}`, { method: "DELETE" }),

  listSessions: (filters: SessionFilters = {}) => {
    const params = new URLSearchParams({ limit: "100" });
    if (filters.bucket) params.set("bucket", filters.bucket);
    if (filters.sourceId) params.set("source_id", String(filters.sourceId));
    if (filters.containsFlag) params.set("contains_flag", "true");
    if (filters.protocol) params.set("protocol", filters.protocol);
    if (filters.payload?.length) params.set("payload", JSON.stringify(filters.payload));
    if (filters.cursor) params.set("cursor", String(filters.cursor));
    return request<SessionPage>(`/api/sessions?${params}`);
  },

  listChains: (filters: SessionFilters = {}, cursor?: string, signal?: AbortSignal) => {
    const params = new URLSearchParams({ limit: "100" });
    if (filters.bucket) params.set("bucket", filters.bucket);
    if (filters.sourceId) params.set("source_id", String(filters.sourceId));
    if (filters.containsFlag) params.set("contains_flag", "true");
    if (filters.protocol) params.set("protocol", filters.protocol);
    if (filters.payload?.length) params.set("payload", JSON.stringify(filters.payload));
    if (cursor) params.set("chain_cursor", cursor);
    return request<ChainPage>(`/api/chains?${params}`, { signal });
  },

  getChainMembers: (id: number, snapshot: number, cursor?: string, signal?: AbortSignal) => {
    const params = new URLSearchParams({ limit: "20", snapshot_id: String(snapshot) });
    if (cursor) params.set("cursor", cursor);
    return request<ChainMemberPage>(`/api/chains/${id}/sessions?${params}`, { signal });
  },

  getSession: (id: number) => request<Session>(`/api/sessions/${id}`),
  getHttpEvents: (id: number, signal?: AbortSignal) => request<HttpEvent[]>(`/api/sessions/${id}/http-events`, { signal }),
  getRuleHighlights: (id: number, selection: string, signal?: AbortSignal) =>
    request<RuleHighlights>(`/api/sessions/${id}/rule-matches?${new URLSearchParams({ selection })}`, { signal }),

  getPayload: async (id: number, direction: "c2s" | "s2c", signal?: AbortSignal) => {
    const response = await fetchApi(
      `/api/sessions/${id}/payload/${direction}`, { signal },
    );
    if (!response.ok) throw new Error(`Payload request failed with ${response.status}`);
    return new Uint8Array(await response.arrayBuffer());
  },

  getFlagMatches: (id: number, signal?: AbortSignal) =>
    request<FlagMatches>(`/api/sessions/${id}/flag-matches`, { signal }),
};
