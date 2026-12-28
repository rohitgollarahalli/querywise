# TLS to PostgreSQL and MySQL

QueryWise connects through sqlx 0.9 (`sqlx::Any`, features `tls-rustls`, `postgres`, `mysql`). The TLS settings go in the connection URL's query string. This page lists what each parameter does, as checked by the tests named at the end, and what does not work.

## PostgreSQL

```
postgres://user:pass@db.example.com/app?sslmode=verify-full&sslrootcert=/path/to/ca.pem
```

| Parameter | Works | What it does |
| --- | --- | --- |
| `sslmode=verify-full` | yes | Encrypts, checks the certificate chain **and** that the host name in the URL is in the certificate. Use this for anything outside localhost. |
| `sslmode=verify-ca` | yes | Checks the chain, **not** the host name. |
| `sslmode=require` | yes, but unverified | Encrypts, accepts any certificate. A wrong or forged CA connects. `sslrootcert` is not even opened, so a missing file does not matter in this mode. |
| `sslmode=prefer` (default) | yes, but unverified | Tries TLS first, and falls back to an unencrypted connection if the server has no TLS (the fallback is sqlx documented behaviour, not tested here). No certificate check. |
| `sslmode=disable` | yes | No TLS. Never use this over a network you do not own. |
| `sslmode=allow` | yes, but not as documented | PostgreSQL's `allow` means "try plain first, then TLS". sqlx has not implemented that (`// FIXME: Implement ALLOW` in `sqlx-postgres` `connection/tls.rs`), so today it behaves like `disable`: no TLS at all. |
| `sslrootcert=/path/ca.pem` (also `ssl-root-cert`, `ssl-ca`) | yes | A PEM file with one or more CA certificates. It is **added to** the built-in root list, it does not replace it. The file is only read under `verify-ca` and `verify-full`, and there a missing or unreadable file is an error, not a silent fallback. A file that exists but holds no PEM certificate (empty, or the wrong format) adds nothing and gives no error of its own; the connection then fails with `UnknownIssuer`. |
| `sslcert=` / `sslkey=` (also `ssl-cert`, `ssl-key`) | read by sqlx | Client certificate and key files, for servers that ask for one. Not tested here. |
| `sslrootcert=system` | **no** | sqlx takes the value as a file name, so this looks for a file called `system` and fails (`No such file or directory`). The error does not name the file. See below for the alternative. |
| `sslrootcert=` with the PEM text itself | **no** (in a URL) | A URL value is always a file path. sqlx can take PEM text through code (`ssl_root_cert_from_pem`), which QueryWise does not use. |

The default mode `prefer` is not secure against an attacker on the network: they can make the server look like it has no TLS, or present their own certificate. For a cloud database, set `sslmode=verify-full`.

## MySQL and MariaDB

```
mysql://user:pass@db.example.com/app?ssl-mode=VERIFY_IDENTITY&ssl-ca=/path/to/ca.pem
```

| Parameter | Works | What it does |
| --- | --- | --- |
| `ssl-mode=VERIFY_IDENTITY` (also `sslmode`) | yes | Encrypts, checks the chain and the host name. Use this outside localhost. |
| `ssl-mode=VERIFY_CA` | yes | Checks the chain, not the host name. |
| `ssl-mode=REQUIRED` | yes, but unverified | Encrypts, accepts any certificate. A wrong CA connects. |
| `ssl-mode=PREFERRED` (default) | yes, but unverified | Uses TLS if the server offers it, otherwise connects unencrypted. |
| `ssl-mode=DISABLED` | yes | No TLS. |
| `ssl-ca=/path/ca.pem` (also `sslca`) | yes | A PEM file of CA certificates, added to the built-in root list. |
| `ssl-cert=` / `ssl-key=` (also `sslcert`, `sslkey`) | read by sqlx | Client certificate and key. Not tested here. |
| `sslrootcert=` | **no** | This is the PostgreSQL name. On a MySQL URL it is ignored, so a private CA is then not trusted and `VERIFY_IDENTITY` fails. Use `ssl-ca`. |
| `ssl-ca=system` | **no** | Treated as a file name, like `sslrootcert=system` above. |

## Which root certificates are trusted

QueryWise builds sqlx with `tls-rustls`, which in sqlx 0.9 is `tls-rustls-ring-webpki`: the trust list is the Mozilla root bundle compiled into the binary (the `webpki-roots` crate). It is **not** the operating system's certificate store. So:

- A server whose certificate comes from a CA in that bundle verifies without any file.
- A private CA, or a provider CA that is not in the bundle (a cloud provider's own root, a company CA), needs `sslrootcert` / `ssl-ca` pointing at its PEM file.
- A CA you installed in the operating system does **not** count. Point `sslrootcert` / `ssl-ca` at its file instead.
- `sslrootcert=system` is not a way to ask for the operating system's list. Using the OS store would need the `tls-rustls-ring-native-roots` sqlx feature, which QueryWise does not enable.

Source: `sqlx-core-0.9.1/src/net/tls/tls_rustls.rs` (`import_root_certs`, and the code that adds the `root_cert_path` certificates to that store) and `src/net/tls/mod.rs` (`CertificateInput::from`, which is why `system` is a file name).

## Passwords in TLS errors

A failed TLS connection says, for example, `invalid peer certificate: UnknownIssuer` or `certificate not valid for name "localhost"`. The error text sqlx produces does not contain the URL or its password, and the MCP server's `redact` removes both anyway.

## How this is tested

- `tests/tls_handshake_test.rs` runs in a plain `cargo test` on Linux, with no Docker. A small fake PostgreSQL and MySQL server speaks just far enough to do the TLS handshake with certificates from `tests/tls/gen-certs.sh`. It covers the verify modes with the right and the wrong CA, the host-name check, `require` and `REQUIRED` accepting a wrong CA, `require` ignoring a missing `sslrootcert`, the parameter aliases, `sslrootcert=system`, `disable`, `allow` and `DISABLED` not asking for TLS, and the password not appearing in the output of `querywise -e` and `querywise mcp` (which must name the TLS failure). Not covered: `prefer` falling back to plain when the server has no TLS, and MySQL `PREFERRED`; those rows describe sqlx's documented behaviour.
- `tests/tls_db_test.rs` runs the same cases against a real PostgreSQL 16 and MySQL 8.4 that serve TLS with that CA, and asks the server whether the session is encrypted. CI starts them in the `db-integration` job (`tests/tls/run-servers.sh`). To run it yourself, see the comments at the top of `tests/tls/run-servers.sh` (needs Docker).

The certificates are made at test time and never committed.
