import {
  AlertTriangle,
  ArrowRight,
  ArrowUpDown,
  Braces,
  Check,
  Flag,
  FolderDown,
  ListFilter,
  Languages,
  LogOut,
  Network,
  Plus,
  Radio,
  RefreshCw,
  Search,
  Server,
  Settings2,
  Trash2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { FormEvent } from "react";
import { api } from "./api";
import { AuthGate } from "./AuthGate";
import logoUrl from "./assets/logo.png";
import { useI18n } from "./i18n";
import { decodeDisplayEscapes } from "./payloadDisplay";
import { Stream } from "./Stream";
import type { PayloadMode } from "./Stream";
import { formatBytes, formatDateTime, formatEndpoint, formatSource, formatTime, messageOf, protocolLabel } from "./format";
import { TrafficFilters } from "./TrafficFilters";
import type { TrafficFilterProps } from "./TrafficFilters";
import { useTrafficFilters } from "./useTrafficFilters";
import { ChainBrowser } from "./ChainBrowser";
import { ExportsView } from "./ExportsView";
import { RuleManager } from "./RuleManager";
import { RuleLabels } from "./RuleLabels";
import { useRuleHighlights } from "./useRuleHighlights";
import type {
  FlagMatches,
  Protocol,
  Session,
  Source,
  SourceInput,
  Collector,
} from "./types";

type View = "sessions" | "sources" | "collectors" | "exports";
type SourceSort = "name-asc" | "name-desc" | "port-asc" | "port-desc";

const emptySource: SourceInput = { collector_id: null, name: "", port: 8080, enabled: true };
const LIVE_REFRESH_INTERVAL_MS = 5_000;
const LIVE_EDGE_THRESHOLD_PX = 80;

type ScrollAnchor = { sessionId: number; top: number };

function mergeSessions(current: Session[], incoming: Session[]) {
  const byId = new Map(current.map((session) => [session.id, session]));
  incoming.forEach((session) => byId.set(session.id, session));
  return Array.from(byId.values()).sort((left, right) => right.id - left.id);
}

function captureSessionAnchor(): ScrollAnchor | null {
  const rows = document.querySelectorAll<HTMLElement>("[data-session-id]");
  for (const row of rows) {
    const bounds = row.getBoundingClientRect();
    if (bounds.bottom > 0 && bounds.top < window.innerHeight) {
      const sessionId = Number(row.dataset.sessionId);
      if (Number.isSafeInteger(sessionId)) return { sessionId, top: bounds.top };
    }
  }
  return null;
}

export function App() {
  return <AuthGate>{(logout, username) => <AuthenticatedApp onLogout={logout} username={username} />}</AuthGate>;
}

function AuthenticatedApp({ onLogout, username }: { onLogout: () => Promise<void>; username: string }) {
  const { t, toggleLanguage } = useI18n();
  const [loggingOut, setLoggingOut] = useState(false);
  const [view, setView] = useState<View>("sessions");
  const [online, setOnline] = useState(false);
  const [sources, setSources] = useState<Source[]>([]);
  const [collectors, setCollectors] = useState<Collector[]>([]);
  const [analyzerMode, setAnalyzerMode] = useState<"local" | "remote" | null>(null);
  const [grouped, setGrouped] = useState(false);
  const [rulesOpen, setRulesOpen] = useState(false);
  const [sessions, setSessions] = useState<Session[]>([]);
  const [olderCursor, setOlderCursorState] = useState<number | null>(null);
  const [selected, setSelected] = useState<Session | null>(null);
  const { filters, applyEdited, invalidateRules, isCurrent, onLoaded, onLoadFailed, chipProps } = useTrafficFilters(username);
  const [initialLoading, setInitialLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [olderError, setOlderError] = useState<string | null>(null);
  const [atLiveEdge, setAtLiveEdge] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const sessionsRef = useRef<Session[]>([]);
  const olderCursorRef = useRef<number | null>(null);
  const feedGenerationRef = useRef(0);
  const initialGenerationRef = useRef<number | null>(null);
  const refreshGenerationRef = useRef<number | null>(null);
  const olderRequestRef = useRef<{ generation: number; cursor: number } | null>(null);
  const liveEdgeRef = useRef(true);
  const pendingAnchorRef = useRef<ScrollAnchor | null>(null);

  const updateOlderCursor = useCallback((cursor: number | null) => {
    olderCursorRef.current = cursor;
    setOlderCursorState(cursor);
  }, []);

  useEffect(() => {
    sessionsRef.current = sessions;
  }, [sessions]);

  useLayoutEffect(() => {
    const anchor = pendingAnchorRef.current;
    if (!anchor) return;
    pendingAnchorRef.current = null;
    const row = document.querySelector<HTMLElement>(`[data-session-id="${anchor.sessionId}"]`);
    if (!row) return;
    window.scrollBy({ top: row.getBoundingClientRect().top - anchor.top, left: 0 });
  }, [sessions]);

  const loadSources = useCallback(async () => {
    try {
      setSources(await api.listSources());
      setOnline(true);
    } catch (caught) {
      setOnline(false);
      setError(messageOf(caught, t("error.unexpected")));
    }
  }, [t]);

  const refreshSessions = useCallback(async () => {
    if (grouped) return;
    const generation = feedGenerationRef.current;
    if (initialGenerationRef.current === generation || refreshGenerationRef.current === generation) return;
    refreshGenerationRef.current = generation;
    setRefreshing(true);
    setError(null);
    try {
      const page = await api.listSessions(filters);
      if (generation !== feedGenerationRef.current || !isCurrent(filters)) return;
      if (!liveEdgeRef.current) pendingAnchorRef.current = captureSessionAnchor();
      // Reconcile the scanned span: new chain members or rule edits can move
      // already visible sessions to another bucket without deleting traffic.
      setSessions((current) => mergeSessions(page.next_cursor === null ? [] : current.filter((session) => session.id < page.next_cursor!), page.items));
      setOnline(true);
      onLoaded(filters);
    } catch (caught) {
      if (generation !== feedGenerationRef.current || !isCurrent(filters)) return;
      onLoadFailed(filters);
      setOnline(false);
      setError(messageOf(caught, t("error.unexpected")));
    } finally {
      if (refreshGenerationRef.current === generation) {
        refreshGenerationRef.current = null;
        setRefreshing(false);
      }
    }
  }, [filters, grouped, isCurrent, onLoaded, onLoadFailed, t]);

  const loadOlderSessions = useCallback(async () => {
    const generation = feedGenerationRef.current;
    const cursor = olderCursorRef.current;
    if (cursor === null || olderRequestRef.current) return;
    olderRequestRef.current = { generation, cursor };
    setLoadingOlder(true);
    setOlderError(null);
    try {
      const page = await api.listSessions({ ...filters, cursor });
      if (generation !== feedGenerationRef.current || !isCurrent(filters) || olderCursorRef.current !== cursor) return;
      const loadedIds = new Set(sessionsRef.current.map((session) => session.id));
      const added = page.items.filter((session) => !loadedIds.has(session.id)).length;
      if (page.next_cursor === cursor || (page.items.length > 0 && added === 0)) {
        setOlderError(t("history.noProgress"));
        return;
      }
      setSessions((current) => mergeSessions(current, page.items));
      updateOlderCursor(page.next_cursor);
      setOnline(true);
    } catch (caught) {
      if (generation !== feedGenerationRef.current || !isCurrent(filters)) return;
      setOnline(false);
      setOlderError(messageOf(caught, t("error.unexpected")));
    } finally {
      const request = olderRequestRef.current;
      if (request?.generation === generation && request.cursor === cursor) {
        olderRequestRef.current = null;
        setLoadingOlder(false);
      }
    }
  }, [filters, isCurrent, t, updateOlderCursor]);

  const loadCollectors = useCallback(async () => {
    try {
      const response = await api.listCollectors();
      setAnalyzerMode(response.mode);
      setCollectors(response.collectors);
      setOnline(true);
    } catch (caught) {
      setOnline(false);
      setError(messageOf(caught, t("error.unexpected")));
    }
  }, [t]);

  useEffect(() => {
    void loadSources();
    void loadCollectors();
  }, [loadCollectors, loadSources]);

  useEffect(() => {
    const generation = ++feedGenerationRef.current;
    if (grouped) return;
    initialGenerationRef.current = generation;
    refreshGenerationRef.current = null;
    olderRequestRef.current = null;
    pendingAnchorRef.current = null;
    sessionsRef.current = [];
    setSessions([]);
    updateOlderCursor(null);
    setInitialLoading(true);
    setRefreshing(false);
    setLoadingOlder(false);
    setOlderError(null);
    setError(null);
    liveEdgeRef.current = true;
    setAtLiveEdge(true);
    window.scrollTo({ top: 0, left: 0 });

    void api.listSessions(filters).then((page) => {
      if (generation !== feedGenerationRef.current || !isCurrent(filters)) return;
      const unique = mergeSessions([], page.items);
      sessionsRef.current = unique;
      setSessions(unique);
      updateOlderCursor(page.next_cursor);
      setOnline(true);
      onLoaded(filters);
    }).catch((caught) => {
      if (generation !== feedGenerationRef.current || !isCurrent(filters)) return;
      onLoadFailed(filters);
      setOnline(false);
      setError(messageOf(caught, t("error.unexpected")));
    }).finally(() => {
      if (initialGenerationRef.current === generation) {
        initialGenerationRef.current = null;
        setInitialLoading(false);
      }
    });
    return () => { feedGenerationRef.current++; };
  }, [filters, grouped, isCurrent, onLoaded, onLoadFailed, t, updateOlderCursor]);

  useEffect(() => {
    let frame = 0;
    let lastPosition = window.scrollY;
    let direction: "up" | "down" | null = null;
    const update = () => {
      frame = 0;
      const position = window.scrollY;
      const nextDirection = position < lastPosition ? "up" : position > lastPosition ? "down" : direction;
      const nextLiveEdge = position <= LIVE_EDGE_THRESHOLD_PX;
      if (nextLiveEdge !== liveEdgeRef.current) {
        liveEdgeRef.current = nextLiveEdge;
        setAtLiveEdge(nextLiveEdge);
      }
      if (
        nextDirection === "up"
        && direction !== "up"
        && !nextLiveEdge
        && view === "sessions"
        && !grouped
        && !selected
        && !filters.payload?.length
      ) {
        void refreshSessions();
      }
      direction = nextDirection;
      lastPosition = position;
    };
    const onScroll = () => {
      if (!frame) frame = window.requestAnimationFrame(update);
    };
    window.addEventListener("scroll", onScroll, { passive: true });
    update();
    return () => {
      window.removeEventListener("scroll", onScroll);
      if (frame) window.cancelAnimationFrame(frame);
    };
  }, [filters.payload, grouped, refreshSessions, selected, view]);

  useEffect(() => {
    const timer = window.setInterval(() => {
      if (view === "sessions" && !grouped && !selected && !filters.payload?.length && atLiveEdge) void refreshSessions();
      if (view === "collectors" || analyzerMode !== "local") void loadCollectors();
    }, LIVE_REFRESH_INTERVAL_MS);
    return () => window.clearInterval(timer);
  }, [analyzerMode, atLiveEdge, filters.payload, grouped, loadCollectors, refreshSessions, selected, view]);

  useEffect(() => {
    if (view === "collectors") void loadCollectors();
  }, [loadCollectors, view]);

  const collectorOnline = collectors.some((collector) => collector.connected);

  return (
    <div className="app-shell">
      <aside className="sidebar">
        <div className="brand"><img src={logoUrl} alt="Нюхач" /></div>
        <nav aria-label={t("nav.primary")}>
          <button title={t("nav.sessions")} className={view === "sessions" ? "nav-item active" : "nav-item"} onClick={() => setView("sessions")}>
            <Radio size={17} /> {t("nav.sessions")}
          </button>
          <button title={t("nav.sources")} className={view === "sources" ? "nav-item active" : "nav-item"} onClick={() => setView("sources")}>
            <Network size={17} /> {t("nav.sources")}
          </button>
          <button title={t("nav.collectors")} className={view === "collectors" ? "nav-item active" : "nav-item"} onClick={() => setView("collectors")}>
            <Server size={17} /> {t("nav.collectors")}
          </button>
          <button title={t("nav.exports")} className={view === "exports" ? "nav-item active" : "nav-item"} onClick={() => setView("exports")}>
            <FolderDown size={17} /> {t("nav.exports")}
          </button>
        </nav>
        <div className="connection-statuses">
          <div className={online ? "connection online" : "connection offline"} title={online ? t("status.analyzerOnline") : t("status.analyzerOffline")}>
            <span /> {online ? t("status.analyzerOnline") : t("status.analyzerOffline")}
          </div>
          {analyzerMode === "remote" && (
            <div className={collectorOnline ? "connection online" : "connection offline"} title={collectorOnline ? t("status.collectorOnline") : t("status.collectorOffline")}>
              <span /> {collectorOnline ? t("status.collectorOnline") : t("status.collectorOffline")}
            </div>
          )}
        </div>
        <button className="nav-item language-button" title={t("language.action")} aria-label={t("language.action")} onClick={toggleLanguage}>
          <Languages size={17} /><span>{t("language.target")}</span>
        </button>
        <button className="nav-item logout-button" title={t("auth.signOut")} aria-label={t("auth.signOut")} disabled={loggingOut} onClick={() => {
          setLoggingOut(true);
          void onLogout().catch(() => setError(t("auth.signOutFailed"))).finally(() => setLoggingOut(false));
        }}><LogOut size={17} /><span>{t("auth.signOut")}</span></button>
      </aside>

      <main className="workspace">
        {view === "sessions" && <div className="bucket-toolbar">
          <div className="protocol-tabs" role="tablist" aria-label={t("buckets.title")}>
            {(["unknown", "known"] as const).map((bucket) => <button key={bucket} role="tab" aria-selected={filters.bucket === bucket} className={filters.bucket === bucket ? "active" : ""}
              onClick={() => { setSelected(null); applyEdited((current) => ({ ...current, bucket })); }}>{t(bucket === "known" ? "buckets.known" : "buckets.unknown")}</button>)}
          </div>
          <button className="secondary-button" onClick={() => setRulesOpen(true)}>{t("rules.title")}</button>
        </div>}
        {view === "sessions" ? grouped ? (
          <ChainBrowser sources={sources} {...chipProps}
            applyEdited={applyEdited} onLoaded={onLoaded} onLoadFailed={onLoadFailed} isCurrent={isCurrent}
            onUngroup={() => setGrouped(false)} />
        ) : (
          <SessionsView
            onGroup={() => { setSelected(null); setGrouped(true); }}
            sources={sources}
            sessions={sessions}
            selected={selected}
            {...chipProps}
            initialLoading={initialLoading}
            refreshing={refreshing}
            loadingOlder={loadingOlder}
            olderError={olderError}
            error={error}
            hasOlder={olderCursor !== null}
            onRefresh={() => { if (!applyEdited()) void refreshSessions(); }}
            onLoadOlder={() => void loadOlderSessions()}
            onSelect={setSelected}
          />
        ) : view === "exports" ? (
          <ExportsView sources={sources} />
        ) : view === "sources" ? (
          <SourcesView sources={sources} mode={analyzerMode} collectors={collectors} onChanged={loadSources} />
        ) : (
          <CollectorsView mode={analyzerMode} collectors={collectors} onRefresh={() => void loadCollectors()} />
        )}
      </main>

      {selected && <SessionDetail session={selected} payloadTerms={filters.payload} onClose={() => setSelected(null)} />}
      {rulesOpen && <RuleManager sources={sources} onClose={() => setRulesOpen(false)} onChanged={() => { setSelected(null); invalidateRules(); }} />}
    </div>
  );
}

function CollectorsView({ mode, collectors, onRefresh }: { mode: "local" | "remote" | null; collectors: Collector[]; onRefresh: () => void }) {
  const { locale, t } = useI18n();
  return (
    <>
      <header className="page-header">
        <div><h1>{t("nav.collectors")}</h1><p>{mode === "local" ? t("collectors.localActive") : t("collectors.connected", { count: collectors.filter((item) => item.connected).length })}</p></div>
        <button className="icon-button" title={t("collectors.refresh")} aria-label={t("collectors.refresh")} onClick={onRefresh}><RefreshCw size={17} /></button>
      </header>
      {mode === "local" && (
        <div className="local-collector-notice">
          <Server size={20} />
          <div>
            <strong>{t("collectors.localTitle")}</strong>
            <p>{t("collectors.localDescriptionBefore")}<code>ANALYZER=remote</code>{t("collectors.localDescriptionAfter")}</p>
          </div>
        </div>
      )}
      {mode === "remote" && (
      <div className="collector-list">
        {collectors.map((collector) => (
          <article className="collector-row" key={collector.collector_id}>
            <div className="collector-identity">
              <span className={collector.connected ? "collector-state online" : "collector-state"} />
              <div><strong>{collector.collector_id}</strong><span className="mono">{collector.peer}</span></div>
            </div>
            <CollectorMetric label={t("collectors.captured")} value={collector.captured_packets} />
            <CollectorMetric label={t("collectors.sent")} value={collector.sent_packets} />
            <CollectorMetric label={t("collectors.dropped")} value={collector.dropped_packets + collector.receiver_dropped_packets} warning={collector.dropped_packets + collector.receiver_dropped_packets > 0} />
            <CollectorMetric label={t("collectors.queue")} value={collector.queue_depth} />
            <CollectorMetric label={t("collectors.reconnects")} value={collector.reconnect_count} />
            <div className="collector-activity"><small>{t("collectors.lastActivity")}</small><span>{formatDateTime(collector.last_activity, locale)}</span></div>
            {collector.last_error && <div className="collector-error" title={collector.last_error}><AlertTriangle size={14} /> {collector.last_error}</div>}
          </article>
        ))}
        {collectors.length === 0 && <div className="empty-state"><Server size={20} /><strong>{t("collectors.empty")}</strong></div>}
      </div>
      )}
    </>
  );
}

function CollectorMetric({ label, value, warning = false }: { label: string; value: number; warning?: boolean }) {
  const { locale } = useI18n();
  return <div className={warning ? "collector-metric warning" : "collector-metric"}><small>{label}</small><strong className="mono">{value.toLocaleString(locale)}</strong></div>;
}

type SessionsViewProps = TrafficFilterProps & {
  onGroup: () => void;
  sessions: Session[];
  selected: Session | null;
  initialLoading: boolean;
  refreshing: boolean;
  loadingOlder: boolean;
  olderError: string | null;
  error: string | null;
  hasOlder: boolean;
  onRefresh: () => void;
  onLoadOlder: () => void;
  onSelect: (session: Session) => void;
};

function SessionsView(props: SessionsViewProps) {
  const { locale, t } = useI18n();
  const historySentinel = useRef<HTMLDivElement>(null);


  useEffect(() => {
    const sentinel = historySentinel.current;
    if (!sentinel || !props.hasOlder || props.loadingOlder || props.olderError) return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) props.onLoadOlder();
    }, { rootMargin: "0px 0px 480px" });
    observer.observe(sentinel);
    return () => observer.disconnect();
  }, [props.hasOlder, props.loadingOlder, props.olderError, props.onLoadOlder, props.sessions.length]);

  return (
    <>
      <header className="page-header">
        <div><h1>{t("nav.sessions")}</h1><p>{t("sessions.loaded", { count: props.sessions.length })}</p></div>
        <button className="icon-button" title={t("sessions.refresh")} aria-label={t("sessions.refresh")} onClick={props.onRefresh} disabled={props.initialLoading || props.refreshing}>
          <RefreshCw size={17} className={props.initialLoading || props.refreshing ? "spin" : ""} />
        </button>
      </header>

      <TrafficFilters {...props} grouped={false} onToggleGroup={props.onGroup} />

      {props.error && <div className="error-strip"><AlertTriangle size={16} /> {props.error}</div>}

      <div className="table-wrap">
        <table className="session-table">
          <thead><tr><th>{t("sessions.time")}</th><th>{t("common.source")}</th><th>{t("sessions.client")}</th><th></th><th>{t("sessions.server")}</th><th>{t("common.protocol")}</th><th>{t("sessions.size")}</th><th>{t("sessions.flag")}</th></tr></thead>
          <tbody>
            {props.sessions.map((session) => (
              <tr
                key={session.id}
                data-session-id={session.id}
                className={[session.contains_flag ? "flag-row" : "", props.selected?.id === session.id ? "selected-row" : ""].filter(Boolean).join(" ")}
                onClick={() => props.onSelect(session)}
              >
                <td className="mono time-cell">{formatTime(session.started_at, locale)}</td>
                <td><RuleLabels source={session.source_name} matches={session.known_matches} /></td>
                <td className="mono endpoint">{formatEndpoint(session.client_ip, session.client_port)}</td>
                <td className="arrow-cell"><ArrowRight size={14} /></td>
                <td className="mono endpoint">{formatEndpoint(session.server_ip, session.server_port)}</td>
                <td><span className={`protocol protocol-${session.protocol}`}>{protocolLabel(session.protocol, t("sessions.rawTcp"))}</span></td>
                <td className="mono">{formatBytes(session.bytes_c2s + session.bytes_s2c)}</td>
                <td>
                  <div className="signals">
                    {session.contains_flag && <span className="flag-signal" title={t("sessions.flagMatches", { count: session.flag_count })}><Flag size={14} /> {session.flag_count}</span>}
                    {session.suricata_alerts > 0 && <span className="alert-signal" title={t("sessions.suricataAlerts")}><AlertTriangle size={14} /> {session.suricata_alerts}</span>}
                    {session.incomplete && <span className="incomplete-dot" title={t("sessions.incomplete")} />}
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
        {!props.initialLoading && props.sessions.length === 0 && (
          <div className="empty-state"><ListFilter size={20} /><strong>{t("sessions.empty")}</strong></div>
        )}
      </div>
      <div ref={historySentinel} className="history-sentinel" role="status" aria-live="polite">
        {props.loadingOlder ? t("sessions.loadingOlder") : props.olderError ? (
          <><span>{props.olderError}</span><button onClick={props.onLoadOlder}>{t("common.retry")}</button></>
        ) : !props.hasOlder && props.sessions.length > 0 ? t("sessions.allShown") : null}
      </div>
    </>
  );
}

function SourcesView({ sources, mode, collectors, onChanged }: {
  sources: Source[];
  mode: "local" | "remote" | null;
  collectors: Collector[];
  onChanged: () => Promise<void>;
}) {
  const { locale, t } = useI18n();
  const [draft, setDraft] = useState<SourceInput>(emptySource);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [query, setQuery] = useState("");
  const [sort, setSort] = useState<SourceSort>("name-asc");

  const collectorId = mode === "local" ? "local" : draft.collector_id ?? "";
  const collectorIds = new Set(collectors.map((collector) => collector.collector_id));
  for (const source of sources) {
    if (source.collector_id) collectorIds.add(source.collector_id);
  }

  const visibleSources = useMemo(() => {
    const normalizedQuery = query.trim().toLocaleLowerCase();
    const filtered = sources.filter((source) => (
      source.name.toLocaleLowerCase().includes(normalizedQuery)
      || (source.collector_id ?? t("sources.allCollectors")).toLocaleLowerCase().includes(normalizedQuery)
      || String(source.port).includes(normalizedQuery)
    ));

    return filtered.sort((left, right) => {
      const direction = sort.endsWith("desc") ? -1 : 1;
      const comparison = sort.startsWith("name")
        ? left.name.localeCompare(right.name, locale, { numeric: true, sensitivity: "base" })
        : left.port - right.port;
      return direction * (comparison || left.id - right.id);
    });
  }, [locale, query, sort, sources, t]);

  async function create(event: FormEvent) {
    event.preventDefault();
    setSaving(true);
    setError(null);
    try {
      await api.createSource({ ...draft, collector_id: collectorId });
      setDraft({ ...emptySource, collector_id: collectorId });
      await onChanged();
    } catch (caught) {
      setError(messageOf(caught, t("error.unexpected")));
    } finally {
      setSaving(false);
    }
  }

  async function toggle(source: Source) {
    try {
      await api.updateSource(source.id, { name: source.name, collector_id: source.collector_id, port: source.port, enabled: !source.enabled });
      await onChanged();
    } catch (caught) { setError(messageOf(caught, t("error.unexpected"))); }
  }

  async function remove(source: Source) {
    if (!window.confirm(t("sources.deleteConfirm", { name: formatSource(source, t("sources.allCollectors")) }))) return;
    try {
      await api.deleteSource(source.id);
      await onChanged();
    } catch (caught) { setError(messageOf(caught, t("error.unexpected"))); }
  }

  return (
    <>
      <header className="page-header"><div><h1>{t("nav.sources")}</h1><p>{t("sources.subtitle")}</p></div></header>
      <form className="source-form" onSubmit={create}>
        <label>{t("sources.name")}<input required maxLength={80} value={draft.name} onChange={(event) => setDraft({ ...draft, name: event.target.value })} placeholder="web" /></label>
        <label>{t("chains.collector")}
          <input required list="source-collector-ids" value={collectorId} disabled={mode !== "remote"}
            placeholder="COLLECTOR_ID" onChange={(event) => setDraft({ ...draft, collector_id: event.target.value })} />
          <datalist id="source-collector-ids">{Array.from(collectorIds).sort().map((id) => <option key={id} value={id} />)}</datalist>
        </label>
        <label>{t("sources.tcpPort")}<input required type="number" min={1} max={65535} value={draft.port} onChange={(event) => setDraft({ ...draft, port: Number(event.target.value) })} /></label>
        <label className="enabled-field"><input type="checkbox" checked={draft.enabled} onChange={(event) => setDraft({ ...draft, enabled: event.target.checked })} /> {t("sources.enabled")}</label>
        <button className="primary-button" disabled={saving || !mode || !collectorId.trim()}><Plus size={16} /> {t("sources.add")}</button>
      </form>
      {error && <div className="error-strip"><AlertTriangle size={16} /> {error}</div>}
      <section className="source-tools" aria-label={t("sources.controls")}>
        <div className="search-box">
          <Search size={16} />
          <input
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder={t("sources.search")}
            aria-label={t("sources.search")}
          />
          {query && <button type="button" title={t("common.clearSearch")} aria-label={t("common.clearSearch")} onClick={() => setQuery("")}><X size={15} /></button>}
        </div>
        <label className="source-sort">
          <ArrowUpDown size={15} />
          <select value={sort} onChange={(event) => setSort(event.target.value as SourceSort)} aria-label={t("sources.sort")}>
            <option value="name-asc">{t("sources.nameAsc")}</option>
            <option value="name-desc">{t("sources.nameDesc")}</option>
            <option value="port-asc">{t("sources.portAsc")}</option>
            <option value="port-desc">{t("sources.portDesc")}</option>
          </select>
        </label>
      </section>
      <div className="source-list">
        <div className="source-list-head"><span>{t("sources.name")}</span><span>{t("chains.collector")}</span><span>{t("sources.port")}</span><span>{t("sources.status")}</span><span></span></div>
        {visibleSources.map((source) => (
          <div className="source-row" key={source.id}>
            <span className="source-title"><Network size={16} /> {source.name}</span>
            <span className="source-collector mono">{source.collector_id ?? t("sources.allCollectors")}</span>
            <span className="mono">{source.port}</span>
            <button className={source.enabled ? "status-toggle enabled" : "status-toggle"} onClick={() => void toggle(source)}>
              <span>{source.enabled ? <Check size={12} /> : null}</span>{source.enabled ? t("sources.enabled") : t("sources.disabled")}
            </button>
            <button className="icon-button danger" title={t("sources.delete")} aria-label={t("sources.delete")} onClick={() => void remove(source)}><Trash2 size={16} /></button>
          </div>
        ))}
        {visibleSources.length === 0 && (
          <div className="empty-state">
            {sources.length === 0 ? <Network size={20} /> : <ListFilter size={20} />}
            <strong>{sources.length === 0 ? t("sources.empty") : t("sources.noMatch")}</strong>
          </div>
        )}
      </div>
    </>
  );
}

function SessionDetail({ session, payloadTerms, onClose }: { session: Session; payloadTerms?: readonly string[]; onClose: () => void }) {
  const { locale, t } = useI18n();
  const [payloads, setPayloads] = useState<{ c2s: Uint8Array; s2c: Uint8Array } | null>(null);
  const [matches, setMatches] = useState<FlagMatches>({ c2s: [], s2c: [] });
  const [mode, setMode] = useState<PayloadMode>("text");
  const [formatJson, setFormatJson] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const panelRef = useRef<HTMLElement>(null);
  const rules = useRuleHighlights(session.id, session.known_matches, !!payloads);

  useEffect(() => {
    const panel = panelRef.current;
    if (!panel) return;
    const containWheel = (event: WheelEvent) => {
      const target = event.target instanceof Element ? event.target : null;
      const scrollable = target?.closest<HTMLElement>(".stream pre");
      const canScroll = scrollable && (
        (event.deltaY < 0 && scrollable.scrollTop > 0)
        || (event.deltaY > 0 && scrollable.scrollTop + scrollable.clientHeight < scrollable.scrollHeight)
      );
      if (!canScroll) event.preventDefault();
      event.stopPropagation();
    };
    panel.addEventListener("wheel", containWheel, { passive: false });
    return () => panel.removeEventListener("wheel", containWheel);
  }, []);

  useEffect(() => {
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", closeOnEscape);
    return () => window.removeEventListener("keydown", closeOnEscape);
  }, [onClose]);

  useEffect(() => {
    let active = true;
    Promise.all([api.getPayload(session.id, "c2s"), api.getPayload(session.id, "s2c"), api.getFlagMatches(session.id)])
      .then(([c2s, s2c, found]) => { if (active) { setPayloads({ c2s, s2c }); setMatches(found); } })
      .catch((caught) => { if (active) setError(messageOf(caught, t("error.unexpected"))); });
    return () => { active = false; };
  }, [session.id, t]);

  return (
    <aside
      ref={panelRef}
      className="detail-panel"
      aria-label={t("detail.label")}
    >
      <header className="detail-header">
        <div><span className="eyebrow">{t("detail.session", { id: session.id })}</span><h2>{session.http.method ? `${session.http.method} ${decodeDisplayEscapes(session.http.path ?? "")}` : protocolLabel(session.protocol, t("sessions.rawTcp"))}</h2></div>
        <div className="detail-close">
          <span className="close-hint"><kbd>Esc</kbd> {t("detail.closeHint")}</span>
          <button className="icon-button" title={t("detail.close")} aria-label={t("detail.close")} onClick={onClose}><X size={18} /></button>
        </div>
      </header>
      <div className="detail-meta">
        {!!session.known_matches?.length && <div className="detail-rule-summary"><small>{t("rules.matchedRules")}</small><RuleLabels matches={session.known_matches} /></div>}
        <span><small>{t("common.source")}</small>{session.source_name} :{session.server_port}</span>
        <span><small>{t("detail.started")}</small>{formatDateTime(session.started_at, locale)}</span>
        <span><small>{t("detail.traffic")}</small>{formatBytes(session.bytes_c2s + session.bytes_s2c)}</span>
        <span><small>{t("common.protocol")}</small>{protocolLabel(session.protocol, t("sessions.rawTcp"))}</span>
      </div>
      {session.contains_flag && <div className="flag-banner"><Flag size={16} /><strong>{t("detail.flagMatches", { count: session.flag_count })}</strong><span>{session.flag_direction.toUpperCase()}</span></div>}
      {error && <div className="error-strip"><AlertTriangle size={16} /> {error}</div>}
      {rules.status}
      <div className="payload-toolbar">
        <label className={mode === "text" ? "json-toggle" : "json-toggle disabled"}>
          <input
            type="checkbox"
            checked={formatJson}
            disabled={mode !== "text"}
            onChange={(event) => setFormatJson(event.target.checked)}
          />
          {t("detail.formatJson")}
        </label>
        <div className="segmented" role="group" aria-label={t("detail.payloadFormat")}>
          <button className={mode === "text" ? "active" : ""} onClick={() => setMode("text")}><Braces size={14} /> {t("detail.text")}</button>
          <button className={mode === "hex" ? "active" : ""} onClick={() => setMode("hex")}><Settings2 size={14} /> {t("detail.hex")}</button>
        </div>
      </div>
      {!payloads ? <div className="payload-loading"><RefreshCw className="spin" size={17} /></div> : (
        <div className="streams">
          <Stream rules={rules.data.c2s} payloadTerms={payloadTerms} direction="c2s" replayTarget={{ host: session.server_ip, port: session.server_port }} title={t("detail.clientToServer")} bytes={payloads.c2s} ranges={matches.c2s} mode={mode} formatJson={formatJson} flagged={session.flag_direction === "c2s" || session.flag_direction === "both"} />
          <Stream rules={rules.data.s2c} payloadTerms={payloadTerms} direction="s2c" title={t("detail.serverToClient")} bytes={payloads.s2c} ranges={matches.s2c} mode={mode} formatJson={formatJson} flagged={session.flag_direction === "s2c" || session.flag_direction === "both"} />
        </div>
      )}
    </aside>
  );
}
