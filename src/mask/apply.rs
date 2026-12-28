//! Replaces the values of masked columns in a finished result.

use super::plan::{Plan, PlanMode, Seg};
use super::rules::{MaskConfig, MaskMode};
use crate::db::QueryResult;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::path::Path;

/// What shows in place of a value.
pub const REDACTED: &str = "***";

/// The secret behind `mode = "hash"`: equal values give equal hashes, but
/// nobody without the key can check a guess against them.
#[derive(Clone)]
pub struct MaskKey([u8; 32]);

impl std::fmt::Debug for MaskKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaskKey(..)")
    }
}

impl MaskKey {
    pub fn from_bytes(b: [u8; 32]) -> Self {
        Self(b)
    }

    /// Reads `path` (64 hex characters), or creates it with 32 random bytes,
    /// readable by the current user only. Losing the file changes every hash.
    pub fn load_or_create(path: &Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => return Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|e| std::io::Error::other(format!("no random bytes: {e}")))?;
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(mut f) => {
                f.write_all(hex.as_bytes())?;
                f.sync_all()?;
                Ok(Self(bytes))
            }
            // Another process created it first: use its key.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Self::parse(&std::fs::read_to_string(path)?)
            }
            Err(e) => Err(e),
        }
    }

    fn parse(text: &str) -> std::io::Result<Self> {
        let t = text.trim();
        let bad = || std::io::Error::other("mask.key is not 64 hex characters");
        if t.len() != 64 || !t.is_ascii() {
            return Err(bad());
        }
        let mut b = [0u8; 32];
        for (i, byte) in b.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
        }
        Ok(Self(b))
    }

    fn hash(&self, text: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(text.as_bytes());
        let out = mac.finalize().into_bytes();
        let hex: String = out.iter().take(6).map(|b| format!("{b:02x}")).collect();
        format!("h:{hex}")
    }
}

/// `value` shown under `mode`.
pub fn mask_cell(mode: MaskMode, key: Option<&MaskKey>, value: &str) -> String {
    // A cell cut by the size cap is not the real value: a hash of it would
    // not match the same value elsewhere, and its tail is the marker.
    let cut = value.ends_with(" bytes in all]") && value.contains("… [truncated, ");
    // SQL NULL arrives as the text "NULL" (the driver layer has no separate
    // null), so it cannot be told from the string 'NULL'. It must not stand
    // out among the masked values of its column:
    // - `hash`: it is hashed like any value, so the NULL rows are not the
    //   only ones without a hash. All NULLs share one hash, and which hash
    //   that is can be found out (an outer join that matches nothing shows
    //   it), so which rows are NULL is visible under `hash`. A known limit.
    // - `partial`: nothing of it is shown, like any value too short to show
    //   a tail of (its tail would be "LL").
    if value == "NULL" && matches!(mode, MaskMode::Partial(_)) {
        return REDACTED.to_string();
    }
    match mode {
        MaskMode::Hash if !cut => match key {
            Some(k) => k.hash(value),
            // No key (the key file could not be made): fail closed.
            None => REDACTED.to_string(),
        },
        MaskMode::Partial(keep) if !cut => {
            let keep = keep as usize;
            let n = value.chars().count();
            if n >= 2 * keep {
                let tail: String = value.chars().skip(n - keep).collect();
                format!("{REDACTED}{tail}")
            } else {
                REDACTED.to_string()
            }
        }
        _ => REDACTED.to_string(),
    }
}

/// What `apply` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to mask (or masking is off).
    Untouched,
    /// `n` columns were replaced.
    Masked(usize),
    /// The plan and the real result disagree (a table changed after the
    /// schema was read, or an unexpected shape): every column was replaced.
    Mismatch,
}

/// Whether `plan` can be applied to a result with these column names: the
/// number and the names of the plain columns are what the plan expects. When
/// not, the schema the plan came from is out of date.
pub fn fits(plan: &Plan, cfg: &MaskConfig, columns: &[String]) -> bool {
    match &plan.mode {
        PlanMode::Segs(segs) => per_column(segs, cfg, columns).is_some(),
        _ => true,
    }
}

/// Masks `result` in place as `plan` says.
pub fn apply(
    plan: &Plan,
    cfg: &MaskConfig,
    key: Option<&MaskKey>,
    result: &mut QueryResult,
) -> Outcome {
    let n = result.columns.len();
    let actions: Vec<Option<MaskMode>> = match &plan.mode {
        PlanMode::Off | PlanMode::Clear => return Outcome::Untouched,
        PlanMode::All => vec![Some(MaskMode::Redact); n],
        PlanMode::Segs(segs) => match per_column(segs, cfg, &result.columns) {
            Some(a) => a,
            None => {
                replace(result, &vec![Some(MaskMode::Redact); n], key);
                return Outcome::Mismatch;
            }
        },
    };
    let count = actions.iter().filter(|a| a.is_some()).count();
    replace(result, &actions, key);
    if count == 0 {
        Outcome::Untouched
    } else {
        Outcome::Masked(count)
    }
}

fn replace(result: &mut QueryResult, actions: &[Option<MaskMode>], key: Option<&MaskKey>) {
    result.masked_columns = result
        .columns
        .iter()
        .zip(actions)
        .filter(|(_, a)| a.is_some())
        .map(|(c, _)| c.clone())
        .collect();
    for (r, row) in result.rows.iter_mut().enumerate() {
        for (c, (cell, action)) in row.iter_mut().zip(actions).enumerate() {
            if let Some(mode) = action {
                *cell = mask_cell(*mode, key, cell);
                // A masked value is text, never NULL, in every output format.
                if let Some(flag) = result.null_cells.get_mut(r).and_then(|n| n.get_mut(c)) {
                    *flag = false;
                }
            }
        }
        if let Some(nulls) = result.null_cells.get_mut(r) {
            for flag in nulls.iter_mut().skip(actions.len()) {
                *flag = false;
            }
        }
        // A row longer than the header would be a driver bug; hide the rest.
        for cell in row.iter_mut().skip(actions.len()) {
            *cell = REDACTED.to_string();
        }
    }
}

/// One action per result column, or `None` when the plan does not fit.
fn per_column(segs: &[Seg], cfg: &MaskConfig, headers: &[String]) -> Option<Vec<Option<MaskMode>>> {
    let n = headers.len();
    let fixed = segs.iter().filter(|s| matches!(s, Seg::Col { .. })).count();
    let opq = segs.len() - fixed;
    let opq_width = match opq {
        0 if n == fixed => 0,
        1 if n >= fixed => n - fixed,
        _ => return None,
    };
    let mut out = Vec::with_capacity(n);
    let mut pos = 0;
    for seg in segs {
        match seg {
            Seg::Col { action, plain } => {
                if let Some(name) = plain {
                    // ASCII case only: every database reports a name it
                    // was given, at most with its ASCII letters folded.
                    if !headers[pos].eq_ignore_ascii_case(name) {
                        return None;
                    }
                }
                out.push(*action);
                pos += 1;
            }
            Seg::Opq(o) => {
                for h in &headers[pos..pos + opq_width] {
                    let lower = h.to_lowercase();
                    out.push(if o.unknown {
                        Some(MaskMode::Redact)
                    } else if let Some(m) = cfg.mode_for_name(h) {
                        Some(m)
                    } else if o.names.contains(&lower) {
                        Some(MaskMode::Redact)
                    } else {
                        None
                    });
                }
                pos += opq_width;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> MaskKey {
        MaskKey::from_bytes([b; 32])
    }

    #[test]
    fn hash_output_is_stable_across_crate_upgrades() {
        // Masked values must not change when hmac/sha2 are upgraded, or a
        // value hashed before the upgrade no longer matches the same value
        // after it. Expected: HMAC-SHA256(key = 32 x 0x07, "alice@example.com"),
        // first 6 bytes, computed outside Rust (Python hmac).
        assert_eq!(
            mask_cell(MaskMode::Hash, Some(&key(7)), "alice@example.com"),
            "h:09870f7a5555"
        );
    }

    #[test]
    fn apply_redact_hash_partial() {
        let k = key(1);
        assert_eq!(mask_cell(MaskMode::Redact, Some(&k), "bob@x.com"), "***");
        let h = mask_cell(MaskMode::Hash, Some(&k), "bob@x.com");
        assert!(h.starts_with("h:") && h.len() == 14, "{h}");
        assert!(h[2..].chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(h, mask_cell(MaskMode::Hash, Some(&k), "bob@x.com"));
        assert_ne!(h, mask_cell(MaskMode::Hash, Some(&k), "bob@x.co"));
        // A different key gives a different hash: no lookup table of emails.
        assert_ne!(h, mask_cell(MaskMode::Hash, Some(&key(2)), "bob@x.com"));
        assert_eq!(
            mask_cell(MaskMode::Partial(4), None, "4111111111111111"),
            "***1111"
        );
        assert_eq!(mask_cell(MaskMode::Partial(4), None, "12345678"), "***5678");
        // Shorter than 2*keep: nothing of it shows.
        assert_eq!(mask_cell(MaskMode::Partial(4), None, "1234567"), "***");
        assert_eq!(
            mask_cell(MaskMode::Partial(2), None, "日本語です"),
            "***です"
        );
    }

    #[test]
    fn apply_null_does_not_stand_out() {
        // SQL NULL reaches us as the text "NULL". In `hash` mode it gets a
        // hash like every value (a `***` among hashes would mark the NULL
        // rows); in `partial` mode it is too short to show a tail of, like
        // any short value.
        let k = key(1);
        let h = mask_cell(MaskMode::Hash, Some(&k), "NULL");
        assert!(h.starts_with("h:") && h.len() == 14, "{h}");
        assert_eq!(h, mask_cell(MaskMode::Hash, Some(&k), "NULL"));
        assert_ne!(h, mask_cell(MaskMode::Hash, Some(&k), "null"));
        assert_eq!(mask_cell(MaskMode::Hash, None, "NULL"), "***");
        assert_eq!(mask_cell(MaskMode::Partial(1), None, "NULL"), "***");
        assert_eq!(mask_cell(MaskMode::Partial(2), None, "NULL"), "***");
        assert_eq!(mask_cell(MaskMode::Redact, None, "NULL"), "***");
        assert_eq!(mask_cell(MaskMode::Partial(2), None, "NULLS"), "***LS");
    }

    #[test]
    fn apply_hash_without_key_redacts() {
        assert_eq!(mask_cell(MaskMode::Hash, None, "a"), "***");
    }

    #[test]
    fn apply_truncated_cells_are_redacted_not_hashed() {
        let cell = "abc… [truncated, 99 bytes in all]";
        assert_eq!(mask_cell(MaskMode::Hash, Some(&key(1)), cell), "***");
        assert_eq!(mask_cell(MaskMode::Partial(2), None, cell), "***");
    }

    #[test]
    fn apply_key_file_is_created_private_and_reused() {
        let dir = std::env::temp_dir().join(format!("qw-mask-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sub").join("mask.key");
        let a = MaskKey::load_or_create(&path).unwrap();
        let b = MaskKey::load_or_create(&path).unwrap();
        assert_eq!(a.0, b.0);
        assert_ne!(a.0, [0u8; 32]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::write(&path, "nonsense").unwrap();
        assert!(MaskKey::load_or_create(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
