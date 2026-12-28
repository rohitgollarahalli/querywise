//! What the TLS URL parameters do through `sqlx::Any` (#138), checked against
//! a fake server that only speaks as far as the TLS handshake. It needs no
//! database and no Docker, so it runs in plain `cargo test` on Linux.
//!
//! The fake PostgreSQL server answers the SSLRequest with `S`, does the TLS
//! handshake with a certificate from `tests/tls/gen-certs.sh`, and then sends
//! a fatal error. The fake MySQL server sends a greeting that offers SSL,
//! reads the client's SSL request, does the handshake and sends an error. So
//! a connection that gets `REACHED` in its error text passed TLS, and one that
//! does not was stopped by the client. The same parameters against real
//! servers are in `tests/tls_db_test.rs` (needs Docker, run by CI).

#![cfg(target_os = "linux")]

use querywise::db::Database;
use querywise::mcp::{redact, secrets_of};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

const REACHED: &str = "fake-server-reached-after-tls";
const PASSWORD: &str = "S3cretPw-138";

/// A new, empty directory with an unpredictable name. `create_dir` fails if
/// the path exists, so a pre-made directory (or symlink) in the shared temp
/// dir is never reused.
fn fresh_dir(prefix: &str) -> PathBuf {
    use std::hash::{BuildHasher, Hasher};
    for _ in 0..100 {
        let n = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n:016x}", std::process::id()));
        if std::fs::create_dir(&dir).is_ok() {
            return dir;
        }
    }
    panic!("could not create a temporary directory");
}

extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

static CERT_DIR: OnceLock<PathBuf> = OnceLock::new();

extern "C" fn remove_cert_dir() {
    if let Some(d) = CERT_DIR.get() {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// The certificates, made once per test run by the same script CI uses. The
/// directory is removed when the test process exits.
fn certs() -> &'static Path {
    CERT_DIR.get_or_init(|| {
        let dir = fresh_dir("qw-tls-fake");
        // SAFETY: registers a plain function that only removes a directory.
        unsafe {
            atexit(remove_cert_dir);
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tls/gen-certs.sh");
        let out = Command::new("bash")
            .arg(script)
            .arg(&dir)
            .output()
            .expect("bash and openssl are needed to make the test certificates");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        dir
    })
}

fn pem(name: &str) -> String {
    certs().join(name).to_str().unwrap().to_string()
}

#[allow(deprecated)] // the post-quantum provider is not needed for a test server
fn acceptor(leaf: &str) -> TlsAcceptor {
    let chain = CertificateDer::pem_file_iter(certs().join(format!("{leaf}.pem")))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(certs().join(format!("{leaf}.key"))).unwrap();
    let cfg = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(chain, key)
    .unwrap();
    TlsAcceptor::from(Arc::new(cfg))
}

#[derive(Clone, Copy)]
enum Kind {
    Postgres,
    Mysql,
}

struct Fake {
    port: u16,
    /// Handshakes that completed on the server side.
    handshakes: Arc<AtomicUsize>,
    /// Connections where the client did not ask for TLS at all.
    plain: Arc<AtomicUsize>,
}

/// Starts a fake server whose certificate is `leaf` (a name from gen-certs.sh).
async fn fake(kind: Kind, leaf: &str) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handshakes = Arc::new(AtomicUsize::new(0));
    let plain = Arc::new(AtomicUsize::new(0));
    let acc = acceptor(leaf);
    let count = handshakes.clone();
    let plain_count = plain.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (acc, count, plain) = (acc.clone(), count.clone(), plain_count.clone());
            tokio::spawn(async move {
                let _ = match kind {
                    Kind::Postgres => serve_pg(sock, acc, count, plain).await,
                    Kind::Mysql => serve_mysql(sock, acc, count, plain).await,
                };
            });
        }
    });
    Fake {
        port,
        handshakes,
        plain,
    }
}

async fn serve_pg(
    mut s: TcpStream,
    acc: TlsAcceptor,
    count: Arc<AtomicUsize>,
    plain: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let mut req = [0u8; 8];
    s.read_exact(&mut req).await?;
    // SSLRequest: length 8, code 80877103. Anything else is a startup message
    // sent without asking for TLS (sslmode=disable or allow).
    if req[4..] != 80877103u32.to_be_bytes() {
        plain.fetch_add(1, Ordering::SeqCst);
        return Ok(());
    }
    s.write_all(b"S").await?;
    let mut tls = acc.accept(s).await?;
    count.fetch_add(1, Ordering::SeqCst);
    // Read the startup message, then answer with a fatal ErrorResponse.
    let mut len = [0u8; 4];
    tls.read_exact(&mut len).await?;
    let mut rest = vec![0u8; u32::from_be_bytes(len) as usize - 4];
    tls.read_exact(&mut rest).await?;
    let mut body = Vec::new();
    for (code, text) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', "28000"),
        (b'M', REACHED),
    ] {
        body.push(code);
        body.extend_from_slice(text.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = vec![b'E'];
    msg.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    msg.extend_from_slice(&body);
    tls.write_all(&msg).await?;
    tls.shutdown().await
}

fn mysql_packet(seq: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![
        (payload.len() & 0xff) as u8,
        ((payload.len() >> 8) & 0xff) as u8,
        ((payload.len() >> 16) & 0xff) as u8,
        seq,
    ];
    p.extend_from_slice(payload);
    p
}

async fn serve_mysql(
    mut s: TcpStream,
    acc: TlsAcceptor,
    count: Arc<AtomicUsize>,
    plain: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    // Capabilities: PROTOCOL_41 | SSL | SECURE_CONNECTION | PLUGIN_AUTH.
    let caps: u32 = 0x0200 | 0x0800 | 0x8000 | 0x0008_0000;
    let mut g = vec![10u8];
    g.extend_from_slice(b"8.4.0-fake\0");
    g.extend_from_slice(&1u32.to_le_bytes()); // connection id
    g.extend_from_slice(b"abcdefgh\0"); // scramble part 1 + filler
    g.extend_from_slice(&(caps as u16).to_le_bytes());
    g.push(45); // utf8mb4_general_ci
    g.extend_from_slice(&2u16.to_le_bytes()); // status: autocommit
    g.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
    g.push(21); // length of the whole scramble + 1
    g.extend_from_slice(&[0u8; 10]);
    g.extend_from_slice(b"ijklmnopqrst\0"); // scramble part 2
    g.extend_from_slice(b"mysql_native_password\0");
    s.write_all(&mysql_packet(0, &g)).await?;

    // The client's SSL request: a 32-byte payload.
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await?;
    let len = head[0] as usize | (head[1] as usize) << 8 | (head[2] as usize) << 16;
    let mut payload = vec![0u8; len];
    s.read_exact(&mut payload).await?;
    // A client that wants TLS sends a short packet with the SSL capability
    // bit; one that does not sends its full login straight away.
    let wants_tls = len == 32 && u32::from_le_bytes(payload[..4].try_into().unwrap()) & 0x0800 != 0;
    if !wants_tls {
        plain.fetch_add(1, Ordering::SeqCst);
        return Ok(());
    }
    let mut tls = acc.accept(s).await?;
    count.fetch_add(1, Ordering::SeqCst);

    // The full handshake response, then an ERR packet (sequence 3).
    tls.read_exact(&mut head).await?;
    let len = head[0] as usize | (head[1] as usize) << 8 | (head[2] as usize) << 16;
    let mut resp = vec![0u8; len];
    tls.read_exact(&mut resp).await?;
    let mut err = vec![0xffu8];
    err.extend_from_slice(&1045u16.to_le_bytes());
    err.extend_from_slice(b"#28000");
    err.extend_from_slice(REACHED.as_bytes());
    tls.write_all(&mysql_packet(3, &err)).await?;
    tls.shutdown().await
}

async fn connect(url: &str) -> Result<(), String> {
    Database::connect(url)
        .await
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
}

fn pg_url(port: u16, query: &str) -> String {
    format!("postgres://alice:{PASSWORD}@localhost:{port}/db?{query}")
}

fn my_url(port: u16, query: &str) -> String {
    format!("mysql://alice:{PASSWORD}@localhost:{port}/db?{query}")
}

/// The client stopped at the TLS step for the given reason: the server never
/// saw a finished handshake, the error is not the fake's database error, and
/// the text names the cause (`why`, e.g. `UnknownIssuer`).
fn assert_stopped_by_client(r: &Result<(), String>, f: &Fake, why: &str) {
    let msg = r.as_ref().expect_err("connection should have failed");
    assert!(!msg.contains(REACHED), "TLS was accepted: {msg}");
    assert_eq!(f.handshakes.load(Ordering::SeqCst), 0, "{msg}");
    assert!(msg.contains(why), "expected {why:?} in: {msg}");
}

const UNKNOWN_ISSUER: &str = "UnknownIssuer";
const BAD_NAME: &str = "not valid for name";
const NO_FILE: &str = "No such file or directory";

/// The client finished TLS and went on to the database login.
fn assert_passed_tls(r: &Result<(), String>, f: &Fake) {
    let msg = r
        .as_ref()
        .expect_err("the fake server always refuses the login");
    assert!(msg.contains(REACHED), "did not get past TLS: {msg}");
    assert!(f.handshakes.load(Ordering::SeqCst) >= 1);
}

// ---- PostgreSQL ----------------------------------------------------------

#[tokio::test]
async fn pg_verify_full_with_the_right_ca_connects() {
    let f = fake(Kind::Postgres, "server").await;
    let q = format!("sslmode=verify-full&sslrootcert={}", pem("ca.pem"));
    assert_passed_tls(&connect(&pg_url(f.port, &q)).await, &f);
}

#[tokio::test]
async fn pg_verify_full_with_the_wrong_ca_fails() {
    let f = fake(Kind::Postgres, "server").await;
    let q = format!("sslmode=verify-full&sslrootcert={}", pem("other-ca.pem"));
    let r = connect(&pg_url(f.port, &q)).await;
    assert_stopped_by_client(&r, &f, UNKNOWN_ISSUER);
    println!("PG wrong CA: {}", r.unwrap_err());
}

#[tokio::test]
async fn pg_verify_full_without_a_root_cert_fails_for_a_private_ca() {
    let f = fake(Kind::Postgres, "server").await;
    let r = connect(&pg_url(f.port, "sslmode=verify-full")).await;
    assert_stopped_by_client(&r, &f, UNKNOWN_ISSUER);
}

#[tokio::test]
async fn pg_verify_full_checks_the_host_name_verify_ca_does_not() {
    // The certificate is valid for db.invalid only; we connect to localhost.
    let f = fake(Kind::Postgres, "badname").await;
    let ca = pem("ca.pem");
    let full = connect(&pg_url(
        f.port,
        &format!("sslmode=verify-full&sslrootcert={ca}"),
    ))
    .await;
    assert_stopped_by_client(&full, &f, BAD_NAME);
    println!("PG name mismatch: {}", full.unwrap_err());
    let ca_only = connect(&pg_url(
        f.port,
        &format!("sslmode=verify-ca&sslrootcert={ca}"),
    ))
    .await;
    assert_passed_tls(&ca_only, &f);
}

#[tokio::test]
async fn pg_require_does_not_verify_even_with_the_wrong_ca() {
    let f = fake(Kind::Postgres, "server").await;
    let other = pem("other-ca.pem");
    for q in [
        "sslmode=require".to_string(),
        format!("sslmode=require&sslrootcert={other}"),
    ] {
        assert_passed_tls(&connect(&pg_url(f.port, &q)).await, &f);
    }
}

#[tokio::test]
async fn pg_default_mode_does_not_verify_either() {
    let f = fake(Kind::Postgres, "server").await;
    assert_passed_tls(&connect(&pg_url(f.port, "")).await, &f);
}

#[tokio::test]
async fn pg_the_parameter_aliases_sqlx_reads() {
    let f = fake(Kind::Postgres, "server").await;
    let ca = pem("ca.pem");
    for key in ["ssl-root-cert", "ssl-ca"] {
        let q = format!("ssl-mode=verify-full&{key}={ca}");
        assert_passed_tls(&connect(&pg_url(f.port, &q)).await, &f);
    }
}

#[tokio::test]
async fn pg_sslrootcert_system_is_not_supported() {
    // sqlx reads the value as a file path, so "system" is a file that does
    // not exist (sqlx-core 0.9.1 src/net/tls/mod.rs, CertificateInput).
    let f = fake(Kind::Postgres, "server").await;
    let r = connect(&pg_url(f.port, "sslmode=verify-full&sslrootcert=system")).await;
    assert_stopped_by_client(&r, &f, NO_FILE);
    // The error does not even name the file it could not read.
    println!("PG sslrootcert=system: {}", r.unwrap_err());
}

#[tokio::test]
async fn pg_a_missing_root_cert_file_is_an_error_not_a_silent_fallback() {
    let f = fake(Kind::Postgres, "server").await;
    let q = "sslmode=verify-full&sslrootcert=/nonexistent/ca.pem";
    assert_stopped_by_client(&connect(&pg_url(f.port, q)).await, &f, NO_FILE);
}

#[tokio::test]
async fn pg_root_cert_given_inline_as_pem_is_not_supported_in_a_url() {
    // sqlx has `ssl_root_cert_from_pem` for code, but a URL value is always
    // taken as a file path (PgConnectOptions::ssl_root_cert takes a Path).
    let f = fake(Kind::Postgres, "server").await;
    let pem_text = std::fs::read_to_string(pem("ca.pem")).unwrap();
    let encoded: String = pem_text
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    let q = format!("sslmode=verify-full&sslrootcert={encoded}");
    assert_stopped_by_client(
        &connect(&pg_url(f.port, &q)).await,
        &f,
        // Either "File name too long" or "No such file", depending on where
        // the PEM's own `/` characters fall; both are file-system errors.
        "(os error",
    );
}

// ---- MySQL ---------------------------------------------------------------

#[tokio::test]
async fn mysql_verify_identity_with_the_right_ca_connects() {
    let f = fake(Kind::Mysql, "server").await;
    let q = format!("ssl-mode=VERIFY_IDENTITY&ssl-ca={}", pem("ca.pem"));
    assert_passed_tls(&connect(&my_url(f.port, &q)).await, &f);
}

#[tokio::test]
async fn mysql_verify_identity_with_the_wrong_ca_fails() {
    let f = fake(Kind::Mysql, "server").await;
    let q = format!("ssl-mode=VERIFY_IDENTITY&ssl-ca={}", pem("other-ca.pem"));
    let r = connect(&my_url(f.port, &q)).await;
    assert_stopped_by_client(&r, &f, UNKNOWN_ISSUER);
    println!("MySQL wrong CA: {}", r.unwrap_err());
}

#[tokio::test]
async fn mysql_verify_identity_checks_the_host_name_verify_ca_does_not() {
    let f = fake(Kind::Mysql, "badname").await;
    let ca = pem("ca.pem");
    let ident = connect(&my_url(
        f.port,
        &format!("ssl-mode=VERIFY_IDENTITY&ssl-ca={ca}"),
    ))
    .await;
    assert_stopped_by_client(&ident, &f, BAD_NAME);
    let ca_only = connect(&my_url(f.port, &format!("ssl-mode=VERIFY_CA&ssl-ca={ca}"))).await;
    assert_passed_tls(&ca_only, &f);
}

#[tokio::test]
async fn mysql_required_does_not_verify_even_with_the_wrong_ca() {
    let f = fake(Kind::Mysql, "server").await;
    let other = pem("other-ca.pem");
    for q in [
        "ssl-mode=REQUIRED".to_string(),
        format!("ssl-mode=REQUIRED&ssl-ca={other}"),
    ] {
        assert_passed_tls(&connect(&my_url(f.port, &q)).await, &f);
    }
}

#[tokio::test]
async fn mysql_parameter_names() {
    // `ssl-ca` and `sslca` are read; `sslrootcert` is not a MySQL parameter in
    // sqlx and is ignored, so verification then fails for a private CA.
    let f = fake(Kind::Mysql, "server").await;
    let ca = pem("ca.pem");
    for key in ["ssl-ca", "sslca"] {
        let q = format!("ssl-mode=VERIFY_IDENTITY&{key}={ca}");
        assert_passed_tls(&connect(&my_url(f.port, &q)).await, &f);
    }
    let g = fake(Kind::Mysql, "server").await;
    let q = format!("ssl-mode=VERIFY_IDENTITY&sslrootcert={ca}");
    assert_stopped_by_client(&connect(&my_url(g.port, &q)).await, &g, UNKNOWN_ISSUER);
}

#[tokio::test]
async fn mysql_ssl_ca_system_is_not_supported() {
    let f = fake(Kind::Mysql, "server").await;
    let r = connect(&my_url(f.port, "ssl-mode=VERIFY_IDENTITY&ssl-ca=system")).await;
    assert_stopped_by_client(&r, &f, NO_FILE);
    println!("MySQL ssl-ca=system: {}", r.unwrap_err());
}

// ---- Password redaction ---------------------------------------------------

/// The error a user sees when TLS verification fails must not hold the URL
/// password. Each path below is one place the error text can come from.
#[tokio::test]
async fn a_tls_failure_does_not_leak_the_password() {
    let f = fake(Kind::Postgres, "server").await;
    let q = format!("sslmode=verify-full&sslrootcert={}", pem("other-ca.pem"));
    let url = pg_url(f.port, &q);

    // sqlx's own error text (what the TUI and the AI auto-fix would show).
    let msg = connect(&url).await.unwrap_err();
    assert!(
        !msg.contains(PASSWORD),
        "sqlx error holds the password: {msg}"
    );

    // The MCP error path: redact() over the error, as `querywise mcp` does.
    let secrets = secrets_of(&url);
    let hidden = redact(&msg, &secrets);
    assert!(!hidden.contains(PASSWORD), "{hidden}");

    // Positive control: the password is found in a URL that carries the TLS
    // parameters, and redact() really removes it from text that holds it.
    // Without this, the checks above would pass even if secrets_of() missed it.
    assert!(
        secrets.iter().any(|s| s.contains(PASSWORD)),
        "secrets_of() did not find the password in {url}"
    );
    let leaky = format!("failed to connect to {url}: {msg}");
    assert!(leaky.contains(PASSWORD));
    let hidden = redact(&leaky, &secrets);
    assert!(!hidden.contains(PASSWORD), "{hidden}");
}

#[test]
fn the_binary_does_not_print_the_password_on_a_tls_failure() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (f, url) = rt.block_on(async {
        let f = fake(Kind::Postgres, "server").await;
        let q = format!("sslmode=verify-full&sslrootcert={}", pem("other-ca.pem"));
        let url = pg_url(f.port, &q);
        (f, url)
    });
    let home = fresh_dir("qw-tls-home");
    let bin = env!("CARGO_BIN_EXE_querywise");
    let run = |args: &[&str]| {
        let out = Command::new(bin)
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("cfg"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env_remove("QUERYWISE_URL")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success());
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    // One-shot mode and the MCP server's start-up failure.
    for args in [
        vec!["-u", url.as_str(), "-e", "select 1"],
        vec!["mcp", "--url", url.as_str()],
    ] {
        let text = run(&args);
        assert!(
            !text.contains(PASSWORD),
            "{args:?} printed the password:\n{text}"
        );
        // Not vacuous: the output must be the TLS failure, not a timeout.
        assert!(
            text.contains(UNKNOWN_ISSUER),
            "{args:?} did not report the TLS failure:\n{text}"
        );
    }
    assert_eq!(f.handshakes.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&home);
}

// ---- sslrootcert is only read when it is used -----------------------------

#[tokio::test]
async fn pg_require_never_reads_sslrootcert_so_a_missing_file_still_connects() {
    // sqlx-core 0.9.1 tls_rustls.rs: with accept_invalid_certs (every mode but
    // verify-ca and verify-full) the root cert path is not opened.
    let f = fake(Kind::Postgres, "server").await;
    let q = "sslmode=require&sslrootcert=/nonexistent/ca.pem";
    assert_passed_tls(&connect(&pg_url(f.port, q)).await, &f);
}

#[tokio::test]
async fn pg_verify_ca_and_verify_full_fail_on_a_missing_root_cert_file() {
    for mode in ["verify-ca", "verify-full"] {
        let f = fake(Kind::Postgres, "server").await;
        let q = format!("sslmode={mode}&sslrootcert=/nonexistent/ca.pem");
        assert_stopped_by_client(&connect(&pg_url(f.port, &q)).await, &f, NO_FILE);
    }
}

// ---- Modes that do not use TLS ---------------------------------------------

/// The client sent its login without asking for TLS, so there was no
/// handshake and the fake closed the connection.
fn assert_no_tls_attempted(r: &Result<(), String>, f: &Fake) {
    assert!(r.is_err(), "the fake closes plain connections");
    assert_eq!(f.handshakes.load(Ordering::SeqCst), 0);
    assert_eq!(f.plain.load(Ordering::SeqCst), 1, "{r:?}");
}

#[tokio::test]
async fn pg_disable_and_allow_do_not_ask_for_tls() {
    // sqlx-postgres 0.9.1 connection/tls.rs: `Allow` is a FIXME and is handled
    // exactly like `Disable`.
    for mode in ["disable", "allow"] {
        let f = fake(Kind::Postgres, "server").await;
        let r = connect(&pg_url(f.port, &format!("sslmode={mode}"))).await;
        assert_no_tls_attempted(&r, &f);
    }
}

#[tokio::test]
async fn mysql_disabled_does_not_ask_for_tls() {
    let f = fake(Kind::Mysql, "server").await;
    let r = connect(&my_url(f.port, "ssl-mode=DISABLED")).await;
    assert_no_tls_attempted(&r, &f);
}
