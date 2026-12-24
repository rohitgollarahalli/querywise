# README demo

`demo.gif` is recorded with [vhs](https://github.com/charmbracelet/vhs) from `demo.tape`. It shows, in about 23 seconds:

1. Browsing the schema (`users` and its columns).
2. A `SELECT` with a join. `users.email` and `users.ssn` come back as `***`, because `config/querywise/config.toml` masks them.
3. A `DELETE` refused by safe mode (on by default).

The natural-language step is left out on purpose: it needs an AI provider (an API key, or a local Ollama), and the recording should not depend on one. Everything shown is plain SQL.

## Files

- `make_demo_db.py` creates `demo.db` (SQLite, fake rows only; Python standard library). `demo.db` is git-ignored.
- `config/querywise/config.toml` holds the mask rules. The tape points `XDG_CONFIG_HOME` here, so your own config is never used or changed.
- `demo.tape` is the vhs script.

## Re-record

Linux only: on macOS the `dirs` crate ignores `XDG_CONFIG_HOME`, so your real config would be used. Run vhs from the repo root (the tape uses paths relative to it):

```bash
cargo build --release
vhs demo/demo.tape
```

The tape puts `target/release` on `PATH`, rebuilds `demo.db` and writes `demo/demo.gif`. vhs needs `ttyd` and `ffmpeg` on `PATH`.

Recorded with vhs v0.12.2, ttyd 1.7.7, ffmpeg 7.1, Python 3.13, theme Catppuccin Mocha, 1200x640, 12 fps.
