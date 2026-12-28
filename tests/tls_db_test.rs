//! TLS parameters against real PostgreSQL and MySQL servers that serve a
//! certificate from `tests/tls/gen-certs.sh` (#138).
//!
//! Needs Docker: `tests/tls/run-servers.sh DIR` starts both servers (CI does
//! the same in the `db-integration` job). Set:
//!
//!     QW_TEST_TLS_DIR            the DIR given to the script
//!     QW_TEST_POSTGRES_TLS_URL   postgres://postgres:tlstestpassword@localhost:5433/querywise
//!     QW_TEST_MYSQL_TLS_URL      mysql://root:tlstestpassword@localhost:3307/querywise
//!
//! The URLs carry no query string; each test adds its own. The host must be
//! `localhost` (or 127.0.0.1): the certificate is valid for those two names.
//! Without the variables the tests skip with a note, unless `QW_REQUIRE_DB=1`
//! (set in CI), which makes a missing variable, or a server that cannot be
//! reached, fail the test. The same checks run without Docker against a fake
//! server in `tests/tls_handshake_test.rs`.

use querywise::db::Database;
use querywise::gate::Gate;
use querywise::mcp::{redact, secrets_of};

struct Setup {
    dir: String,
    url: String,
}

/// `None` means skip. With QW_REQUIRE_DB=1 a missing variable panics.
fn setup(url_var: &str) -> Option<Setup> {
    let get = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    match (get("QW_TEST_TLS_DIR"), get(url_var)) {
        (Some(dir), Some(url)) => Some(Setup { dir, url }),
        _ => {
            if std::env::var("QW_REQUIRE_DB").as_deref() == Ok("1") {
                panic!("QW_TEST_TLS_DIR or {url_var} is not set but QW_REQUIRE_DB=1");
            }
            println!("skipping: QW_TEST_TLS_DIR or {url_var} is not set");
            None
        }
    }
}

impl Setup {
    fn ca(&self) -> String {
        format!("{}/ca.pem", self.dir)
    }
    fn other_ca(&self) -> String {
        format!("{}/other-ca.pem", self.dir)
    }
    fn with(&self, query: &str) -> String {
        format!("{}?{query}", self.url)
    }
}

/// Connects and wraps the pool in a `Gate`, which is how code outside the
/// crate runs SQL (the raw database methods are crate-private).
async fn open(url: &str) -> anyhow::Result<Gate> {
    let gate = Gate::new(Database::connect(url).await?, None);
    gate.set_read_only(false);
    Ok(gate)
}

/// The server must be up: a refused connection or a timeout fails the test,
/// it never counts as the expected TLS failure. `require` encrypts but does
/// not verify, so it works with any certificate.
async fn server_is_up(s: &Setup) {
    let url = s.with(if s.url.starts_with("postgres") {
        "sslmode=require"
    } else {
        "ssl-mode=REQUIRED"
    });
    let db = open(&url)
        .await
        .unwrap_or_else(|e| panic!("the TLS test server is not reachable: {e:#}"));
    let rows = db.query("SELECT 1", "test").await.unwrap();
    assert_eq!(rows.rows[0][0], "1");
}

/// Asks the server whether this very connection is encrypted.
async fn assert_encrypted(db: &Gate, postgres: bool) {
    let r = if postgres {
        db.query("SELECT CASE WHEN ssl THEN 'on' ELSE 'off' END FROM pg_stat_ssl WHERE pid = pg_backend_pid()", "test")
            .await
    } else {
        db.query("SELECT VARIABLE_VALUE FROM performance_schema.session_status WHERE VARIABLE_NAME = 'Ssl_cipher'", "test")
            .await
    }
    .unwrap();
    assert_eq!(r.rows.len(), 1, "{r:?}");
    let cell = &r.rows[0][0];
    // PostgreSQL says `on`; MySQL gives the name of the cipher in use.
    assert!(
        (postgres && cell == "on") || (!postgres && !cell.is_empty()),
        "connection is not encrypted: {r:?}"
    );
}

fn tls_error(e: &anyhow::Error) -> String {
    format!("{e:#}")
}

// ---- PostgreSQL ----------------------------------------------------------

#[tokio::test]
async fn pg_verify_full_with_the_right_ca_connects_encrypted() {
    let Some(s) = setup("QW_TEST_POSTGRES_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with(&format!("sslmode=verify-full&sslrootcert={}", s.ca()));
    let db = open(&url).await.unwrap();
    assert_encrypted(&db, true).await;
}

#[tokio::test]
async fn pg_verify_full_with_the_wrong_ca_fails_with_a_tls_error() {
    let Some(s) = setup("QW_TEST_POSTGRES_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with(&format!("sslmode=verify-full&sslrootcert={}", s.other_ca()));
    let err = tls_error(&Database::connect(&url).await.err().expect("must fail"));
    assert!(
        err.contains("UnknownIssuer"),
        "not an unknown-CA error: {err}"
    );
    println!("PG wrong CA: {err}");
}

#[tokio::test]
async fn pg_verify_full_without_a_root_cert_fails_for_a_private_ca() {
    let Some(s) = setup("QW_TEST_POSTGRES_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with("sslmode=verify-full");
    assert!(Database::connect(&url).await.is_err());
}

#[tokio::test]
async fn pg_require_connects_with_the_wrong_ca_because_it_does_not_verify() {
    let Some(s) = setup("QW_TEST_POSTGRES_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with(&format!("sslmode=require&sslrootcert={}", s.other_ca()));
    let db = open(&url).await.unwrap();
    // Encrypted, but the certificate was not checked.
    assert_encrypted(&db, true).await;
}

#[tokio::test]
async fn pg_sslrootcert_system_is_not_supported() {
    let Some(s) = setup("QW_TEST_POSTGRES_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with("sslmode=verify-full&sslrootcert=system");
    let err = tls_error(&Database::connect(&url).await.err().expect("must fail"));
    println!("PG sslrootcert=system: {err}");
}

// ---- MySQL ---------------------------------------------------------------

#[tokio::test]
async fn mysql_verify_identity_with_the_right_ca_connects_encrypted() {
    let Some(s) = setup("QW_TEST_MYSQL_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with(&format!("ssl-mode=VERIFY_IDENTITY&ssl-ca={}", s.ca()));
    let db = open(&url).await.unwrap();
    assert_encrypted(&db, false).await;
}

#[tokio::test]
async fn mysql_verify_identity_with_the_wrong_ca_fails_with_a_tls_error() {
    let Some(s) = setup("QW_TEST_MYSQL_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with(&format!("ssl-mode=VERIFY_IDENTITY&ssl-ca={}", s.other_ca()));
    let err = tls_error(&Database::connect(&url).await.err().expect("must fail"));
    assert!(
        err.contains("UnknownIssuer"),
        "not an unknown-CA error: {err}"
    );
    println!("MySQL wrong CA: {err}");
}

#[tokio::test]
async fn mysql_required_connects_with_the_wrong_ca_because_it_does_not_verify() {
    let Some(s) = setup("QW_TEST_MYSQL_TLS_URL") else {
        return;
    };
    server_is_up(&s).await;
    let url = s.with(&format!("ssl-mode=REQUIRED&ssl-ca={}", s.other_ca()));
    let db = open(&url).await.unwrap();
    assert_encrypted(&db, false).await;
}

// ---- Password redaction ---------------------------------------------------

#[tokio::test]
async fn tls_failures_do_not_echo_the_password() {
    for (var, query) in [
        (
            "QW_TEST_POSTGRES_TLS_URL",
            "sslmode=verify-full&sslrootcert=",
        ),
        ("QW_TEST_MYSQL_TLS_URL", "ssl-mode=VERIFY_IDENTITY&ssl-ca="),
    ] {
        let Some(s) = setup(var) else {
            continue;
        };
        server_is_up(&s).await;
        let url = s.with(&format!("{query}{}", s.other_ca()));
        let err = tls_error(&Database::connect(&url).await.err().expect("must fail"));
        let password = url
            .split_once("://")
            .and_then(|(_, r)| r.split_once('@'))
            .and_then(|(ui, _)| ui.split_once(':'))
            .map(|(_, p)| p.to_string())
            .unwrap();
        // A password that is also a user name or a word in the URL would make
        // this check meaningless.
        assert!(password.len() >= 12, "use a distinctive test password");
        assert!(
            !err.contains(&password),
            "{var}: error holds the password: {err}"
        );
        let hidden = redact(&err, &secrets_of(&url));
        assert!(!hidden.contains(&password), "{var}: {hidden}");
    }
}
