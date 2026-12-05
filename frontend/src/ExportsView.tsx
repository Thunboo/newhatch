import { ChevronDown, Download, FolderDown, Plus, Trash2 } from "lucide-react";
import { useEffect, useState } from "react";
import type { FormEvent, MouseEvent } from "react";
import { api } from "./api";
import { formatBytes, formatDateTime, formatSource, messageOf } from "./format";
import { useI18n } from "./i18n";
import type { ExportPage, Source, TrafficExport } from "./types";

function isActive(job: TrafficExport) {
  return job.status === "running" || job.status === "queued";
}

export function ExportsView({ sources }: { sources: Source[] }) {
  const { locale, t } = useI18n();
  const [selected, setSelected] = useState("");
  const [minutes, setMinutes] = useState("5");
  const [entirePeriod, setEntirePeriod] = useState(false);
  const [cursors, setCursors] = useState<number[]>([]);
  const before = cursors.at(-1) ?? null;
  const [page, setPage] = useState<ExportPage | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [saving, setSaving] = useState(false);
  const [actionError, setActionError] = useState("");
  const [listError, setListError] = useState("");
  const source = sources.find(item => String(item.id) === selected) ?? sources[0];

  useEffect(() => {
    const controller = new AbortController();
    let timer: number;
    async function poll() {
      let delay = 1000;
      try {
        const result = await api.listExports(before, controller.signal);
        if (controller.signal.aborted) return;
        setPage(result);
        setListError("");
        if (!result.items.some(isActive)) delay = 5000;
      } catch (error) {
        if (controller.signal.aborted) return;
        setListError(messageOf(error, t("exports.error")));
      }
      timer = window.setTimeout(poll, delay);
    }
    void poll();
    return () => { controller.abort(); window.clearTimeout(timer); };
  }, [before, refresh, t]);

  async function create(event: FormEvent) {
    event.preventDefault();
    if (!source || saving) return;
    setSaving(true);
    setActionError("");
    try {
      await api.createExport(source.id, entirePeriod ? null : Number(minutes));
      setCursors([]);
      setRefresh(value => value + 1);
    } catch (error) {
      setActionError(messageOf(error, t("exports.error")));
    } finally { setSaving(false); }
  }

  async function download(event: MouseEvent<HTMLAnchorElement>, id: number) {
    if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    const url = event.currentTarget.href;
    setActionError("");
    try {
      await api.checkExportDownload(id);
      window.location.assign(url);
    } catch (error) {
      setActionError(messageOf(error, t("exports.error")));
    }
  }

  async function remove(job: TrafficExport) {
    if (!window.confirm(t("exports.confirm", { id: job.id }))) return;
    setActionError("");
    try {
      await api.deleteExport(job.id);
      if (page?.items.length === 1 && before !== null) setCursors(items => items.slice(0, -1));
      setRefresh(value => value + 1);
    } catch (error) {
      setActionError(messageOf(error, t("exports.error")));
    }
  }

  return <>
    <header className="page-header"><h1>{t("nav.exports")}</h1></header>
    <form className="source-form export-form" onSubmit={create}>
      <label className="export-source">{t("rules.source")}
        <span className="export-select">
          <select required aria-label={t("rules.source")} value={source?.id ?? ""} onChange={event => setSelected(event.target.value)}>
            {!sources.length && <option value="">{t("sources.empty")}</option>}
            {sources.map(item => <option key={item.id} value={item.id}>{formatSource(item, t("sources.allCollectors"))}</option>)}
          </select>
          <ChevronDown size={16} aria-hidden="true" />
        </span>
      </label>
      <div className="export-period">
        <label>{t("exports.minutes")}
          <input type="number" min="1" step="1" required disabled={entirePeriod} value={minutes}
            onChange={event => setMinutes(event.target.value)} />
        </label>
        <label className="enabled-field"><input type="checkbox" checked={entirePeriod}
          onChange={event => setEntirePeriod(event.target.checked)} />{t("exports.all")}</label>
      </div>
      <button className="primary-button" disabled={!source || saving}><Plus size={16} />{t("exports.create")}</button>
    </form>
    {(actionError || listError) && <div role="alert" className="error-strip">{actionError || listError}</div>}
    {!page && !listError && <p role="status">{t("exports.loading")}</p>}
    {page && (page.items.length === 0
      ? <div className="empty-state"><FolderDown size={20} /><strong>{t("exports.empty")}</strong></div>
      : <div className="table-wrap">
        <table className="export-table">
          <thead><tr>
            <th>{t("rules.source")}</th><th>{t("exports.period")}</th><th>{t("sources.status")}</th>
            <th>{t("exports.size")}</th><th>{t("exports.actions")}</th>
          </tr></thead>
          <tbody>{page.items.map(job => {
            const progress = t("exports.progress", {
              done: job.completed.toLocaleString(locale), total: job.total.toLocaleString(locale),
            });
            return <tr key={job.id}>
              <td><strong>{job.source_name}</strong><small>traffic-{job.id}.jsonl</small></td>
              <td>{job.period_start === null ? t("exports.all") : formatDateTime(job.period_start, locale)}
                <small>— {formatDateTime(job.period_end, locale)}</small></td>
              <td><strong>{t(`exports.${job.status}`)}</strong><small>{progress}</small>
                {isActive(job) && <progress aria-label={progress} max={Math.max(job.total, 1)} value={job.completed} />}
                {job.error && <small className="filter-error">{job.error}</small>}
              </td>
              <td>{formatBytes(job.bytes)}
                {job.bytes > 20 * 1024 * 1024 && <small className="export-warning">{t("exports.large")}</small>}
              </td>
              <td><div className="export-actions">
                {job.status === "ready" && <a className="export-download" href={`/api/exports/${job.id}/download`}
                  onClick={event => void download(event, job.id)}><Download size={15} />{t("exports.download")}</a>}
                {!isActive(job) && <button className="icon-button danger" type="button" title={t("exports.delete")}
                  aria-label={t("exports.delete")} onClick={() => void remove(job)}><Trash2 size={16} /></button>}
              </div></td>
            </tr>;
          })}</tbody>
        </table>
      </div>)}
    <div className="export-pages">
      {before !== null && <button type="button" onClick={() => {
        setPage(null); setCursors(items => items.slice(0, -1));
      }}>{t("exports.previous")}</button>}
      {page?.next != null && <button type="button" onClick={() => {
        setPage(null); setCursors([...cursors, page.next!]);
      }}>{t("exports.next")}</button>}
    </div>
  </>;
}
