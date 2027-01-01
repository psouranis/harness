# Audit notes

Date: 2026-12-29. Scope: the `harn` workspace at `crates/*` (`core`, `store`,
`harness-opencode`, `harness-pi`, `app`), its shell/frontend helpers, and the
user documentation in `docs/`, `evals/README.md`, and `README.md`.

The audit looked for correctness defects, unsafe path handling, request
hardening gaps, stale-state bugs, non-deterministic tests, and documentation
drift. This file records what was repaired, the evidence for each repair, the
verification actually run, and the items deliberately left as documented
behaviour.

## Repairs

| # | Severity | Area | Finding | Repair |
|---|---|---|---|---|
| 1 | Medium | `crates/app/src/openai.rs` | `POST /v1/chat/completions` parsed JSON regardless of `Content-Type`. A browser page could send a CORS-simple `text/plain` request to a keyless loopback gateway and trigger agent turns (writes in the workspace, model usage) without reading the response. | `POST /v1/chat/completions` now requires `application/json` (parameters allowed) and returns `415` otherwise. `415` has a proper reason phrase. Test: `rejects_chat_posts_that_are_not_json`. Updated the chunked-body test to send the header. |
| 2 | Medium | `crates/core/src/state.rs` | `StateStore::{read,write,remove}` and `LockGuard::acquire` put `profile` straight into a path. Board routes such as remove/editor acquire the profile lock before `Core` validates the id, so a crafted profile id (`../...`) could create/remove a `.lock` file or read an arbitrary `.json` state file. | Both APIs validate ids with `validate_id`. `StateStore::list` ignores state files whose stored profile does not match the file stem or is invalid. Test: `state_and_lock_paths_reject_unsafe_profile_ids`. |
| 3 | Medium | `crates/harness-opencode/src/sources.rs` | `fetch_plugin` used an unvalidated name from `name@git+URL` (and npm package names) as a directory under the temp folder. A spec such as `../x@git+https://...` could clone into and later delete a directory outside the temp checkout. | Git spec names must pass `valid_name`; npm specs cannot be empty, control-bearing, or start with `-`; extracted package directory names are checked before use. Test: `fetch_rejects_unsafe_plugin_names_before_spawning_tools`. |
| 4 | Medium | `crates/app/src/eval.rs` | Suite `name` and case `id` were used verbatim in output paths (`state/evals/<stamp>-<name>`, `<out>/cases/<id>-<run>`), allowing `..`/slashes to escape the run folder. Duplicate case ids overwrote each other's `result.json`, JSONL suites accepted zero cases, invalid `--repeat`/`--timeout` values silently fell back to defaults, and `prepare` used the default harness directory instead of the profile's harness. | Added `safe_output_name` and collision-free `case_directory_names`; default output directories are sanitized; case dirs get a numeric suffix on collision. Numeric flags and missing values now error. `prepare` resolves the profile's harness. Tests: `output_names_are_safe_and_case_directories_do_not_collide`, extended `loads_a_suite`. |
| 5 | Low-Medium | `crates/harness-opencode/src/{context,prompt,verify}.rs` | Several `opencode api get` calls hardcoded `"opencode"` and ignored `HARNESSER_OPENCODE_BIN`, contrary to the documented override. `context::measure` and `verify::capture` generated into the default harness directory instead of the profile's harness, and `verify` could leave its probe plugin behind when spawning failed. | All calls go through `launch::program()`; generated dirs use the profile's harness; scratch work dirs use the unique temp helper; the probe file is removed even if spawn fails. |
| 6 | Low-Medium | `crates/app/src/board_data.rs` | Board background jobs called OpenCode-only modules (measure, verify, agent prompt, plugin text, latest prompt, overlay) without checking the profile harness capability; a Pi profile could run OpenCode against a Pi config. | `validate_job_request` now checks the matching `Capability` (`Context`, `Verify`, `Preview`, `Prompt`, `Overlay`) and returns a clear input error. Test harnesses in board tests declare `supports` so existing route tests still exercise the paths. |
| 7 | Low | `crates/core/src/util.rs` | `atomic_write` temp names used only target name + pid + whole seconds, so concurrent writers in one process could collide; failed writes left temp files behind. | Temp names include nanoseconds and a process-wide atomic counter; temp files are removed on write/sync/rename failure. Added `temp_dir(prefix)` for unique scratch directories. Tests: `concurrent_atomic_writes_never_collide_on_the_temp_file`, `failed_write_removes_its_temporary_file`. |
| 8 | Low | `crates/harness-pi/src/lib.rs` | `ApplyMode::Live` pruned managed `prompts/` and `skills/` but left stale root files such as `AGENTS.md` or `settings.json` after instructions/settings were removed. | Live apply removes non-desired root files/symlinks, and full apply uses `remove_any` so a symlinked destination is not followed. Test: `live_apply_removes_stale_generated_files`. |
| 9 | Low | `crates/app/src/board_store.rs` | Remote store HTTP responses were read without an explicit size limit (unlike the bundle fetch). | Responses are bounded to 64 MiB before parsing. |
| 10 | Test reliability | `crates/harness-opencode/src/overlay.rs` | `temp_core` built its temp name from `Arc::new(())` as a pointer. `()` is zero-sized, so the pointer is a constant; parallel tests in the same second shared one directory. This caused an observed flaky failure in `doctor_reports_broken_overlay_entries_and_invalid_patches`. | Uses an atomic counter through `util::temp_dir`; parallel overlay tests now have distinct roots. |
| 11 | Docs | `docs/usage.md`, `evals/README.md`, `README.md`, CLI help | `usage.md` required Rust 1.80 while `Cargo.toml` requires 1.85; gateway docs omitted the JSON content-type requirement; eval docs did not mention sanitized case directories; `harn help` described `store` incorrectly; README did not link audit notes. | Corrected all four and linked this file. |

## Reviewed and left as documented

- **No `unsafe` blocks in workspace source.** `cargo clippy --workspace
  --all-targets -- -D warnings` is clean after the changes.
- **Local board trust model.** `handle_head` enforces the exact `Host`, rejects
  bad `Origin`s, requires `Origin` on `/api/*` POSTs, and `require_json`
  requires `application/json`; responses carry CSP and nosniff headers. Any
  local process can still reach the loopback board while it runs, as
  `docs/usage.md` states.
- **Service auth.** `/v1/*` and board routes on the service listener require a
  constant-time Bearer/Basic token check; `/health` is intentionally
  unauthenticated. Profile bundles validate paths and sizes before writing.
- **Boxes/gate.** Site proxying checks the SNI name and only dials public
  addresses; model keys are kept outside the box. The documented caveats in
  `docs/boxes.md` remain accurate.
- **Redaction is best effort.** `redact::line`/`redact::json` cover the common
  command/config shapes and are tested; arbitrary prose secrets remain a
  documented privacy limit for stored session logs and prompt views.
- **FNV-1a hashes** for profile revisions, bundle ETags, file editor hashes and
  plugin source fingerprints are stability/concurrency stamps, not
  authentication or tamper evidence. This matches their doc comments.
- **Scratch directories with fixed names** (`implsrc::clone_dir`, test helpers
  using process ids) were left alone; they are not request-reachable and
  changing them would expand this patch beyond the findings above.

## Verification run

From the `audit-repairs` worktree:

```sh
cargo fmt --all -- --check          # passed
cargo clippy --workspace --all-targets -- -D warnings   # passed
cargo test --workspace              # all passed
```

Test counts after the repairs:

- `harnesser-core`: 60 passed
- `harnesser-opencode`: 93 passed
- `harnesser-pi`: 3 passed
- `harnesser-store`: 14 passed (including task-statistics and log-limit tests added after the audit)
- `harnesser` (binary): 66 passed
- plus doc tests (0)

Not run as part of this audit: `make plugin-test` (requires Bun and frontend
dependencies), `make plugin-build`, and live OpenCode/Pi model turns. Box tests
that require `bwrap`/`pasta`/systemd are part of `cargo test`; any test that
skips itself on a host without those tools reports as passed, as before.
