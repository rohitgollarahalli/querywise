## What changed

<!-- One or two sentences: what does this PR change? -->

Fixes #<issue number> <!-- delete this line if there is no issue, e.g. a typo fix -->

## Why

<!-- What problem does this solve? Skip if the issue already says it. -->

## How I tested it

<!-- Commands you ran, and what you checked by hand.
For a bug fix: how you saw the bug before, and how you confirmed it's gone.
We can't review without this, so please fill it in. -->

## Checklist

- [ ] I read every line of my change and can explain it
- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` all pass, and I didn't edit existing tests just to make them pass
- [ ] I read the code around my change and checked I didn't break anything nearby
- [ ] If behaviour changed, I added or updated tests (a bug fix starts with a test that fails without the fix)
- [ ] If users will notice the change, I updated the README

## Security

- [ ] My change doesn't touch safe mode / read-only checks, column masking, SQL building, the MCP server, API keys or network calls
- [ ] If it does: it fails closed, a test covers that, no keys or passwords are logged, and any new dependency is explained ([Security](https://github.com/rohitgollarahalli/querywise/blob/main/CONTRIBUTING.md#security))
