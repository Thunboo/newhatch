use std::{collections::BTreeMap, net::IpAddr, str};

use axum::http::uri::Authority;
use blake2::{Blake2s256, Digest};
use serde::{Deserialize, Serialize};
use tower_sessions::cookie::Cookie;

pub(super) const MAX_COOKIE_PAIRS: usize = 16;
pub(super) const DIGEST_LEN: usize = 32;
pub(super) type Fingerprint = [u8; DIGEST_LEN];
pub(super) type RequestCookies = BTreeMap<String, Fingerprint>;

pub(super) fn request_cookies(header: &[u8]) -> Option<RequestCookies> {
    let mut cookies = BTreeMap::new();
    for pair in str::from_utf8(header).ok()?.split(';') {
        let (name, value) = pair.trim_ascii().split_once('=')?;
        let (name, value) = (name.trim_ascii(), value.trim_ascii());
        if name.eq_ignore_ascii_case("language") {
            continue;
        }
        if !valid_pair(name, value) {
            return None;
        }
        if cookies.len() == MAX_COOKIE_PAIRS || cookies.insert(name, value).is_some() {
            return None;
        }
    }
    Some(
        cookies
            .into_iter()
            .filter(|(_, value)| !value.is_empty() && *value != "\"\"")
            .map(|(name, value)| (name.to_owned(), fingerprint(name, value)))
            .collect(),
    )
}

fn valid_pair(name: &str, value: &str) -> bool {
    let octets = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&b))
        && octets
            .bytes()
            .all(|b| matches!(b, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e))
}

fn fingerprint(name: &str, value: &str) -> Fingerprint {
    Blake2s256::new()
        .chain_update(name)
        .chain_update([0])
        .chain_update(value)
        .finalize()
        .into()
}

pub(super) struct RequestScope<'a> {
    host: String,
    path: &'a str,
}

impl<'a> RequestScope<'a> {
    pub fn from_metadata(host: Option<&str>, target: Option<&'a str>) -> Option<Self> {
        let host = host?.parse::<Authority>().ok()?;
        let host = host.host().to_ascii_lowercase();
        let target = target?;
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        if host.is_empty() || host.len() > 253 || !path.starts_with('/') || path.len() > 1024 {
            return None;
        }
        Some(Self { host, path })
    }

    fn default_path(&self) -> &str {
        match self.path.rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => parent,
            _ => "/",
        }
    }
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.parse::<IpAddr>().is_err()
            && host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.')))
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct IssuedCookie {
    pub fingerprint: Fingerprint,
    domain: String,
    host_only: bool,
    path: String,
    expires_at: Option<i64>,
}

impl IssuedCookie {
    pub fn matches(&self, scope: &RequestScope<'_>, at: i64) -> bool {
        let host_matches = if self.host_only {
            scope.host == self.domain
        } else {
            domain_matches(&scope.host, &self.domain)
        };
        let path_matches = scope.path.strip_prefix(&self.path).is_some_and(|rest| {
            rest.is_empty() || self.path.ends_with('/') || rest.starts_with('/')
        });
        host_matches && path_matches && self.expires_at.is_none_or(|expires| at < expires)
    }
}

#[derive(Default, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ResponseCookies {
    pub issued: Vec<IssuedCookie>,
    pub replaces_request: bool,
}

impl ResponseCookies {
    pub fn extract(
        response: &[u8],
        scope: &RequestScope<'_>,
        ended_at: i64,
        request: &RequestCookies,
    ) -> Self {
        let mut result = Self::default();
        let mut headers = [];
        let mut status = httparse::Response::new(&mut headers);
        if !matches!(
            status.parse(response),
            Ok(httparse::Status::Complete(_)) | Err(httparse::Error::TooManyHeaders)
        ) || !status.code.is_some_and(|code| (200..=599).contains(&code))
        {
            return result;
        }
        let mut issued = BTreeMap::new();
        let parsed = crate::protocol::for_each_header(response, |header| {
            if !header.name.eq_ignore_ascii_case("set-cookie") {
                return Ok(());
            }
            let Ok(value) = str::from_utf8(header.value) else {
                return Ok(());
            };
            let Ok(cookie) = Cookie::parse(value) else {
                return Ok(());
            };
            let (name, value) = cookie.name_value();
            if name.eq_ignore_ascii_case("language") || !valid_pair(name, value) {
                return Ok(());
            }
            let domain = cookie.domain().map(str::to_ascii_lowercase);
            if domain.as_deref().is_some_and(|domain| {
                domain.is_empty() || domain.len() > 253 || !domain_matches(&scope.host, domain)
            }) {
                return Ok(());
            }
            let path = cookie
                .path()
                .filter(|path| path.starts_with('/'))
                .unwrap_or(scope.default_path());
            if path.len() > 1024 {
                return Ok(());
            }
            let expires_at = if let Some(age) = cookie.max_age() {
                Some(
                    ended_at.saturating_add(
                        age.whole_microseconds()
                            .clamp(i64::MIN as i128, i64::MAX as i128)
                            as i64,
                    ),
                )
            } else {
                cookie.expires_datetime().map(|date| {
                    (date.unix_timestamp_nanos() / 1000).clamp(i64::MIN as i128, i64::MAX as i128)
                        as i64
                })
            };
            let active = !value.is_empty()
                && value != "\"\""
                && expires_at.is_none_or(|expires| ended_at < expires);
            let pair = fingerprint(name, value);
            result.replaces_request |= request.get(name).is_some_and(|old| !active || *old != pair);
            if issued.len() == MAX_COOKIE_PAIRS {
                return Err(());
            }
            let entry = active.then(|| IssuedCookie {
                fingerprint: pair,
                host_only: domain.is_none(),
                domain: domain.unwrap_or_else(|| scope.host.clone()),
                path: path.into(),
                expires_at,
            });
            issued
                .entry(name.to_owned())
                .and_modify(|previous| *previous = None)
                .or_insert(entry);
            Ok(())
        });
        if parsed.is_ok() {
            result.issued = issued.into_values().flatten().collect();
        }
        result
    }

    pub fn metadata(&self) -> Option<String> {
        (!self.issued.is_empty() || self.replaces_request)
            .then(|| serde_json::to_string(self).expect("serializable cookie metadata"))
    }
}
