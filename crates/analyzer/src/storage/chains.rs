//! On-demand session chains. SQL reads are interruptible and payload search is
//! resumable; neither grouping nor chain lifetime adds state to packet workers.
use std::{
    cell::{Cell, RefCell},
    collections::{HashSet, VecDeque},
    net::IpAddr,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use rusqlite::{params_from_iter, types::Value, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{
    catalog::{blob_to_ip, ip_to_blob, map_session_summary, to_sql_error},
    read_payload, Catalog, SessionFilter,
};
use crate::{config::ChainQueryLimits, domain::SessionSummary, payload_search::PayloadSearch};

const MAX_PAYLOAD_CANDIDATES: usize = 2_000;
const SESSION_COLUMNS: &str = "s.id, s.source_id, src.name, s.started_at, s.ended_at,
    s.client_ip, s.client_port, s.server_ip, s.server_port, s.protocol,
    s.bytes_c2s, s.bytes_s2c, s.contains_flag, s.flag_direction, s.flag_count,
    s.suricata_alerts, s.incomplete, s.http_method, s.http_host, s.http_path,
    s.http_status, s.http_content_type, s.collector_id,
    s.first_payload_c2s_at, s.first_payload_s2c_at, s.connection_id";

#[derive(Clone, Debug, Serialize)]
pub struct ChainSummary {
    #[serde(skip)]
    pub(crate) member_ids: Vec<i64>,
    pub known_matches: Vec<crate::attack_rules::RuleMatch>,
    pub id: i64,
    pub collector_id: Option<String>,
    pub source_id: i64,
    pub source_name: String,
    pub client_ip: IpAddr,
    pub started_at: i64,
    pub ended_at: i64,
    pub session_count: u64,
    pub bytes_c2s: u64,
    pub bytes_s2c: u64,
    pub contains_flag: bool,
    pub flag_count: u64,
    pub suricata_alerts: u64,
    pub incomplete: bool,
    pub snapshot_id: i64,
}

impl ChainSummary {
    pub fn contains_session(&self, session: &SessionSummary) -> bool {
        self.member_ids.binary_search(&session.id).is_ok()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Position {
    pub started_at: i64,
    pub id: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchPosition {
    pub chain_id: i64,
    pub after: Option<Position>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChainCursor {
    pub snapshot: i64,
    pub before: Option<Position>,
    pub search: Option<SearchPosition>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemberCursor {
    pub snapshot: i64,
    pub after: Position,
}

pub fn decode_cursor<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    if value.len() > 1024 {
        bail!("invalid chain cursor");
    }
    serde_json::from_str(value).context("invalid chain cursor")
}

fn encode_cursor(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

#[derive(Serialize)]
pub struct ChainPage {
    pub items: Vec<ChainSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize)]
pub struct MemberPage {
    pub chain: ChainSummary,
    pub items: Vec<SessionSummary>,
    pub next_cursor: Option<String>,
}

pub struct ChainReader {
    connection: Connection,
    deadline: Instant,
    membership_snapshot: Cell<Option<i64>>,
    loaded_scopes: RefCell<HashSet<String>>,
}

#[derive(Debug, thiserror::Error)]
#[error("chain query budget exceeded; narrow filters and retry")]
struct ChainQueryBudgetExceeded;

impl ChainReader {
    pub fn rules(&self, owner: &str) -> Result<Vec<crate::attack_rules::AttackRule>> {
        super::rules::read_rules(&self.connection, owner)
    }
    /// Classification sees complete unfiltered membership from this reader's
    /// snapshot, so protocol/search filters cannot manufacture adjacency.
    pub fn classify(
        &self,
        chain: &ChainSummary,
        rules: &[crate::attack_rules::CompiledRule],
        data_dir: &Path,
    ) -> Result<Vec<crate::attack_rules::RuleMatch>> {
        let rules: Vec<_> = rules
            .iter()
            .filter(|r| r.rule.input.source_id == chain.source_id)
            .collect();
        if rules.is_empty() {
            return Ok(Vec::new());
        }
        let mut states: Vec<_> = rules
            .into_iter()
            .map(crate::attack_rules::MatchState::new)
            .collect();
        // Exact IDs are bounded by 100. Time ranges can contain other chains.
        let mut values = vec![Value::Integer(chain.snapshot_id)];
        let ids = chain
            .member_ids
            .iter()
            .map(|id| bind(&mut values, *id))
            .collect::<Vec<_>>()
            .join(",");
        let mut statement = self.connection.prepare(&format!(
            "SELECT s.id, s.protocol FROM sessions s WHERE s.id<=?1
             AND s.id IN ({ids}) ORDER BY s.started_at, s.id"
        ))?;
        let mut members = statement.query(params_from_iter(values))?;
        while let Some(member) = members.next()? {
            self.check_classification_deadline()?;
            let id = member.get(0)?;
            if member.get::<_, i64>(1)? != crate::domain::SessionProtocol::Http as i64 {
                for state in &mut states {
                    state.feed(None);
                }
                continue;
            }
            if let Some(stored) = self.stored_session(id)? {
                let payload = read_payload(data_dir.to_path_buf(), &stored)?;
                let extracted = crate::attack_rules::extract_events(id, &payload)?;
                if extracted.is_empty() {
                    for state in &mut states {
                        state.feed(None);
                    }
                } else {
                    for event in extracted {
                        for state in &mut states {
                            state.feed(Some(&event));
                        }
                    }
                }
            } else {
                for state in &mut states {
                    state.feed(None);
                }
            }
            if states.iter().all(|state| state.matched.is_some()) {
                return Ok(states
                    .into_iter()
                    .filter_map(|state| state.matched)
                    .collect());
            }
        }
        Ok(states
            .into_iter()
            .filter_map(|state| state.matched)
            .collect())
    }

    fn check_classification_deadline(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(ChainQueryBudgetExceeded.into());
        }
        Ok(())
    }
    pub fn open(catalog: &Catalog) -> Result<Self> {
        Self::open_with_limits(catalog, ChainQueryLimits::default())
    }

    pub fn open_with_limits(catalog: &Catalog, limits: ChainQueryLimits) -> Result<Self> {
        let connection = catalog.connection()?;
        // Keep read work isolated from capture/storage. The deadline and VM budget
        // cover all SQL in a request, including repeated payload-search pages.
        let deadline = limits.deadline()?;
        let interval = limits.max_vm_steps.min(10_000) as i32;
        let mut steps = 0u64;
        connection.progress_handler(
            interval,
            Some(move || {
                steps = steps.saturating_add(interval as u64);
                steps >= limits.max_vm_steps || Instant::now() >= deadline
            }),
        );
        super::chain_membership::register(&connection, deadline)?;
        connection.busy_timeout(Duration::from_millis(250))?;
        connection.execute_batch("PRAGMA temp_store = FILE; PRAGMA cache_size = -2048;
            CREATE TEMP TABLE chain_membership(session_id INTEGER PRIMARY KEY, chain_token INTEGER NOT NULL);
            CREATE INDEX temp.idx_chain_membership_token ON chain_membership(chain_token);
            BEGIN;")?;
        Ok(Self {
            connection,
            deadline,
            membership_snapshot: Cell::new(None),
            loaded_scopes: RefCell::new(HashSet::new()),
        })
    }

    pub fn snapshot(&self) -> Result<i64> {
        Ok(self
            .connection
            .query_row("SELECT COALESCE(MAX(id), 0) FROM sessions", [], |row| {
                row.get(0)
            })?)
    }

    pub fn list(
        &self,
        filter: &SessionFilter,
        cursor: Option<ChainCursor>,
        search: &PayloadSearch,
        data_dir: &Path,
    ) -> Result<ChainPage> {
        let mut cursor = cursor.unwrap_or(ChainCursor {
            snapshot: self.snapshot()?,
            before: None,
            search: None,
        });
        if cursor.snapshot < 0 {
            bail!("invalid chain snapshot");
        }
        let limit = filter.limit.clamp(1, 200);
        if search.is_empty() {
            let mut items = self.summaries(filter, &cursor, limit + 1)?;
            let has_more = items.len() > limit;
            items.truncate(limit);
            if let Some(last) = items.last() {
                cursor.before = Some(Position {
                    started_at: last.started_at,
                    id: last.id,
                });
            }
            cursor.search = None;
            return Ok(ChainPage {
                items,
                next_cursor: if has_more {
                    Some(encode_cursor(&cursor)?)
                } else {
                    None
                },
            });
        }

        let mut items = Vec::with_capacity(limit);
        let mut scanned = 0;
        let mut active_chain: Option<ChainSummary> = None;
        let mut pending_summaries = VecDeque::new();
        loop {
            if scanned > 0 && Instant::now() >= self.deadline {
                return Ok(ChainPage {
                    items,
                    next_cursor: Some(encode_cursor(&cursor)?),
                });
            }
            let lookup = if let Some(pending) = &cursor.search {
                match &active_chain {
                    Some(chain) if chain.id == pending.chain_id => Ok(Some(chain.clone())),
                    _ => self.summary(pending.chain_id, cursor.snapshot),
                }
            } else {
                let load = if pending_summaries.is_empty() {
                    self.summaries(filter, &cursor, 200)
                        .map(|chains| pending_summaries.extend(chains))
                } else {
                    Ok(())
                };
                load.map(|()| pending_summaries.pop_front())
            };
            let chain = match lookup {
                Err(error) if scanned > 0 && is_interrupted(&error) => {
                    return Ok(ChainPage {
                        items,
                        next_cursor: Some(encode_cursor(&cursor)?),
                    })
                }
                other => other?,
            };
            let Some(chain) = chain else {
                // A pending chain can disappear through retention. Continue below
                // the saved ordering position rather than restarting its search.
                if cursor.search.take().is_some() {
                    continue;
                }
                return Ok(ChainPage {
                    items,
                    next_cursor: None,
                });
            };
            // A resumed search resolves membership again after retention. The
            // flag belongs to the complete chain, not the payload candidate.
            if filter
                .contains_flag
                .is_some_and(|flag| flag != chain.contains_flag)
            {
                cursor.before = Some(Position {
                    started_at: chain.started_at,
                    id: chain.id,
                });
                cursor.search = None;
                active_chain = None;
                continue;
            }
            let after = cursor
                .search
                .as_ref()
                .and_then(|search| search.after.clone());
            active_chain = Some(chain.clone());
            let candidates = self.members(
                chain.id,
                cursor.snapshot,
                after.as_ref(),
                (MAX_PAYLOAD_CANDIDATES - scanned).min(200) + 1,
                Some(filter),
            );
            let candidates = match candidates {
                Err(error) if scanned > 0 && is_interrupted(&error) => {
                    return Ok(ChainPage {
                        items,
                        next_cursor: Some(encode_cursor(&cursor)?),
                    })
                }
                other => other?,
            };
            let has_more = candidates.len() > (MAX_PAYLOAD_CANDIDATES - scanned).min(200);
            let take = (MAX_PAYLOAD_CANDIDATES - scanned).min(200);
            let mut found = false;
            let mut last = after;
            for session in candidates.into_iter().take(take) {
                if scanned > 0 && Instant::now() >= self.deadline {
                    cursor.search = Some(SearchPosition {
                        chain_id: chain.id,
                        after: last,
                    });
                    return Ok(ChainPage {
                        items,
                        next_cursor: Some(encode_cursor(&cursor)?),
                    });
                }
                scanned += 1;
                last = Some(Position {
                    started_at: session.started_at,
                    id: session.id,
                });
                if let Some(stored) = self.stored_session(session.id)? {
                    let payload = read_payload(data_dir.to_path_buf(), &stored)?;
                    if search.matches(&payload.c2s, &payload.s2c) {
                        found = true;
                        break;
                    }
                }
            }
            if found || !has_more {
                cursor.before = Some(Position {
                    started_at: chain.started_at,
                    id: chain.id,
                });
                cursor.search = None;
                active_chain = None;
                if found {
                    items.push(chain);
                }
            } else {
                // Save the previous completed chain position as well as progress
                // inside this one. Empty search pages still have a advancing cursor.
                cursor.search = Some(SearchPosition {
                    chain_id: chain.id,
                    after: last,
                });
            }
            if items.len() == limit || scanned == MAX_PAYLOAD_CANDIDATES {
                return Ok(ChainPage {
                    items,
                    next_cursor: Some(encode_cursor(&cursor)?),
                });
            }
        }
    }

    fn stored_session(&self, id: i64) -> Result<Option<crate::domain::StoredSession>> {
        // Read segment addressing within the same SQLite snapshot as membership.
        Ok(self.connection.query_row(&format!("SELECT {SESSION_COLUMNS}, s.segment_id, seg.filename, s.segment_offset, s.record_length FROM sessions s JOIN sources src ON src.id=s.source_id JOIN segments seg ON seg.id=s.segment_id WHERE s.id=?1"), [id], |row| Ok(crate::domain::StoredSession {
            summary: map_session_summary(row)?, segment_id: row.get(26)?, segment_filename: row.get(27)?, segment_offset: row.get::<_, i64>(28)? as u64, record_length: row.get::<_, i64>(29)? as u64,
        })).optional()?)
    }

    pub fn member_page(
        &self,
        id: i64,
        cursor: Option<MemberCursor>,
        snapshot: Option<i64>,
        limit: usize,
    ) -> Result<Option<MemberPage>> {
        let snapshot = match &cursor {
            Some(cursor) => cursor.snapshot,
            None => snapshot.unwrap_or(self.snapshot()?),
        };
        if snapshot < 0 {
            bail!("invalid chain snapshot");
        }
        let Some(chain) = self.summary(id, snapshot)? else {
            return Ok(None);
        };
        let limit = limit.clamp(1, 200);
        let mut items = self.members(
            id,
            snapshot,
            cursor.as_ref().map(|cursor| &cursor.after),
            limit + 1,
            None,
        )?;
        let has_more = items.len() > limit;
        items.truncate(limit);
        let next_cursor = if has_more {
            items
                .last()
                .map(|last| {
                    encode_cursor(&MemberCursor {
                        snapshot,
                        after: Position {
                            started_at: last.started_at,
                            id: last.id,
                        },
                    })
                })
                .transpose()?
        } else {
            None
        };
        Ok(Some(MemberPage {
            chain,
            items,
            next_cursor,
        }))
    }

    fn summaries(
        &self,
        filter: &SessionFilter,
        cursor: &ChainCursor,
        limit: usize,
    ) -> Result<Vec<ChainSummary>> {
        let mut values = vec![Value::Integer(cursor.snapshot)];
        let mut scope = String::new();
        // Only complete key components may prune input before gap detection.
        if let Some(source) = filter.source_id {
            scope.push_str(&format!(" AND source_id = {}", bind(&mut values, source)));
        }
        if let Some(client) = filter.client_ip {
            scope.push_str(&format!(
                " AND client_ip = {}",
                bind(&mut values, Value::Blob(ip_to_blob(client)))
            ));
        }
        let cte = self.membership_cte(cursor.snapshot, &scope, &values, None)?;
        let matched = member_conditions(filter, &mut values);
        let mut predicates = Vec::new();
        if let Some(flag) = filter.contains_flag {
            let value = bind(&mut values, i64::from(flag));
            predicates.push(format!("contains_flag = {value}"));
        }
        if let Some(before) = &cursor.before {
            let time = bind(&mut values, before.started_at);
            let id = bind(&mut values, before.id);
            predicates.push(format!("(started_at, id) < ({time}, {id})"));
        }
        let after = if predicates.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", predicates.join(" AND "))
        };
        let limit = bind(&mut values, limit as i64);
        let sql = format!("{cte}, summaries AS ({}) SELECT * FROM summaries{after} ORDER BY started_at DESC, id DESC LIMIT {limit}", aggregate(&matched, None));
        self.query_summaries(&sql, values, cursor.snapshot)
    }

    pub fn summary(&self, id: i64, snapshot: i64) -> Result<Option<ChainSummary>> {
        let Some(scope) = self.anchor_scope(id, snapshot)? else {
            return Ok(None);
        };
        let values = vec![Value::Integer(snapshot), Value::Integer(id)];
        let sql = format!(
            "{} {}",
            self.membership_cte(snapshot, &scope, &values, Some(id))?,
            aggregate(
                "1",
                Some("s.chain_start = (SELECT chain_token FROM temp.chain_membership WHERE session_id=?2)")
            )
        );
        Ok(self
            .query_summaries(&sql, values, snapshot)?
            .into_iter()
            .next())
    }

    /// Resolve a bounded session page together, keeping full unfiltered chains.
    /// Prune only complete keys before gap detection, then select chains that
    /// contain an anchor. This avoids one catalog window scan per page row.
    pub fn summaries_for_sessions(&self, ids: &[i64], snapshot: i64) -> Result<Vec<ChainSummary>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut values = vec![Value::Integer(snapshot)];
        let anchors = ids
            .iter()
            .map(|id| bind(&mut values, *id))
            .collect::<Vec<_>>()
            .join(",");
        let scope = format!(
            " AND ((collector_id, client_ip, source_id) IN
                (SELECT collector_id, client_ip, source_id FROM sessions WHERE id IN ({anchors}))
                OR (collector_id IS NULL AND id IN ({anchors})))"
        );
        let sql = format!(
            "{} {}",
            self.membership_cte(snapshot, &scope, &values, None)?,
            aggregate(&format!("s.id IN ({anchors})"), None)
        );
        self.query_summaries(&sql, values, snapshot)
    }

    /// Materialize only complete selected keys, once per request/snapshot. The
    /// file-backed temporary ID index prevents payload search from re-running
    /// correlation for every singleton chain. It never writes the main catalog.
    fn membership_cte(
        &self,
        snapshot: i64,
        scope: &str,
        values: &[Value],
        anchor: Option<i64>,
    ) -> Result<String> {
        if self.membership_snapshot.get() != Some(snapshot) {
            self.connection
                .execute("DELETE FROM temp.chain_membership", [])?;
            self.loaded_scopes.borrow_mut().clear();
            self.membership_snapshot.set(Some(snapshot));
        }
        let known_anchor = match anchor {
            Some(id) => self
                .connection
                .query_row(
                    "SELECT 1 FROM temp.chain_membership WHERE session_id=?1",
                    [id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some(),
            None => false,
        };
        let key = format!("{scope}:{values:?}");
        if !known_anchor && !self.loaded_scopes.borrow().contains(&key) {
            self.connection.execute(&format!(
                "{} INSERT OR REPLACE INTO temp.chain_membership SELECT id, chain_start FROM members",
                correlation_cte(scope)), params_from_iter(values))?;
            self.loaded_scopes.borrow_mut().insert(key);
        }
        Ok(format!(
            "WITH members AS (
            SELECT s.*, CASE WHEN collector_id IS NULL THEN id ELSE 0 END AS legacy_id,
                m.chain_token AS chain_start
            FROM sessions s JOIN temp.chain_membership m ON m.session_id=s.id
            WHERE s.id<=?1 AND (s.protocol!=0 OR s.bytes_c2s!=0 OR s.bytes_s2c!=0){scope}
        )"
        ))
    }

    fn query_summaries(
        &self,
        sql: &str,
        values: Vec<Value>,
        snapshot: i64,
    ) -> Result<Vec<ChainSummary>> {
        let mut statement = self.connection.prepare(sql)?;
        let rows = statement.query_map(params_from_iter(values), |row| {
            Ok(ChainSummary {
                member_ids: {
                    let ids: String = row.get(14)?;
                    let mut ids = ids
                        .split(',')
                        .map(|id| {
                            id.parse::<i64>()
                                .map_err(|error| to_sql_error(error.into()))
                        })
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    ids.sort_unstable();
                    ids
                },
                known_matches: Vec::new(),
                id: row.get(0)?,
                collector_id: row.get(1)?,
                source_id: row.get(2)?,
                source_name: row.get(3)?,
                client_ip: blob_to_ip(&row.get::<_, Vec<u8>>(4)?).map_err(to_sql_error)?,
                started_at: row.get(5)?,
                ended_at: row.get(6)?,
                session_count: row.get::<_, i64>(7)? as u64,
                bytes_c2s: row.get::<_, i64>(8)? as u64,
                bytes_s2c: row.get::<_, i64>(9)? as u64,
                contains_flag: row.get(10)?,
                flag_count: row.get::<_, i64>(11)? as u64,
                suricata_alerts: row.get::<_, i64>(12)? as u64,
                incomplete: row.get(13)?,
                snapshot_id: snapshot,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn anchor_scope(&self, id: i64, snapshot: i64) -> Result<Option<String>> {
        let exists = self
            .connection
            .query_row(
                "SELECT 1 FROM sessions WHERE id=?1 AND id<=?2",
                [id, snapshot],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        Ok(exists.then(|| " AND ((collector_id IS NOT NULL AND collector_id = (SELECT collector_id FROM sessions WHERE id=?2) AND client_ip = (SELECT client_ip FROM sessions WHERE id=?2) AND source_id = (SELECT source_id FROM sessions WHERE id=?2)) OR (collector_id IS NULL AND id=?2))".to_owned()))
    }

    fn members(
        &self,
        id: i64,
        snapshot: i64,
        after: Option<&Position>,
        limit: usize,
        filter: Option<&SessionFilter>,
    ) -> Result<Vec<SessionSummary>> {
        let Some(scope) = self.anchor_scope(id, snapshot)? else {
            return Ok(Vec::new());
        };
        let mut values = vec![Value::Integer(snapshot), Value::Integer(id)];
        let cte = self.membership_cte(snapshot, &scope, &values, Some(id))?;
        let mut extra = String::new();
        if let Some(after) = after {
            let time = bind(&mut values, after.started_at);
            let id = bind(&mut values, after.id);
            extra.push_str(&format!(" AND (s.started_at, s.id) > ({time}, {id})"));
        }
        if let Some(filter) = filter {
            extra.push_str(&format!(
                " AND ({})",
                member_conditions(filter, &mut values)
            ));
        }
        let limit = bind(&mut values, limit as i64);
        let sql = format!("{cte} SELECT {SESSION_COLUMNS} FROM members s JOIN sources src ON src.id=s.source_id WHERE s.chain_start=(SELECT chain_token FROM temp.chain_membership WHERE session_id=?2){extra} ORDER BY s.started_at, s.id LIMIT {limit}");
        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values), map_session_summary)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn bind(values: &mut Vec<Value>, value: impl Into<Value>) -> String {
    values.push(value.into());
    format!("?{}", values.len())
}

// Flags are a whole-chain predicate; the remaining metadata and all payload
// terms must still match one member. Standalone filtering lives in catalog.rs.
fn member_conditions(filter: &SessionFilter, values: &mut Vec<Value>) -> String {
    let mut result = vec!["1".to_owned()];
    for (column, value) in [
        ("source_id", filter.source_id.map(Value::Integer)),
        (
            "protocol",
            filter.protocol.map(|v| Value::Integer(v as i64)),
        ),
        (
            "client_ip",
            filter.client_ip.map(|v| Value::Blob(ip_to_blob(v))),
        ),
        (
            "server_ip",
            filter.server_ip.map(|v| Value::Blob(ip_to_blob(v))),
        ),
        (
            "client_port",
            filter.client_port.map(|v| Value::Integer(i64::from(v))),
        ),
        (
            "server_port",
            filter.server_port.map(|v| Value::Integer(i64::from(v))),
        ),
    ] {
        if let Some(value) = value {
            result.push(format!("s.{column} = {}", bind(values, value)));
        }
    }
    if let Some(value) = filter.started_after {
        result.push(format!("s.started_at >= {}", bind(values, value)));
    }
    result.join(" AND ")
}

fn correlation_cte(scope: &str) -> String {
    // A window callback streams one complete key in capture order. Its active
    // heads expire twelve seconds after their last response ends. Payload filters
    // run only after membership.
    format!(
        "WITH members AS (
        SELECT id,
            chain_v3(id, started_at, connection_id, client_port, server_ip, server_port,
                chain_cookie, chain_authorization, ended_at,
                chain_cookie_pairs, chain_set_cookie, http_host, http_path) OVER (
                PARTITION BY collector_id, client_ip, source_id,
                    CASE WHEN collector_id IS NULL THEN id ELSE 0 END
                ORDER BY started_at, id ROWS UNBOUNDED PRECEDING) AS chain_start
        FROM sessions WHERE id<=?1 AND (protocol!=0 OR bytes_c2s!=0 OR bytes_s2c!=0){scope}
    )"
    )
}

fn aggregate(matched: &str, target: Option<&str>) -> String {
    let target = target.map_or(String::new(), |value| format!(" WHERE {value}"));
    format!("SELECT MIN(s.id) AS id, s.collector_id, s.source_id, src.name AS source_name, s.client_ip,
        MIN(s.started_at) AS started_at, MAX(s.ended_at) AS ended_at, COUNT(*) AS session_count,
        SUM(s.bytes_c2s) AS bytes_c2s, SUM(s.bytes_s2c) AS bytes_s2c, MAX(s.contains_flag) AS contains_flag,
        SUM(s.flag_count) AS flag_count, SUM(s.suricata_alerts) AS suricata_alerts, MAX(s.incomplete) AS incomplete,
        GROUP_CONCAT(s.id) AS member_ids
        FROM members s JOIN sources src ON src.id=s.source_id{target}
        GROUP BY s.collector_id, s.client_ip, s.source_id, s.legacy_id, s.chain_start HAVING MAX({matched}) != 0")
}

pub fn is_interrupted(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ChainQueryBudgetExceeded>().is_some()
        || error.chain().any(|cause| {
            matches!(cause.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(code, _)) if code.code == rusqlite::ErrorCode::OperationInterrupted)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::SourceInput, storage::record::append_record};
    use std::fs::OpenOptions;

    struct Fixture {
        directory: tempfile::TempDir,
        catalog: Catalog,
    }
    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let catalog = Catalog::open(directory.path().join("index.sqlite")).unwrap();
            for (name, port) in [("web", 8080), ("other", 9000)] {
                catalog
                    .create_source(&SourceInput {
                        collector_id: None,
                        name: name.into(),
                        port,
                        enabled: true,
                    })
                    .unwrap();
            }
            catalog
                .connection()
                .unwrap()
                .execute(
                    "INSERT INTO segments(id,filename,created_at) VALUES(1,'test.seg',0)",
                    [],
                )
                .unwrap();
            Self { directory, catalog }
        }
        fn add(
            &self,
            id: i64,
            start: i64,
            collector: Option<&str>,
            client: &str,
            source: i64,
            flag: bool,
        ) {
            let mut segment = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(self.directory.path().join("segments/test.seg"))
                .unwrap();
            let request = format!("GET /{id} HTTP/1.1\r\nHost: test\r\n\r\n");
            let reply = if flag {
                b"FLAG{test}".as_slice()
            } else {
                b"response"
            };
            let record = append_record(&mut segment, id, request.as_bytes(), reply).unwrap();
            self.catalog.connection().unwrap().execute(
                "INSERT INTO sessions(id,segment_id,segment_offset,record_length,started_at,ended_at,source_id,client_ip,client_port,server_ip,server_port,protocol,bytes_c2s,bytes_s2c,contains_flag,flag_count,collector_id,first_payload_c2s_at,first_payload_s2c_at) VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8,?9,8080,1,?10,?11,?12,?12,?13,?4,?5)",
                rusqlite::params![id, record.offset as i64, record.length as i64, start, start, source, ip_to_blob(client.parse().unwrap()), 40_000, ip_to_blob("10.0.0.1".parse().unwrap()), request.len() as i64, reply.len() as i64, flag, collector],
            ).unwrap();
        }
        fn reader(&self) -> ChainReader {
            ChainReader::open(&self.catalog).unwrap()
        }
        fn list(&self, filter: &SessionFilter) -> ChainPage {
            self.reader()
                .list(
                    filter,
                    None,
                    &PayloadSearch::default(),
                    self.directory.path(),
                )
                .unwrap()
        }
    }

    #[test]
    fn legacy_auth_backfill_is_resumable_and_preserves_record_pointers_and_bytes() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        let mut segment = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(f.directory.path().join("segments/test.seg"))
            .unwrap();
        let request = b"GET / HTTP/1.1\r\nCookie: sid=shared\r\n\r\n";
        for id in 1..=2 {
            let location = append_record(
                &mut segment,
                id,
                request,
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            )
            .unwrap();
            f.catalog.connection().unwrap().execute(
                "INSERT INTO sessions(id,segment_id,segment_offset,record_length,started_at,ended_at,source_id,client_ip,client_port,server_ip,server_port,protocol,bytes_c2s,bytes_s2c,collector_id) VALUES(?1,1,?2,?3,?4,?4,1,X'0A000002',?5,X'0A000001',8080,1,?6,38,'one')",
                rusqlite::params![id,location.offset as i64,location.length as i64,id*100_000,40000+id,request.len() as i64]).unwrap();
        }
        let path = f.directory.path().join("segments/test.seg");
        let before = std::fs::read(&path).unwrap();
        let stored = f.catalog.get_session(1).unwrap().unwrap();
        assert_eq!(
            f.list(&SessionFilter {
                limit: 100,
                ..Default::default()
            })
            .items
            .len(),
            2
        );
        f.catalog.refresh_chain_auth(f.directory.path()).unwrap();
        assert_eq!(
            f.list(&SessionFilter {
                limit: 100,
                ..Default::default()
            })
            .items
            .len(),
            1
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let after = f.catalog.get_session(1).unwrap().unwrap();
        assert_eq!(
            (after.segment_offset, after.record_length),
            (stored.segment_offset, stored.record_length)
        );
        assert_eq!(after.summary.connection_id, None);
        // An already indexed catalog does not reread payloads at startup.
        std::fs::remove_file(path).unwrap();
        f.catalog.refresh_chain_auth(f.directory.path()).unwrap();
        f.catalog
            .connection()
            .unwrap()
            .execute("UPDATE sessions SET chain_auth_version=NULL WHERE id=2", [])
            .unwrap();
        assert!(f.catalog.refresh_chain_auth(f.directory.path()).is_err());
        let version: Option<i64> = f
            .catalog
            .connection()
            .unwrap()
            .query_row(
                "SELECT chain_auth_version FROM sessions WHERE id=2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            version, None,
            "a failed payload read must not mark backfill complete"
        );
    }

    #[test]
    fn indexed_response_cookies_bridge_connections_with_scope_and_exclude_language() {
        let f = Fixture::new();
        let dir = f.directory.path();
        std::fs::create_dir(dir.join("segments")).unwrap();
        let mut segment = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("segments/test.seg"))
            .unwrap();
        let db = f.catalog.connection().unwrap();
        let version_one_cookie = vec![7u8; 32];
        for (index, (start, end, connection, host, path, cookie, set_cookie)) in [
            (0, 100, "a", "web.test", "/login", "", "sid=one; Path=/api"),
            (50, 80, "b", "web.test", "/api", "sid=one; v=parallel", ""),
            (
                200,
                200,
                "c",
                "other.test",
                "/api",
                "sid=one; v=parallel",
                "",
            ),
            (300, 300, "d", "web.test", "/apix", "sid=one; v=x", ""),
            (
                12_000_100,
                12_000_100,
                "e",
                "web.test",
                "/api/x",
                "language=ru; sid=one",
                "",
            ),
            (
                12_000_200,
                12_000_200,
                "f",
                "web.test",
                "/api/x",
                "sid=one; language=en",
                "",
            ),
            (
                12_000_300,
                12_000_300,
                "f",
                "web.test",
                "/api/x",
                "sid=one",
                "sid=one; Max-Age=0; Path=/api",
            ),
            (
                12_000_400, 12_000_400, "g", "web.test", "/api/x", "sid=one", "",
            ),
            (
                30_000_000,
                30_000_000,
                "h",
                "web.test",
                "/",
                "",
                "language=ru",
            ),
            (
                30_000_001,
                30_000_001,
                "i",
                "web.test",
                "/",
                "language=ru",
                "",
            ),
            (
                30_000_002,
                30_000_002,
                "j",
                "web.test",
                "/",
                "language=ru",
                "",
            ),
            (
                60_000_000,
                60_000_000,
                "k",
                "web.test",
                "/",
                "",
                "sid=shared",
            ),
            (
                60_000_001,
                60_000_001,
                "l",
                "web.test",
                "/",
                "",
                "sid=shared",
            ),
            (
                60_000_002,
                60_000_002,
                "m",
                "web.test",
                "/",
                "sid=shared",
                "",
            ),
            (
                80_000_000,
                80_000_000,
                "n",
                "web.test",
                "/",
                "",
                "sid=short; Max-Age=1",
            ),
            (
                81_000_000,
                81_000_000,
                "o",
                "web.test",
                "/",
                "sid=short",
                "",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let id = index as i64 + 1;
            let request_header = if cookie.is_empty() {
                String::new()
            } else {
                format!("Cookie: {cookie}\r\n")
            };
            let response_header = if set_cookie.is_empty() {
                String::new()
            } else {
                format!("Set-Cookie: {set_cookie}\r\n")
            };
            let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{request_header}\r\n");
            let response = format!("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n{response_header}\r\n");
            let record =
                append_record(&mut segment, id, request.as_bytes(), response.as_bytes()).unwrap();
            db.execute(
                "INSERT INTO sessions(
                    id,segment_id,segment_offset,record_length,started_at,ended_at,
                    source_id,client_ip,client_port,server_ip,server_port,protocol,
                    bytes_c2s,bytes_s2c,collector_id,http_host,http_path,connection_id,
                    chain_auth_version,chain_cookie
                ) VALUES(?1,1,?2,?3,?4,?5,1,X'0A000002',40000,X'0A000001',8080,1,
                    ?6,?7,'one',?8,?9,?10,1,?11)",
                rusqlite::params![
                    id,
                    record.offset as i64,
                    record.length as i64,
                    start,
                    end,
                    request.len() as i64,
                    response.len() as i64,
                    host,
                    path,
                    connection,
                    version_one_cookie
                ],
            )
            .unwrap();
        }
        f.catalog.refresh_chain_auth(dir).unwrap();
        let mut members = f
            .list(&SessionFilter {
                limit: 100,
                ..Default::default()
            })
            .items
            .into_iter()
            .map(|chain| chain.member_ids)
            .collect::<Vec<_>>();
        members.sort_unstable();
        assert_eq!(
            members,
            vec![
                vec![1, 5, 6, 7],
                vec![2, 3],
                vec![4],
                vec![8],
                vec![9],
                vec![10],
                vec![11],
                vec![12],
                vec![13],
                vec![14],
                vec![15],
                vec![16]
            ]
        );
    }

    #[test]
    fn slow_responses_do_not_count_as_idle_but_over_twelve_seconds_after_response_splits() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for (id, start, end, port) in [
            (1, 0, 20_000_000, 41000),
            (2, 1_000_000, 1_100_000, 42000),
            (3, 20_300_000, 22_000_000, 41000),
            (4, 26_500_000, 29_000_000, 41000),
            (5, 41_000_000, 41_100_000, 41000),
            (6, 53_100_001, 53_100_100, 41000),
        ] {
            f.add(id, start, Some("one"), "10.0.0.2", 1, false);
            f.catalog
                .connection()
                .unwrap()
                .execute(
                    "UPDATE sessions SET ended_at=?1,client_port=?2 WHERE id=?3",
                    [end, port, id],
                )
                .unwrap();
        }
        let page = f.list(&SessionFilter {
            limit: 100,
            ..Default::default()
        });
        assert_eq!(
            page.items
                .iter()
                .map(|c| (c.id, c.session_count))
                .collect::<Vec<_>>(),
            vec![(6, 1), (2, 1), (1, 4)]
        );
        let members = f.reader().member_page(1, None, None, 100).unwrap().unwrap();
        assert_eq!(
            members.items.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![1, 3, 4, 5]
        );
        assert_eq!(members.chain.ended_at, 41_100_000);
    }

    #[test]
    fn parallel_connections_do_not_supply_each_others_idle_context() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for (id, time, port) in [
            (1, 0, 41000),
            (2, 8_000_000, 42000),
            (3, 16_000_000, 41000),
            (4, 20_000_000, 42000),
        ] {
            f.add(id, time, Some("one"), "10.0.0.2", 1, false);
            f.catalog
                .connection()
                .unwrap()
                .execute("UPDATE sessions SET client_port=?1 WHERE id=?2", [port, id])
                .unwrap();
        }
        let page = f.list(&SessionFilter {
            limit: 100,
            ..Default::default()
        });
        assert_eq!(
            page.items
                .iter()
                .map(|c| (c.id, c.session_count))
                .collect::<Vec<_>>(),
            vec![(3, 1), (2, 2), (1, 1)]
        );
        let reader = f.reader();
        let middle = reader.summary(2, 4).unwrap().unwrap();
        assert!(middle.contains_session(&f.catalog.get_session(4).unwrap().unwrap().summary));
        assert!(!middle.contains_session(&f.catalog.get_session(3).unwrap().unwrap().summary));
        assert_eq!(
            reader
                .member_page(2, None, Some(4), 20)
                .unwrap()
                .unwrap()
                .items
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![2, 4]
        );
    }

    #[test]
    fn credentials_bridge_connections_but_only_the_latest_step_supplies_evidence() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        let db = f.catalog.connection().unwrap();
        for (id, connection, cookie, authorization) in [
            (1, "a", Some("sid=one"), None),
            (2, "b", Some("sid=one"), None),
            (3, "b", None, None),
            (4, "c", Some("sid=one"), None),
            (5, "d", None, Some("Bearer one")),
            (6, "e", None, Some("Bearer one")),
            (7, "f", None, None),
            (8, "g", None, None),
            (9, "h", None, Some("sid=one")),
        ] {
            f.add(id, id * 5_000_000, Some("one"), "10.0.0.2", 1, false);
            let headers = format!(
                "GET / HTTP/1.1\r\n{}{}\r\n",
                cookie
                    .map(|s| format!("Cookie: {s}\r\n"))
                    .unwrap_or_default(),
                authorization
                    .map(|s| format!("Authorization: {s}\r\n"))
                    .unwrap_or_default()
            );
            let auth = super::super::chain_auth::Credentials::from_session(
                crate::domain::SessionProtocol::Http,
                headers.as_bytes(),
                &[],
                None,
                0,
            );
            db.execute("UPDATE sessions SET connection_id=?1,chain_cookie=?2,chain_authorization=?3 WHERE id=?4",
                rusqlite::params![connection,auth.cookie,auth.authorization,id]).unwrap();
        }
        let mut chains = f
            .list(&SessionFilter {
                limit: 100,
                ..Default::default()
            })
            .items;
        chains.sort_by_key(|c| c.id);
        assert_eq!(
            chains
                .iter()
                .map(|c| (c.id, c.session_count))
                .collect::<Vec<_>>(),
            vec![(1, 3), (4, 1), (5, 2), (7, 1), (8, 1), (9, 1)]
        );
    }

    #[test]
    fn latest_candidate_wins_without_union_and_connection_generations_are_distinct() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        let db = f.catalog.connection().unwrap();
        for (id, connection, cookie) in [
            (1, "a", 1u8),
            (2, "b", 2),
            (3, "a", 2),
            (4, "fresh-generation", 3),
        ] {
            f.add(id, 0, Some("one"), "10.0.0.2", 1, false);
            db.execute(
                "UPDATE sessions SET connection_id=?1,chain_cookie=?2 WHERE id=?3",
                rusqlite::params![connection, vec![cookie; 32], id],
            )
            .unwrap();
        }
        let mut chains = f
            .list(&SessionFilter {
                limit: 100,
                ..Default::default()
            })
            .items;
        chains.sort_by_key(|c| c.id);
        assert_eq!(
            chains
                .iter()
                .map(|c| (c.id, c.session_count))
                .collect::<Vec<_>>(),
            vec![(1, 1), (2, 2), (4, 1)]
        );
        assert_eq!(chains[1].member_ids, vec![2, 3]);
    }

    #[test]
    fn one_hundred_steps_is_a_hard_boundary_even_with_equal_times_and_credentials() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for id in 1..=201 {
            f.add(id, 0, Some("one"), "10.0.0.2", 1, id == 101);
        }
        f.catalog
            .connection()
            .unwrap()
            .execute(
                "UPDATE sessions SET chain_cookie=?1,connection_id=CAST(id AS TEXT)",
                [vec![7u8; 32]],
            )
            .unwrap();
        let page = f.list(&SessionFilter {
            limit: 100,
            ..Default::default()
        });
        assert_eq!(
            page.items
                .iter()
                .map(|c| (c.id, c.session_count))
                .collect::<Vec<_>>(),
            vec![(201, 1), (101, 100), (1, 100)]
        );
        assert!(page.items.iter().all(|c| c.member_ids.len() <= 100));
        let matched = f.list(&SessionFilter {
            contains_flag: Some(true),
            ..Default::default()
        });
        assert_eq!(matched.items.len(), 1);
        assert_eq!(matched.items[0].member_ids, (101..=200).collect::<Vec<_>>());
        let reader = f.reader();
        let old = reader.summary(101, 100).unwrap();
        assert!(old.is_none());
        assert_eq!(
            reader.summary(100, 100).unwrap().unwrap().session_count,
            100
        );
        assert_eq!(reader.summary(101, 201).unwrap().unwrap().id, 101);
    }

    #[test]
    fn idle_window_uses_response_endings_and_all_key_components() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        f.add(1, 0, Some("one"), "10.0.0.2", 1, false);
        f.add(2, 8_000_000, Some("one"), "10.0.0.2", 1, false);
        f.add(3, 16_000_000, Some("one"), "10.0.0.2", 1, true);
        f.add(4, 28_000_000, Some("one"), "10.0.0.2", 1, false);
        f.add(5, 40_000_001, Some("one"), "10.0.0.2", 1, false);
        f.add(6, 8_000_000, Some("two"), "10.0.0.2", 1, false);
        f.add(7, 8_000_000, Some("one"), "10.0.0.3", 1, false);
        f.add(8, 8_000_000, Some("one"), "10.0.0.2", 2, false);
        f.add(9, 8_000_000, None, "10.0.0.2", 1, false);
        f.add(10, 8_000_000, None, "10.0.0.2", 1, false);
        let page = f.list(&SessionFilter {
            limit: 100,
            ..Default::default()
        });
        assert_eq!(page.items.len(), 7);
        let chain = page.items.iter().find(|chain| chain.id == 1).unwrap();
        assert_eq!(chain.session_count, 4);
        assert_eq!(chain.started_at, 0);
        assert!(chain.contains_flag);
        assert_eq!(chain.flag_count, 1);
        assert!(chain.contains_session(&f.catalog.get_session(3).unwrap().unwrap().summary));
        assert!(!chain.contains_session(&f.catalog.get_session(5).unwrap().unwrap().summary));
        assert!(!chain.contains_session(&f.catalog.get_session(6).unwrap().unwrap().summary));
        assert!(page
            .items
            .iter()
            .filter(|chain| chain.collector_id.is_none())
            .all(|chain| chain.session_count == 1));
        let mut batch = f
            .reader()
            .summaries_for_sessions(&[3, 5, 6, 7, 8, 9, 10], 10)
            .unwrap();
        batch.sort_by_key(|chain| chain.id);
        assert_eq!(
            batch
                .iter()
                .map(|chain| (chain.id, chain.session_count))
                .collect::<Vec<_>>(),
            vec![(1, 4), (5, 1), (6, 1), (7, 1), (8, 1), (9, 1), (10, 1)]
        );
    }

    #[test]
    fn filters_preserve_context_and_member_pages_keep_whole_chain() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for id in 1..=3 {
            f.add(id, (id - 1) * 800_000, Some("one"), "::1", 1, id == 3);
        }
        let filter = SessionFilter {
            contains_flag: Some(true),
            limit: 1,
            ..Default::default()
        };
        let page = f.list(&filter);
        assert_eq!(page.items[0].session_count, 3);
        assert_eq!(page.items[0].started_at, 0);
        let reader = f.reader();
        let mut cursor = None;
        let mut ids = Vec::new();
        loop {
            let page = reader.member_page(1, cursor, None, 1).unwrap().unwrap();
            ids.extend(page.items.iter().map(|member| member.id));
            cursor = page
                .next_cursor
                .as_deref()
                .map(decode_cursor::<MemberCursor>)
                .transpose()
                .unwrap();
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(ids, vec![1, 2, 3]);
        let payload = f
            .reader()
            .list(
                &filter,
                None,
                &PayloadSearch::new(vec!["FLAG{test}".into(), "/3 HTTP".into()]).unwrap(),
                f.directory.path(),
            )
            .unwrap();
        assert_eq!(payload.items[0].session_count, 3);
        assert_eq!(payload.items[0].id, 1);
        let context = f
            .reader()
            .list(
                &filter,
                None,
                &PayloadSearch::new(vec!["/1 HTTP".into()]).unwrap(),
                f.directory.path(),
            )
            .unwrap();
        assert_eq!(
            context.items.len(),
            1,
            "the flag can belong to a later member"
        );
        assert_eq!(context.items[0].id, 1);
        assert_eq!(context.items[0].session_count, 3);
        let no_match = f
            .reader()
            .list(
                &filter,
                None,
                &PayloadSearch::new(vec!["FLAG{test}".into(), "/1 HTTP".into()]).unwrap(),
                f.directory.path(),
            )
            .unwrap();
        assert!(
            no_match.items.is_empty(),
            "all payload terms must still match the same member"
        );
        // A mixed chain has non-flag context, but is not a flag-free chain.
        f.add(4, 14_000_000, Some("one"), "::1", 1, false);
        let unflagged = SessionFilter {
            contains_flag: Some(false),
            limit: 100,
            ..Default::default()
        };
        let page = f.list(&unflagged);
        assert_eq!(page.items.iter().map(|c| c.id).collect::<Vec<_>>(), vec![4]);
        let excluded = f
            .reader()
            .list(
                &unflagged,
                None,
                &PayloadSearch::new(vec!["/1 HTTP".into()]).unwrap(),
                f.directory.path(),
            )
            .unwrap();
        assert!(excluded.items.is_empty());
    }

    #[test]
    fn resumed_payload_search_rechecks_chain_flags_after_retention() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        f.add(1, 0, Some("one"), "::1", 1, false);
        f.add(2, 100_000, Some("one"), "::1", 1, true);
        let resume = ChainCursor {
            snapshot: 2,
            before: None,
            search: Some(SearchPosition {
                chain_id: 1,
                after: None,
            }),
        };
        f.catalog
            .connection()
            .unwrap()
            .execute("DELETE FROM sessions WHERE id=2", [])
            .unwrap();
        let page = f
            .reader()
            .list(
                &SessionFilter {
                    contains_flag: Some(true),
                    limit: 100,
                    ..Default::default()
                },
                Some(resume),
                &PayloadSearch::new(vec!["/1 HTTP".into()]).unwrap(),
                f.directory.path(),
            )
            .unwrap();
        assert!(
            page.items.is_empty(),
            "retention removed the chain's only flag"
        );
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn classification_deadline_returns_error_instead_of_unknown() {
        use crate::attack_rules::{
            AttackRule, CompiledRule, Condition, Field, Operator, RuleInput,
        };
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for id in 1..=3 {
            f.add(id, id * 100_000, Some("one"), "10.0.0.2", 1, false);
        }
        let rule = CompiledRule::new(AttackRule {
            id: 1,
            owner: "team".into(),
            input: RuleInput {
                source_id: 1,
                label: "test".into(),
                enabled: true,
                adjacent: true,
                max_gap: 0,
                steps: vec![vec![Condition {
                    field: Field::Path,
                    op: Operator::Equals,
                    value: "/missing".into(),
                    name: None,
                }]],
            },
        })
        .unwrap();
        let mut reader = f.reader();
        let chain = reader.summary(1, 3).unwrap().unwrap();
        reader.deadline = Instant::now();
        let error = reader
            .classify(&chain, &[rule], f.directory.path())
            .unwrap_err();
        assert!(is_interrupted(&error));
        assert!(error.to_string().contains("chain query budget exceeded"));
    }

    #[test]
    fn late_bridge_merges_chains_but_snapshot_pagination_stays_stable() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        f.add(1, 24_000_000, Some("one"), "10.0.0.2", 1, false);
        f.add(2, 0, Some("one"), "10.0.0.2", 1, false);
        let filter = SessionFilter {
            limit: 1,
            ..Default::default()
        };
        let first = f.list(&filter);
        let cursor = decode_cursor::<ChainCursor>(first.next_cursor.as_deref().unwrap()).unwrap();
        f.add(3, 12_000_000, Some("one"), "10.0.0.2", 1, false);
        let older = f
            .reader()
            .list(
                &filter,
                Some(cursor),
                &PayloadSearch::default(),
                f.directory.path(),
            )
            .unwrap();
        assert_eq!(older.items[0].id, 2);
        assert_eq!(older.items[0].session_count, 1);
        let refreshed = f.list(&filter);
        assert_eq!(refreshed.items.len(), 1);
        assert_eq!(refreshed.items[0].session_count, 3);
        assert_eq!(refreshed.items[0].started_at, 0);
        let old_batch = f.reader().summaries_for_sessions(&[1, 2], 2).unwrap();
        assert_eq!(old_batch.len(), 2);
        assert!(old_batch.iter().all(|chain| chain.session_count == 1));
        let batch = f.reader().summaries_for_sessions(&[2], 3).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].id, 1);
        assert_eq!(batch[0].session_count, 3);
        let members = f.reader().member_page(1, None, None, 20).unwrap().unwrap();
        assert_eq!(
            members
                .items
                .iter()
                .map(|member| member.id)
                .collect::<Vec<_>>(),
            vec![2, 3, 1]
        );
        f.catalog
            .connection()
            .unwrap()
            .execute("DELETE FROM sessions WHERE id=2", [])
            .unwrap();
        assert_eq!(f.list(&filter).items[0].session_count, 2);
    }

    #[test]
    fn payload_search_resumes_across_capped_chains_after_candidate_budget() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for id in 1..=2002 {
            f.add(id, id * 100, Some("one"), "10.0.0.2", 1, false);
        }
        let filter = SessionFilter {
            limit: 10,
            ..Default::default()
        };
        let first = f
            .reader()
            .list(
                &filter,
                None,
                &PayloadSearch::new(vec!["GET /100 HTTP".into(), "Host: test".into()]).unwrap(),
                f.directory.path(),
            )
            .unwrap();
        assert!(first.items.is_empty());
        let cursor = decode_cursor::<ChainCursor>(first.next_cursor.as_deref().unwrap()).unwrap();
        assert_eq!(
            cursor.search.as_ref().unwrap().after.as_ref().unwrap().id,
            98
        );
        let second = f
            .reader()
            .list(
                &filter,
                Some(cursor),
                &PayloadSearch::new(vec!["GET /100 HTTP".into(), "Host: test".into()]).unwrap(),
                f.directory.path(),
            )
            .unwrap();
        assert_eq!(second.items[0].session_count, 100);
        assert_eq!(second.items[0].id, 1);
        assert!(second.next_cursor.is_none());
    }

    #[test]
    fn equal_times_have_deterministic_members_and_chain_pagination() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for id in 1..=5 {
            f.add(id, 0, Some("one"), "10.0.0.2", 1, false);
        }
        f.add(6, 0, Some("two"), "10.0.0.2", 1, false);
        let filter = SessionFilter {
            limit: 1,
            ..Default::default()
        };
        let first = f.list(&filter);
        assert_eq!(first.items[0].id, 6);
        let cursor = decode_cursor(first.next_cursor.as_deref().unwrap()).unwrap();
        let second = f
            .reader()
            .list(
                &filter,
                Some(cursor),
                &PayloadSearch::default(),
                f.directory.path(),
            )
            .unwrap();
        assert_eq!(second.items[0].id, 1);
        assert!(second.next_cursor.is_none());
        let members = f.reader().member_page(1, None, None, 20).unwrap().unwrap();
        assert_eq!(
            members
                .items
                .iter()
                .map(|member| member.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn expensive_read_is_interrupted_without_affecting_storage_or_next_reader() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.directory.path().join("segments")).unwrap();
        for limits in [
            ChainQueryLimits {
                timeout: Duration::from_secs(10),
                max_vm_steps: 20_000,
            },
            ChainQueryLimits {
                timeout: Duration::from_nanos(1),
                ..Default::default()
            },
        ] {
            let reader = ChainReader::open_with_limits(&f.catalog, limits).unwrap();
            let error = reader.connection.query_row(
                "WITH RECURSIVE numbers(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM numbers WHERE x<10000000) SELECT SUM(x) FROM numbers",
                [], |row| row.get::<_, i64>(0),
            ).unwrap_err();
            assert!(is_interrupted(&error.into()));
        }
        f.add(1, 0, Some("one"), "10.0.0.2", 1, false);
        assert_eq!(f.list(&SessionFilter::default()).items.len(), 1);
    }

    #[test]
    fn vm_step_budget_is_shared_by_all_statements_in_a_reader() {
        let f = Fixture::new();
        let reader = ChainReader::open_with_limits(
            &f.catalog,
            ChainQueryLimits {
                max_vm_steps: 30_000,
                ..Default::default()
            },
        )
        .unwrap();
        let query = "WITH RECURSIVE numbers(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM numbers WHERE x<1000) SELECT SUM(x) FROM numbers";
        assert_eq!(
            reader
                .connection
                .query_row(query, [], |row| row.get::<_, i64>(0))
                .unwrap(),
            500_500
        );
        let mut interrupted = false;
        for _ in 0..5 {
            if let Err(error) = reader
                .connection
                .query_row(query, [], |row| row.get::<_, i64>(0))
            {
                assert!(is_interrupted(&error.into()));
                interrupted = true;
                break;
            }
        }
        assert!(
            interrupted,
            "VM budget must not reset between SQL statements"
        );
    }
}
