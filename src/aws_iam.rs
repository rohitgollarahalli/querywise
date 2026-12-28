//! AWS RDS / Aurora IAM database authentication (PostgreSQL).
//!
//! With IAM auth the database "password" is a short-lived token: an AWS
//! Signature V4 *presigned* `GET` request for the `rds-db` service with
//! `Action=connect`, built locally from the caller's AWS credentials. No AWS
//! API call is made. A token is valid for 15 minutes and is only checked when
//! a connection is opened. TLS is required.
//! <https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.IAMDBAuth.html>
//!
//! The signer is small (HMAC-SHA256 over a canonical request), so it is written
//! here on top of `hmac` and `sha2`, which are already dependencies, instead of
//! pulling in the AWS SDK. Only static credentials are read (environment
//! variables, or a profile in the shared credentials file). SSO, assumed
//! roles, `credential_process` and instance metadata are not supported.
//!
//! The token and the secret key are held in types whose `Debug` output is
//! `[redacted]`, and nothing here formats them into an error message.

use anyhow::{anyhow, bail, Result};
use hmac::{Hmac, KeyInit, Mac};
use jiff::{tz::TimeZone, Timestamp};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;

/// How long a token is valid, in seconds (fixed by RDS).
pub const TOKEN_LIFETIME_SECS: u64 = 900;

/// Query parameters in the QueryWise URL that switch IAM auth on. They are
/// removed before the URL reaches the database driver.
pub const FLAG_PARAM: &str = "aws_iam";
pub const REGION_PARAM: &str = "aws_region";

/// A string that never prints itself.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// An IAM auth token (used as the database password).
pub type Token = Secret;

#[derive(Clone, Debug)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: Secret,
    pub session_token: Option<Secret>,
}

impl Credentials {
    /// Environment variables first, then the shared credentials file.
    pub fn load() -> Result<Self> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(c) = Self::from_lookup(&env) {
            return Ok(c);
        }
        let profile = env("AWS_PROFILE").unwrap_or_else(|| "default".to_string());
        let path = env("AWS_SHARED_CREDENTIALS_FILE")
            .map(std::path::PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".aws").join("credentials")))
            .ok_or_else(|| anyhow!("no home directory to find ~/.aws/credentials in"))?;
        let text = std::fs::read_to_string(&path).map_err(|e| {
            anyhow!(
                "no AWS credentials: AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are not set and {} could not be read ({})",
                path.display(),
                e.kind()
            )
        })?;
        Self::from_profile(&text, &profile)
    }

    pub(crate) fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        Some(Self {
            access_key_id: get("AWS_ACCESS_KEY_ID")?,
            secret_access_key: Secret::new(get("AWS_SECRET_ACCESS_KEY")?),
            session_token: get("AWS_SESSION_TOKEN").map(Secret::new),
        })
    }

    /// Reads `aws_access_key_id`, `aws_secret_access_key` and the optional
    /// `aws_session_token` from `[profile]` of an INI-style credentials file.
    pub(crate) fn from_profile(text: &str, profile: &str) -> Result<Self> {
        let mut in_profile = false;
        let mut vals: HashMap<String, String> = HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                in_profile = name.trim() == profile;
                continue;
            }
            if in_profile {
                if let Some((k, v)) = line.split_once('=') {
                    vals.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
        }
        let key = vals.remove("aws_access_key_id").filter(|v| !v.is_empty());
        let secret = vals
            .remove("aws_secret_access_key")
            .filter(|v| !v.is_empty());
        match (key, secret) {
            (Some(access_key_id), Some(secret)) => Ok(Self {
                access_key_id,
                secret_access_key: Secret::new(secret),
                session_token: vals
                    .remove("aws_session_token")
                    .filter(|v| !v.is_empty())
                    .map(Secret::new),
            }),
            _ => bail!(
                "profile [{profile}] has no static aws_access_key_id and aws_secret_access_key (only static keys are supported)"
            ),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// RFC 3986 percent-encoding as SigV4 wants it: only `A-Za-z0-9-_.~` stay.
fn uri_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The SigV4 signing key for `date` (`YYYYMMDD`), `region` and `service`.
fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let k = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac_sha256(&k, region.as_bytes());
    let k = hmac_sha256(&k, service.as_bytes());
    hmac_sha256(&k, b"aws4_request")
}

/// Presigns `GET {path}` on `host` (the whole `Host` header value) and returns
/// the query string, `X-Amz-Signature` last. `extra` are the request's own
/// query parameters. The payload is empty, and `host` is the only signed
/// header.
#[allow(clippy::too_many_arguments)]
pub(crate) fn presign_query(
    creds: &Credentials,
    host: &str,
    path: &str,
    extra: &[(&str, &str)],
    region: &str,
    service: &str,
    now: Timestamp,
    expires_secs: u64,
) -> String {
    let stamp = TimeZone::UTC
        .to_datetime(now)
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string();
    let date = &stamp[..8];
    let scope = format!("{date}/{region}/{service}/aws4_request");

    let mut params: Vec<(String, String)> = extra
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    params.push(("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()));
    params.push((
        "X-Amz-Credential".into(),
        format!("{}/{scope}", creds.access_key_id),
    ));
    params.push(("X-Amz-Date".into(), stamp.clone()));
    params.push(("X-Amz-Expires".into(), expires_secs.to_string()));
    if let Some(t) = &creds.session_token {
        params.push(("X-Amz-Security-Token".into(), t.expose().to_string()));
    }
    params.push(("X-Amz-SignedHeaders".into(), "host".into()));

    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (uri_encode(k), uri_encode(v)))
        .collect();
    encoded.sort();
    let query = encoded
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let canonical = format!(
        "GET\n{path}\n{query}\nhost:{host}\n\nhost\n{}",
        sha256_hex(b"")
    );
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let key = signing_key(creds.secret_access_key.expose(), date, region, service);
    let signature = hex(&hmac_sha256(&key, to_sign.as_bytes()));
    format!("{query}&X-Amz-Signature={signature}")
}

/// An RDS IAM auth token for `user` on `host:port`.
pub fn rds_token(
    creds: &Credentials,
    host: &str,
    port: u16,
    user: &str,
    region: &str,
    now: Timestamp,
) -> Token {
    let hostport = format!("{host}:{port}");
    let query = presign_query(
        creds,
        &hostport,
        "/",
        &[("Action", "connect"), ("DBUser", user)],
        region,
        "rds-db",
        now,
        TOKEN_LIFETIME_SECS,
    );
    Secret::new(format!("{hostport}/?{query}"))
}

/// A QueryWise URL with IAM auth switched on, taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IamTarget {
    /// `postgres://`
    scheme: String,
    /// Percent-encoded user name, as written in the URL.
    user_enc: String,
    pub user: String,
    pub host: String,
    pub port: u16,
    /// `/db`, or empty.
    path: String,
    /// The remaining query parameters, `sslmode` forced to a TLS mode.
    query: String,
    pub region: String,
}

/// Whether the URL asks for IAM auth (the `aws_iam` parameter is true).
pub fn requested(url: &str) -> bool {
    query_pairs(url)
        .iter()
        .any(|(k, v)| k == FLAG_PARAM && is_true(v))
}

/// True when the URL mentions `aws_iam` at all, so a build without the
/// feature can refuse it instead of sending it on without auth.
pub fn mentioned(url: &str) -> bool {
    query_pairs(url).iter().any(|(k, _)| k == FLAG_PARAM)
}

fn is_true(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
}

fn query_pairs(url: &str) -> Vec<(String, String)> {
    let Some((_, q)) = url.split_once('?') else {
        return Vec::new();
    };
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (p.to_string(), String::new()),
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl IamTarget {
    /// Reads `postgres://user@host[:port]/db?aws_iam=true[&aws_region=..]`.
    /// `default_region` is used when the URL has no `aws_region`.
    ///
    /// Refuses: a password in the URL, a missing user, any non-PostgreSQL
    /// scheme, a missing region, and a `sslmode` that does not use TLS. A URL
    /// without `sslmode` gets `sslmode=require`.
    pub fn parse(url: &str, default_region: Option<&str>) -> Result<Self> {
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| anyhow!("not a connection URL"))?;
        if scheme != "postgres" && scheme != "postgresql" {
            bail!("AWS IAM authentication supports PostgreSQL only (MySQL is not implemented yet)");
        }
        let (before_query, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = match before_query.find('/') {
            Some(i) => (&before_query[..i], &before_query[i..]),
            None => (before_query, ""),
        };
        let (userinfo, hostport) = authority
            .rsplit_once('@')
            .ok_or_else(|| anyhow!("IAM auth needs a user name: postgres://USER@HOST:5432/DB"))?;
        if userinfo.contains(':') {
            bail!("IAM auth generates the password: remove it from the URL");
        }
        if userinfo.is_empty() {
            bail!("IAM auth needs a user name in the URL");
        }
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (
                h,
                p.parse::<u16>()
                    .map_err(|_| anyhow!("the port in the URL is not a number"))?,
            ),
            _ => (hostport, 5432),
        };
        if host.is_empty() {
            bail!("the URL has no host");
        }

        let mut region = default_region.map(str::to_string);
        let mut kept: Vec<String> = Vec::new();
        let mut sslmode: Option<String> = None;
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            match k {
                FLAG_PARAM => {}
                REGION_PARAM => region = Some(v.to_string()),
                "password" | "passwd" => {
                    bail!("IAM auth generates the password: remove it from the URL")
                }
                "sslmode" => sslmode = Some(v.to_ascii_lowercase()),
                _ => kept.push(pair.to_string()),
            }
        }
        match sslmode.as_deref() {
            None | Some("require") | Some("verify-ca") | Some("verify-full") => {}
            Some(other) => bail!(
                "IAM auth needs TLS: sslmode={other} is refused (use require, verify-ca or verify-full)"
            ),
        }
        kept.push(format!(
            "sslmode={}",
            sslmode.as_deref().unwrap_or("require")
        ));
        let region = region.filter(|r| !r.is_empty()).ok_or_else(|| {
            anyhow!(
                "IAM auth needs a region: add aws_region=us-east-1 to the URL or set AWS_REGION"
            )
        })?;
        Ok(Self {
            scheme: scheme.to_string(),
            user_enc: userinfo.to_string(),
            user: percent_decode(userinfo),
            host: host.to_string(),
            port,
            path: path.to_string(),
            query: kept.join("&"),
            region,
        })
    }

    /// A URL for the database driver with `token` as the password.
    pub fn connect_url(&self, token: &Token) -> Secret {
        Secret::new(format!(
            "{}://{}:{}@{}:{}{}?{}",
            self.scheme,
            self.user_enc,
            uri_encode(token.expose()),
            self.host,
            self.port,
            self.path,
            self.query
        ))
    }

    pub fn token(&self, creds: &Credentials, now: Timestamp) -> Token {
        rds_token(creds, &self.host, self.port, &self.user, &self.region, now)
    }
}

/// Region from the environment, for URLs without `aws_region`.
pub fn env_region() -> Option<String> {
    ["AWS_REGION", "AWS_DEFAULT_REGION"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // AWS's published SigV4 test suite (presigned "query-*" variants):
    // https://github.com/awslabs/aws-c-auth/tree/main/tests/aws-signing-test-suite/v4
    // credentials AKIDEXAMPLE / wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY,
    // region us-east-1, service "service", time 2015-08-30T12:36:00Z,
    // expires 3600, host example.amazonaws.com.
    fn suite_creds() -> Credentials {
        Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: Secret::new("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            session_token: None,
        }
    }

    fn suite_time() -> Timestamp {
        "2015-08-30T12:36:00Z".parse().unwrap()
    }

    #[test]
    fn signing_key_matches_the_aws_documented_example() {
        // The signing-key derivation example from AWS's Signature V4 docs
        // (iam, 20150830, us-east-1). The value is from memory of that page;
        // the signature tests below are the checked vectors.
        let k = signing_key(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20150830",
            "us-east-1",
            "iam",
        );
        assert_eq!(
            hex(&k),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );
    }

    #[test]
    fn suite_get_vanilla_query() {
        let q = presign_query(
            &suite_creds(),
            "example.amazonaws.com",
            "/",
            &[],
            "us-east-1",
            "service",
            suite_time(),
            3600,
        );
        assert_eq!(
            q,
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIDEXAMPLE%2F20150830%2Fus-east-1%2Fservice%2Faws4_request&X-Amz-Date=20150830T123600Z&X-Amz-Expires=3600&X-Amz-SignedHeaders=host&X-Amz-Signature=e93c787ed7f371d5c6b165c1b38ede9550f4dce4144713e844b25b7192d3865d"
        );
    }

    #[test]
    fn suite_get_vanilla_query_order_key_case() {
        let q = presign_query(
            &suite_creds(),
            "example.amazonaws.com",
            "/",
            &[("Param2", "value2"), ("Param1", "value1")],
            "us-east-1",
            "service",
            suite_time(),
            3600,
        );
        assert!(q.ends_with(
            "X-Amz-Signature=86012e2c9ad4d77369f5d81c11f75158aae4f895a085212cc6d3f923d300bed5"
        ));
        assert!(q.starts_with("Param1=value1&Param2=value2&X-Amz-Algorithm="));
    }

    #[test]
    fn rds_token_has_the_documented_shape() {
        let creds = Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: Secret::new("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            session_token: Some(Secret::new("tok/en+1")),
        };
        let t = rds_token(
            &creds,
            "db.abc.us-east-1.rds.amazonaws.com",
            5432,
            "iam_user",
            "us-east-1",
            suite_time(),
        );
        let t = t.expose();
        assert!(t.starts_with(
            "db.abc.us-east-1.rds.amazonaws.com:5432/?Action=connect&DBUser=iam_user&X-Amz-Algorithm=AWS4-HMAC-SHA256&"
        ));
        assert!(t.contains(
            "X-Amz-Credential=AKIDEXAMPLE%2F20150830%2Fus-east-1%2Frds-db%2Faws4_request"
        ));
        assert!(t.contains("X-Amz-Expires=900"));
        assert!(t.contains("X-Amz-Security-Token=tok%2Fen%2B1"));
        assert!(t.contains("X-Amz-SignedHeaders=host&X-Amz-Signature="));
        assert!(!t.starts_with("http"));
    }

    #[test]
    fn rds_token_is_deterministic_and_changes_with_inputs() {
        let c = suite_creds();
        let a = rds_token(&c, "h", 5432, "u", "us-east-1", suite_time());
        let b = rds_token(&c, "h", 5432, "u", "us-east-1", suite_time());
        let other_user = rds_token(&c, "h", 5432, "v", "us-east-1", suite_time());
        let later = rds_token(
            &c,
            "h",
            5432,
            "u",
            "us-east-1",
            suite_time() + jiff::SignedDuration::from_secs(1),
        );
        assert_eq!(a.expose(), b.expose());
        assert_ne!(a.expose(), other_user.expose());
        assert_ne!(a.expose(), later.expose());
    }

    #[test]
    fn token_and_secret_are_redacted_in_debug_output() {
        let c = Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: Secret::new("SUPERSECRETKEY"),
            session_token: Some(Secret::new("SESSIONTOKENVALUE")),
        };
        let t = rds_token(&c, "h", 5432, "u", "us-east-1", suite_time());
        let target =
            IamTarget::parse("postgres://u@h/db?aws_iam=true&aws_region=us-east-1", None).unwrap();
        let shown = format!("{c:?} {t:?} {:?} {:?}", target, target.connect_url(&t));
        assert!(!shown.contains("SUPERSECRETKEY"));
        assert!(!shown.contains("SESSIONTOKENVALUE"));
        assert!(!shown.contains("X-Amz-Signature"));
        assert!(!shown.contains("Signature"));
        assert!(shown.contains("[redacted]"));
    }

    #[test]
    fn credentials_from_env_lookup() {
        let env: HashMap<&str, &str> = [
            ("AWS_ACCESS_KEY_ID", "AK"),
            ("AWS_SECRET_ACCESS_KEY", "SK"),
            ("AWS_SESSION_TOKEN", "ST"),
        ]
        .into_iter()
        .collect();
        let c = Credentials::from_lookup(&|k| env.get(k).map(|v| v.to_string())).unwrap();
        assert_eq!(c.access_key_id, "AK");
        assert_eq!(c.secret_access_key.expose(), "SK");
        assert_eq!(c.session_token.unwrap().expose(), "ST");
        assert!(Credentials::from_lookup(&|_| None).is_none());
    }

    #[test]
    fn credentials_from_profile_file() {
        let text = "# comment\n[default]\naws_access_key_id = AKD\naws_secret_access_key = SKD\n\n[prod]\naws_access_key_id=AKP\naws_secret_access_key=SKP\naws_session_token=STP\n";
        let d = Credentials::from_profile(text, "default").unwrap();
        assert_eq!(d.access_key_id, "AKD");
        assert!(d.session_token.is_none());
        let p = Credentials::from_profile(text, "prod").unwrap();
        assert_eq!(p.secret_access_key.expose(), "SKP");
        assert_eq!(p.session_token.unwrap().expose(), "STP");
        let err = Credentials::from_profile(text, "missing")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[missing]"));
        assert!(!err.contains("SKD"));
    }

    #[test]
    fn parse_forces_tls_and_strips_the_aws_params() {
        let t = IamTarget::parse(
            "postgres://app%40x@db.example:6543/app?aws_iam=true&aws_region=eu-west-1&application_name=qw",
            None,
        )
        .unwrap();
        assert_eq!(t.user, "app@x");
        assert_eq!(t.host, "db.example");
        assert_eq!(t.port, 6543);
        assert_eq!(t.region, "eu-west-1");
        let url = t.connect_url(&Secret::new("a b/c")).expose().to_string();
        assert_eq!(
            url,
            "postgres://app%40x:a%20b%2Fc@db.example:6543/app?application_name=qw&sslmode=require"
        );
    }

    #[test]
    fn parse_keeps_a_stronger_sslmode_and_refuses_weaker_ones() {
        let t = IamTarget::parse(
            "postgres://u@h/db?aws_iam=1&sslmode=verify-full&aws_region=r",
            None,
        )
        .unwrap();
        assert!(t
            .connect_url(&Secret::new("t"))
            .expose()
            .ends_with("sslmode=verify-full"));
        for bad in ["disable", "allow", "prefer"] {
            let e = IamTarget::parse(
                &format!("postgres://u@h/db?aws_iam=true&aws_region=r&sslmode={bad}"),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(e.contains("TLS"), "{bad}: {e}");
        }
    }

    #[test]
    fn parse_refuses_bad_urls() {
        let e = |u: &str, r: Option<&str>| IamTarget::parse(u, r).unwrap_err().to_string();
        assert!(e("postgres://u:pw@h/db?aws_iam=true&aws_region=r", None).contains("remove it"));
        assert!(e(
            "postgres://u@h/db?aws_iam=true&aws_region=r&password=x",
            None
        )
        .contains("remove it"));
        assert!(e("postgres://h/db?aws_iam=true&aws_region=r", None).contains("user"));
        assert!(e("mysql://u@h/db?aws_iam=true&aws_region=r", None).contains("PostgreSQL only"));
        assert!(e("postgres://u@h/db?aws_iam=true", None).contains("region"));
        assert!(IamTarget::parse("postgres://u@h/db?aws_iam=true", Some("us-west-2")).is_ok());
    }

    #[test]
    fn requested_and_mentioned() {
        assert!(requested("postgres://u@h/db?aws_iam=true"));
        assert!(!requested("postgres://u@h/db?aws_iam=false"));
        assert!(!requested("postgres://u@h/db"));
        assert!(mentioned("postgres://u@h/db?aws_iam=false"));
        assert!(!mentioned("postgres://u@h/db"));
    }
}
