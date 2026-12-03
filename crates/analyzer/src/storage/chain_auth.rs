//! Bounded fingerprints of captured HTTP credentials. Payloads remain
//! the authority; no credential values or decoded bodies are copied into SQLite.
use std::path::Path;

use anyhow::{Context, Result};
use blake2::{Blake2s256, Digest};
use rusqlite::params;

use crate::domain::SessionProtocol;

use super::{
    chain_cookies::{request_cookies, RequestScope, ResponseCookies},
    segment::SegmentManager,
    Catalog,
};

pub(super) const CHAIN_AUTH_VERSION: i64 = 2;

#[derive(Default, Debug, PartialEq)]
pub(super) struct Credentials {
    pub cookie: Option<Vec<u8>>,
    pub authorization: Option<Vec<u8>>,
    pub cookie_pairs: Option<Vec<u8>>,
    pub response_cookies: ResponseCookies,
}

impl Credentials {
    pub fn from_session(
        protocol: SessionProtocol,
        c2s: &[u8],
        s2c: &[u8],
        scope: Option<RequestScope<'_>>,
        ended_at: i64,
    ) -> Self {
        if protocol != SessionProtocol::Http {
            return Self::default();
        }
        let mut result = Self::default();
        let mut seen = [false; 2];
        let mut cookies = None;
        let valid = crate::protocol::for_each_header(c2s, |header| {
            if header.name.eq_ignore_ascii_case("cookie") {
                cookies = (!seen[0]).then(|| request_cookies(header.value)).flatten();
                seen[0] = true;
            } else if header.name.eq_ignore_ascii_case("authorization") {
                let value = header.value.trim_ascii();
                result.authorization =
                    (!seen[1] && !value.is_empty()).then(|| Blake2s256::digest(value).to_vec());
                seen[1] = true;
            }
            Ok(())
        });
        if valid.is_err() {
            return Self::default();
        }
        let cookies = cookies.unwrap_or_default();
        if !cookies.is_empty() {
            let pairs: Vec<_> = cookies.values().flatten().copied().collect();
            result.cookie = Some(Blake2s256::digest(&pairs).to_vec());
            result.cookie_pairs = Some(pairs);
        }
        if let Some(scope) = scope {
            result.response_cookies = ResponseCookies::extract(s2c, &scope, ended_at, &cookies);
        }
        result
    }
}

impl Catalog {
    /// Before ingest/readers start, backfill missing or outdated credential metadata.
    /// Each committed batch is resumable; connection IDs and segments stay intact.
    pub fn refresh_chain_auth(&self, data_dir: &Path) -> Result<()> {
        let mut connection = self.connection()?;
        let mut after = 0i64;
        let mut scanned = 0usize;
        loop {
            let batch = {
                let mut statement = connection.prepare(
                    "SELECT s.id, s.protocol, seg.filename, s.segment_offset, s.record_length,
                            s.http_host, s.http_path, s.ended_at
                     FROM sessions s JOIN segments seg ON seg.id=s.segment_id
                     WHERE s.id>?1 AND COALESCE(s.chain_auth_version,0)<?2 ORDER BY s.id LIMIT 200",
                )?;
                let rows = statement.query_map([after, CHAIN_AUTH_VERSION], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            if batch.is_empty() {
                break;
            }
            if scanned == 0 {
                tracing::info!("indexing retained chain credentials");
            }
            let mut updates = Vec::with_capacity(batch.len());
            for (id, protocol, filename, offset, length, host, path, ended_at) in batch {
                after = id;
                let credentials = if protocol == SessionProtocol::Http as i64 {
                    let payload = SegmentManager::read_payload(
                        data_dir,
                        &filename,
                        id,
                        offset as u64,
                        length as u64,
                    )
                    .with_context(|| format!("index chain credentials for session {id}"))?;
                    Credentials::from_session(
                        SessionProtocol::Http,
                        &payload.c2s,
                        &payload.s2c,
                        RequestScope::from_metadata(host.as_deref(), path.as_deref()),
                        ended_at,
                    )
                } else {
                    Credentials::default()
                };
                updates.push((id, credentials));
            }
            let transaction = connection.transaction()?;
            for (id, credentials) in updates {
                transaction.execute(
                    "UPDATE sessions SET chain_cookie=?1, chain_authorization=?2,
                         chain_cookie_pairs=?3, chain_set_cookie=?4, chain_auth_version=?5 WHERE id=?6",
                    params![credentials.cookie, credentials.authorization, credentials.cookie_pairs,
                        credentials.response_cookies.metadata(), CHAIN_AUTH_VERSION, id],
                )?;
                scanned += 1;
            }
            transaction.commit()?;
        }
        if scanned != 0 {
            tracing::info!(sessions = scanned, "retained chain credentials indexed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(headers: &str) -> Credentials {
        Credentials::from_session(
            SessionProtocol::Http,
            format!("GET / HTTP/1.1\r\n{headers}\r\n").as_bytes(),
            &[],
            None,
            0,
        )
    }

    #[test]
    fn exact_nonempty_values_and_header_names() {
        assert_eq!(
            credentials("Cookie: sid=one\r\n"),
            credentials("cOoKiE:  sid=one \r\n")
        );
        assert_ne!(
            credentials("Cookie: sid=one\r\n"),
            credentials("Cookie: sid=two\r\n")
        );
        assert_ne!(
            credentials("Cookie: sid=one; other=x\r\n"),
            credentials("Cookie: sid=one\r\n")
        );
        assert_eq!(
            credentials("Cookie: other=x; sid=one; language=ru\r\n"),
            credentials("Cookie: sid=one; other=x; language=en\r\n")
        );
        assert_eq!(
            credentials("Cookie: language=ru\r\n"),
            Credentials::default()
        );
        assert_eq!(
            credentials("Cookie: \r\nAuthorization: \r\n"),
            Credentials::default()
        );
        assert_eq!(
            credentials("Cookie: sid=one\r\nCookie: sid=two\r\nCookie: sid=three\r\n"),
            Credentials::default()
        );
        let value = credentials("Cookie: sid=one\r\nAuthorization: Bearer token\r\n");
        assert_eq!(value.cookie.unwrap().len(), 32);
        assert_eq!(value.authorization.unwrap().len(), 32);
        assert_eq!(
            Credentials::from_session(
                SessionProtocol::RawTcp,
                b"raw\r\nCookie: sid=one\r\n\r\n",
                &[],
                None,
                0,
            ),
            Credentials::default()
        );
    }
}
