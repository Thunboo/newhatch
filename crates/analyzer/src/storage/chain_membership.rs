//! Ordered correlation inside one collector/client/Source partition. Only the
//! latest step of each live chain contributes evidence; histories never union.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Instant,
};

use rusqlite::{
    functions::{Aggregate, Context, FunctionFlags, WindowAggregate},
    Connection,
};

use super::chain_cookies::{
    Fingerprint, IssuedCookie, RequestScope, ResponseCookies, DIGEST_LEN, MAX_COOKIE_PAIRS,
};

pub(super) const MAX_CHAIN_SESSIONS: usize = 100;
const WINDOW_MICROS: i64 = 12_000_000;
const MAX_ACTIVE_CHAINS: usize = 16_384;
type Position = (i64, i64);

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum Signal {
    Connection(String),
    Legacy(i64, Vec<u8>, i64),
    Cookie(Vec<u8>),
    Authorization(Vec<u8>),
    IssuedCookie(Fingerprint),
}

struct Head {
    token: i64,
    count: usize,
    ended_at: i64,
    signals: Vec<Signal>,
    issued: Vec<IssuedCookie>,
}

#[derive(Default)]
struct StepCookies<'a> {
    pairs: &'a [u8],
    scope: Option<RequestScope<'a>>,
    response: ResponseCookies,
}

#[derive(Default)]
struct Membership {
    heads: BTreeMap<Position, Head>,
    endings: BTreeSet<(i64, Position)>,
    signals: HashMap<Signal, BTreeSet<Position>>,
    current: i64,
}

// A custom message would make rusqlite reset SQLITE_INTERRUPT to SQLITE_ERROR.
// The existing API budget handler supplies the user-facing message.
fn interrupted() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
        None,
    )
}

impl Membership {
    fn remove(&mut self, position: Position) -> Head {
        let head = self.heads.remove(&position).expect("indexed chain head");
        self.endings.remove(&(head.ended_at, position));
        for signal in &head.signals {
            if let Some(positions) = self.signals.get_mut(signal) {
                positions.remove(&position);
                if positions.is_empty() {
                    self.signals.remove(signal);
                }
            }
        }
        head
    }

    fn push(
        &mut self,
        position: Position,
        ended_at: i64,
        mut signals: Vec<Signal>,
        cookies: StepCookies<'_>,
    ) -> rusqlite::Result<()> {
        let oldest = position.0.saturating_sub(WINDOW_MICROS);
        // Response endings need not follow request-start order: parallel and
        // pipelined requests can overlap a slow response. Expire by ending,
        // while candidate precedence still follows (request start, session ID).
        while let Some(&(ending, first)) = self.endings.first() {
            if ending >= oldest {
                break;
            }
            self.remove(first);
        }
        let previous = signals
            .iter()
            .filter_map(|signal| self.signals.get(signal)?.last().copied())
            .chain(self.issued_previous(position.0, &cookies))
            .max();
        let (token, count) = match previous.map(|position| self.remove(position)) {
            Some(head) if head.count < MAX_CHAIN_SESSIONS => (head.token, head.count + 1),
            _ => (position.1, 1),
        };
        if self.heads.len() >= MAX_ACTIVE_CHAINS {
            return Err(interrupted());
        }
        let ResponseCookies {
            issued,
            replaces_request,
        } = cookies.response;
        if replaces_request {
            signals.retain(|signal| !matches!(signal, Signal::Cookie(_)));
        }
        signals.extend(
            issued
                .iter()
                .map(|cookie| Signal::IssuedCookie(cookie.fingerprint)),
        );
        for signal in &signals {
            self.signals
                .entry(signal.clone())
                .or_default()
                .insert(position);
        }
        let ended_at = ended_at.max(position.0);
        self.endings.insert((ended_at, position));
        self.heads.insert(
            position,
            Head {
                token,
                count,
                ended_at,
                signals,
                issued,
            },
        );
        self.current = token;
        Ok(())
    }

    fn issued_previous(&self, at: i64, cookies: &StepCookies<'_>) -> Option<Position> {
        let scope = cookies.scope.as_ref()?;
        let mut candidate = None;
        for pair in cookies.pairs.chunks_exact(DIGEST_LEN) {
            let fingerprint = pair.try_into().expect("fixed-size fingerprint");
            let Some(positions) = self.signals.get(&Signal::IssuedCookie(fingerprint)) else {
                continue;
            };
            if positions.len() != 1 {
                continue;
            }
            let position = *positions.first().expect("unique issuer");
            let head = &self.heads[&position];
            if head.ended_at > at
                || !head
                    .issued
                    .iter()
                    .any(|cookie| cookie.fingerprint == fingerprint && cookie.matches(scope, at))
            {
                continue;
            }
            if candidate.is_some_and(|previous| previous != position) {
                return None;
            }
            candidate = Some(position);
        }
        candidate
    }
}

struct ChainWindow {
    deadline: Instant,
}

impl Aggregate<Membership, i64> for ChainWindow {
    fn init(&self, _: &mut Context<'_>) -> rusqlite::Result<Membership> {
        Ok(Membership::default())
    }

    fn step(&self, context: &mut Context<'_>, state: &mut Membership) -> rusqlite::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(interrupted());
        }
        let position = (context.get(1)?, context.get(0)?);
        let connection: Option<String> = context.get(2)?;
        let mut signals = vec![match connection.filter(|id| !id.is_empty()) {
            Some(id) => Signal::Connection(id),
            None => Signal::Legacy(context.get(3)?, context.get(4)?, context.get(5)?),
        }];
        for (index, cookie) in [(6, true), (7, false)] {
            if let Some(value) = context
                .get::<Option<Vec<u8>>>(index)?
                .filter(|v| v.len() == 32)
            {
                signals.push(if cookie {
                    Signal::Cookie(value)
                } else {
                    Signal::Authorization(value)
                });
            }
        }
        let pairs = context.get::<Option<Vec<u8>>>(9)?.unwrap_or_default();
        let pairs = if pairs.len() <= MAX_COOKIE_PAIRS * DIGEST_LEN && pairs.len() % DIGEST_LEN == 0
        {
            pairs.as_slice()
        } else {
            &[]
        };
        let mut response: ResponseCookies = context
            .get::<Option<String>>(10)?
            .and_then(|encoded| serde_json::from_str(&encoded).ok())
            .unwrap_or_default();
        response.issued.truncate(MAX_COOKIE_PAIRS);
        let host: Option<String> = context.get(11)?;
        let path: Option<String> = context.get(12)?;
        state.push(
            position,
            context.get(8)?,
            signals,
            StepCookies {
                pairs,
                scope: (!pairs.is_empty())
                    .then(|| RequestScope::from_metadata(host.as_deref(), path.as_deref()))
                    .flatten(),
                response,
            },
        )
    }

    fn finalize(&self, _: &mut Context<'_>, state: Option<Membership>) -> rusqlite::Result<i64> {
        Ok(state.map_or(0, |state| state.current))
    }
}

impl WindowAggregate<Membership, i64> for ChainWindow {
    fn value(&self, state: Option<&mut Membership>) -> rusqlite::Result<i64> {
        Ok(state.map_or(0, |state| state.current))
    }

    fn inverse(&self, _: &mut Context<'_>, _: &mut Membership) -> rusqlite::Result<()> {
        // The SQL frame must remain ROWS UNBOUNDED PRECEDING.
        Err(rusqlite::Error::InvalidQuery)
    }
}

pub(super) fn register(connection: &Connection, deadline: Instant) -> rusqlite::Result<()> {
    connection.create_window_function(
        "chain_v3",
        13,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        ChainWindow { deadline },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_responses_expire_by_ending_and_only_the_last_step_keeps_a_head_alive() {
        let connection = |name: &str| Signal::Connection(name.into());
        let cookie = |value: u8| Signal::Cookie(vec![value; 32]);
        let mut state = Membership::default();
        state
            .push(
                (0, 1),
                50_000_000,
                vec![connection("a"), cookie(1)],
                StepCookies::default(),
            )
            .unwrap();
        state
            .push(
                (100, 2),
                200,
                vec![connection("b"), cookie(2)],
                StepCookies::default(),
            )
            .unwrap();
        state
            .push(
                (300, 3),
                400,
                vec![connection("a"), cookie(2)],
                StepCookies::default(),
            )
            .unwrap();
        assert_eq!(state.current, 2, "newest matching chain wins without union");
        // The newer head's response ended first. It expires while the older,
        // overlapping response is still active and remains a valid candidate.
        state
            .push(
                (13_000_000, 4),
                13_000_100,
                vec![connection("a")],
                StepCookies::default(),
            )
            .unwrap();
        assert_eq!(state.current, 1);
        assert_eq!(state.heads.len(), 1);
        assert_eq!(state.endings.len(), 1);
        // Use the latest member's response, not the maximum ending ever seen.
        state
            .push(
                (25_000_101, 5),
                25_000_101,
                vec![connection("a")],
                StepCookies::default(),
            )
            .unwrap();
        assert_eq!(state.current, 5);
        assert_eq!(state.endings.len(), 1);
    }

    #[test]
    fn active_head_memory_is_bounded_and_overflow_is_visible() {
        let mut state = Membership::default();
        for id in 1..=MAX_ACTIVE_CHAINS as i64 {
            state
                .push(
                    (0, id),
                    0,
                    vec![Signal::Connection(id.to_string())],
                    StepCookies::default(),
                )
                .unwrap();
        }
        assert!(
            matches!(state.push((0, 99_999), 0, vec![Signal::Connection("extra".into())], StepCookies::default()),
            Err(rusqlite::Error::SqliteFailure(code, _)) if code.code == rusqlite::ErrorCode::OperationInterrupted)
        );
        state
            .push(
                (WINDOW_MICROS + 1, 100_000),
                WINDOW_MICROS + 1,
                vec![Signal::Connection("new".into())],
                StepCookies::default(),
            )
            .unwrap();
        assert_eq!(state.heads.len(), 1);
        assert_eq!(state.signals.len(), 1);
        assert_eq!(state.endings.len(), 1);

        // SQLite must preserve the interrupt code so the API returns 503,
        // rather than turning bounded-state exhaustion into an internal error.
        let db = Connection::open_in_memory().unwrap();
        register(&db, Instant::now() + std::time::Duration::from_secs(10)).unwrap();
        let error = db
            .query_row(
                "WITH RECURSIVE numbers(x) AS (
                SELECT 1 UNION ALL SELECT x+1 FROM numbers WHERE x<16385
             ) SELECT MAX(token) FROM (
                SELECT chain_v3(x,0,CAST(x AS TEXT),0,X'7F000001',80,NULL,NULL,0,NULL,NULL,NULL,NULL)
                    OVER (ORDER BY x ROWS UNBOUNDED PRECEDING) AS token FROM numbers
             )",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_err();
        assert!(
            matches!(&error,rusqlite::Error::SqliteFailure(code,_)
            if code.code==rusqlite::ErrorCode::OperationInterrupted),
            "{error:?}"
        );
    }
}
